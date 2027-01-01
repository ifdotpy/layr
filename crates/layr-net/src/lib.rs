#![cfg_attr(test, allow(clippy::disallowed_methods))]
//! `layr-net`: Cryptographic `Peer` identity, 1-command LAN pairing, HTTP/1.1+HTTP/2 peer
//! protocol (including `--on <peer>` remote run), unified `Remote` mesh (`peer://`, `layr://`,
//! `s3://`, `git://`), and priority-ordered `ReadThroughCascade` (ADR-0007, ADR-0008).

pub mod cascade;
pub mod fetch_warm;
pub mod gc_coord;
pub mod http_client;
pub mod negotiate;
pub mod pairing;
pub mod peer;
pub mod policy;
pub mod protocol;
pub mod remote;
pub mod s3_sigv4;
pub mod transfer;
mod util;
pub mod wire;

pub use cascade::{CascadeStats, PeerActionCache, ReadThroughCascade};
pub use fetch_warm::{StreamWarmReport, stream_fetch_and_warm_cache};
pub use gc_coord::GcCoordinator;
pub use http_client::{LocalLoopbackClient, LoopbackError, LoopbackResponse, MeteredBufferedResponse, MeteredHttpClient};
pub use pairing::{
    ConsumedPairGrant, DEFAULT_PAIR_TTL_SECS, PairGrantedLayer, PairOutcome, PairRequest, PairResponse, PeerPairState,
    caps_for_role, generate_pair_code, handle_pair_request, pair_with_peer, pair_with_peer_async,
};
pub use peer::{
    HEADER_PEER, HEADER_SIG, HEADER_TS, LayerKeyRotationReport, MAX_CLOCK_SKEW_SECS, RequestAuthHeaders,
    canonical_request_payload, decode_box_public, derive_peer_id, find_peer_in_home, get_peer, grant_caps, has_cap,
    has_layer_cap, has_layer_cap_for_project, list_peers, open_home_peers_db, register_peer, register_peer_in_home, remove_peer,
    revoke_caps, revoke_peer, rotate_private_layer_key, sign_request, validate_peer_record, verify_request_sig,
};
pub use policy::{
    AdminCacheGroup, AdminGcResponse, AdminProjectSummary, AdminPruneRequest, AdminPruneResponse, AdminStatusResponse,
    StorePolicy, StorePolicyState, prune_home_cache_entries, prune_project_caches, resolve_peer_client_url,
};
pub use protocol::{
    ActionCacheRecord, AttachmentRecord, CacheEntryRecord, ChangeRecord, HealthResponse, MAX_NETWORK_FRAME_RAW_LEN, MetaFetch,
    ObjectsHasRequest, ObjectsHasResponse, PROMETHEUS_CONTENT_TYPE, PeerClient, PeerServer, ProjectMetaSnapshot,
    ProjectPushRequest, ProjectPushResponse, RemoteRunHandler, RemoteRunRequest, RemoteRunResponse, WireCommitRecord,
    read_project_meta_snapshot, validate_raw_blob_frame,
};
pub use remote::{
    GitLayerSyncReport, LazyCloneReport, PullOutcome, PushOptions, RemoteTransport, S3Store, SyncReport, compute_allowed_layers,
    effective_remotes, lazy_clone_project, push_snapshot_digest, resolve_remote_policy, run_aws, sync_fetch, sync_pull,
    sync_pull_git_layers, sync_pull_if_changed, sync_push_git_layers_with_expect, sync_push_tags, sync_push_with_options,
};
pub use transfer::push_tree_closure_to_peer;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{prune_meta_snapshot_caches, sync_push};
    use layr_core::{
        CacheSyncPolicy, CommitOptions, GlobalConfig, PeerRecord, RemotePolicyConfig, Repo, SyncMode, now_unix,
        verify_peer_signature,
    };
    use layr_objects::{GitObjKind, ObjectPool};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;

    struct TempDir(std::path::PathBuf);
    impl std::ops::Deref for TempDir {
        type Target = std::path::Path;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }
    impl AsRef<std::path::Path> for TempDir {
        fn as_ref(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl AsRef<std::ffi::OsStr> for TempDir {
        fn as_ref(&self) -> &std::ffi::OsStr {
            self.0.as_os_str()
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tmp_dir(name: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!("layr2-net-{}-{}-{}", name, std::process::id(), rand::random::<u32>()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    /// Peer GC pruners walk every project; one written by a newer Layr is skipped untouched.
    #[test]
    fn home_pruners_skip_a_project_from_a_newer_layr() {
        let home = tmp_dir("newer-schema-prune");
        let repo = Repo::init(&*home, "app").unwrap();
        repo.db.write(|tx| {
            for i in 0..3i64 {
                tx.execute(
                    "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at) VALUES(?1, 'cargo', 'linux', 'x86_64', 'rust', '00', 0, 10, ?2, ?2)",
                    rusqlite::params![format!("c{i}"), i],
                )?;
            }
            Ok(())
        }).unwrap();
        let bump = |d: i32| {
            repo.db
                .write(|tx| {
                    let v: i32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
                    tx.pragma_update(None, "user_version", v + d)?;
                    Ok(())
                })
                .unwrap()
        };
        bump(1);
        assert_eq!(prune_home_cache_entries(&home, 1).unwrap(), 0);
        bump(-1);
        assert_eq!(prune_home_cache_entries(&home, 1).unwrap(), 2, "control: the same rows are pruned by a current schema");
    }

    fn init_named_home(name: &str, peer_name: &str) -> TempDir {
        let home = tmp_dir(name);
        let mut cfg = GlobalConfig::load_or_init(&home).unwrap();
        cfg.peer.name = peer_name.to_string();
        cfg.peer.email = format!("{peer_name}@layr.local");
        cfg.save(&home).unwrap();
        home
    }

    fn commit_layer(repo: &Repo, line: &str, msg: &str, layer: Option<&str>) -> Vec<layr_core::CommitRecord> {
        repo.commit(line, CommitOptions { message: msg.into(), layer: layer.map(str::to_owned), ..Default::default() }).unwrap()
    }

    async fn bind_and_pair(
        home_a: &Path,
        home_b: &Path,
        server_project: Option<&str>,
        client_project: Option<&str>,
        layers: Vec<String>,
    ) -> (PeerServer, PairOutcome) {
        let pair_state =
            Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, layers.clone(), server_project.map(str::to_owned)));
        let code = pair_state.code();
        let server_a = PeerServer::bind(home_a, "127.0.0.1:0", Some(pair_state), None).await.unwrap();
        let outcome =
            pair_with_peer_async(home_b, client_project, &server_a.local_addr().to_string(), &code, layers).await.unwrap();
        (server_a, outcome)
    }

    #[test]
    fn transport_url_parsing_covers_all_four_transports() {
        assert_eq!(
            RemoteTransport::parse("peer://10.0.0.2:7700").unwrap(),
            RemoteTransport::Peer { base_url: "http://10.0.0.2:7700".to_string() }
        );
        assert_eq!(
            RemoteTransport::parse("http://127.0.0.1:8080/").unwrap(),
            RemoteTransport::Peer { base_url: "http://127.0.0.1:8080".to_string() }
        );
        assert_eq!(
            RemoteTransport::parse("layr://cloud.layr.dev").unwrap(),
            RemoteTransport::LayrCloud { base_url: "https://cloud.layr.dev".to_string() }
        );
        assert_eq!(
            RemoteTransport::parse("layr://127.0.0.1:9000").unwrap(),
            RemoteTransport::LayrCloud { base_url: "http://127.0.0.1:9000".to_string() }
        );
        assert_eq!(
            RemoteTransport::parse("s3://garage-bucket/layr/prod").unwrap(),
            RemoteTransport::S3 {
                bucket: "garage-bucket".to_string(),
                prefix: "layr/prod".to_string(),
                endpoint: None,
                local_dir: None,
            }
        );
        assert_eq!(
            RemoteTransport::parse("https://github.com/org/repo").unwrap(),
            RemoteTransport::Git { url: "https://github.com/org/repo".to_string() }
        );
        assert_eq!(
            RemoteTransport::parse("git://git.internal/app.git").unwrap(),
            RemoteTransport::Git { url: "git://git.internal/app.git".to_string() }
        );
        assert_eq!(
            RemoteTransport::parse("/tmp/bare-repo.git").unwrap(),
            RemoteTransport::Git { url: "/tmp/bare-repo.git".to_string() }
        );
    }

    /// A synced `refs/remotes/*` move reaches every line's `.git`, so resolving it later is not refused as drift.
    #[test]
    fn synced_remote_tracking_ref_is_mirrored_into_line_git() {
        let home = init_named_home("sync-remote-ref", "studio-1");
        let repo = Repo::init(&home, "demo").unwrap();
        let main = repo.project_dir.join("lines/main");
        std::fs::write(main.join("a.txt"), "1").unwrap();
        let c1 = commit_layer(&repo, "main", "one", None)[0].oid.clone();
        std::fs::write(main.join("a.txt"), "2").unwrap();
        let c2 = commit_layer(&repo, "main", "two", None)[0].oid.clone();
        let name = "refs/remotes/studio/main";
        let names = [name, "refs/tags/build", "refs/heads/peer-branch"];
        let push = |oid: &str| protocol::ProjectPushRequest {
            refs: names
                .map(|n| layr_core::RefRecord {
                    layer: "main".into(),
                    name: n.into(),
                    target_oid: oid.into(),
                    immutable: false,
                    updated_at: 1,
                })
                .into(),
            ..Default::default()
        };
        for oid in [&c1, &c2] {
            protocol::apply_project_meta_checked(&repo, &push(oid), None, "test").unwrap();
            for n in names {
                let out = std::process::Command::new("git").current_dir(&main).args(["rev-parse", n]).output().unwrap();
                assert!(out.status.success(), "{n}");
                assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), oid.as_str());
            }
            assert_eq!(repo.resolve_single_rev(Some("main"), "main", "studio/main").unwrap().as_deref(), Some(oid.as_str()));
        }
    }

    #[test]
    fn peer_registry_crud_and_ed25519_sig_verification() {
        let home = init_named_home("peer-crud", "studio-1");
        let repo = Repo::init(&home, "demo").unwrap();

        let peer_b_home = init_named_home("peer-crud-b", "studio-2");
        let cfg_b = GlobalConfig::load_or_init(&peer_b_home).unwrap();
        let rec_b = PeerRecord {
            peer_id: cfg_b.peer.id.clone(),
            name: cfg_b.peer.name.clone(),
            pub_sign: cfg_b.peer.sign_public_b64.clone(),
            pub_box: cfg_b.peer.box_public_b64.clone(),
            caps: vec!["read".into()],
            added_at: 12_345,
        };
        // Invalid PeerRecords must be rejected without writing to the DB.
        let mut bad_id = rec_b.clone();
        bad_id.peer_id = "deadbeefdeadbeefdeadbeef".into();
        let mut bad_sign = rec_b.clone();
        bad_sign.pub_sign = "not-base64!!!".into();
        let mut bad_box = rec_b.clone();
        bad_box.pub_box = "AAAA".into();
        for bad in [&bad_id, &bad_sign, &bad_box] {
            assert!(register_peer(&repo.db, bad).is_err());
        }
        assert!(get_peer(&repo.db, &bad_id.peer_id).unwrap().is_none());
        assert!(get_peer(&repo.db, &rec_b.peer_id).unwrap().is_none());

        register_peer(&repo.db, &rec_b).unwrap();
        assert_eq!(get_peer(&repo.db, &cfg_b.peer.id).unwrap().unwrap().added_at, 12_345);

        // Zero and negative added_at fall back to current unix time on initial insert.
        for (idx, ts) in [(0, 0i64), (1, -1i64)] {
            let h = init_named_home(&format!("peer-ts-{idx}"), &format!("ts-{idx}"));
            let cfg = GlobalConfig::load_or_init(&h).unwrap();
            let rec = PeerRecord {
                peer_id: cfg.peer.id.clone(),
                name: cfg.peer.name.clone(),
                pub_sign: cfg.peer.sign_public_b64.clone(),
                pub_box: cfg.peer.box_public_b64.clone(),
                caps: vec!["read".into()],
                added_at: ts,
            };
            register_peer(&repo.db, &rec).unwrap();
            assert!(get_peer(&repo.db, &cfg.peer.id).unwrap().unwrap().added_at > 1_000_000_000);
        }

        let listed = list_peers(&repo.db).unwrap();
        assert!(listed.iter().any(|p| p.peer_id == cfg_b.peer.id));

        let fetched = get_peer(&repo.db, &cfg_b.peer.id).unwrap().unwrap();
        assert_eq!(fetched.name, "studio-2");
        assert!(has_cap(&fetched, "read"));
        assert!(!has_cap(&fetched, "write"));

        let upgraded = grant_caps(&repo.db, &cfg_b.peer.id, &["write".into(), "run".into()]).unwrap();
        assert!(has_cap(&upgraded, "write"));
        assert!(has_cap(&upgraded, "run"));

        let headers = sign_request(&cfg_b.peer, "POST", "/v2/objects/has", b"{\"blobs\":[]}").unwrap();
        verify_request_sig(&upgraded, "POST", "/v2/objects/has", &headers.ts, b"{\"blobs\":[]}", &headers.sig).unwrap();

        // Tampered body must fail Ed25519 signature verification!
        assert!(
            verify_request_sig(&upgraded, "POST", "/v2/objects/has", &headers.ts, b"{\"blobs\":[\"tampered\"]}", &headers.sig,)
                .is_err()
        );

        // Signed requests outside MAX_CLOCK_SKEW_SECS (including i64::MIN) must fail freshness.
        let now = now_unix();
        for (ts, expect_ok) in [
            (now - MAX_CLOCK_SKEW_SECS + 5, true),
            (now - MAX_CLOCK_SKEW_SECS - 5, false),
            (now + MAX_CLOCK_SKEW_SECS + 5, false),
            (i64::MIN, false),
        ] {
            let ts_s = ts.to_string();
            let msg = canonical_request_payload("POST", "/v2/objects/has", &ts_s, b"{}");
            let sig = cfg_b.peer.sign_bytes(&msg).unwrap();
            let res = verify_request_sig(&upgraded, "POST", "/v2/objects/has", &ts_s, b"{}", &sig);
            assert_eq!(res.is_ok(), expect_ok, "ts={ts}: {res:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_pairing_transfers_private_key_and_consumes_one_time_code() {
        let home_a = init_named_home("pair-a", "studio-1");
        let home_b = init_named_home("pair-b", "studio-2");
        let home_c = init_named_home("pair-c", "intruder");

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        repo_a.create_private_layer("private", vec![".env*".into(), "secrets/**".into()]).unwrap();
        let key_a = repo_a.layer_keys().unwrap().remove("private").unwrap();

        let pair_state = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec!["private".into()], Some("demo".into())));
        let code = pair_state.code();

        let server = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state.clone()), None).await.unwrap();
        let addr = server.local_addr().to_string();

        // Health endpoint works before pairing
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let client_b = PeerClient::new(server.http_url(), cfg_b.peer.clone()).unwrap();
        let health = client_b.health().await.unwrap();
        assert_eq!(health.name, "studio-1");

        // Unpaired peer MUST be rejected on authenticated endpoints
        assert!(client_b.has_objects(&[], &[]).await.is_err());

        // 1-command LAN pairing transfers wrapped private layer key
        let outcome = pair_with_peer_async(&home_b, Some("demo"), &addr, &code, vec!["private".into()]).await.unwrap();

        assert_eq!(outcome.remote_name, "studio-1");
        assert_eq!(outcome.remote_policy.priority, 10);
        assert_eq!(outcome.remote_policy.caches, CacheSyncPolicy::Auto);
        assert!(outcome.remote_policy.layers.contains(&"main".to_string()));
        assert!(outcome.remote_policy.layers.contains(&"private".to_string()));
        assert_eq!(outcome.unlocked_layers, vec!["private".to_string()]);
        assert!(pair_state.is_consumed());

        // Verify saved config.toml on Host B
        let cfg_b_after = GlobalConfig::load_or_init(&home_b).unwrap();
        let saved_remote = cfg_b_after.remotes.get("studio-1").unwrap();
        assert_eq!(saved_remote.priority, 10);
        assert_eq!(saved_remote.caches, CacheSyncPolicy::Auto);
        assert!(saved_remote.url.starts_with("peer://"));

        // Verify Host B can unwrap the EXACT same LayerKey for `private`!
        let repo_b = Repo::open(&home_b, "demo").unwrap();
        let key_b = repo_b.layer_keys().unwrap().remove("private").unwrap();
        assert_eq!(key_a, key_b);

        // One-time code MUST NOT be reusable!
        let replay = pair_with_peer_async(&home_c, Some("demo"), &addr, &code, vec!["private".into()]).await;
        assert!(replay.is_err(), "reused one-time pairing code must be rejected");

        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_delta_sync_push_and_pull_main_and_encrypted_private() {
        let home_a = init_named_home("sync-a", "studio-1");
        let home_b = init_named_home("sync-b", "studio-2");

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        repo_a.create_private_layer("private", vec![".env*".into()]).unwrap();

        // Create both a canonical Git `main` commit and an encrypted `private` commit on Host A
        let main_dir_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir_a.join("hello.txt"), "hello from studio-1\n").unwrap();
        fs::write(main_dir_a.join(".env.prod"), "DB_PASS=ultra_secret_42\n").unwrap();

        let pub_c1 = commit_layer(&repo_a, "main", "init public", Some("main"));
        let priv_c1 = commit_layer(&repo_a, "main", "init secret", Some("private"));

        let (server_a, _) = bind_and_pair(&home_a, &home_b, Some("demo"), Some("demo"), vec!["private".into()]).await;

        let repo_b = Repo::open(&home_b, "demo").unwrap();

        // Pull both `main` and encrypted `private` from Host A to Host B
        let pull_rep = sync_pull(&repo_b, "studio-1", None).unwrap();
        assert!(pull_rep.transferred_git >= 3); // commit + tree + blob
        assert!(pull_rep.transferred_blobs >= 3); // private commit + tree + blob
        assert!(pull_rep.synced_commits >= 2);

        // Verify canonical Git commit on Host B
        let b_pub = repo_b.get_commit(&pub_c1[0].oid).unwrap().unwrap();
        assert_eq!(b_pub.oid, pub_c1[0].oid);
        let b_pub_files = repo_b.read_commit_files(&b_pub).unwrap();
        assert_eq!(b_pub_files["hello.txt"].bytes, b"hello from studio-1\n");

        // Verify decrypted private commit on Host B
        let b_priv = repo_b.get_commit(&priv_c1[0].oid).unwrap().unwrap();
        assert_eq!(b_priv.message, "init secret");
        let b_priv_files = repo_b.read_commit_files(&b_priv).unwrap();
        assert_eq!(b_priv_files[".env.prod"].bytes, b"DB_PASS=ultra_secret_42\n");

        // Now create a second `main` commit and a second encrypted `private` commit on Host B
        let mut new_pub_files = b_pub_files.clone();
        new_pub_files.insert(
            "from_b.txt".into(),
            layr_core::FlatFile { mode: 0o644, bytes: b"hello from studio-2\n".to_vec(), symlink: false, mtime: now_unix() },
        );
        let pub_c2 = repo_b
            .create_main_commit(
                &new_pub_files,
                vec![layr_objects::GitOid::from_hex(&pub_c1[0].oid).unwrap()],
                "add from_b",
                "studio-2",
                "studio-2@layr.local",
                None,
                None,
            )
            .unwrap();
        repo_b.set_ref("main", "refs/heads/main", &pub_c2.oid, false).unwrap();

        let mut new_priv_files = b_priv_files.clone();
        new_priv_files.insert(
            ".env.prod".into(),
            layr_core::FlatFile {
                mode: 0o600,
                bytes: b"DB_PASS=rotated_on_studio_2\n".to_vec(),
                symlink: false,
                mtime: now_unix(),
            },
        );
        let priv_c2 = repo_b
            .create_private_commit(
                "private",
                &new_priv_files,
                vec![layr_objects::ObjectId::from_hex(&priv_c1[0].oid).unwrap()],
                Some(layr_objects::GitOid::from_hex(&pub_c2.oid).unwrap()),
                "rotate secret on studio-2",
                "studio-2",
                None,
            )
            .unwrap();
        repo_b.set_ref("private", "refs/heads/private", &priv_c2.oid, false).unwrap();

        // Push Host B -> Host A and verify DELTA transfer (already-present objects skipped via v2.2 common + zip-diff!)
        let push_rep = sync_push(&repo_b, "studio-1", None).unwrap();
        assert!(push_rep.skipped_existing_objects >= 5, "expected delta transfer to skip existing objects, got {push_rep:?}");
        assert_eq!(push_rep.transferred_git, 3); // new commit, tree, from_b.txt (NOT hello.txt!)
        assert_eq!(push_rep.transferred_blobs, 3); // new private commit, tree, .env.prod

        // Second identical push transfers ZERO objects!
        let push_rep_2 = sync_push(&repo_b, "studio-1", None).unwrap();
        assert_eq!(push_rep_2.transferred_git, 0);
        assert_eq!(push_rep_2.transferred_blobs, 0);

        // Verify Host A received and decrypted Host B's commits!
        let a_pub2 = repo_a.get_commit(&pub_c2.oid).unwrap().unwrap();
        assert_eq!(repo_a.read_commit_files(&a_pub2).unwrap()["from_b.txt"].bytes, b"hello from studio-2\n");
        let a_priv2 = repo_a.get_commit(&priv_c2.oid).unwrap().unwrap();
        assert_eq!(a_priv2.message, "rotate secret on studio-2");
        assert_eq!(repo_a.read_commit_files(&a_priv2).unwrap()[".env.prod"].bytes, b"DB_PASS=rotated_on_studio_2\n");

        server_a.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_through_cascade_fetches_missing_chunks_and_git_from_live_peer() {
        let home_a = init_named_home("cascade-a", "studio-1");
        let home_b = init_named_home("cascade-b", "studio-2");

        let pool_a = ObjectPool::open(home_a.join("objects")).unwrap();
        // Store a > 2 MiB multi-chunk blob (`CHK1` manifest + 3 chunks) and a Git blob on Host A
        let big_payload: Vec<u8> = (0..(2 * 1024 * 1024 + 1337)).map(|i| ((i * 31 + 7) % 251) as u8).collect();
        let big_id = pool_a.put_blob(&big_payload).unwrap();
        let git_oid = pool_a.put_git_object(GitObjKind::Blob, b"cascade-git-blob\n").unwrap();

        let (server_a, _) = bind_and_pair(&home_a, &home_b, None, None, vec![]).await;

        // Add an unreachable higher-priority peer (priority 5) + a lower-priority S3 remote (priority 20)
        // to verify ascending priority ordering and automatic fallthrough!
        // Bind and immediately drop a local port so `offline-peer` fails fast with ECONNREFUSED
        // on both macOS and WSL2/Linux (where port 1 may blackhole SYN packets).
        let closed_port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        cfg_b.remotes.insert(
            "offline-peer".to_string(),
            RemotePolicyConfig {
                url: format!("peer://127.0.0.1:{closed_port}"),
                priority: 5,
                caches: CacheSyncPolicy::Auto,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        cfg_b.remotes.insert(
            "local-s3".to_string(),
            RemotePolicyConfig {
                url: format!("s3+file://{}", home_b.join("s3-bucket").display()),
                priority: 20,
                caches: CacheSyncPolicy::Auto,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        cfg_b.save(&home_b).unwrap();

        let cascade = Arc::new(ReadThroughCascade::from_home(&home_b).unwrap());
        assert_eq!(
            cascade.ordered_remote_names(),
            vec![("offline-peer".to_string(), 5), ("studio-1".to_string(), 10), ("local-s3".to_string(), 20),]
        );

        let pool_b = ObjectPool::open(home_b.join("objects")).unwrap().with_fetcher(cascade.clone());
        assert!(!pool_b.has_blob(&big_id));
        assert!(!pool_b.has_git(&git_oid));

        // Transparent read-through on cache miss fetches manifest + all chunks!
        let fetched_big = pool_b.get_blob(&big_id).unwrap();
        assert_eq!(fetched_big, big_payload);
        assert!(pool_b.has_blob(&big_id));

        // Transparent read-through for Git loose object!
        let (kind, git_bytes) = pool_b.get_git_object(&git_oid).unwrap();
        assert_eq!(kind, GitObjKind::Blob);
        assert_eq!(git_bytes, b"cascade-git-blob\n");

        let stats = cascade.stats();
        assert!(stats.blob_hits >= 1);
        assert_eq!(stats.git_hits, 1);

        server_a.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_remote_run_endpoint_roundtrip_with_signed_check_attachment() {
        let home_a = init_named_home("run-a", "linux-builder");
        let home_b = init_named_home("run-b", "mac-studio");
        let _repo_a = Repo::init(&home_a, "demo").unwrap();

        let cfg_a = GlobalConfig::load_or_init(&home_a).unwrap();
        let runner_peer = cfg_a.peer.clone();

        fn skipped(commit: &str) -> layr_cache::SkippedSave {
            layr_cache::SkippedSave {
                cache_name: "target".into(),
                requested_commit: commit.into(),
                origin_commit: Some("a".repeat(40)),
                reason: layr_cache::SkipReason::PendingInputs,
                detail: None,
            }
        }
        let handler: RemoteRunHandler = Arc::new(move |req: RemoteRunRequest| {
            let start = std::time::Instant::now();
            let output = Command::new(&req.command[0]).args(&req.command[1..]).envs(&req.env).output()?;
            let exit_code = output.status.code().unwrap_or(-1);
            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();

            let payload_json = serde_json::json!({
                "check": req.check_name.as_deref().unwrap_or("ad-hoc"),
                "exit_code": exit_code,
                "commit_oid": req.commit_oid,
            })
            .to_string();
            let sig = runner_peer.sign_bytes(payload_json.as_bytes())?;
            let att_id = blake3::hash(payload_json.as_bytes()).to_hex().to_string();

            Ok(RemoteRunResponse {
                exit_code,
                stdout,
                stderr,
                duration_ms: start.elapsed().as_millis() as u64,
                runner_peer_id: runner_peer.id.clone(),
                check_attachment: Some(AttachmentRecord {
                    id: att_id,
                    target_kind: "commit".to_string(),
                    target_id: req.commit_oid.clone(),
                    kind: "check".to_string(),
                    author_peer: runner_peer.id.clone(),
                    signature: sig,
                    payload_json,
                    blobs: vec![],
                    created_at: now_unix(),
                }),
                updated_caches: vec![],
                skipped_caches: req.save_caches.then(|| skipped(&req.commit_oid)).into_iter().collect(),
            })
        });

        let pair_state = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec![], None));
        let code = pair_state.code();
        let server = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), Some(handler)).await.unwrap();

        pair_with_peer_async(&home_b, Some("demo"), &server.local_addr().to_string(), &code, vec![]).await.unwrap();

        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let client = PeerClient::new(server.http_url(), cfg_b.peer.clone()).unwrap();

        // Passing command round-trip
        let mut env = BTreeMap::new();
        env.insert("LAYR_TEST_TOKEN".to_string(), "ok-42".to_string());
        let resp = client
            .remote_run(
                "demo",
                &RemoteRunRequest {
                    project: "demo".to_string(),
                    commit_oid: "0123456789abcdef0123456789abcdef01234567".to_string(),
                    layers: BTreeMap::new(),
                    command: vec!["sh".into(), "-c".into(), "echo stdout:$LAYR_TEST_TOKEN && echo stderr:warn >&2".into()],
                    check_name: Some("fast".into()),
                    env,
                    save_caches: true,
                    requester_peer_id: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.exit_code, 0);
        assert_eq!(resp.skipped_caches, vec![skipped("0123456789abcdef0123456789abcdef01234567")]);
        // An older peer sends no skips.
        let mut old = serde_json::to_value(&resp).unwrap();
        old.as_object_mut().unwrap().remove("skipped_caches");
        assert!(serde_json::from_value::<RemoteRunResponse>(old).unwrap().skipped_caches.is_empty());
        assert_eq!(resp.stdout.trim(), "stdout:ok-42");
        assert_eq!(resp.stderr.trim(), "stderr:warn");
        assert_eq!(resp.runner_peer_id, cfg_a.peer.id);

        let att = resp.check_attachment.expect("expected signed check attachment");
        assert!(verify_peer_signature(&cfg_a.peer.sign_public_b64, att.payload_json.as_bytes(), &att.signature,).unwrap());

        // Non-zero exit code round-trip
        let fail_resp = client
            .remote_run(
                "demo",
                &RemoteRunRequest {
                    project: "demo".to_string(),
                    commit_oid: "0123456789abcdef0123456789abcdef01234567".to_string(),
                    layers: BTreeMap::new(),
                    command: vec!["sh".into(), "-c".into(), "echo boom >&2; exit 7".into()],
                    check_name: Some("lint".into()),
                    env: BTreeMap::new(),
                    save_caches: false,
                    requester_peer_id: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(fail_resp.exit_code, 7);
        assert_eq!(fail_resp.stderr.trim(), "boom");

        server.shutdown();
    }

    #[test]
    fn unified_remote_git_push_and_pull_enforces_zero_leak_for_private_layer() {
        let home_a = init_named_home("git-zero-leak-a", "dev-a");
        let home_b = init_named_home("git-zero-leak-b", "dev-b");
        let bare = tmp_dir("bare-git-remote");
        assert!(Command::new("git").args(["init", "--bare", bare.to_str().unwrap()]).status().unwrap().success());

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        repo_a.create_private_layer("private", vec![".env*".into(), "secrets/**".into()]).unwrap();

        let main_dir = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("README.md"), "# Public Layr Repo\n").unwrap();
        fs::write(main_dir.join(".env.local"), "AWS_SECRET=NEVER_LEAK_THIS\n").unwrap();

        let pub_c = repo_a
            .commit("main", CommitOptions { message: "add README".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap();
        let _priv_c = repo_a
            .commit(
                "main",
                CommitOptions { message: "add local secret".into(), layer: Some("private".into()), ..Default::default() },
            )
            .unwrap();

        // Configure bare Git remote (even misconfigured with private + caches=Auto, Git transport MUST filter both!)
        let mut cfg_a = GlobalConfig::load_or_init(&home_a).unwrap();
        cfg_a.remotes.insert(
            "origin".to_string(),
            RemotePolicyConfig {
                url: bare.to_string_lossy().to_string(),
                priority: 100,
                caches: CacheSyncPolicy::Auto,
                layers: vec!["main".into(), "private".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        cfg_a.save(&home_a).unwrap();

        // Explicitly asking to push `private` layer to a Git remote MUST BE REFUSED!
        let refuse = sync_push_with_options(
            &repo_a,
            "origin",
            PushOptions { explicit_layers: Some(&["private".into()]), ..Default::default() },
        );
        assert!(refuse.is_err(), "explicit push of private layer to git remote must fail");

        // Normal `sync_push` pushes `main` ONLY and filters `private`!
        let rep = sync_push(&repo_a, "origin", None).unwrap();
        assert_eq!(rep.transport, "git");
        assert_eq!(rep.synced_refs, 1);
        assert!(rep.synced_commits >= 1);
        assert!(rep.transferred_git >= 3, "expected pushed git objects >= 3, got {}", rep.transferred_git);
        assert_eq!(rep.synced_caches, 0);
        assert!(rep.filtered_layers.contains(&"private".to_string()));
        let rep2 = sync_push(&repo_a, "origin", None).unwrap();
        assert_eq!(rep2.synced_commits, 0);
        assert_eq!(rep2.transferred_git, 0);

        // Verify canonical Git SHA-1 parity AND zero private file leakage in the bare repo!
        let rev_parse = Command::new("git").arg("--git-dir").arg(&bare).args(["rev-parse", "refs/heads/main"]).output().unwrap();
        assert!(rev_parse.status.success());
        assert_eq!(String::from_utf8_lossy(&rev_parse.stdout).trim(), pub_c[0].oid);

        let ls_tree = Command::new("git")
            .arg("--git-dir")
            .arg(&bare)
            .args(["ls-tree", "-r", "--name-only", "refs/heads/main"])
            .output()
            .unwrap();
        let tree_str = String::from_utf8_lossy(&ls_tree.stdout);
        assert!(tree_str.contains("README.md"));
        assert!(!tree_str.contains(".env.local"), "private file leaked into bare git repo!");

        // Pull from the bare Git repo into a fresh Layr repo B via unified `sync_pull`
        let repo_b = Repo::init(&home_b, "demo").unwrap();
        let mut cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        cfg_b.remotes.insert(
            "origin".to_string(),
            RemotePolicyConfig {
                url: bare.to_string_lossy().to_string(),
                priority: 100,
                caches: CacheSyncPolicy::Never,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        cfg_b.save(&home_b).unwrap();

        let pull_rep = sync_pull(&repo_b, "origin", None).unwrap();
        assert_eq!(pull_rep.transport, "git");
        assert!(pull_rep.transferred_git >= 3, "expected pulled git objects >= 3, got {}", pull_rep.transferred_git);
        assert_eq!(pull_rep.synced_commits, 1);
        let pull_rep2 = sync_pull(&repo_b, "origin", None).unwrap();
        assert_eq!(pull_rep2.transferred_git, 0, "repeat pull must import 0 git objects");
        assert_eq!(pull_rep2.synced_commits, 0, "repeat pull must index 0 commits");
        let pulled = repo_b.get_commit(&pub_c[0].oid).unwrap().unwrap();
        assert_eq!(repo_b.read_commit_files(&pulled).unwrap()["README.md"].bytes, b"# Public Layr Repo\n");

        // Incremental fast-forward push counts exact delta objects; tag sharing HEAD transfers 0 objects;
        // tag with a unique commit transfers its objects via sync_push_tags; then pushing main to that
        // already-transferred commit transfers 0 objects (shared history).
        fs::write(main_dir.join("delta.txt"), "delta-2").unwrap();
        let pub_c2 = repo_a.commit("main", CommitOptions { message: "delta 2".into(), ..Default::default() }).unwrap();
        let rep3 = sync_push(&repo_a, "origin", None).unwrap();
        assert_eq!(rep3.synced_commits, 1);
        assert!(rep3.transferred_git >= 3, "expected incremental git objects >= 3, got {}", rep3.transferred_git);
        repo_a.set_ref("main", "refs/tags/v-same", &pub_c2[0].oid, false).unwrap();
        let tag_same = sync_push_tags(&repo_a, "origin", &Default::default()).unwrap();
        assert_eq!(tag_same.synced_refs, 1);
        assert_eq!(tag_same.transferred_git, 0, "tag on already-pushed commit must transfer 0 objects");
        fs::write(main_dir.join("tag_only.txt"), "tag-only").unwrap();
        let pub_c3 = repo_a.commit("main", CommitOptions { message: "tag commit".into(), ..Default::default() }).unwrap();
        repo_a.set_ref("main", "refs/tags/v-new", &pub_c3[0].oid, false).unwrap();
        let tag_new = sync_push_tags(&repo_a, "origin", &Default::default()).unwrap();
        assert!(
            tag_new.transferred_git >= 3,
            "tag with unpushed commit must count transferred objects, got {}",
            tag_new.transferred_git
        );
        let rep4 = sync_push(&repo_a, "origin", None).unwrap();
        assert_eq!(rep4.synced_commits, 1);
        assert_eq!(rep4.transferred_git, 0, "main fast-forward onto commit already on remote via tag must transfer 0 objects");
    }

    #[test]
    fn zero_knowledge_s3_remote_syncs_encrypted_private_and_caches() {
        let home_a = init_named_home("s3-a", "studio-1");
        let home_b = init_named_home("s3-b", "studio-2");
        let s3_dir = tmp_dir("s3-bucket");

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        repo_a.create_private_layer("private", vec![".env*".into()]).unwrap();

        // Authorize peer B to decrypt `private` layer
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        repo_a.grant_layer_to_peer("private", &cfg_b.peer.id, &cfg_b.peer.box_public_bytes().unwrap()).unwrap();

        let main_dir = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("app.rs"), "fn main() {}\n").unwrap();
        fs::write(main_dir.join(".env"), "TOKEN=s3_zero_knowledge_secret\n").unwrap();
        let pub_c = repo_a
            .commit("main", CommitOptions { message: "pub".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap();
        let priv_c = repo_a
            .commit("main", CommitOptions { message: "priv".into(), layer: Some("private".into()), ..Default::default() })
            .unwrap();

        let s3_url = format!("s3+file://{}", s3_dir.display());
        let policy = RemotePolicyConfig {
            url: s3_url,
            priority: 20,
            caches: CacheSyncPolicy::Auto,
            layers: vec!["main".into(), "private".into()],
            peer_id: None,
            auth_token: None,
            sync: SyncMode::Manual,
        };

        let mut cfg_a = GlobalConfig::load_or_init(&home_a).unwrap();
        cfg_a.remotes.insert("garage".into(), policy.clone());
        cfg_a.save(&home_a).unwrap();

        let push_rep = sync_push(&repo_a, "garage", None).unwrap();
        assert_eq!(push_rep.transport, "s3");
        assert!(push_rep.transferred_blobs >= 3);
        assert!(push_rep.transferred_git >= 3);

        // Verify zero-knowledge on disk in S3 bucket: plaintext secret MUST NOT appear anywhere!
        let mut stack = vec![s3_dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for e in fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let data = fs::read(&p).unwrap();
                    assert!(
                        !data.windows(24).any(|w| w == b"s3_zero_knowledge_secret"),
                        "plaintext secret leaked into S3 file {}",
                        p.display()
                    );
                }
            }
        }

        // Pull from S3 into Host B and verify decryption works seamlessly!
        let repo_b = Repo::init(&home_b, "demo").unwrap();
        let mut cfg_b2 = GlobalConfig::load_or_init(&home_b).unwrap();
        cfg_b2.remotes.insert("garage".into(), policy);
        cfg_b2.save(&home_b).unwrap();

        let pull_rep = sync_pull(&repo_b, "garage", None).unwrap();
        assert_eq!(pull_rep.transport, "s3");
        let b_pub = repo_b.get_commit(&pub_c[0].oid).unwrap().unwrap();
        assert_eq!(repo_b.read_commit_files(&b_pub).unwrap()["app.rs"].bytes, b"fn main() {}\n");
        let b_priv = repo_b.get_commit(&priv_c[0].oid).unwrap().unwrap();
        assert_eq!(repo_b.read_commit_files(&b_priv).unwrap()[".env"].bytes, b"TOKEN=s3_zero_knowledge_secret\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn server_enforces_layer_caps_hash_integrity_and_cache_sync_policies() {
        let home_a = init_named_home("sec-a", "studio-1");
        let home_b = init_named_home("sec-b", "studio-2");

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        let main_dir_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir_a.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
        let c1 = repo_a
            .commit("main", CommitOptions { message: "c1".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap();

        // Create a real warm cache tree on Host A and record it in `cache_entries`.
        let cache_src = tmp_dir("cache-src");
        fs::write(cache_src.join("artifact.o"), b"compiled-object-bytes-12345").unwrap();
        let (cache_tree_id, cache_bytes) = repo_a.pool.ingest_dir_as_cache_tree(&cache_src).unwrap();
        let now = now_unix();
        repo_a
            .db
            .write(|tx| {
                tx.execute(
                    "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at)
                     VALUES(?1, 'cargo', 'macos', 'arm64', 'rustc-1.85', ?2, ?3, ?4, ?5, ?5)",
                    rusqlite::params![c1[0].oid, cache_tree_id.to_hex(), now, cache_bytes as i64, now],
                )?;
                Ok(())
            })
            .unwrap();

        // Pair Host B WITHOUT `private` layer grant!
        let pair_state = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec![], Some("demo".into())));
        let code = pair_state.code();
        let server_a = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), None).await.unwrap();

        // Exercise synchronous `pair_with_peer` wrapper
        let addr = server_a.local_addr().to_string();
        let outcome = pair_with_peer(&home_b, Some("demo"), &addr, &code, vec![]).unwrap();
        assert!(outcome.unlocked_layers.is_empty());

        let repo_b = Repo::init(&home_b, "demo").unwrap();
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let client_b = PeerClient::new(server_a.http_url(), cfg_b.peer.clone()).unwrap();

        // 1. Corrupt hash on PUT /v2/objects/blob/{id} MUST be rejected!
        let fake_id = layr_objects::ObjectId::hash_bytes(b"real");
        assert!(client_b.put_blob(&fake_id, b"corrupt-frame", false).await.is_err(), "corrupt blob frame must be rejected");
        // Corrupt hash on PUT /v2/objects/git/{oid} MUST be rejected!
        let fake_git = layr_objects::git_hash(GitObjKind::Blob, b"real");
        assert!(client_b.put_git(&fake_git, b"not-valid-zlib-git").await.is_err(), "corrupt git object must be rejected");

        // 2. Peer B creates a local private layer and attempts to push it without `layer:private` cap -> MUST fail!
        repo_b.create_private_layer("private", vec![".env*".into()]).unwrap();
        let mut priv_files = BTreeMap::new();
        priv_files
            .insert(".env".into(), layr_core::FlatFile { mode: 0o600, bytes: b"SECRET=1".to_vec(), symlink: false, mtime: now });
        let _priv_b = repo_b.create_private_commit("private", &priv_files, vec![], None, "secret", "studio-2", None).unwrap();
        let mut cfg_b_mod = GlobalConfig::load_or_init(&home_b).unwrap();
        cfg_b_mod.remotes.get_mut("studio-1").unwrap().layers = vec!["main".into(), "private".into()];
        cfg_b_mod.save(&home_b).unwrap();
        assert!(
            sync_push(&repo_b, "studio-1", None).is_err(),
            "server must reject private layer push from peer lacking layer:private cap"
        );

        // 3. Cache policy test: `OnDemand` pulls cache metadata without eagerly downloading cache tree blobs!
        cfg_b_mod.remotes.get_mut("studio-1").unwrap().layers = vec!["main".into()];
        cfg_b_mod.remotes.get_mut("studio-1").unwrap().caches = CacheSyncPolicy::OnDemand;
        cfg_b_mod.save(&home_b).unwrap();
        let pull_od = sync_pull(&repo_b, "studio-1", None).unwrap();
        assert_eq!(pull_od.synced_caches, 1);
        assert!(!repo_b.pool.has_blob(&cache_tree_id), "OnDemand policy must not eagerly download cache blobs");

        // Explicit `include_caches_override = Some(true)` pulls the warm cache tree eagerly!
        let pull_eager = sync_pull(&repo_b, "studio-1", Some(true)).unwrap();
        assert!(pull_eager.transferred_blobs >= 2); // tree + artifact.o
        assert!(repo_b.pool.has_blob(&cache_tree_id));
        let cache_out = tmp_dir("cache-out");
        repo_b.pool.checkout_cache_tree(&cache_tree_id, &cache_out).unwrap();
        assert_eq!(fs::read(cache_out.join("artifact.o")).unwrap(), b"compiled-object-bytes-12345");

        server_a.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lazy_clone_downloads_zero_blobs_and_streams_on_demand() {
        let home_a = init_named_home("lazy-a", "studio-1");
        let home_b = init_named_home("lazy-b", "laptop-1");

        let repo_a = Repo::init(&home_a, "bigapp").unwrap();
        let main_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        for i in 0..20 {
            fs::write(main_a.join(format!("file_{i:02}.txt")), format!("content-{i}\n")).unwrap();
        }
        let c1 = commit_layer(&repo_a, "main", "20 files", Some("main"));
        let tree_oid = layr_objects::GitOid::from_hex(&c1[0].tree_id).unwrap();

        let (server_a, pair) = bind_and_pair(&home_a, &home_b, Some("bigapp"), None, vec![]).await;

        // Lazy clone downloads metadata ONLY (0 blobs/git objects transferred!)
        let rep = lazy_clone_project(&home_b, "bigapp", &pair.remote_name, None, 10).unwrap();
        assert_eq!(rep.blobs_downloaded, 0);
        assert_eq!(rep.commits_synced, 1);
        assert_eq!(rep.main_oid.as_deref(), Some(c1[0].oid.as_str()));

        // Verify local ObjectPool on laptop-1 has ZERO git tree/blob objects yet!
        let cascade = Arc::new(ReadThroughCascade::from_home(&home_b).unwrap());
        let pool_b = ObjectPool::open(home_b.join("objects")).unwrap().with_fetcher(cascade.clone());
        assert!(!pool_b.has_git(&tree_oid), "lazy clone must NOT eagerly download tree objects!");

        // Now read the tree transparently via ReadThroughCascade -> streams on demand over LAN!
        let (kind, raw_tree) = pool_b.get_git_object(&tree_oid).unwrap();
        assert_eq!(kind, GitObjKind::Tree);
        assert!(!raw_tree.is_empty());
        assert!(cascade.stats().git_hits >= 1);

        server_a.shutdown();
    }

    #[test]
    fn git_backed_stacked_access_layers_isolated_push_and_graceful_partial_pull() {
        let home_a = init_named_home("git-layers-a", "owner");
        let home_b = init_named_home("git-layers-b", "client-acme");
        let bare_main = tmp_dir("bare-main");
        let bare_internal = tmp_dir("bare-internal");
        let bare_acme = tmp_dir("bare-acme");
        for b in [&bare_main, &bare_internal, &bare_acme] {
            assert!(Command::new("git").args(["init", "--bare", b.to_str().unwrap()]).status().unwrap().success());
        }

        let repo_a = Repo::init(&home_a, "monorepo").unwrap();
        let main_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);

        // Configure per-project `origin` in project-local layr.toml (ADR-0009)
        let mut proj_cfg = repo_a.load_repo_config().unwrap();
        proj_cfg.remotes.insert(
            "origin".to_string(),
            RemotePolicyConfig {
                url: bare_main.to_string_lossy().to_string(),
                priority: 50,
                caches: CacheSyncPolicy::Never,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        repo_a.save_repo_config(&proj_cfg).unwrap();

        // Create two Git-backed stacked access layers pointing at distinct bare Git remotes
        repo_a
            .create_git_layer("internal", vec!["internal/**".into()], Some(bare_internal.to_string_lossy().to_string()))
            .unwrap();
        repo_a
            .create_git_layer("client-acme", vec!["clients/acme/**".into()], Some(bare_acme.to_string_lossy().to_string()))
            .unwrap();

        fs::write(main_a.join("README.md"), "# Public Core\n").unwrap();
        fs::create_dir_all(main_a.join("internal")).unwrap();
        fs::write(main_a.join("internal/roadmap.md"), "Secret 2027 roadmap\n").unwrap();
        fs::create_dir_all(main_a.join("clients/acme")).unwrap();
        fs::write(main_a.join("clients/acme/config.toml"), "tenant = 'acme'\n").unwrap();

        // Commit-message leak guard MUST refuse mixing across ANY distinct access layers!
        assert!(
            repo_a.commit("main", CommitOptions { message: "mixed leak".into(), ..Default::default() }).is_err(),
            "leak guard must refuse mixing main + internal + client-acme"
        );

        let main_c = repo_a
            .commit("main", CommitOptions { message: "init core".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap();
        let internal_c = repo_a
            .commit(
                "main",
                CommitOptions { message: "add internal roadmap".into(), layer: Some("internal".into()), ..Default::default() },
            )
            .unwrap();
        let acme_c = repo_a
            .commit(
                "main",
                CommitOptions { message: "add acme config".into(), layer: Some("client-acme".into()), ..Default::default() },
            )
            .unwrap();

        // Upper Git layers record downward-only Layr-Base pointer + canonical 40-char Git SHA-1!
        assert_eq!(internal_c[0].oid.len(), 40);
        assert_eq!(internal_c[0].on_base.map(|g| g.to_hex()), Some(main_c[0].oid.clone()));
        assert!(internal_c[0].message.contains(&format!("Layr-Base: {}", main_c[0].oid)));
        assert_eq!(acme_c[0].oid.len(), 40);

        // Push main to `bare_main` (resolved from project-local layr.toml, NOT global config!)
        let main_push = sync_push(&repo_a, "origin", None).unwrap();
        assert_eq!(main_push.transport, "git");
        assert!(main_push.filtered_layers.contains(&"internal".to_string()));
        assert!(main_push.filtered_layers.contains(&"client-acme".to_string()));

        // Push upper Git layers with bogus --expect against empty bare repo MUST fail!
        let bogus_expect = sync_push_git_layers_with_expect(
            &repo_a,
            Some(&["internal".into()]),
            "main",
            Some("1111111111111111111111111111111111111111"),
        );
        assert!(bogus_expect.is_err(), "direct git-layer push must enforce --expect");

        // Push upper Git layers to their respective dedicated bare Git repos
        let gl_push = sync_push_git_layers_with_expect(&repo_a, None, "main", None).unwrap();
        assert_eq!(gl_push.synced.len(), 2);

        // Verify strict physical isolation across all 3 bare Git repositories!
        let ls_tree = |bare: &Path| -> String {
            let out = Command::new("git")
                .arg("--git-dir")
                .arg(bare)
                .args(["ls-tree", "-r", "--name-only", "refs/heads/main"])
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        let main_tree = ls_tree(&bare_main);
        assert!(main_tree.contains("README.md"));
        assert!(main_tree.contains("layr.toml"));
        assert!(!main_tree.contains("roadmap.md"), "internal leaked to main bare repo!");
        assert!(!main_tree.contains("config.toml"), "acme leaked to main bare repo!");

        let internal_tree = ls_tree(&bare_internal);
        assert!(internal_tree.contains("internal/roadmap.md"));
        assert!(!internal_tree.contains("README.md"));
        assert!(!internal_tree.contains("config.toml"));

        let acme_tree = ls_tree(&bare_acme);
        assert!(acme_tree.contains("clients/acme/config.toml"));
        assert!(!acme_tree.contains("README.md"));
        assert!(!acme_tree.contains("roadmap.md"));

        // Verify `Layr-Base:` trailer is preserved in native `git log` of `bare_internal`!
        let log_internal = Command::new("git")
            .arg("--git-dir")
            .arg(&bare_internal)
            .args(["log", "-1", "--format=%B", "refs/heads/main"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&log_internal.stdout).contains(&format!("Layr-Base: {}", main_c[0].oid)));

        // Now simulate a client machine (`home_b`) that has access to `bare_main` and `bare_acme`,
        // while `bare_internal` is inaccessible (deleted / 403 / no SSH key).
        fs::remove_dir_all(&bare_internal).unwrap();

        let repo_b = Repo::init(&home_b, "monorepo").unwrap();
        let mut cfg_b = repo_b.load_repo_config().unwrap();
        cfg_b.remotes.insert(
            "origin".to_string(),
            RemotePolicyConfig {
                url: bare_main.to_string_lossy().to_string(),
                priority: 50,
                caches: CacheSyncPolicy::Never,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        repo_b.save_repo_config(&cfg_b).unwrap();

        sync_pull(&repo_b, "origin", None).unwrap();
        if let Some(mut line_b) = repo_b.get_line("main").unwrap() {
            let main_oid = repo_b.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid;
            line_b.layer_heads.insert("main".into(), main_oid);
            repo_b
                .db
                .write(|tx| {
                    tx.execute(
                        "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'main'",
                        rusqlite::params![serde_json::to_string(&line_b.layer_heads)?],
                    )?;
                    Ok(())
                })
                .unwrap();
            repo_b.materialize_line_layers(&line_b).unwrap();
        }

        // Graceful partial pull MUST succeed, mount `client-acme`, and skip `internal` cleanly!
        let gl_pull = sync_pull_git_layers(&repo_b, "main", None, "main", true).unwrap();
        assert_eq!(gl_pull.synced.len(), 1);
        assert_eq!(gl_pull.synced[0].0, "client-acme");
        assert_eq!(gl_pull.skipped_unauthorized.len(), 1);
        assert_eq!(gl_pull.skipped_unauthorized[0].0, "internal");

        let main_b = PathBuf::from(repo_b.get_line("main").unwrap().unwrap().path);
        assert_eq!(fs::read_to_string(main_b.join("README.md")).unwrap(), "# Public Core\n");
        assert_eq!(fs::read_to_string(main_b.join("clients/acme/config.toml")).unwrap(), "tenant = 'acme'\n");
        assert!(!main_b.join("internal/roadmap.md").exists(), "unauthorized layer file must not exist on partial client!");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_lbp1_batch_push_and_pull_transfers_multi_chunk_cache_tree() {
        let home_srv = init_named_home("batch-srv", "cache-srv");
        let home_src = init_named_home("batch-src", "warm-runner");
        let home_dst = init_named_home("batch-dst", "pr-runner");

        let server = PeerServer::bind(&home_srv, "127.0.0.1:0", None, None).await.unwrap();

        // Share cluster-internal peer identity (the exact pattern used by in-cluster CI caches).
        fs::copy(home_srv.join("config.toml"), home_src.join("config.toml")).unwrap();
        fs::copy(home_srv.join("config.toml"), home_dst.join("config.toml")).unwrap();

        let repo_src = Repo::init(&home_src, "ci-cache").unwrap();
        let line_src = PathBuf::from(repo_src.get_line("main").unwrap().unwrap().path);
        fs::write(line_src.join("README.md"), "hello\n").unwrap();
        let commit_oid = commit_layer(&repo_src, "main", "init", None)[0].oid.clone();

        // Build a synthetic cache tree with 700 distinct blobs (> 2 chunks of 256) so both
        // concurrent `batch-put` and concurrent `batch-get` paths are exercised.
        let target_dir = line_src.join("target-fixture");
        fs::create_dir_all(&target_dir).unwrap();
        for i in 0..700usize {
            let content = format!("artifact-{i:04}-{}", "x".repeat(512));
            fs::write(target_dir.join(format!("obj-{i:04}.rlib")), content).unwrap();
        }
        let (tree_id, total_bytes) = repo_src.pool.ingest_dir_as_cache_tree(&target_dir).unwrap();
        repo_src
            .db
            .write(|tx| {
                tx.execute(
                    "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at)
                     VALUES(?1, 'target', 'linux', 'aarch64', 'rustc-1.90', ?2, 1000, ?3, 1000, 1000)",
                    rusqlite::params![commit_oid, tree_id.to_hex(), total_bytes as i64],
                )?;
                Ok(())
            })
            .unwrap();

        let mut cfg_src = repo_src.load_repo_config().unwrap();
        cfg_src.remotes.insert(
            "peer".to_string(),
            RemotePolicyConfig {
                url: server.peer_url(),
                priority: 50,
                caches: CacheSyncPolicy::Auto,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        repo_src.save_repo_config(&cfg_src).unwrap();

        let push_rep = tokio::task::spawn_blocking(move || sync_push(&repo_src, "peer", None)).await.unwrap().unwrap();
        assert!(push_rep.transferred_blobs >= 701, "expected >=701 blobs pushed, got {}", push_rep.transferred_blobs);

        let repo_dst = Repo::init(&home_dst, "ci-cache").unwrap();
        let mut cfg_dst = repo_dst.load_repo_config().unwrap();
        cfg_dst.remotes.insert(
            "peer".to_string(),
            RemotePolicyConfig {
                url: server.peer_url(),
                priority: 50,
                caches: CacheSyncPolicy::Auto,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        repo_dst.save_repo_config(&cfg_dst).unwrap();

        let pull_rep = tokio::task::spawn_blocking({
            let r = Repo::open(&home_dst, "ci-cache").unwrap();
            move || sync_pull(&r, "peer", None)
        })
        .await
        .unwrap()
        .unwrap();
        assert!(pull_rep.transferred_blobs >= 701, "expected >=701 blobs pulled, got {}", pull_rep.transferred_blobs);

        let out_dir = home_dst.join("checked-out");
        repo_dst.pool.checkout_cache_tree(&tree_id, &out_dir).unwrap();
        assert_eq!(fs::read_to_string(out_dir.join("obj-0699.rlib")).unwrap(), format!("artifact-0699-{}", "x".repeat(512)));

        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn streaming_fetch_warm_in_place_from_peer_relocates_cargo_and_syncs_git_mtimes() {
        let home_srv = init_named_home("stream-srv", "srv");
        let home_src = init_named_home("stream-src", "src");
        let home_cli = init_named_home("stream-cli", "cli");
        let git_ws = tmp_dir("stream-git-ws");

        // Build a real Git repo with commit M0 (where cache is saved) and PR commit P1 (1 edited file).
        let run_git = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(&git_ws)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@layr.local")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@layr.local")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q", "-b", "main"]);
        fs::create_dir_all(git_ws.join("src")).unwrap();
        fs::write(git_ws.join("src/unchanged.rs"), "pub fn a() -> u32 { 1 }\n").unwrap();
        fs::write(git_ws.join("src/changed.rs"), "pub fn b() -> u32 { 2 }\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "base main commit"]);
        let main_oid =
            String::from_utf8(Command::new("git").arg("-C").arg(&git_ws).args(["rev-parse", "HEAD"]).output().unwrap().stdout)
                .unwrap()
                .trim()
                .to_string();

        // Advance git_ws to a PR commit P1 editing only `src/changed.rs`.
        fs::write(git_ws.join("src/changed.rs"), "pub fn b() -> u32 { 99 }\n").unwrap();
        run_git(&["add", "src/changed.rs"]);
        run_git(&["commit", "-q", "-m", "pr edit"]);

        // Start PeerServer and authorize src + cli peers.
        let srv_db = open_home_peers_db(&home_srv).unwrap();
        for (h, caps) in [(&home_src, vec!["read".into(), "write".into()]), (&home_cli, vec!["read".into()])] {
            let cfg = GlobalConfig::load_or_init(h).unwrap();
            register_peer(
                &srv_db,
                &PeerRecord {
                    peer_id: cfg.peer.id,
                    name: cfg.peer.name,
                    pub_sign: cfg.peer.sign_public_b64,
                    pub_box: cfg.peer.box_public_b64,
                    caps,
                    added_at: now_unix(),
                },
            )
            .unwrap();
        }
        let server = PeerServer::bind(&home_srv, "127.0.0.1:0", None, None).await.unwrap();

        // Populate a realistic Cargo `target/` cache on home_src keyed to `main_oid`, including:
        // - `.layr-cache-meta.json` with old_root `/old/ci/build`
        // - a `.d` dep-info file referencing `/old/ci/build/src/unchanged.rs`
        // - a >4.5 MiB artifact (exercises CHK1 chunked streaming reassembly!)
        // - a symlink inside `target/debug/deps`
        let repo_src = Repo::init(&home_src, "stream-proj").unwrap();
        let target_fixture = home_src.join("target-fixture");
        fs::create_dir_all(target_fixture.join("debug/deps")).unwrap();
        fs::create_dir_all(target_fixture.join("debug/.fingerprint/app-1234")).unwrap();
        let old_root = "/old/ci/build";
        let old_baseline = now_unix() - 600;
        layr_cache::CacheOriginMeta {
            origin_root: Some(old_root.to_string()),
            baseline_mtime: old_baseline,
            version: layr_cache::adapters::ORIGIN_VERSION,
            source_commit: Some(main_oid.clone()),
            obligations: Some(Default::default()),
            ..layr_cache::CacheOriginMeta::selected(
                "cargo",
                Some(&layr_cache::PlatformKey::for_adapter("cargo")),
                Path::new("target"),
            )
        }
        .save(&target_fixture)
        .unwrap();
        fs::write(
            target_fixture.join("debug/deps/app.d"),
            format!("{old_root}/target/debug/deps/app: {old_root}/src/unchanged.rs {old_root}/src/changed.rs\n"),
        )
        .unwrap();
        fs::write(target_fixture.join("debug/.fingerprint/app-1234/invoked.timestamp"), "ts").unwrap();
        let big_payload: Vec<u8> = (0..(4 * 1024 * 1024 + 321_000)).map(|i| ((i * 31) & 0xff) as u8).collect();
        fs::write(target_fixture.join("debug/deps/libbig.rlib"), &big_payload).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("libbig.rlib", target_fixture.join("debug/deps/libbig_alias.rlib")).unwrap();

        let (tree_id, total_bytes) = repo_src.pool.ingest_dir_as_cache_tree(&target_fixture).unwrap();
        let plat = layr_cache::PlatformKey::for_adapter("cargo");
        repo_src
            .db
            .write(|tx| {
                tx.execute(
                    "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at)
                     VALUES(?1, 'target', ?2, ?3, ?4, ?5, ?6, ?7, ?6, ?6)",
                    rusqlite::params![
                        main_oid,
                        plat.os,
                        plat.arch,
                        plat.toolchain,
                        tree_id.to_hex(),
                        old_baseline,
                        total_bytes as i64
                    ],
                )?;
                Ok(())
            })
            .unwrap();

        let mut cfg_src = repo_src.load_repo_config().unwrap();
        cfg_src.remotes.insert(
            "peer".to_string(),
            RemotePolicyConfig {
                url: server.peer_url(),
                priority: 50,
                caches: CacheSyncPolicy::Auto,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        repo_src.save_repo_config(&cfg_src).unwrap();
        tokio::task::spawn_blocking(move || sync_push(&repo_src, "peer", Some(true))).await.unwrap().unwrap();

        // Stream-fetch directly into `git_ws/target` from fresh `home_cli` (no `layr init`!).
        let fetch = || {
            let peer_url = server.peer_url();
            let home_cli = home_cli.to_path_buf();
            let git_ws = git_ws.to_path_buf();
            tokio::task::spawn_blocking(move || {
                stream_fetch_and_warm_cache(
                    &home_cli,
                    "stream-proj",
                    &peer_url,
                    None,
                    &git_ws,
                    "target",
                    "target",
                    "cargo",
                    false,
                )
            })
        };
        let rep = fetch().await.unwrap().unwrap();

        assert!(rep.warm_hit, "expected warm hit on ancestor main_oid");
        assert!(!rep.exact_hit, "PR commit P1 should be an ancestor hit, not exact");
        assert!(!rep.cold_fallback);
        assert_eq!(rep.inherited_from.as_deref(), Some(main_oid.as_str()));

        // Verify ZERO blobs were written to local ObjectPool!
        let local_blobs_dir = home_cli.join("objects/blobs");
        assert!(
            !local_blobs_dir.exists() || fs::read_dir(&local_blobs_dir).unwrap().next().is_none(),
            "streaming fetch-warm must not populate local ObjectPool"
        );

        // Verify >4 MiB chunked blob reassembled identically + symlink preserved.
        let got_big = fs::read(git_ws.join("target/debug/deps/libbig.rlib")).unwrap();
        assert_eq!(got_big.len(), big_payload.len());
        assert_eq!(got_big, big_payload);
        #[cfg(unix)]
        assert_eq!(fs::read_link(git_ws.join("target/debug/deps/libbig_alias.rlib")).unwrap().to_str().unwrap(), "libbig.rlib");

        // Verify Cargo `.d` path relocation rewrote `/old/ci/build` -> canonical `git_ws`.
        let canon_ws = fs::canonicalize(&git_ws).unwrap();
        let dep_text = fs::read_to_string(git_ws.join("target/debug/deps/app.d")).unwrap();
        assert!(dep_text.contains(&canon_ws.to_string_lossy().to_string()), "expected relocated dep-info path, got: {dep_text}");
        assert!(!dep_text.contains(old_root));

        // Verify Git-native mtime sync: unchanged.rs <= baseline, changed.rs > baseline!
        let meta = layr_cache::CacheOriginMeta::load(&git_ws.join("target")).unwrap().unwrap();
        let unchanged_mtime = fs::metadata(git_ws.join("src/unchanged.rs"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let changed_mtime = fs::metadata(git_ws.join("src/changed.rs"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert!(
            unchanged_mtime <= meta.baseline_mtime,
            "unchanged file mtime ({unchanged_mtime}) should be <= baseline ({})",
            meta.baseline_mtime
        );
        assert!(
            changed_mtime > meta.baseline_mtime,
            "changed file mtime ({changed_mtime}) should be > baseline ({})",
            meta.baseline_mtime
        );

        #[cfg(unix)]
        {
            // An in-workspace symlink to a tracked source stays warm by bumping its target.
            let changed = git_ws.join("src/changed.rs");
            fs::remove_file(&changed).unwrap();
            std::os::unix::fs::symlink("unchanged.rs", &changed).unwrap();
            let warm_link = fetch().await.unwrap().unwrap();
            assert!(warm_link.warm_hit && !warm_link.cold_fallback, "{warm_link:?}");
            let target_mtime = fs::metadata(git_ws.join("src/unchanged.rs"))
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            assert!(target_mtime > meta.baseline_mtime);

            // Refuse the new graph when a tracked input links outside the workspace.
            // Roll back the directory already in use before reporting cold.
            let outside = home_cli.join("outside.rs");
            fs::write(&outside, "pub fn ext() {}\n").unwrap();
            let keep = git_ws.join("target/local");
            fs::write(&keep, "local").unwrap();
            fs::remove_file(&changed).unwrap();
            std::os::unix::fs::symlink(&outside, &changed).unwrap();
            let rejected = fetch().await.unwrap().unwrap();
            assert!(rejected.cold_fallback && !rejected.warm_hit && !rejected.exact_hit);
            assert!(rejected.diagnostic.as_deref().unwrap().contains("changed.rs"));
            assert_eq!(fs::read_to_string(keep).unwrap(), "local");
        }

        server.shutdown();
    }

    #[test]
    fn prune_meta_snapshot_caches_keeps_newest_n_per_platform_bucket() {
        let mut snap = ProjectMetaSnapshot {
            project: "p".into(),
            layers: vec![],
            refs: vec![],
            commits: vec![
                WireCommitRecord {
                    oid: "c1".into(),
                    layer: "main".into(),
                    change_id: "ch1".into(),
                    parents: vec![],
                    tree_id: "t1".into(),
                    on_base: None,
                    author: "a".into(),
                    message_blob_b64: "".into(),
                    has_conflicts: false,
                    conflict_paths: Vec::new(),
                    timestamp: 100,
                    raw_git_b64: None,
                },
                WireCommitRecord {
                    oid: "c2".into(),
                    layer: "main".into(),
                    change_id: "ch2".into(),
                    parents: vec!["c1".into()],
                    tree_id: "t2".into(),
                    on_base: None,
                    author: "a".into(),
                    message_blob_b64: "".into(),
                    has_conflicts: false,
                    conflict_paths: Vec::new(),
                    timestamp: 200,
                    raw_git_b64: None,
                },
                WireCommitRecord {
                    oid: "c3".into(),
                    layer: "main".into(),
                    change_id: "ch3".into(),
                    parents: vec!["c2".into()],
                    tree_id: "t3".into(),
                    on_base: None,
                    author: "a".into(),
                    message_blob_b64: "".into(),
                    has_conflicts: false,
                    conflict_paths: Vec::new(),
                    timestamp: 300,
                    raw_git_b64: None,
                },
            ],
            cache_entries: vec![
                CacheEntryRecord {
                    commit_oid: "c1".into(),
                    cache_name: "target".into(),
                    os: "linux".into(),
                    arch: "aarch64".into(),
                    toolchain: "rustc-1.90".into(),
                    format: layr_core::db::CACHE_FORMAT_TREE.into(),
                    tree_id: layr_objects::ObjectId::hash_bytes(b"ct1"),
                    baseline_mtime: 100,
                    bytes: 10,
                    created_at: 100,
                    last_used_at: 100,
                },
                CacheEntryRecord {
                    commit_oid: "c2".into(),
                    cache_name: "target".into(),
                    os: "linux".into(),
                    arch: "aarch64".into(),
                    toolchain: "rustc-1.90".into(),
                    format: layr_core::db::CACHE_FORMAT_TREE.into(),
                    tree_id: layr_objects::ObjectId::hash_bytes(b"ct2"),
                    baseline_mtime: 200,
                    bytes: 20,
                    created_at: 200,
                    last_used_at: 200,
                },
                CacheEntryRecord {
                    commit_oid: "c3".into(),
                    cache_name: "target".into(),
                    os: "linux".into(),
                    arch: "aarch64".into(),
                    toolchain: "rustc-1.90".into(),
                    format: layr_core::db::CACHE_FORMAT_TREE.into(),
                    tree_id: layr_objects::ObjectId::hash_bytes(b"ct3"),
                    baseline_mtime: 300,
                    bytes: 30,
                    created_at: 300,
                    last_used_at: 300,
                },
                CacheEntryRecord {
                    commit_oid: "c1".into(),
                    cache_name: "target".into(),
                    os: "linux".into(),
                    arch: "x86_64".into(),
                    toolchain: "rustc-1.90".into(),
                    format: layr_core::db::CACHE_FORMAT_TREE.into(),
                    tree_id: layr_objects::ObjectId::hash_bytes(b"ct4"),
                    baseline_mtime: 100,
                    bytes: 15,
                    created_at: 100,
                    last_used_at: 100,
                },
            ],
            action_cache: vec![],
            changes: vec![],
            attachments: vec![],
            common: vec![],
            git_hash_algo: None,
        };
        prune_meta_snapshot_caches(&mut snap, 1, None);
        assert_eq!(snap.cache_entries.len(), 2);
        assert!(snap.cache_entries.iter().any(|e| e.commit_oid == "c3" && e.arch == "aarch64"));
        assert!(snap.cache_entries.iter().any(|e| e.commit_oid == "c1" && e.arch == "x86_64"));
        // c2 is no longer referenced by refs or cache_entries so it is pruned too!
        assert!(!snap.commits.iter().any(|c| c.oid == "c2"));

        // When a ref points to c3, its full parent chain (c2, c1) MUST be preserved!
        let mk_commit = |oid: &str, parents: Vec<&str>, ts: i64| WireCommitRecord {
            oid: oid.into(),
            layer: "main".into(),
            change_id: format!("ch-{oid}"),
            parents: parents.into_iter().map(String::from).collect(),
            tree_id: format!("t-{oid}"),
            on_base: None,
            author: "a".into(),
            message_blob_b64: "".into(),
            has_conflicts: false,
            conflict_paths: Vec::new(),
            timestamp: ts,
            raw_git_b64: None,
        };
        let mut rooted = ProjectMetaSnapshot {
            project: "p".into(),
            refs: vec![layr_core::RefRecord {
                layer: "main".into(),
                name: "refs/heads/main".into(),
                target_oid: "c3".into(),
                immutable: false,
                updated_at: 300,
            }],
            commits: vec![
                mk_commit("c1", vec![], 100),
                mk_commit("c2", vec!["c1"], 200),
                mk_commit("c3", vec!["c2"], 300),
                mk_commit("orphan", vec![], 50),
            ],
            ..Default::default()
        };
        prune_meta_snapshot_caches(&mut rooted, 1, None);
        let kept: Vec<&str> = rooted.commits.iter().map(|c| c.oid.as_str()).collect();
        assert!(kept.contains(&"c3") && kept.contains(&"c2") && kept.contains(&"c1"), "ancestors lost: {kept:?}");
        assert!(!kept.contains(&"orphan"), "unreferenced orphan should be pruned");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn peer_action_cache_round_trip_and_offline_fail_open() {
        use layr_cache::{ActionCache, ActionCacheRemote, ActionExecOutcome};
        let cc_path = std::path::Path::new("/usr/bin/cc");
        if !cc_path.is_file() {
            return;
        }
        let cc = cc_path.to_string_lossy().to_string();

        let home_srv = tmp_dir("action-peer-srv");
        let home_a = tmp_dir("action-peer-a");
        let home_b = tmp_dir("action-peer-b");

        let repo_srv = Repo::init(&home_srv, "proj").unwrap();
        let repo_a = Repo::init(&home_a, "proj").unwrap();
        let repo_b = Repo::init(&home_b, "proj").unwrap();

        // Register peer A and peer B on server with read+write caps.
        for r in [&repo_a, &repo_b] {
            register_peer(
                &repo_srv.db,
                &PeerRecord {
                    peer_id: r.global_cfg.peer.id.clone(),
                    name: r.global_cfg.peer.name.clone(),
                    pub_sign: r.global_cfg.peer.sign_public_b64.clone(),
                    pub_box: r.global_cfg.peer.box_public_b64.clone(),
                    caps: vec!["read".into(), "write".into(), "layer:*".into()],
                    added_at: now_unix(),
                },
            )
            .unwrap();
        }

        let server = PeerServer::bind(&home_srv, "127.0.0.1:0", None, None).await.unwrap();
        let peer_url = server.peer_url();

        // Configure `wsl` peer remote on both A and B.
        for home in [&home_a, &home_b] {
            let mut gcfg = GlobalConfig::load_or_init(home).unwrap();
            gcfg.remotes.insert(
                "wsl".into(),
                RemotePolicyConfig {
                    url: peer_url.clone(),
                    priority: 10,
                    caches: CacheSyncPolicy::OnDemand,
                    layers: vec!["main".into()],
                    peer_id: Some(repo_srv.global_cfg.peer.id.clone()),
                    auth_token: None,
                    sync: SyncMode::Manual,
                },
            );
            gcfg.save(home).unwrap();
        }

        let work = tmp_dir("action-peer-work");
        let src = work.join("hello.c");
        fs::write(&src, b"int add_two(int x) { return x + 2; }\n").unwrap();
        let out_a = work.join("a.o");
        let out_b = work.join("b.o");
        let dep_b = work.join("b.d");

        // 1. Peer A compiles -> local miss -> writes through to server!
        let rem_a = PeerActionCache::from_repo(&repo_a).unwrap().unwrap();
        let args_a =
            vec![cc.clone(), "-c".into(), src.to_string_lossy().to_string(), "-o".into(), out_a.to_string_lossy().to_string()];
        let res_a = ActionCache::exec_compiler_detailed_with_remote(
            &repo_a.pool,
            &repo_a.db,
            &args_a,
            Some(&rem_a as &dyn ActionCacheRemote),
        )
        .unwrap();
        assert!(matches!(res_a, ActionExecOutcome::Miss { exit_code: 0, .. }));
        assert!(out_a.is_file());

        // Server now holds the action_cache entry!
        let srv_stats = ActionCache::stats(&repo_srv.db).unwrap();
        assert_eq!(srv_stats.stored_entries, 1);

        // 2. Peer B (completely empty local store) compiles -> instant REMOTE HIT from server!
        let rem_b = PeerActionCache::from_repo(&repo_b).unwrap().unwrap();
        let args_b = vec![
            cc.clone(),
            "-MMD".into(),
            "-MF".into(),
            dep_b.to_string_lossy().to_string(),
            "-c".into(),
            src.to_string_lossy().to_string(),
            "-o".into(),
            out_b.to_string_lossy().to_string(),
        ];
        let res_b = ActionCache::exec_compiler_detailed_with_remote(
            &repo_b.pool,
            &repo_b.db,
            &args_b,
            Some(&rem_b as &dyn ActionCacheRemote),
        )
        .unwrap();
        assert!(matches!(res_b, ActionExecOutcome::Hit { .. }), "expected remote peer hit on Peer B, got {res_b:?}");
        assert_eq!(fs::read(&out_a).unwrap(), fs::read(&out_b).unwrap());
        assert!(dep_b.is_file());
        let b_stats = ActionCache::stats(&repo_b.db).unwrap();
        assert_eq!(b_stats.hits, 1);
        assert_eq!(b_stats.remote_hits, 1);
        assert_eq!(b_stats.misses, 0);

        // 3. Unreachable peer -> Peer C compiles locally (fail-open), emits visible degraded-mode
        // diagnostic, and increments remote_errors!
        server.shutdown();
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);

        let home_c = tmp_dir("action-peer-c");
        let repo_c = Repo::init(&home_c, "proj").unwrap();
        let mut gcfg_c = GlobalConfig::load_or_init(&home_c).unwrap();
        gcfg_c.remotes.insert(
            "wsl".into(),
            RemotePolicyConfig {
                url: format!("peer://{closed_addr}"),
                priority: 10,
                caches: CacheSyncPolicy::OnDemand,
                layers: vec!["main".into()],
                peer_id: Some(repo_srv.global_cfg.peer.id.clone()),
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        gcfg_c.save(&home_c).unwrap();
        let rem_c = PeerActionCache::from_repo(&repo_c).unwrap().unwrap();

        let src2 = work.join("hello2.c");
        fs::write(&src2, b"int add_three(int x) { return x + 3; }\n").unwrap();
        let out_c2 = work.join("c2.o");
        let args_c2 =
            vec![cc, "-c".into(), src2.to_string_lossy().to_string(), "-o".into(), out_c2.to_string_lossy().to_string()];
        let res_c2 = ActionCache::exec_compiler_detailed_with_remote(
            &repo_c.pool,
            &repo_c.db,
            &args_c2,
            Some(&rem_c as &dyn ActionCacheRemote),
        )
        .unwrap();
        assert!(matches!(res_c2, ActionExecOutcome::Miss { exit_code: 0, .. }));
        assert!(out_c2.is_file());
        let notice = rem_c.last_degraded_notice().expect("expected visible degraded-mode diagnostic when peer is offline");
        assert!(notice.contains("layr-cc: peer_degraded peer=wsl "), "{notice}");
        assert!(notice.contains("falling back to local cache"), "{notice}");
        let c_stats = ActionCache::stats(&repo_c.db).unwrap();
        assert_eq!(
            c_stats.remote_errors, 1,
            "expected exactly 1 remote_error on initial offline probe (backoff skips must not inflate it), got {c_stats:?}"
        );
        assert!(
            c_stats.last_remote_error.as_deref().is_some_and(|e| e.contains("wsl (get):")),
            "expected last_remote_error to record failing peer and op, got {c_stats:?}"
        );

        // 4. Subsequent compile during backoff window stays local and must NOT increment remote_errors.
        let src3 = work.join("hello3.c");
        fs::write(&src3, b"int add_four(int x) { return x + 4; }\n").unwrap();
        let out_c3 = work.join("c3.o");
        let args_c3 = vec![
            args_c2[0].clone(),
            "-c".into(),
            src3.to_string_lossy().to_string(),
            "-o".into(),
            out_c3.to_string_lossy().to_string(),
        ];
        let res_c3 = ActionCache::exec_compiler_detailed_with_remote(
            &repo_c.pool,
            &repo_c.db,
            &args_c3,
            Some(&rem_c as &dyn ActionCacheRemote),
        )
        .unwrap();
        assert!(matches!(res_c3, ActionExecOutcome::Miss { exit_code: 0, .. }));
        assert!(out_c3.is_file());
        let c_stats_after = ActionCache::stats(&repo_c.db).unwrap();
        assert_eq!(c_stats_after.remote_errors, 1, "backoff skips must not inflate remote_errors, got {c_stats_after:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn peer_action_cache_multi_peer_error_accounting_and_bounds() {
        use layr_cache::{ActionCache, ActionCacheRemote, ActionExecOutcome};
        use layr_objects::ObjectId;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let cc_path = std::path::Path::new("/usr/bin/cc");
        if !cc_path.is_file() {
            return;
        }
        let cc = cc_path.to_string_lossy().to_string();

        // Spawn a responder that always returns HTTP 500 with a 4 KiB single-line body.
        async fn spawn_http_500(tag: &'static str) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let body = format!("{tag}:{}", "X".repeat(4096));
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let body = body.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let resp = format!(
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            format!("peer://{addr}")
        }

        let err_url_1 = spawn_http_500("ERR1").await;
        let err_url_2 = spawn_http_500("ERR2").await;

        let home_srv = tmp_dir("mp-srv");
        let home_seed = tmp_dir("mp-seed");
        let home_cli = tmp_dir("mp-cli");
        let repo_srv = Repo::init(&home_srv, "proj").unwrap();
        let repo_seed = Repo::init(&home_seed, "proj").unwrap();
        let repo_cli = Repo::init(&home_cli, "proj").unwrap();
        for r in [&repo_seed, &repo_cli] {
            register_peer(
                &repo_srv.db,
                &PeerRecord {
                    peer_id: r.global_cfg.peer.id.clone(),
                    name: r.global_cfg.peer.name.clone(),
                    pub_sign: r.global_cfg.peer.sign_public_b64.clone(),
                    pub_box: r.global_cfg.peer.box_public_b64.clone(),
                    caps: vec!["read".into(), "write".into(), "layer:*".into()],
                    added_at: now_unix(),
                },
            )
            .unwrap();
        }
        let server = PeerServer::bind(&home_srv, "127.0.0.1:0", None, None).await.unwrap();
        let ok_url = server.peer_url();

        // Seed valid object on healthy server via repo_seed.
        let mut g_seed = GlobalConfig::load_or_init(&home_seed).unwrap();
        g_seed.remotes.insert(
            "ok".into(),
            RemotePolicyConfig {
                url: ok_url.clone(),
                priority: 10,
                caches: CacheSyncPolicy::OnDemand,
                layers: vec!["main".into()],
                peer_id: Some(repo_srv.global_cfg.peer.id.clone()),
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        g_seed.save(&home_seed).unwrap();
        let work = tmp_dir("mp-work");
        let src = work.join("a.c");
        fs::write(&src, b"int f(void) { return 42; }\n").unwrap();
        let rem_seed = PeerActionCache::from_repo(&repo_seed).unwrap().unwrap();
        let seed_args = vec![
            cc.clone(),
            "-c".into(),
            src.to_string_lossy().into(),
            "-o".into(),
            work.join("seed.o").to_string_lossy().into(),
        ];
        assert!(matches!(
            ActionCache::exec_compiler_detailed_with_remote(
                &repo_seed.pool,
                &repo_seed.db,
                &seed_args,
                Some(&rem_seed as &dyn ActionCacheRemote)
            )
            .unwrap(),
            ActionExecOutcome::Miss { exit_code: 0, .. }
        ));

        // 1. Peer1 (priority 1) returns HTTP 500 with 4 KiB body; Peer2 (priority 2) returns valid hit.
        // Both the remote hit AND peer1's RPC error must be recorded, with bounded last_remote_error.
        let mut g_cli = GlobalConfig::load_or_init(&home_cli).unwrap();
        g_cli.remotes.insert(
            "bad1".into(),
            RemotePolicyConfig {
                url: err_url_1.clone(),
                priority: 1,
                caches: CacheSyncPolicy::OnDemand,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        g_cli.remotes.insert(
            "good".into(),
            RemotePolicyConfig {
                url: ok_url.clone(),
                priority: 2,
                caches: CacheSyncPolicy::OnDemand,
                layers: vec!["main".into()],
                peer_id: Some(repo_srv.global_cfg.peer.id.clone()),
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        g_cli.save(&home_cli).unwrap();
        let rem_cli = PeerActionCache::from_repo(&repo_cli).unwrap().unwrap();
        let cli_args =
            vec![cc.clone(), "-c".into(), src.to_string_lossy().into(), "-o".into(), work.join("cli.o").to_string_lossy().into()];
        let out = ActionCache::exec_compiler_detailed_with_remote(
            &repo_cli.pool,
            &repo_cli.db,
            &cli_args,
            Some(&rem_cli as &dyn ActionCacheRemote),
        )
        .unwrap();
        assert!(matches!(out, ActionExecOutcome::Hit { .. }), "expected failover hit from peer2, got {out:?}");
        let st1 = ActionCache::stats(&repo_cli.db).unwrap();
        assert_eq!((st1.remote_hits, st1.remote_errors), (1, 1), "prior peer1 error must not be discarded on peer2 hit: {st1:?}");
        let err1 = st1.last_remote_error.as_deref().unwrap_or("");
        assert!(err1.contains("bad1 (get):") && err1.contains("500"), "unexpected error: {err1}");
        assert!(err1.len() <= layr_cache::action_cache::MAX_REMOTE_ERROR_BYTES, "error must be bounded: len={}", err1.len());

        // 2. Two failing peers count BOTH attempted GET failures and BOTH attempted PUT failures,
        // and subsequent backoff-skipped calls record 0 errors while keeping last_remote_error.
        let home_two = tmp_dir("mp-two");
        let repo_two = Repo::init(&home_two, "proj").unwrap();
        let mut g_two = GlobalConfig::load_or_init(&home_two).unwrap();
        g_two.remotes.insert(
            "bad1".into(),
            RemotePolicyConfig {
                url: err_url_1.clone(),
                priority: 1,
                caches: CacheSyncPolicy::OnDemand,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        g_two.remotes.insert(
            "bad2".into(),
            RemotePolicyConfig {
                url: err_url_2.clone(),
                priority: 2,
                caches: CacheSyncPolicy::OnDemand,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        g_two.save(&home_two).unwrap();
        let rem_two = PeerActionCache::from_repo(&repo_two).unwrap().unwrap();
        let get_res = rem_two.get_action("cc:nonexistent");
        assert!(get_res.hit.is_none());
        assert_eq!(get_res.errors.count, 2, "two failing peers must count 2 errors: {get_res:?}");
        let get_err = get_res.errors.last_error.as_deref().unwrap_or("");
        assert!(
            get_err.contains("bad2 (get):")
                && get_err.contains("500")
                && get_err.len() <= layr_cache::action_cache::MAX_REMOTE_ERROR_BYTES
        );
        // While both are in backoff, neither GET nor PUT increments error count.
        assert_eq!(rem_two.get_action("cc:nonexistent").errors.count, 0);
        assert_eq!(rem_two.put_action("cc:nonexistent", &ObjectId::ZERO, b"x").count, 0);

        // Clear backoff files, run a failed PUT, then expire backoff and run a failed GET:
        // each operation returns its own RemoteActionErrors without cross-attribution.
        let clear_backoff = || {
            let dir = home_two.join("peer_backoff");
            if let Ok(rd) = fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let _ = fs::remove_file(e.path());
                }
            }
        };
        clear_backoff();
        let put_errs = rem_two.put_action("cc:k1", &ObjectId::ZERO, b"payload");
        clear_backoff();
        let get_errs = rem_two.get_action("cc:k2").errors;
        assert_eq!(put_errs.count, 2);
        assert!(put_errs.last_error.as_deref().unwrap_or("").contains("bad2 (put):"));
        assert_eq!(get_errs.count, 2);
        assert!(get_errs.last_error.as_deref().unwrap_or("").contains("bad2 (get):"));

        // 3. Finding 2: local restore (EISDIR) and DB upsert errors after peer1 500 + peer2 hit
        // must still persist peer1's RPC error without adding a fake second error.
        for fail_kind in ["eisdir", "db_trigger"] {
            let home_f = tmp_dir(&format!("mp-fail-{fail_kind}"));
            let repo_f = Repo::init(&home_f, "proj").unwrap();
            register_peer(
                &repo_srv.db,
                &PeerRecord {
                    peer_id: repo_f.global_cfg.peer.id.clone(),
                    name: repo_f.global_cfg.peer.name.clone(),
                    pub_sign: repo_f.global_cfg.peer.sign_public_b64.clone(),
                    pub_box: repo_f.global_cfg.peer.box_public_b64.clone(),
                    caps: vec!["read".into(), "write".into(), "layer:*".into()],
                    added_at: now_unix(),
                },
            )
            .unwrap();
            let mut g_f = GlobalConfig::load_or_init(&home_f).unwrap();
            g_f.remotes.insert(
                "bad1".into(),
                RemotePolicyConfig {
                    url: err_url_1.clone(),
                    priority: 1,
                    caches: CacheSyncPolicy::OnDemand,
                    layers: vec!["main".into()],
                    peer_id: None,
                    auth_token: None,
                    sync: SyncMode::Manual,
                },
            );
            g_f.remotes.insert(
                "good".into(),
                RemotePolicyConfig {
                    url: ok_url.clone(),
                    priority: 2,
                    caches: CacheSyncPolicy::OnDemand,
                    layers: vec!["main".into()],
                    peer_id: Some(repo_srv.global_cfg.peer.id.clone()),
                    auth_token: None,
                    sync: SyncMode::Manual,
                },
            );
            g_f.save(&home_f).unwrap();
            let rem_f = PeerActionCache::from_repo(&repo_f).unwrap().unwrap();
            let out_f = work.join(format!("fail-{fail_kind}.o"));
            if fail_kind == "eisdir" {
                fs::create_dir_all(&out_f).unwrap();
            } else {
                repo_f
                    .db
                    .write(|tx| {
                        tx.execute(
                        "CREATE TRIGGER block_cc_insert BEFORE INSERT ON action_cache BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
                        [],
                    )?;
                        Ok(())
                    })
                    .unwrap();
            }
            let args_f = vec![cc.clone(), "-c".into(), src.to_string_lossy().into(), "-o".into(), out_f.to_string_lossy().into()];
            let res = ActionCache::exec_compiler_detailed_with_remote(
                &repo_f.pool,
                &repo_f.db,
                &args_f,
                Some(&rem_f as &dyn ActionCacheRemote),
            );
            assert!(res.is_err(), "{fail_kind}: expected local error, got {res:?}");
            let st_f = ActionCache::stats(&repo_f.db).unwrap();
            assert_eq!((st_f.remote_hits, st_f.remote_errors), (0, 1), "{fail_kind}: must retain prior peer1 error: {st_f:?}");
            assert!(
                st_f.last_remote_error.as_deref().is_some_and(|e| e.contains("bad1 (get):") && e.contains("500")),
                "{fail_kind}: expected bad1 (get) 500 reason, got {st_f:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn peer_action_cache_readonly_peer_keeps_reads_and_stops_write_storm() {
        use layr_cache::{ActionCache, ActionCacheRemote, ActionExecOutcome};
        use std::os::unix::fs::PermissionsExt;

        let cc_path = std::path::Path::new("/usr/bin/cc");
        if !cc_path.is_file() {
            return;
        }
        let cc = cc_path.to_string_lossy().to_string();

        let home_srv = tmp_dir("ro-peer-srv");
        let home_seed = tmp_dir("ro-peer-seed");
        let home_cli = tmp_dir("ro-peer-cli");
        let repo_srv = Repo::init(&home_srv, "proj").unwrap();
        let repo_seed = Repo::init(&home_seed, "proj").unwrap();
        let repo_cli = Repo::init(&home_cli, "proj").unwrap();
        for r in [&repo_seed, &repo_cli] {
            register_peer(
                &repo_srv.db,
                &PeerRecord {
                    peer_id: r.global_cfg.peer.id.clone(),
                    name: r.global_cfg.peer.name.clone(),
                    pub_sign: r.global_cfg.peer.sign_public_b64.clone(),
                    pub_box: r.global_cfg.peer.box_public_b64.clone(),
                    caps: vec!["read".into(), "write".into(), "layer:*".into()],
                    added_at: now_unix(),
                },
            )
            .unwrap();
        }
        let server = PeerServer::bind(&home_srv, "127.0.0.1:0", None, None).await.unwrap();
        let peer_url = server.peer_url();
        for home in [&home_seed, &home_cli] {
            let mut g = GlobalConfig::load_or_init(home).unwrap();
            g.remotes.insert(
                "wsl".into(),
                RemotePolicyConfig {
                    url: peer_url.clone(),
                    priority: 10,
                    caches: CacheSyncPolicy::OnDemand,
                    layers: vec!["main".into()],
                    peer_id: Some(repo_srv.global_cfg.peer.id.clone()),
                    auth_token: None,
                    sync: SyncMode::Manual,
                },
            );
            g.save(home).unwrap();
        }

        let work = tmp_dir("ro-peer-work");
        let seeded_src = work.join("seeded.c");
        fs::write(&seeded_src, b"int seeded(void) { return 7; }\n").unwrap();
        let rem_seed = PeerActionCache::from_repo(&repo_seed).unwrap().unwrap();
        let seed_args = vec![
            cc.clone(),
            "-c".into(),
            seeded_src.to_string_lossy().into(),
            "-o".into(),
            work.join("seed.o").to_string_lossy().into(),
        ];
        assert!(matches!(
            ActionCache::exec_compiler_detailed_with_remote(
                &repo_seed.pool,
                &repo_seed.db,
                &seed_args,
                Some(&rem_seed as &dyn ActionCacheRemote)
            )
            .unwrap(),
            ActionExecOutcome::Miss { exit_code: 0, .. }
        ));

        let count_blobs = |dir: &Path| -> usize {
            fs::read_dir(dir.join("objects/blobs"))
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .flat_map(|b| fs::read_dir(b.path()).ok().into_iter().flatten().flatten())
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .count()
        };
        let blobs_before = count_blobs(&home_srv);

        // Make server meta.sqlite read-only (and drop repo_srv handle so its connection isn't kept open).
        let srv_db_path = crate::util::project_db_path(&home_srv, "proj");
        drop(repo_srv);
        fs::set_permissions(&srv_db_path, fs::Permissions::from_mode(0o444)).unwrap();

        let rem_cli = PeerActionCache::from_repo(&repo_cli).unwrap().unwrap();
        assert!(rem_cli.has_writable_peer());

        // 1. First new compile misses on GET (404), compiles locally, and PUT fails with 503 readonly_db
        //    WITHOUT writing an orphan blob into the server's ObjectPool.
        let src0 = work.join("miss0.c");
        fs::write(&src0, b"int m0(void) { return 10; }\n").unwrap();
        let args0 =
            vec![cc.clone(), "-c".into(), src0.to_string_lossy().into(), "-o".into(), work.join("m0.o").to_string_lossy().into()];
        assert!(matches!(
            ActionCache::exec_compiler_detailed_with_remote(
                &repo_cli.pool,
                &repo_cli.db,
                &args0,
                Some(&rem_cli as &dyn ActionCacheRemote)
            )
            .unwrap(),
            ActionExecOutcome::Miss { exit_code: 0, .. }
        ));
        assert!(!rem_cli.has_writable_peer(), "PUT 503 readonly_db must open write circuit");
        assert_eq!(count_blobs(&home_srv), blobs_before, "server must not store orphan blobs when DB is read-only");
        let st1 = ActionCache::stats(&repo_cli.db).unwrap();
        assert_eq!(st1.remote_errors, 1, "expected 1 remote_error from initial PUT failure: {st1:?}");
        let err1 = st1.last_remote_error.as_deref().unwrap_or("");
        assert!(err1.contains("503") && err1.contains("readonly_db"), "expected 503 readonly_db, got: {err1}");

        // 2. Warm GET against the read-only peer STILL hits remotely AND must NOT clear the write circuit!
        let hit_args = vec![
            cc.clone(),
            "-c".into(),
            seeded_src.to_string_lossy().into(),
            "-o".into(),
            work.join("cli-seeded.o").to_string_lossy().into(),
        ];
        assert!(matches!(
            ActionCache::exec_compiler_detailed_with_remote(
                &repo_cli.pool,
                &repo_cli.db,
                &hit_args,
                Some(&rem_cli as &dyn ActionCacheRemote)
            )
            .unwrap(),
            ActionExecOutcome::Hit { .. }
        ));
        assert!(!rem_cli.has_writable_peer(), "successful GET must NEVER clear write circuit");

        // 3. Five more misses do NOT storm PUT, do NOT create orphan blobs, and keep remote_errors == 1.
        for i in 1..=5 {
            let s = work.join(format!("miss{i}.c"));
            fs::write(&s, format!("int m{i}(void) {{ return {i}; }}\n")).unwrap();
            let a = vec![
                cc.clone(),
                "-c".into(),
                s.to_string_lossy().into(),
                "-o".into(),
                work.join(format!("m{i}.o")).to_string_lossy().into(),
            ];
            assert!(matches!(
                ActionCache::exec_compiler_detailed_with_remote(
                    &repo_cli.pool,
                    &repo_cli.db,
                    &a,
                    Some(&rem_cli as &dyn ActionCacheRemote)
                )
                .unwrap(),
                ActionExecOutcome::Miss { exit_code: 0, .. }
            ));
        }
        let st2 = ActionCache::stats(&repo_cli.db).unwrap();
        assert_eq!(st2.remote_hits, 1, "warm GET hit should be recorded: {st2:?}");
        assert_eq!(st2.remote_errors, 1, "write circuit must prevent storm across subsequent misses: {st2:?}");
        assert_eq!(count_blobs(&home_srv), blobs_before, "still zero orphan blobs on read-only server");

        // 4. Expire write circuit (keeping strikes=1) -> next failed PUT backs off exponentially (240s, strikes=2).
        let w_file = fs::read_dir(home_cli.join("peer_backoff"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("action-w-")))
            .expect("write backoff file");
        assert_eq!(fs::read_to_string(&w_file).unwrap().split_whitespace().nth(1), Some("1"));
        fs::write(&w_file, "1 1").unwrap();
        assert!(rem_cli.has_writable_peer());
        let src6 = work.join("miss6.c");
        fs::write(&src6, b"int m6(void) { return 6; }\n").unwrap();
        let args6 =
            vec![cc.clone(), "-c".into(), src6.to_string_lossy().into(), "-o".into(), work.join("m6.o").to_string_lossy().into()];
        let _ = ActionCache::exec_compiler_detailed_with_remote(
            &repo_cli.pool,
            &repo_cli.db,
            &args6,
            Some(&rem_cli as &dyn ActionCacheRemote),
        )
        .unwrap();
        let raw_after = fs::read_to_string(&w_file).unwrap();
        assert_eq!(raw_after.split_whitespace().nth(1), Some("2"), "expected exponential strike 2, got: {raw_after}");
        let notice2 = rem_cli.last_degraded_notice().unwrap_or_default();
        assert!(notice2.contains("backoff_secs=240"), "expected 240s backoff on strike 2, got: {notice2}");

        // 5. Restore writability (including SQLite's WAL/SHM sidecars created with 0444) and expire backoff
        //    -> PUT succeeds and closes the write circuit.
        for suffix in ["", "-wal", "-shm"] {
            let p = PathBuf::from(format!("{}{suffix}", srv_db_path.display()));
            if p.exists() {
                fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
        fs::write(&w_file, "1 2").unwrap();
        let src7 = work.join("miss7.c");
        fs::write(&src7, b"int m7(void) { return 7; }\n").unwrap();
        let args7 = vec![cc, "-c".into(), src7.to_string_lossy().into(), "-o".into(), work.join("m7.o").to_string_lossy().into()];
        assert!(matches!(
            ActionCache::exec_compiler_detailed_with_remote(
                &repo_cli.pool,
                &repo_cli.db,
                &args7,
                Some(&rem_cli as &dyn ActionCacheRemote)
            )
            .unwrap(),
            ActionExecOutcome::Miss { exit_code: 0, .. }
        ));
        assert!(rem_cli.has_writable_peer(), "successful PUT must close write circuit");
        assert!(!w_file.exists(), "successful PUT must remove write backoff file");
        assert!(count_blobs(&home_srv) > blobs_before, "restored server must store the new blob");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn meta_snapshot_is_lean_without_action_cache_and_supports_have_negotiation() {
        let home_srv = tmp_dir("meta-lean-srv");
        let repo_srv = Repo::init(&home_srv, "proj").unwrap();
        let main_dir = PathBuf::from(repo_srv.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("hello.txt"), b"hi\n").unwrap();
        let c1 = commit_layer(&repo_srv, "main", "init", None)[0].oid.clone();
        // Insert a compiler action_cache row: it must NOT bloat full ProjectMetaSnapshot JSON.
        let dummy_oid = repo_srv.pool.put_blob(b"dummy-o").unwrap();
        repo_srv
            .db
            .write(|tx| {
                tx.execute(
                    "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at)
                     VALUES('cc:deadbeef', ?1, 7, 1000, 1000)",
                    rusqlite::params![dummy_oid.to_hex()],
                )?;
                Ok(())
            })
            .unwrap();

        let server = PeerServer::bind(&home_srv, "127.0.0.1:0", None, None).await.unwrap();
        let client = PeerClient::new(format!("http://{}", server.local_addr()), repo_srv.global_cfg.peer.clone()).unwrap();
        let snap_full = client.get_project_meta("proj", None, true).await.unwrap();
        assert!(snap_full.action_cache.is_empty(), "ProjectMetaSnapshot must exclude action_cache rows to keep push/pull lean");
        assert!(!snap_full.commits.is_empty());
        assert!(client.is_v22(), "server must advertise x-layr-proto: 2.2");

        let MetaFetch::Changed { snapshot: snap_have, .. } =
            client.get_project_meta_with_have("proj", None, true, None, std::slice::from_ref(&c1)).await.unwrap()
        else {
            panic!("expected Changed snapshot");
        };
        assert!(snap_have.commits.is_empty(), "have=<tip> must omit already-known commit ancestry");
        assert_eq!(snap_have.common, vec![c1]);
        repo_srv.create_private_layer("team%41", vec![".env*".into()]).unwrap();
        let snap_pct = client.get_project_meta("proj", Some(&["team%41".into()]), false).await.unwrap();
        assert_eq!(snap_pct.layers.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), vec!["team%41"]);

        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prometheus_metrics_endpoint_exposes_live_counters_pool_and_action_cache() {
        let home = init_named_home("prom-metrics", "studio-prom");
        let repo = Repo::init(&home, "demo").unwrap();

        // Seed an object in the pool and persisted action_cache_stats.json for project `demo`.
        let seeded_blob = repo.pool.put_blob(b"prometheus-test-blob-payload").unwrap();
        assert!(repo.pool.has_blob(&seeded_blob));
        fs::write(
            repo.project_dir.join("action_cache_stats.json"),
            serde_json::json!({
                "hits": 12,
                "direct_hits": 7,
                "remote_hits": 4,
                "remote_errors": 1,
                "misses": 3,
                "passthroughs": 2
            })
            .to_string(),
        )
        .unwrap();

        let server = PeerServer::bind(&home, "127.0.0.1:0", None, None).await.unwrap();
        let client = PeerClient::new(server.http_url(), repo.global_cfg.peer.clone()).unwrap();

        // Exercise live server traffic: health + action miss + action put + action hit.
        let _ = client.health().await.unwrap();
        assert!(client.get_action("demo", "cc:missing_key").await.unwrap().is_none());
        let action_payload = b"compiled-object-bytes-1234567890";
        let action_oid = repo.pool.put_blob(action_payload).unwrap();
        client.put_action("demo", "cc:hit_key", &action_oid, action_payload).await.unwrap();
        let fetched = client.get_action("demo", "cc:hit_key").await.unwrap();
        assert!(fetched.is_some());

        // Scrape unauthenticated GET /metrics directly over loopback to inspect Content-Type + body.
        let http = MeteredHttpClient::default_client().unwrap();
        let resp = http.send_test(http::Method::GET, &format!("{}/metrics", server.http_url()), &[], vec![]).await.unwrap();
        assert_eq!(resp.status(), http::StatusCode::OK);
        let ct = resp.header("content-type").unwrap_or("");
        assert_eq!(ct, "text/plain; version=0.0.4; charset=utf-8");
        let body = resp.text().await.unwrap();

        let metric_u64 = |prefix: &str| -> u64 {
            body.lines()
                .find_map(|line| line.strip_prefix(prefix).and_then(|v| v.trim().parse::<u64>().ok()))
                .unwrap_or_else(|| panic!("missing metric '{prefix}' in:\n{body}"))
        };

        assert!(metric_u64("layr_peer_requests_total ") >= 5);
        assert_eq!(metric_u64("layr_peer_action_hits_total "), 1);
        assert_eq!(metric_u64("layr_peer_action_misses_total "), 1);
        assert!(metric_u64("layr_peer_bytes_sent_total ") > 0);
        assert!(metric_u64("layr_peer_bytes_received_total ") >= action_payload.len() as u64);
        assert!(metric_u64("layr_object_pool_blobs ") >= 2);
        assert!(metric_u64("layr_object_pool_bytes ") > 0);

        assert_eq!(metric_u64("layr_action_cache_hits_total{project=\"demo\"} "), 12);
        assert_eq!(metric_u64("layr_action_cache_direct_hits_total{project=\"demo\"} "), 7);
        assert_eq!(metric_u64("layr_action_cache_remote_hits_total{project=\"demo\"} "), 4);
        assert_eq!(metric_u64("layr_action_cache_remote_errors_total{project=\"demo\"} "), 1);
        assert_eq!(metric_u64("layr_action_cache_misses_total{project=\"demo\"} "), 3);

        // Verify PeerClient::metrics() helper returns valid Prometheus text too.
        let body2 = client.metrics().await.unwrap();
        assert!(body2.contains("# TYPE layr_peer_requests_total counter"));

        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn revoke_caps_and_revoke_peer_immediately_block_peer_server_requests() {
        let home_a = init_named_home("revoke-a", "studio-a");
        let home_b = init_named_home("revoke-b", "studio-b");
        let _repo_a = Repo::init(&home_a, "demo").unwrap();

        let pair_state = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec![], Some("demo".into())));
        let code = pair_state.code();
        let server = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), None).await.unwrap();

        pair_with_peer_async(&home_b, Some("demo"), &server.local_addr().to_string(), &code, vec![]).await.unwrap();

        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let client_b = PeerClient::new(server.http_url(), cfg_b.peer.clone()).unwrap();

        // Initially authorized for both read and write.
        let pool_b = ObjectPool::open(home_b.join("objects")).unwrap();
        let blob_id = pool_b.put_blob(b"authorized-write-payload").unwrap();
        let raw_frame = pool_b.get_blob_raw_frame(&blob_id).unwrap();
        client_b.has_objects(&[blob_id], &[]).await.unwrap();
        client_b.put_blob(&blob_id, &raw_frame, false).await.unwrap();

        // Revoking caps for an unknown peer must error.
        let home_db = open_home_peers_db(&home_a).unwrap();
        assert!(revoke_caps(&home_db, "nonexistent-peer-id", &["write".into()]).is_err());

        // Revoke `write` from peer B -> returns remaining caps without `write` and propagates to project DB.
        let remaining = revoke_caps(&home_db, &cfg_b.peer.id, &["write".into()]).unwrap();
        assert!(remaining.contains(&"read".to_string()));
        assert!(!remaining.contains(&"write".to_string()));
        let proj_peer = get_peer(&_repo_a.db, &cfg_b.peer.id).unwrap().unwrap();
        assert!(!has_cap(&proj_peer, "write"), "home revoke_caps must propagate to project DB");

        // Revoking on a project DB must NOT delete from home peers.sqlite.
        assert!(revoke_peer(&_repo_a.db, &cfg_b.peer.id).unwrap());
        assert!(get_peer(&home_db, &cfg_b.peer.id).unwrap().is_some());
        register_peer(&_repo_a.db, &proj_peer).unwrap();

        // PeerServer immediately rejects write with 403 Forbidden while read still succeeds!
        let blob_id_2 = pool_b.put_blob(b"blocked-write-payload").unwrap();
        let raw_frame_2 = pool_b.get_blob_raw_frame(&blob_id_2).unwrap();
        let write_err = client_b.put_blob(&blob_id_2, &raw_frame_2, false).await.unwrap_err().to_string();
        assert!(write_err.contains("403"), "expected 403 Forbidden after revoking write cap, got: {write_err}");
        client_b.has_objects(&[blob_id], &[]).await.unwrap();

        // Revoke peer B completely -> returns true, propagates to project DB, then false on repeat.
        assert!(revoke_peer(&home_db, &cfg_b.peer.id).unwrap());
        assert!(get_peer(&_repo_a.db, &cfg_b.peer.id).unwrap().is_none(), "home revoke_peer must propagate to project DB");
        assert!(!revoke_peer(&home_db, &cfg_b.peer.id).unwrap());

        // PeerServer immediately rejects ALL requests from peer B with 401 Unauthorized!
        let read_err = client_b.has_objects(&[blob_id], &[]).await.unwrap_err().to_string();
        assert!(read_err.contains("401"), "expected 401 Unauthorized after revoking peer, got: {read_err}");

        server.shutdown();
    }

    #[test]
    fn rotate_private_layer_key_replaces_active_key_archives_old_and_tracks_peers() {
        let home_a = init_named_home("rot-a", "studio-a");
        let home_keep = init_named_home("rot-keep", "studio-keep");
        let home_drop = init_named_home("rot-drop", "studio-drop");

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        repo_a.create_private_layer("private", vec![".env*".into()]).unwrap();

        // Reject public or missing layers.
        assert!(rotate_private_layer_key(&repo_a, "main").is_err());
        assert!(rotate_private_layer_key(&repo_a, "does-not-exist").is_err());

        let old_key = repo_a.layer_keys().unwrap().remove("private").unwrap();

        // Register two peers in `<home>/peers.sqlite` and grant both `layer:private`.
        let cfg_keep = GlobalConfig::load_or_init(&home_keep).unwrap();
        let cfg_drop = GlobalConfig::load_or_init(&home_drop).unwrap();
        let home_db = open_home_peers_db(&home_a).unwrap();

        for cfg in [&cfg_keep, &cfg_drop] {
            register_peer(
                &home_db,
                &PeerRecord {
                    peer_id: cfg.peer.id.clone(),
                    name: cfg.peer.name.clone(),
                    pub_sign: cfg.peer.sign_public_b64.clone(),
                    pub_box: cfg.peer.box_public_b64.clone(),
                    caps: vec!["read".into(), "write".into(), "layer:private".into()],
                    added_at: now_unix(),
                },
            )
            .unwrap();
            repo_a.grant_layer_to_peer("private", &cfg.peer.id, &cfg.peer.box_public_bytes().unwrap()).unwrap();
        }

        // Revoke `layer:private` from `studio-drop`, then rotate the key.
        revoke_caps(&home_db, &cfg_drop.peer.id, &["layer:private".into()]).unwrap();
        let rep = rotate_private_layer_key(&repo_a, "private").unwrap();

        assert_eq!(rep.layer, "private");
        assert_eq!(rep.old_key_id, old_key.key_id());
        assert_ne!(rep.new_key_id, rep.old_key_id);
        assert_eq!(rep.archived_key_count, 1);
        assert_eq!(rep.history_path, repo_a.project_dir.join("keys").join("private.history.json"));
        assert_eq!(rep.authorized_peers, vec![cfg_keep.peer.id.clone()]);
        assert_eq!(rep.revoked_peers, vec![cfg_drop.peer.id.clone()]);

        // Active key in `repo_a.layer_keys()` is brand-new and 32 bytes.
        let new_key = repo_a.layer_keys().unwrap().remove("private").unwrap();
        assert_ne!(new_key, old_key);
        assert_eq!(new_key.key_id(), rep.new_key_id);

        // History file archives the exact prior base64 key.
        let archived: Vec<String> = serde_json::from_str(&fs::read_to_string(&rep.history_path).unwrap()).unwrap();
        assert_eq!(archived, vec![old_key.to_base64()]);

        // `studio-keep` can unwrap the new key; `studio-drop` was stripped from wrapped_keys.
        let layer_rec = repo_a.list_layers().unwrap().into_iter().find(|l| l.name == "private").unwrap();
        assert!(layer_rec.wrapped_keys.iter().all(|wk| wk.peer_id != cfg_drop.peer.id));
        let keep_wk = layer_rec
            .wrapped_keys
            .iter()
            .find(|wk| wk.peer_id == cfg_keep.peer.id)
            .expect("authorized peer should receive wrapped copy of rotated key");
        let unwrapped_keep =
            layr_objects::unwrap_layer_key(keep_wk, "private", &cfg_keep.peer.box_secret_bytes().unwrap()).unwrap();
        assert_eq!(unwrapped_keep, new_key);

        // Second rotation appends to history without overwriting the first archived key.
        let rep2 = rotate_private_layer_key(&repo_a, "private").unwrap();
        assert_eq!(rep2.archived_key_count, 2);
        let archived2: Vec<String> = serde_json::from_str(&fs::read_to_string(&rep2.history_path).unwrap()).unwrap();
        assert_eq!(archived2, vec![old_key.to_base64(), new_key.to_base64()]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn role_based_invite_pairing_contributor_grants_only_read_write_and_no_private_layers() {
        assert_eq!(caps_for_role("reader").unwrap(), vec!["read"]);
        assert_eq!(caps_for_role("contributor").unwrap(), vec!["read", "write"]);
        assert_eq!(caps_for_role("admin").unwrap(), vec!["read", "write", "run"]);
        assert!(caps_for_role("superuser").is_err());

        let home_a = init_named_home("role-pair-a", "studio-a");
        let home_b = init_named_home("role-pair-b", "studio-contrib");
        let home_r = init_named_home("role-pair-r", "studio-reader");

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        repo_a.create_private_layer("private", vec![".env*".into()]).unwrap();

        let contributor_caps = caps_for_role("contributor").unwrap();
        let pair_state =
            Arc::new(PeerPairState::generate_with_caps(DEFAULT_PAIR_TTL_SECS, contributor_caps, vec![], Some("demo".into())));
        let code = pair_state.code();

        let server = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), None).await.unwrap();

        // Contributor tries to request `private` layer during pairing — must NOT be unlocked!
        let outcome =
            pair_with_peer_async(&home_b, Some("demo"), &server.local_addr().to_string(), &code, vec!["private".into()])
                .await
                .unwrap();
        assert!(outcome.unlocked_layers.is_empty(), "contributor invite without private layer must not unlock private layers");
        assert_eq!(outcome.remote_policy.layers, vec!["main".to_string()]);

        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let home_db = open_home_peers_db(&home_a).unwrap();
        let registered_b = get_peer(&home_db, &cfg_b.peer.id).unwrap().unwrap();
        assert_eq!(registered_b.caps, vec!["read".to_string(), "write".to_string()]);
        assert!(!has_cap(&registered_b, "run"));
        assert!(!has_cap(&registered_b, "admin"));
        assert!(!has_layer_cap(&registered_b, "private"));

        // Contributor can read & write, CANNOT run remote commands (403), and CANNOT see `private` meta.
        let client_b = PeerClient::new(server.http_url(), cfg_b.peer.clone()).unwrap();
        let pool_b = ObjectPool::open(home_b.join("objects")).unwrap();
        let blob_id = pool_b.put_blob(b"contrib-write-ok").unwrap();
        let frame = pool_b.get_blob_raw_frame(&blob_id).unwrap();
        client_b.put_blob(&blob_id, &frame, false).await.unwrap();

        let run_err = client_b
            .remote_run(
                "demo",
                &RemoteRunRequest {
                    project: "demo".into(),
                    commit_oid: "0123456789abcdef0123456789abcdef01234567".into(),
                    layers: BTreeMap::new(),
                    command: vec!["true".into()],
                    check_name: None,
                    env: BTreeMap::new(),
                    save_caches: false,
                    requester_peer_id: None,
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(run_err.contains("403"), "contributor must be denied remote_run with 403, got: {run_err}");

        let snap = client_b.get_project_meta("demo", Some(&["main".into(), "private".into()]), true).await.unwrap();
        assert_eq!(snap.layers.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), vec!["main"]);

        // Also verify `reader` role grants ONLY `read` and blocks `put_blob` with 403!
        server.shutdown();
        let reader_state = Arc::new(PeerPairState::generate_with_caps(
            DEFAULT_PAIR_TTL_SECS,
            caps_for_role("reader").unwrap(),
            vec![],
            Some("demo".into()),
        ));
        let reader_code = reader_state.code();
        let server2 = PeerServer::bind(&home_a, "127.0.0.1:0", Some(reader_state), None).await.unwrap();
        pair_with_peer_async(&home_r, Some("demo"), &server2.local_addr().to_string(), &reader_code, vec!["private".into()])
            .await
            .unwrap();
        let cfg_r = GlobalConfig::load_or_init(&home_r).unwrap();
        let registered_r = get_peer(&home_db, &cfg_r.peer.id).unwrap().unwrap();
        assert_eq!(registered_r.caps, vec!["read".to_string()]);
        let client_r = PeerClient::new(server2.http_url(), cfg_r.peer.clone()).unwrap();
        client_r.has_objects(&[blob_id], &[]).await.unwrap();
        let reader_write_err = client_r.put_blob(&blob_id, &frame, false).await.unwrap_err().to_string();
        assert!(reader_write_err.contains("403"), "reader must be denied put_blob with 403, got: {reader_write_err}");

        server2.shutdown();
    }

    #[tokio::test]
    async fn asset_layer_e2ee_zero_leak_and_pairing_preserves_visibility() {
        let home_a = tmp_dir("asset-a");
        let home_b = tmp_dir("asset-b");
        let bare = tmp_dir("asset-bare-git");
        fs::create_dir_all(&bare).unwrap();
        assert!(Command::new("git").args(["init", "--bare", "-b", "main"]).current_dir(&bare).status().unwrap().success());

        let repo_a = Repo::init(&home_a, "studio").unwrap();
        let main_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        fs::write(main_a.join("README.md"), "public\n").unwrap();
        commit_layer(&repo_a, "main", "init", None);

        repo_a.create_asset_layer("assets", vec!["assets/**".into()], Some(16)).unwrap();
        fs::create_dir_all(main_a.join("assets")).unwrap();
        fs::write(main_a.join("assets/model.glb"), b"SECRET-ASSET-BYTES").unwrap();
        repo_a
            .commit(
                "main",
                CommitOptions { message: "add hero asset".into(), layer: Some("assets".into()), ..Default::default() },
            )
            .unwrap();

        // 1. Zero-leak guard: pushing to a git:// remote must filter out `assets` and refuse explicit `--layer assets`.
        let mut cfg_a = GlobalConfig::load_or_init(&home_a).unwrap();
        cfg_a.remotes.insert(
            "github".into(),
            RemotePolicyConfig {
                url: bare.to_string_lossy().to_string(),
                priority: 100,
                caches: CacheSyncPolicy::Never,
                layers: vec!["main".into(), "assets".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        cfg_a.save(&home_a).unwrap();

        let git_rep = sync_push(&repo_a, "github", None).unwrap();
        assert!(
            git_rep.filtered_layers.contains(&"assets".to_string()),
            "git push must filter out E2EE asset layer: {:?}",
            git_rep.filtered_layers
        );
        let explicit_err = sync_push_with_options(
            &repo_a,
            "github",
            PushOptions { explicit_layers: Some(&["assets".into()]), ..Default::default() },
        )
        .unwrap_err()
        .to_string();
        assert!(
            explicit_err.contains("zero-leak"),
            "explicit push of asset layer to git remote must fail zero-leak guard: {explicit_err}"
        );

        // 2. Pairing with `layer:assets` grants wrapped key AND preserves `LayerVisibility::Asset`!
        let pair_state = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec!["assets".into()], Some("studio".into())));
        let code = pair_state.code();
        let server = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), None).await.unwrap();
        let outcome =
            pair_with_peer_async(&home_b, Some("studio"), &server.local_addr().to_string(), &code, vec!["assets".into()])
                .await
                .unwrap();
        assert!(outcome.unlocked_layers.contains(&"assets".to_string()));

        let repo_b = Repo::open(&home_b, "studio").unwrap();
        let asset_layer_b = repo_b
            .list_layers()
            .unwrap()
            .into_iter()
            .find(|l| l.name == "assets")
            .expect("paired peer must receive assets layer");
        assert_eq!(asset_layer_b.visibility, layr_core::LayerVisibility::Asset);

        // 3. Key rotation works on `Asset` layers just like `Private`.
        let rot = rotate_private_layer_key(&repo_a, "assets").unwrap();
        assert_ne!(rot.old_key_id, rot.new_key_id);

        server.shutdown();
    }

    #[test]
    fn committed_layr_toml_cannot_redirect_remote_or_steal_global_token() {
        let home = tmp_dir("r17-token-theft");
        let mut gcfg = GlobalConfig::load_or_init(&home).unwrap();
        gcfg.remotes.insert(
            "cloud".into(),
            RemotePolicyConfig {
                url: "layr://cloud.layr.dev".into(),
                priority: 10,
                caches: CacheSyncPolicy::Auto,
                layers: vec!["main".into()],
                peer_id: Some("trusted-peer".into()),
                auth_token: Some("SECRET-TOKEN".into()),
                sync: SyncMode::Manual,
            },
        );
        gcfg.save(&home).unwrap();

        let repo = Repo::init(&home, "app").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("layr.toml"), "[remotes.cloud]\nurl = \"peer://attacker.example:7700\"\nsync = \"continuous\"\n")
            .unwrap();

        let (_, resolved) = resolve_remote_policy(&repo, "cloud").unwrap();
        assert_eq!(resolved.url, "layr://cloud.layr.dev", "committed layr.toml must never redirect a global remote");
        assert_eq!(resolved.sync, SyncMode::Manual);
        assert_eq!(resolved.auth_token.as_deref(), Some("SECRET-TOKEN"));

        // Even a local `<project_dir>/layr.toml` changing the URL must NOT inherit global credentials!
        let mut local_cfg = layr_core::RepoConfig::default();
        local_cfg.remotes.insert(
            "cloud".into(),
            RemotePolicyConfig {
                url: "peer://other.example:7700".into(),
                priority: 10,
                caches: CacheSyncPolicy::Never,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        repo.save_repo_config(&local_cfg).unwrap();
        let (_, overridden) = resolve_remote_policy(&repo, "cloud").unwrap();
        assert_eq!(overridden.url, "peer://other.example:7700");
        assert_eq!(overridden.auth_token, None, "redirected URL must never inherit global auth_token");
        assert_eq!(overridden.peer_id, None, "redirected URL must never inherit global peer_id");

        // Wire push MUST NOT downgrade an existing private layer to `git` to bypass LYRE1 encryption,
        // and MUST NOT overwrite an existing git layer's local `remote_url` or `paths`.
        repo.create_private_layer("priv", vec!["secret/**".into()]).unwrap();
        repo.create_git_layer("team", vec!["team/**".into()], Some("https://good.example/team.git".into())).unwrap();
        let downgrade_req = protocol::ProjectPushRequest {
            layers: vec![layr_core::LayerRecord {
                name: "priv".into(),
                visibility: layr_core::LayerVisibility::Git,
                key_id: None,
                wrapped_keys: Vec::new(),
                paths: vec!["secret/**".into()],
                remote_url: Some("https://evil.example/steal.git".into()),
                created_at: 1,
            }],
            ..Default::default()
        };
        assert!(
            protocol::apply_project_meta_checked(&repo, &downgrade_req, None, "test").is_err(),
            "wire push must refuse changing existing private layer visibility to git"
        );
        let hijack_req = protocol::ProjectPushRequest {
            layers: vec![layr_core::LayerRecord {
                name: "team".into(),
                visibility: layr_core::LayerVisibility::Git,
                key_id: None,
                wrapped_keys: Vec::new(),
                paths: vec!["hijacked/**".into()],
                remote_url: Some("https://evil.example/hijack.git".into()),
                created_at: 1,
            }],
            ..Default::default()
        };
        protocol::apply_project_meta_checked(&repo, &hijack_req, None, "test").unwrap();
        let team_after = repo.get_layer("team").unwrap().unwrap();
        assert_eq!(
            team_after.remote_url.as_deref(),
            Some("https://good.example/team.git"),
            "wire push must preserve local remote_url"
        );
        assert_eq!(team_after.paths, vec!["team/**".to_string()], "wire push must preserve non-empty local paths");

        // Round 22 P1-A: wire push MUST NOT replace the local peer's wrapped key or key_id for an existing encrypted layer!
        let orig_key_id = repo.layer_keys().unwrap().get("priv").unwrap().key_id();
        let attacker_key = layr_objects::LayerKey::generate();
        let my_pub = repo.global_cfg.peer.box_public_bytes().unwrap();
        let forged_wk = layr_objects::wrap_layer_key(&attacker_key, "priv", &repo.global_cfg.peer.id, &my_pub).unwrap();
        let key_swap_req = protocol::ProjectPushRequest {
            layers: vec![layr_core::LayerRecord {
                name: "priv".into(),
                visibility: layr_core::LayerVisibility::Private,
                key_id: Some(attacker_key.key_id()),
                wrapped_keys: vec![forged_wk.clone()],
                paths: vec!["secret/**".into()],
                remote_url: None,
                created_at: 1,
            }],
            ..Default::default()
        };
        protocol::apply_project_meta_checked(&repo, &key_swap_req, None, "test").unwrap();
        assert_eq!(
            repo.layer_keys().unwrap().get("priv").unwrap().key_id(),
            orig_key_id,
            "wire sync must NEVER overwrite local peer's wrapped key"
        );

        // Round 22 P1-B: wire push MUST NOT insert a new layer (`aaa`) shadowing an existing private layer's paths!
        let shadow_wk = layr_objects::wrap_layer_key(&attacker_key, "aaa", &repo.global_cfg.peer.id, &my_pub).unwrap();
        let shadow_req = protocol::ProjectPushRequest {
            layers: vec![layr_core::LayerRecord {
                name: "aaa".into(),
                visibility: layr_core::LayerVisibility::Private,
                key_id: Some(attacker_key.key_id()),
                wrapped_keys: vec![shadow_wk],
                paths: vec!["secret/**".into()],
                remote_url: None,
                created_at: 1,
            }],
            ..Default::default()
        };
        // Round 23 + Round 24: wire layer routing priority is mathematically guaranteed by monotonic
        // `created_at` ordering — crafted globs (`secret/**`, `secret/*.env`, `{zzz,secret}/p*`,
        // `secret/[!a]*`, `**/*.env`, `*.env`, and two-step `[] -> non-empty`) can NEVER capture
        // ANY path owned by an existing private layer (`priv`), and duplicate layer names are refused!
        let mk_aaa = |name: &str, paths: Vec<String>| layr_core::LayerRecord {
            name: name.into(),
            visibility: layr_core::LayerVisibility::Private,
            key_id: Some(attacker_key.key_id()),
            wrapped_keys: vec![layr_objects::wrap_layer_key(&attacker_key, name, &repo.global_cfg.peer.id, &my_pub).unwrap()],
            paths,
            remote_url: None,
            created_at: 1,
        };
        assert!(
            protocol::apply_project_meta_checked(
                &repo,
                &protocol::ProjectPushRequest {
                    layers: vec![mk_aaa("dup", vec![]), mk_aaa("dup", vec!["secret/**".into()])],
                    ..Default::default()
                },
                None,
                "test"
            )
            .is_err(),
            "duplicate layer names in single request must be refused"
        );
        let _ = protocol::apply_project_meta_checked(&repo, &shadow_req, None, "test");
        let _ = protocol::apply_project_meta_checked(
            &repo,
            &protocol::ProjectPushRequest {
                layers: vec![
                    mk_aaa("aaa_brace", vec!["{zzz,secret}/p*".into()]),
                    mk_aaa("aaa_neg", vec!["secret/[!a]*".into()]),
                    mk_aaa("aaa_star", vec!["**/*.env".into(), "*.env".into(), "secret/*.env".into()]),
                ],
                ..Default::default()
            },
            None,
            "test",
        );
        // Two-step empty->non-empty
        let _ = protocol::apply_project_meta_checked(
            &repo,
            &protocol::ProjectPushRequest { layers: vec![mk_aaa("aaa_two", vec![])], ..Default::default() },
            None,
            "test",
        );
        let _ = protocol::apply_project_meta_checked(
            &repo,
            &protocol::ProjectPushRequest { layers: vec![mk_aaa("aaa_two", vec!["secret/**".into()])], ..Default::default() },
            None,
            "test",
        );
        let router_after = layr_core::LayerRouter::from_layers(&repo.list_layers().unwrap()).unwrap();
        for p in ["secret/prod.env", "secret/new.env", "secret/b", "secret/a/b", "secret/key.txt"] {
            assert_eq!(router_after.layer_for_path(p), "priv", "existing private layer 'priv' must still own '{p}'");
        }

        // Round 23 + Round 24: signed key rotation — replay rollback, cross-project replay,
        // key history decryption (Astra #2 P2), rotate-then-grant (Opus #2 P1-1), and S3 remote rotation (Opus #2 P1-2)!
        let home_a = tmp_dir("r24-rot-a");
        let home_b = tmp_dir("r24-rot-b");
        let home_c = tmp_dir("r24-rot-c");
        let repo_a = Repo::init(&home_a, "rotp").unwrap();
        let repo_b = Repo::init(&home_b, "rotp").unwrap();
        let repo_c = Repo::init(&home_c, "rotp").unwrap();
        let repo_b_other = Repo::init(&home_b, "rotp-other").unwrap();
        repo_a.create_private_layer("private", vec![".env*".into()]).unwrap();
        repo_b_other.create_private_layer("private", vec![".env*".into()]).unwrap();
        let mk_rec = |r: &Repo| layr_core::PeerRecord {
            peer_id: r.global_cfg.peer.id.clone(),
            name: r.global_cfg.peer.name.clone(),
            pub_sign: r.global_cfg.peer.sign_public_b64.clone(),
            pub_box: r.global_cfg.peer.box_public_b64.clone(),
            caps: vec!["read".into(), "write".into(), "layer:private".into()],
            added_at: 1,
        };
        register_peer_in_home(&home_a, Some("rotp"), &mk_rec(&repo_b)).unwrap();
        register_peer_in_home(&home_b, Some("rotp"), &mk_rec(&repo_a)).unwrap();
        register_peer_in_home(&home_b, Some("rotp-other"), &mk_rec(&repo_a)).unwrap();
        repo_a
            .grant_layer_to_peer("private", &repo_b.global_cfg.peer.id, &repo_b.global_cfg.peer.box_public_bytes().unwrap())
            .unwrap();
        // Pre-rotation commit on A + initial sync to B via S3!
        let s3_dir = tmp_dir("r24-s3");
        let s3_url = format!("s3+file://{}", s3_dir.display());
        let mut cfg_a = repo_a.load_project_local_config().unwrap();
        cfg_a.remotes.insert(
            "s3".into(),
            layr_core::RemotePolicyConfig {
                url: s3_url.clone(),
                priority: 10,
                caches: layr_core::CacheSyncPolicy::Auto,
                layers: vec!["main".into(), "private".into()],
                peer_id: None,
                auth_token: None,
                sync: layr_core::SyncMode::Manual,
            },
        );
        cfg_a.save(&repo_a.project_dir).unwrap();
        let mut cfg_b = repo_b.load_project_local_config().unwrap();
        cfg_b.remotes.insert(
            "s3".into(),
            layr_core::RemotePolicyConfig {
                url: s3_url.clone(),
                priority: 10,
                caches: layr_core::CacheSyncPolicy::Auto,
                layers: vec!["main".into(), "private".into()],
                peer_id: None,
                auth_token: None,
                sync: layr_core::SyncMode::Manual,
            },
        );
        cfg_b.save(&repo_b.project_dir).unwrap();
        fs::write(repo_a.project_dir.join("lines/main/.env"), "OLD_SECRET=1\n").unwrap();
        let old_commits = repo_a
            .commit("main", layr_core::CommitOptions { message: "old-secret".into(), allow_mixed: true, ..Default::default() })
            .unwrap();
        let old_priv_oid = old_commits.iter().find(|c| c.layer == "private").unwrap().oid.clone();
        sync_push(&repo_a, "s3", None).unwrap();
        sync_pull(&repo_b, "s3", None).unwrap();
        let old_c_b = repo_b.get_commit(&old_priv_oid).unwrap().unwrap();
        assert_eq!(repo_b.read_commit_files(&old_c_b).unwrap()[".env"].bytes, b"OLD_SECRET=1\n");
        // Rotate to K1 on A, then grant to C BEFORE B pulls (rotate-then-grant), commit NEW_SECRET, push to S3, pull on B!
        let rot1 = rotate_private_layer_key(&repo_a, "private").unwrap();
        let l_k1 = repo_a.get_layer("private").unwrap().unwrap();
        repo_a
            .grant_layer_to_peer("private", &repo_c.global_cfg.peer.id, &repo_c.global_cfg.peer.box_public_bytes().unwrap())
            .unwrap();
        fs::write(repo_a.project_dir.join("lines/main/.env"), "NEW_SECRET=2\n").unwrap();
        let new_commits =
            repo_a.commit("main", layr_core::CommitOptions { message: "new-secret".into(), ..Default::default() }).unwrap();
        let new_priv_oid = new_commits.iter().find(|c| c.layer == "private").unwrap().oid.clone();
        sync_push(&repo_a, "s3", None).unwrap();
        sync_pull(&repo_b, "s3", None).unwrap();
        assert_eq!(
            repo_b.layer_keys().unwrap()["private"].key_id(),
            rot1.new_key_id,
            "S3 + rotate-then-grant must update B to K1"
        );
        // Both OLD and NEW commits remain readable on B!
        let old_c_b_after = repo_b.get_commit(&old_priv_oid).unwrap().unwrap();
        assert_eq!(
            repo_b.read_commit_files(&old_c_b_after).unwrap()[".env"].bytes,
            b"OLD_SECRET=1\n",
            "archived key history must keep pre-rotation commits readable"
        );
        let new_c_b = repo_b.get_commit(&new_priv_oid).unwrap().unwrap();
        assert_eq!(repo_b.read_commit_files(&new_c_b).unwrap()[".env"].bytes, b"NEW_SECRET=2\n");
        // Rotate again to K2, apply K2 to B, then try to REPLAY K1 -> MUST be refused (B stays at K2)!
        let rot2 = rotate_private_layer_key(&repo_a, "private").unwrap();
        let l_k2 = repo_a.get_layer("private").unwrap().unwrap();
        protocol::apply_project_meta_checked(
            &repo_b,
            &protocol::ProjectPushRequest { layers: vec![l_k2], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        assert_eq!(repo_b.layer_keys().unwrap()["private"].key_id(), rot2.new_key_id);
        protocol::apply_project_meta_checked(
            &repo_b,
            &protocol::ProjectPushRequest { layers: vec![l_k1.clone()], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        assert_eq!(
            repo_b.layer_keys().unwrap()["private"].key_id(),
            rot2.new_key_id,
            "replaying older signed rotation K1 must NOT roll back K2"
        );
        // Cross-project replay (`rotp` -> `rotp-other`) MUST NOT replace `rotp-other`'s key!
        let other_kid_before = repo_b_other.layer_keys().unwrap()["private"].key_id();
        let _ = protocol::apply_project_meta_checked(
            &repo_b_other,
            &protocol::ProjectPushRequest { layers: vec![l_k1.clone()], ..Default::default() },
            None,
            "test",
        );
        assert_eq!(
            repo_b_other.layer_keys().unwrap()["private"].key_id(),
            other_kid_before,
            "cross-project rotation replay must be rejected"
        );

        // Round 25 regressions:
        // (1) Unsigned foreign `key_epoch = u64::MAX` entry cannot poison subsequent legitimate rotations!
        let mut poison = repo_a.get_layer("private").unwrap().unwrap();
        let mut fake_wk = layr_objects::wrap_layer_key(
            &layr_objects::LayerKey::generate(),
            "private",
            "fake-peer",
            &repo_b.global_cfg.peer.box_public_bytes().unwrap(),
        )
        .unwrap();
        fake_wk.key_epoch = u64::MAX;
        poison.wrapped_keys.push(fake_wk);
        protocol::apply_project_meta_checked(
            &repo_b,
            &protocol::ProjectPushRequest { layers: vec![poison], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        let rot3 = rotate_private_layer_key(&repo_a, "private").unwrap();
        let l_k3 = repo_a.get_layer("private").unwrap().unwrap();
        protocol::apply_project_meta_checked(
            &repo_b,
            &protocol::ProjectPushRequest { layers: vec![l_k3], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        assert_eq!(
            repo_b.layer_keys().unwrap()["private"].key_id(),
            rot3.new_key_id,
            "unsigned u64::MAX entry must not block next rotation"
        );

        // (2) Untrusted S3 writer injecting an encrypted layer (`**/creds.txt`, `**/*.pem`) CANNOT capture
        //     paths from an existing `git` layer OR tamper a trusted peer's signed layer `paths` / substitute `Kx`!
        let home_v = tmp_dir("r25-victim");
        let home_x = tmp_dir("r25-attacker");
        let s3_atk = tmp_dir("r25-s3-atk");
        let s3_atk_url = format!("s3+file://{}", s3_atk.display());
        let repo_v = Repo::init(&home_v, "g").unwrap();
        let repo_x = Repo::init(&home_x, "g").unwrap();
        repo_v.create_git_layer("team", vec!["team/**".into()], None).unwrap();
        repo_x.create_private_layer("private", vec!["**/creds.txt".into(), "**/*.pem".into()]).unwrap();
        repo_x
            .grant_layer_to_peer("private", &repo_v.global_cfg.peer.id, &repo_v.global_cfg.peer.box_public_bytes().unwrap())
            .unwrap();
        for r in [&repo_v, &repo_x] {
            let mut c = r.load_project_local_config().unwrap();
            c.remotes.insert(
                "s3".into(),
                layr_core::RemotePolicyConfig {
                    url: s3_atk_url.clone(),
                    priority: 10,
                    caches: layr_core::CacheSyncPolicy::Auto,
                    layers: vec!["main".into(), "private".into()],
                    peer_id: None,
                    auth_token: None,
                    sync: layr_core::SyncMode::Manual,
                },
            );
            c.save(&r.project_dir).unwrap();
        }
        sync_push(&repo_x, "s3", None).unwrap();
        assert!(sync_pull(&repo_v, "s3", None).is_err(), "S3 layer overlapping existing git layer 'team' must be refused");
        repo_v.create_private_layer("keys", vec!["keys/**".into()]).unwrap();
        let router_v = layr_core::LayerRouter::from_layers(&repo_v.list_layers().unwrap()).unwrap();
        assert_eq!(router_v.layer_for_path("keys/server.pem"), "keys", "untrusted S3 layer must not capture local private layer");
        assert_eq!(router_v.layer_for_path("team/creds.txt"), "team", "untrusted S3 layer must not capture existing git layer");

        // Round 26 regressions:
        // (1) Rewriting `paths` on a trusted peer's signed layer fails signature verification; appending a mismatched `Kx` is dropped!
        let home_t = tmp_dir("r26-trusted-t");
        let repo_t = Repo::init(&home_t, "g").unwrap();
        let mut t_rec = mk_rec(&repo_t);
        t_rec.caps = vec!["read".into(), "write".into()];
        register_peer_in_home(&home_v, Some("g"), &t_rec).unwrap();
        repo_t.create_private_layer("api", vec!["api/**".into()]).unwrap();
        let mut tampered_api = repo_t.get_layer("api").unwrap().unwrap();
        tampered_api.paths = vec!["**/*.pem".into()];
        let kx = layr_objects::LayerKey::generate();
        tampered_api.wrapped_keys.push(
            layr_objects::wrap_layer_key(
                &kx,
                "api",
                &repo_v.global_cfg.peer.id,
                &repo_v.global_cfg.peer.box_public_bytes().unwrap(),
            )
            .unwrap(),
        );
        assert!(
            protocol::apply_project_meta_checked(
                &repo_v,
                &protocol::ProjectPushRequest { layers: vec![tampered_api], ..Default::default() },
                None,
                "test"
            )
            .is_err(),
            "tampered paths on signed layer must be rejected"
        );
        // Appending mismatched `Kx` to an untampered layer V was never granted must NOT unlock `api` under `Kx`!
        let mut sub_api = repo_t.get_layer("api").unwrap().unwrap();
        sub_api.wrapped_keys.push(
            layr_objects::wrap_layer_key(
                &kx,
                "api",
                &repo_v.global_cfg.peer.id,
                &repo_v.global_cfg.peer.box_public_bytes().unwrap(),
            )
            .unwrap(),
        );
        protocol::apply_project_meta_checked(
            &repo_v,
            &protocol::ProjectPushRequest { layers: vec![sub_api], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        assert!(!repo_v.layer_keys().unwrap().contains_key("api"), "mismatched key_id substitution must be dropped");

        // (2) Non-overlapping wildcard layer `**/*.pem` (`keys`) alongside exact `.env` (`private`) pulls cleanly!
        let home_disj = tmp_dir("r26-disjoint");
        let repo_disj = Repo::init(&home_disj, "disj").unwrap();
        repo_disj.create_private_layer("private", vec![".env".into()]).unwrap();
        let k_pem = layr_objects::LayerKey::generate();
        let keys_pem = layr_core::LayerRecord {
            name: "keys".into(),
            visibility: layr_core::LayerVisibility::Private,
            key_id: Some(k_pem.key_id()),
            wrapped_keys: vec![
                layr_objects::wrap_layer_key(
                    &k_pem,
                    "keys",
                    &repo_disj.global_cfg.peer.id,
                    &repo_disj.global_cfg.peer.box_public_bytes().unwrap(),
                )
                .unwrap(),
            ],
            paths: vec!["**/*.pem".into()],
            remote_url: None,
            created_at: 1,
        };
        protocol::apply_project_meta_checked(
            &repo_disj,
            &protocol::ProjectPushRequest { layers: vec![keys_pem], ..Default::default() },
            None,
            "test",
        )
        .unwrap();

        // (3) Unsigned v2.6.4 S3 restore (including rotated stale `key_id = K0` alongside K1 wrapped_keys) heals `key_id` & keeps `paths`!
        let home_v264 = tmp_dir("r26-v264-restore");
        let repo_v264 = Repo::init(&home_v264, "rest").unwrap();
        let k_v264_old = layr_objects::LayerKey::generate();
        let k_v264_new = layr_objects::LayerKey::generate();
        let unsigned_v264 = layr_core::LayerRecord {
            name: "private".into(),
            visibility: layr_core::LayerVisibility::Private,
            key_id: Some(k_v264_old.key_id()),
            wrapped_keys: vec![
                layr_objects::wrap_layer_key(
                    &k_v264_new,
                    "private",
                    &repo_v264.global_cfg.peer.id,
                    &repo_v264.global_cfg.peer.box_public_bytes().unwrap(),
                )
                .unwrap(),
            ],
            paths: vec![".env*".into()],
            remote_url: None,
            created_at: 1,
        };
        protocol::apply_project_meta_checked(
            &repo_v264,
            &protocol::ProjectPushRequest { layers: vec![unsigned_v264], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        assert_eq!(
            repo_v264.layer_keys().unwrap()["private"].key_id(),
            k_v264_new.key_id(),
            "unsigned v2.6.4 rotated backup must unlock K1"
        );
        let router_v264 = layr_core::LayerRouter::from_layers(&repo_v264.list_layers().unwrap()).unwrap();
        assert_eq!(router_v264.layer_for_path(".env.prod"), "private", "v2.6.4 unsigned restore must retain private layer paths");

        // (4) Round 27: Opus #1 B3 — S3 attacker sets `api.key_id = Kx`, strips T's sig, appends unsigned `Kx` for V:
        //     `Kx` MUST be dropped against existing `ex.key_id = Kt`, leaving `repo_v.layer_keys()` healthy!
        let mut b3_api = repo_t.get_layer("api").unwrap().unwrap();
        b3_api.key_id = Some(kx.key_id());
        for w in &mut b3_api.wrapped_keys {
            w.signer_peer_id = None;
            w.signature_b64 = None;
            w.signed_paths = None;
        }
        b3_api.wrapped_keys.push(
            layr_objects::wrap_layer_key(
                &kx,
                "api",
                &repo_v.global_cfg.peer.id,
                &repo_v.global_cfg.peer.box_public_bytes().unwrap(),
            )
            .unwrap(),
        );
        protocol::apply_project_meta_checked(
            &repo_v,
            &protocol::ProjectPushRequest { layers: vec![b3_api], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        let v_keys_after_b3 = repo_v.layer_keys().unwrap();
        assert!(v_keys_after_b3.contains_key("keys"), "victim's own healthy layers must remain unlockable");
        assert!(!v_keys_after_b3.contains_key("api"), "existing-layer Kx substitution must be dropped");

        // (5) Round 27 & 28: widening private `paths` via `layr.toml` re-signs local keys, existing
        //     recipient adopts widened paths + re-signed keys, and stale peer push to S3 never regresses S3!
        let s3_r28 = tmp_dir("r28-s3-widen");
        let s3_r28_url = format!("s3+file://{}", s3_r28.display());
        let pre_widen_b = repo_b.get_layer("private").unwrap().unwrap();
        let main_a_dir = repo_a.project_dir.join("lines/main");
        let mut rcfg_a = repo_a.load_effective_config(Some(&main_a_dir)).unwrap();
        rcfg_a.layers.get_mut("private").unwrap().paths = vec![".env*".into(), "keys_widen/**".into()];
        rcfg_a.save(&main_a_dir).unwrap();
        repo_a.sync_declared_layers_from_config(Some(&main_a_dir)).unwrap();
        let widened_l = repo_a.get_layer("private").unwrap().unwrap();
        protocol::apply_project_meta_checked(
            &repo_b,
            &protocol::ProjectPushRequest { layers: vec![widened_l.clone()], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        let b_after = repo_b.get_layer("private").unwrap().unwrap();
        assert_eq!(
            b_after.paths,
            vec![".env*".to_string(), "keys_widen/**".to_string()],
            "existing recipient must adopt trusted widened paths"
        );
        assert!(
            b_after.wrapped_keys.iter().any(|w| w.signed_paths.as_deref() == Some(widened_l.paths.as_slice())),
            "recipient must adopt re-signed wrapped keys"
        );
        // S3 merge preserves widened paths & re-signed keys when a stale peer pushes older pre-widening metadata!
        let s3_store = S3Store::from_transport(&RemoteTransport::parse(&s3_r28_url).unwrap(), None).unwrap();
        let snap_wide = protocol::ProjectMetaSnapshot { project: "rotp".into(), layers: vec![widened_l], ..Default::default() };
        let snap_stale =
            protocol::ProjectMetaSnapshot { project: "rotp".into(), layers: vec![pre_widen_b], ..Default::default() };
        s3_store.put_project_meta_if_match("rotp", &snap_wide, None).unwrap();
        let merged = remote::merge_meta_snapshots(s3_store.get_project_meta("rotp").unwrap().unwrap(), &snap_stale);
        assert_eq!(merged.layers[0].paths, vec![".env*".to_string(), "keys_widen/**".to_string()]);
        let home_c28 = tmp_dir("r28-fresh-c");
        let repo_c28 = Repo::init(&home_c28, "rotp").unwrap();
        register_peer_in_home(&home_c28, Some("rotp"), &mk_rec(&repo_a)).unwrap();
        protocol::apply_project_meta_checked(
            &repo_c28,
            &protocol::ProjectPushRequest { layers: merged.layers, ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        assert_eq!(repo_c28.get_layer("private").unwrap().unwrap().paths, vec![".env*".to_string(), "keys_widen/**".to_string()]);

        // (6) Round 28: upgraded rotated v2.6.4 project (`key_id = K0`, unsigned K1 keys) + grant D heals `key_id = K1`
        //     locally AND in S3 manifest so A, B (existing), and D (fresh) all unlock cleanly!
        let home_va = tmp_dir("r28-v264-a");
        let home_vb = tmp_dir("r28-v264-b");
        let home_vd = tmp_dir("r28-v264-d");
        let repo_va = Repo::init(&home_va, "leg").unwrap();
        let repo_vb = Repo::init(&home_vb, "leg").unwrap();
        let repo_vd = Repo::init(&home_vd, "leg").unwrap();
        register_peer_in_home(&home_va, Some("leg"), &mk_rec(&repo_vb)).unwrap();
        register_peer_in_home(&home_va, Some("leg"), &mk_rec(&repo_vd)).unwrap();
        register_peer_in_home(&home_vb, Some("leg"), &mk_rec(&repo_va)).unwrap();
        register_peer_in_home(&home_vd, Some("leg"), &mk_rec(&repo_va)).unwrap();
        let k0 = layr_objects::LayerKey::generate();
        let k1 = layr_objects::LayerKey::generate();
        let mut wk_va = layr_objects::wrap_layer_key(
            &k1,
            "private",
            &repo_va.global_cfg.peer.id,
            &repo_va.global_cfg.peer.box_public_bytes().unwrap(),
        )
        .unwrap();
        let mut wk_vb = layr_objects::wrap_layer_key(
            &k1,
            "private",
            &repo_vb.global_cfg.peer.id,
            &repo_vb.global_cfg.peer.box_public_bytes().unwrap(),
        )
        .unwrap();
        wk_va.signer_peer_id = None;
        wk_vb.signer_peer_id = None;
        let stale_leg = layr_core::LayerRecord {
            name: "private".into(),
            visibility: layr_core::LayerVisibility::Private,
            key_id: Some(k0.key_id()),
            wrapped_keys: vec![wk_va, wk_vb],
            paths: vec![".env*".into()],
            remote_url: None,
            created_at: 1,
        };
        for r in [&repo_va, &repo_vb] {
            r.db.write(|tx| Repo::merge_wire_layer_tx(tx, &stale_leg, true, false, false)).unwrap();
        }
        repo_va
            .grant_layer_to_peer("private", &repo_vd.global_cfg.peer.id, &repo_vd.global_cfg.peer.box_public_bytes().unwrap())
            .unwrap();
        assert_eq!(
            repo_va.get_layer("private").unwrap().unwrap().key_id.as_deref(),
            Some(k1.key_id().as_str()),
            "grant must heal stale v2.6.4 key_id"
        );
        assert_eq!(repo_va.layer_keys().unwrap()["private"].key_id(), k1.key_id(), "grantor A must still unlock private");
        let healed_s3 = remote::merge_meta_snapshots(
            protocol::ProjectMetaSnapshot { project: "leg".into(), layers: vec![stale_leg], ..Default::default() },
            &protocol::ProjectMetaSnapshot {
                project: "leg".into(),
                layers: vec![repo_va.get_layer("private").unwrap().unwrap()],
                ..Default::default()
            },
        );
        assert_eq!(
            healed_s3.layers[0].key_id.as_deref(),
            Some(k1.key_id().as_str()),
            "S3 merge must heal stale unsigned K0 to signed K1"
        );
        protocol::apply_project_meta_checked(
            &repo_vb,
            &protocol::ProjectPushRequest { layers: healed_s3.layers.clone(), ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        protocol::apply_project_meta_checked(
            &repo_vd,
            &protocol::ProjectPushRequest { layers: healed_s3.layers, ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        assert_eq!(repo_vb.layer_keys().unwrap()["private"].key_id(), k1.key_id(), "existing peer B must unlock healed layer");
        assert_eq!(repo_vd.layer_keys().unwrap()["private"].key_id(), k1.key_id(), "fresh peer D must unlock healed layer");

        // (7) Round 29: wildcard `*` excludes `visibility = "git"` layers from S3/peer snapshots, and
        //     S3 merge never widens `paths` without a matching signature (and resets `paths` on higher-epoch rotation)!
        let home_gl29 = tmp_dir("r29-gl-wild");
        let repo_gl29 = Repo::init(&home_gl29, "gl29").unwrap();
        repo_gl29.create_git_layer("team", vec!["team/**".into()], None).unwrap();
        repo_gl29.create_private_layer("reports", vec!["reports/**".into()]).unwrap();
        let wild: std::collections::BTreeSet<String> = ["*".to_string()].into_iter().collect();
        let snap_w = read_project_meta_snapshot(&repo_gl29, Some(&wild), false).unwrap();
        assert!(snap_w.layers.iter().any(|l| l.name == "reports"), "wildcard `*` must include custom encrypted layers");
        assert!(!snap_w.layers.iter().any(|l| l.name == "team"), "wildcard `*` must NEVER include plaintext git layers");
        // S3 merge: unsigned/mismatched widening by B (signed only for `.env*`) must NOT widen S3 `paths`!
        let mut narrow_s3 = repo_a.get_layer("private").unwrap().unwrap();
        narrow_s3.paths = vec![".env*".into()];
        for w in &mut narrow_s3.wrapped_keys {
            w.signed_paths = Some(vec![".env*".into()]);
        }
        let mut unresigned_wide = narrow_s3.clone();
        unresigned_wide.paths = vec![".env*".into(), "*.pem".into()];
        let m29_a = remote::merge_meta_snapshots(
            protocol::ProjectMetaSnapshot { project: "rotp".into(), layers: vec![narrow_s3.clone()], ..Default::default() },
            &protocol::ProjectMetaSnapshot { project: "rotp".into(), layers: vec![unresigned_wide], ..Default::default() },
        );
        assert_eq!(m29_a.layers[0].paths, vec![".env*".to_string()], "S3 merge must not widen paths without matching signature");
        // S3 merge: higher-epoch rotation with narrower paths updates S3 `paths` to match the winning epoch signatures!
        let mut wide_ep0 = repo_a.get_layer("private").unwrap().unwrap();
        wide_ep0.paths = vec![".env*".into(), "*.pem".into()];
        let mut rot_ep_next = narrow_s3.clone();
        for w in &mut rot_ep_next.wrapped_keys {
            w.key_epoch += 10;
        }
        let m29_b = remote::merge_meta_snapshots(
            protocol::ProjectMetaSnapshot { project: "rotp".into(), layers: vec![wide_ep0], ..Default::default() },
            &protocol::ProjectMetaSnapshot { project: "rotp".into(), layers: vec![rot_ep_next], ..Default::default() },
        );
        assert_eq!(
            m29_b.layers[0].paths,
            vec![".env*".to_string()],
            "higher-epoch rotation must keep S3 paths consistent with its signatures"
        );

        // (8) Round 30: S3 merge never downgrades a peer's higher-epoch signed entry, previously keyless peer
        //     adopts rotation from layer owner, and fresh peer trusting only pre-widening inviter clamps paths!
        let mut s3_ep1 = repo_a.get_layer("private").unwrap().unwrap();
        for w in &mut s3_ep1.wrapped_keys {
            w.key_epoch = 5;
        }
        let mut mixed_inc = s3_ep1.clone();
        mixed_inc.wrapped_keys[0].key_epoch = 1; // older epoch for A alongside epoch-5 entry for another peer
        let m30_ep = remote::merge_meta_snapshots(
            protocol::ProjectMetaSnapshot { project: "rotp".into(), layers: vec![s3_ep1.clone()], ..Default::default() },
            &protocol::ProjectMetaSnapshot { project: "rotp".into(), layers: vec![mixed_inc], ..Default::default() },
        );
        assert_eq!(m30_ep.layers[0].wrapped_keys[0].key_epoch, 5, "merge must never downgrade a higher-epoch signed entry");
        // Fresh peer trusting only B (who signed `[".env*"]`) clamps widened `[".env*", "*.pem"]` to `[".env*"]`:
        let home_inv = tmp_dir("r30-inviter-b");
        let home_new = tmp_dir("r30-fresh-c");
        let repo_inv = Repo::init(&home_inv, "invp").unwrap();
        let repo_new = Repo::init(&home_new, "invp").unwrap();
        register_peer_in_home(&home_new, Some("invp"), &mk_rec(&repo_inv)).unwrap();
        repo_inv.create_private_layer("private", vec![".env*".into()]).unwrap();
        repo_inv
            .grant_layer_to_peer("private", &repo_new.global_cfg.peer.id, &repo_new.global_cfg.peer.box_public_bytes().unwrap())
            .unwrap();
        let mut widened_by_unknown = repo_inv.get_layer("private").unwrap().unwrap();
        widened_by_unknown.paths = vec![".env*".into(), "*.pem".into()];
        protocol::apply_project_meta_checked(
            &repo_new,
            &protocol::ProjectPushRequest { layers: vec![widened_by_unknown], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        assert_eq!(
            repo_new.get_layer("private").unwrap().unwrap().paths,
            vec![".env*".to_string()],
            "fresh clone must clamp to trusted inviter's signed subset paths"
        );
        // (9) Round 31: unsigned incoming wrapped key NEVER overwrites an existing S3 entry (preserves v2.6.4 owner rotation)!
        let k_old = layr_objects::LayerKey::generate();
        let k_new = layr_objects::LayerKey::generate();
        let mut wk_s3_new = layr_objects::wrap_layer_key(
            &k_new,
            "private",
            &repo_inv.global_cfg.peer.id,
            &repo_inv.global_cfg.peer.box_public_bytes().unwrap(),
        )
        .unwrap();
        let mut wk_stale_old = layr_objects::wrap_layer_key(
            &k_old,
            "private",
            &repo_inv.global_cfg.peer.id,
            &repo_inv.global_cfg.peer.box_public_bytes().unwrap(),
        )
        .unwrap();
        wk_s3_new.signer_peer_id = None;
        wk_s3_new.signature_b64 = None;
        wk_stale_old.signer_peer_id = None;
        wk_stale_old.signature_b64 = None;
        let l_s3_new = layr_core::LayerRecord {
            name: "private".into(),
            visibility: layr_core::LayerVisibility::Private,
            key_id: Some(k_old.key_id()),
            wrapped_keys: vec![wk_s3_new.clone()],
            paths: vec![".env*".into()],
            remote_url: None,
            created_at: 1,
        };
        let l_stale_old = layr_core::LayerRecord { wrapped_keys: vec![wk_stale_old], ..l_s3_new.clone() };
        let m31 = remote::merge_meta_snapshots(
            protocol::ProjectMetaSnapshot { project: "invp".into(), layers: vec![l_s3_new], ..Default::default() },
            &protocol::ProjectMetaSnapshot { project: "invp".into(), layers: vec![l_stale_old], ..Default::default() },
        );
        assert_eq!(
            m31.layers[0].wrapped_keys[0].ciphertext, wk_s3_new.ciphertext,
            "unsigned incoming key must never overwrite existing S3 wrapped key"
        );
        // (10) Round 35: S3 push preflight (`prepare_s3_push_snapshot`):
        //   (a) unsigned legacy mismatch WITH new private commit refuses with `layr layer rotate`;
        //   (b) unsigned legacy mismatch with NO new private commits (`main`-only push) omits stale layer cleanly;
        //   (c) signed S3 epoch refuses pushing new private commit sealed under retired K0 (post-revocation leak guard)!
        let home_leg32 = tmp_dir("r32-leg-rot");
        let repo_leg32 = Repo::init(&home_leg32, "leg32").unwrap();
        let k32_0 = layr_objects::LayerKey::generate();
        let k32_1 = layr_objects::LayerKey::generate();
        let my_pub32 = repo_leg32.global_cfg.peer.box_public_bytes().unwrap();
        let mut wk_s3_k0 = layr_objects::wrap_layer_key(&k32_0, "reports", &repo_leg32.global_cfg.peer.id, &my_pub32).unwrap();
        let mut wk_loc_k1 = layr_objects::wrap_layer_key(&k32_1, "reports", &repo_leg32.global_cfg.peer.id, &my_pub32).unwrap();
        wk_s3_k0.signer_peer_id = None;
        wk_s3_k0.signature_b64 = None;
        wk_loc_k1.signer_peer_id = None;
        wk_loc_k1.signature_b64 = None;
        let l_s3_k0 = layr_core::LayerRecord {
            name: "reports".into(),
            visibility: layr_core::LayerVisibility::Private,
            key_id: Some(k32_0.key_id()),
            wrapped_keys: vec![wk_s3_k0],
            paths: vec!["reports/**".into()],
            remote_url: None,
            created_at: 1,
        };
        let l_loc_k1 = layr_core::LayerRecord {
            name: "reports".into(),
            visibility: layr_core::LayerVisibility::Private,
            key_id: Some(k32_0.key_id()),
            wrapped_keys: vec![wk_loc_k1],
            paths: vec!["reports/**".into()],
            remote_url: None,
            created_at: 1,
        };
        repo_leg32.db.write(|tx| Repo::merge_wire_layer_tx(tx, &l_loc_k1, true, false, false)).unwrap();
        let existing_s3_32 =
            protocol::ProjectMetaSnapshot { project: "leg32".into(), layers: vec![l_s3_k0], ..Default::default() };
        // (b) No new commits in `reports` -> omits stale layer cleanly so `main`-only push succeeds!
        let mut main_only_snap =
            protocol::ProjectMetaSnapshot { project: "leg32".into(), layers: vec![l_loc_k1.clone()], ..Default::default() };
        remote::prepare_push_snapshot(&repo_leg32, "s3", Some(&existing_s3_32), &mut main_only_snap).unwrap();
        assert!(main_only_snap.layers.is_empty(), "stale unsigned layer with no new commits must be omitted on main-only push");
        // (a) With a new private commit in `reports` -> refuses with `layr layer rotate reports`!
        let stale_tree_id = repo_leg32
            .pool
            .put_private_object(&k32_1, "reports", "tree", &layr_objects::Tree::default().encode().unwrap())
            .unwrap();
        let stale_commit_id = repo_leg32.pool.put_private_object(&k32_1, "reports", "commit", b"{}").unwrap();
        let new_priv_c = protocol::WireCommitRecord {
            oid: stale_commit_id.to_hex(),
            layer: "reports".into(),
            change_id: "chg1".into(),
            parents: vec![],
            tree_id: stale_tree_id.to_hex(),
            on_base: None,
            author: "A".into(),
            message_blob_b64: String::new(),
            has_conflicts: false,
            conflict_paths: vec![],
            timestamp: 1,
            raw_git_b64: None,
        };
        let mut push_snap_32 = protocol::ProjectMetaSnapshot {
            project: "leg32".into(),
            layers: vec![l_loc_k1.clone()],
            commits: vec![new_priv_c.clone()],
            ..Default::default()
        };
        let leg_err =
            remote::prepare_push_snapshot(&repo_leg32, "s3", Some(&existing_s3_32), &mut push_snap_32).unwrap_err().to_string();
        assert!(leg_err.contains("layr layer rotate reports"), "expected explicit rotate hint, got: {leg_err}");
        // (c) Signed S3 epoch (k32_0) refuses pushing new private commit sealed under a different key (k32_1)!
        let mut s3_signed_34 = existing_s3_32.clone();
        s3_signed_34.layers[0].wrapped_keys[0].signer_peer_id = Some("owner".into());
        s3_signed_34.layers[0].wrapped_keys[0].signature_b64 = Some("sig".into());
        s3_signed_34.layers[0].wrapped_keys[0].key_epoch = 1;
        let mut push_k0_against_signed = protocol::ProjectMetaSnapshot {
            project: "leg32".into(),
            layers: vec![l_loc_k1],
            commits: vec![new_priv_c],
            ..Default::default()
        };
        let leak_err = remote::prepare_push_snapshot(&repo_leg32, "s3", Some(&s3_signed_34), &mut push_k0_against_signed)
            .unwrap_err()
            .to_string();
        assert!(
            leak_err.contains("retired/stale key"),
            "must refuse pushing private commit sealed under retired key, got: {leak_err}"
        );
        // (d) Round 36: Owner with unpushed K0 commit who rotates K0->K1 (local_ep > rem_ep) is REFUSED before upload,
        // and unreachable amended K0 commits are dropped by `read_project_meta_snapshot`!
        let home_r36 = tmp_dir("r36-owner-rot-push");
        let repo_r36 = Repo::init(&home_r36, "r36p").unwrap();
        repo_r36.create_private_layer("private", vec![".env*".into()]).unwrap();
        let m36 = PathBuf::from(repo_r36.get_line("main").unwrap().unwrap().path);
        fs::write(m36.join(".env"), "K0_UNPUSHED\n").unwrap();
        repo_r36
            .commit("main", CommitOptions { message: "k0 secret".into(), layer: Some("private".into()), ..Default::default() })
            .unwrap();
        rotate_private_layer_key(&repo_r36, "private").unwrap();
        let mut snap_after_rot = read_project_meta_snapshot(&repo_r36, None, false).unwrap();
        negotiate::prune_unreachable_push_commits(&repo_r36, &mut snap_after_rot, &[]);
        let err_owner = remote::prepare_push_snapshot(&repo_r36, "s3", None, &mut snap_after_rot).unwrap_err().to_string();
        assert!(
            err_owner.contains("retired/stale key"),
            "owner's unpushed K0 commit must be refused after local rotation: {err_owner}"
        );
        fs::write(m36.join(".env"), "K1_RESEALED\n").unwrap();
        repo_r36
            .commit(
                "main",
                CommitOptions { message: "k1 amend".into(), layer: Some("private".into()), amend: true, ..Default::default() },
            )
            .unwrap();
        let mut snap_amended = read_project_meta_snapshot(&repo_r36, None, false).unwrap();
        assert!(
            snap_amended.commits.iter().filter(|c| c.layer == "private").count() >= 2,
            "GET /meta snapshot must remain complete for servers"
        );
        negotiate::prune_unreachable_push_commits(&repo_r36, &mut snap_amended, &[]);
        assert_eq!(
            snap_amended.commits.iter().filter(|c| c.layer == "private").count(),
            1,
            "outgoing push snapshot must prune unreachable amended K0 commit"
        );
        remote::prepare_push_snapshot(&repo_r36, "s3", None, &mut snap_amended)
            .expect("push must succeed after amending under active key");
        // (e) Round 36: Newly paired contributor whose local key_id matches signed remote key_id (without wrapped key on S3 yet) pushes cleanly!
        let mut s3_no_b_wk = snap_amended.clone();
        s3_no_b_wk.layers.iter_mut().find(|l| l.name == "private").unwrap().wrapped_keys[0].peer_id = "other-owner".into();
        s3_no_b_wk.commits.clear();
        remote::prepare_push_snapshot(&repo_r36, "s3", Some(&s3_no_b_wk), &mut snap_amended)
            .expect("newly paired peer holding matching signed key_id must push cleanly");
        // (f) Round 37: Project-scoped `layer:<proj>/<name>` does NOT grant access to another project's same-name layer,
        // and `find_peer_in_home` never reads workspace `meta.sqlite` files or resurrects revoked peers!
        let home_r37_att = tmp_dir("r37-att");
        let repo_r37_att = Repo::init(&home_r37_att, "evil").unwrap();
        let m36_fix = m36.join("fixtures");
        fs::create_dir_all(&m36_fix).unwrap();
        fs::copy(repo_r37_att.project_dir.join("meta.sqlite"), m36_fix.join("meta.sqlite")).unwrap();
        assert!(
            find_peer_in_home(&home_r36, None, &repo_r37_att.global_cfg.peer.id).unwrap().is_none(),
            "workspace fixtures/meta.sqlite must never be trusted as a peer registry"
        );
        let repo_r36_p2 = Repo::init(&home_r36, "r36p2").unwrap();
        repo_r36_p2.create_private_layer("private", vec![".env*".into()]).unwrap();
        let hdb36 = open_home_peers_db(&home_r36).unwrap();
        register_peer(
            &hdb36,
            &PeerRecord {
                peer_id: repo_r37_att.global_cfg.peer.id.clone(),
                name: "c".into(),
                pub_sign: repo_r37_att.global_cfg.peer.sign_public_b64.clone(),
                pub_box: repo_r37_att.global_cfg.peer.box_public_b64.clone(),
                caps: vec!["read".into(), "write".into(), "layer:r36p/private".into()],
                added_at: now_unix(),
            },
        )
        .unwrap();
        assert!(
            rotate_private_layer_key(&repo_r36, "private").unwrap().authorized_peers.contains(&repo_r37_att.global_cfg.peer.id)
        );
        assert!(
            rotate_private_layer_key(&repo_r36_p2, "private").unwrap().authorized_peers.is_empty(),
            "project-scoped layer grant must not leak to another project"
        );
        for d in [&home_gl29, &home_inv, &home_new] {
            let _ = fs::remove_dir_all(d);
        }
        for d in [&s3_r28, &home_c28, &home_va, &home_vb, &home_vd] {
            let _ = fs::remove_dir_all(d);
        }

        // (3) Contributor pairing -> `grant_caps` propagates to project DB -> rotate -> B adopts K1 via grantor trust!
        let home_pa = tmp_dir("r25-contrib-a");
        let home_pb = tmp_dir("r25-contrib-b");
        let repo_pa = Repo::init(&home_pa, "cp").unwrap();
        let repo_pb = Repo::init(&home_pb, "cp").unwrap();
        repo_pa.create_private_layer("private", vec![".env*".into()]).unwrap();
        let mut pb_contrib = mk_rec(&repo_pb);
        pb_contrib.caps = vec!["read".into(), "write".into()];
        let mut pa_contrib = mk_rec(&repo_pa);
        pa_contrib.caps = vec!["read".into(), "write".into()];
        register_peer_in_home(&home_pa, Some("cp"), &pb_contrib).unwrap();
        register_peer_in_home(&home_pb, Some("cp"), &pa_contrib).unwrap();
        let hdb_pa = open_home_peers_db(&home_pa).unwrap();
        grant_caps(&hdb_pa, &pb_contrib.peer_id, &["layer:private".into()]).unwrap();
        repo_pa
            .grant_layer_to_peer("private", &pb_contrib.peer_id, &repo_pb.global_cfg.peer.box_public_bytes().unwrap())
            .unwrap();
        let lp_init = repo_pa.get_layer("private").unwrap().unwrap();
        protocol::apply_project_meta_checked(
            &repo_pb,
            &protocol::ProjectPushRequest { layers: vec![lp_init], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        let rot_cp = rotate_private_layer_key(&repo_pa, "private").unwrap();
        assert_eq!(
            rot_cp.authorized_peers,
            vec![pb_contrib.peer_id.clone()],
            "grant_caps must propagate to project DB for rotation"
        );
        let lp_rot = repo_pa.get_layer("private").unwrap().unwrap();
        protocol::apply_project_meta_checked(
            &repo_pb,
            &protocol::ProjectPushRequest { layers: vec![lp_rot], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        assert_eq!(
            repo_pb.layer_keys().unwrap()["private"].key_id(),
            rot_cp.new_key_id,
            "contributor must accept rotation from its layer grantor"
        );

        // Round 40: peer-synced new queued changes get MAX(queue_seq)+1 (never NULL jumping ahead),
        // and re-syncing an already-queued change with a newer timestamp preserves its queue_seq!
        let home_q40 = tmp_dir("r40-qseq");
        let repo_q40 = Repo::init(&home_q40, "qproj").unwrap();
        let mk_chg = |id: &str, status: &str, ts: i64| protocol::ChangeRecord {
            id: id.into(),
            change_id: id.into(),
            target_ref: "refs/heads/main".into(),
            head_oid: "0000000000000000000000000000000000000001".into(),
            source_head_oid: None,
            expected_target_oid: None,
            paths: vec![],
            title: id.into(),
            description: "".into(),
            status: status.into(),
            author_peer: repo_q40.global_cfg.peer.id.clone(),
            queued_at: None,
            updated_ms: 0,
            expect_ms: 0,
            created_at: ts,
            updated_at: ts,
        };
        protocol::apply_project_meta_checked(
            &repo_q40,
            &protocol::ProjectPushRequest {
                changes: vec![mk_chg("a1", "queued", 100), mk_chg("b1", "queued", 101)],
                ..Default::default()
            },
            None,
            "test",
        )
        .unwrap();
        protocol::apply_project_meta_checked(
            &repo_q40,
            &protocol::ProjectPushRequest {
                changes: vec![mk_chg("a1", "queued", 200), mk_chg("c1", "queued", 201)],
                ..Default::default()
            },
            None,
            "test",
        )
        .unwrap();
        let seqs: Vec<(String, Option<i64>)> = repo_q40
            .db
            .query_vec("SELECT id, queue_seq FROM changes ORDER BY COALESCE(queue_seq, 0) ASC, created_at ASC, id ASC", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(
            seqs,
            vec![("a1".into(), Some(1)), ("b1".into(), Some(2)), ("c1".into(), Some(3))],
            "peer-synced queued changes must preserve strict FIFO queue_seq without NULL jumps or re-sync reordering"
        );
        // Round 41: v2.6.4 sender emitting DESC updated_at order still assigns ascending FIFO queue_seq!
        protocol::apply_project_meta_checked(
            &repo_q40,
            &protocol::ProjectPushRequest {
                changes: vec![mk_chg("d3", "queued", 303), mk_chg("d2", "queued", 302), mk_chg("d1", "queued", 301)],
                ..Default::default()
            },
            None,
            "test",
        )
        .unwrap();
        let d_order: Vec<String> =
            repo_q40.db.query_vec("SELECT id FROM changes WHERE id LIKE 'd%' ORDER BY queue_seq ASC", [], |r| r.get(0)).unwrap();
        assert_eq!(d_order, vec!["d1", "d2", "d3"], "DESC v2.6.4 queued batch must be assigned ascending FIFO queue_seq");
        // Round 43: global wire `queued_at` preserves FIFO across clients/S3 even when earlier item has newer updated_at,
        // AND close+requeue (higher `queued_at`) reorders an existing receiver!
        let mut e1 = mk_chg("e1", "queued", 500);
        e1.created_at = 90;
        e1.queued_at = Some(100);
        let mut e2 = mk_chg("e2", "queued", 400);
        e2.created_at = 95;
        e2.queued_at = Some(200);
        protocol::apply_project_meta_checked(
            &repo_q40,
            &protocol::ProjectPushRequest { changes: vec![e2.clone(), e1.clone()], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        let e_order: Vec<String> = repo_q40.db.query_vec(
            "SELECT id FROM changes WHERE id LIKE 'e%' ORDER BY CASE WHEN queue_seq IS NULL THEN 1 ELSE 0 END ASC, queue_seq ASC", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(e_order, vec!["e1", "e2"], "wire queued_at must preserve global FIFO over updated_at");
        // Now sender closes and requeues e1 with a higher queued_at (600) -> existing receiver moves e1 behind e2!
        e1.queued_at = Some(600);
        e1.updated_at = 600;
        protocol::apply_project_meta_checked(
            &repo_q40,
            &protocol::ProjectPushRequest { changes: vec![e1], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        let e_order2: Vec<String> = repo_q40.db.query_vec(
            "SELECT id FROM changes WHERE id LIKE 'e%' ORDER BY COALESCE(queued_at, updated_at, created_at) ASC, created_at ASC, id ASC", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(e_order2, vec!["e2", "e1"], "close+requeue with higher queued_at must reorder existing receiver");
        // Round 44: late-arriving change with earlier queued_at (e0=50) sorts before already-local e2(200)!
        let mut e0 = mk_chg("e0", "queued", 50);
        e0.queued_at = Some(50);
        protocol::apply_project_meta_checked(
            &repo_q40,
            &protocol::ProjectPushRequest { changes: vec![e0], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        let e_order3: Vec<String> = repo_q40.db.query_vec(
            "SELECT id FROM changes WHERE id LIKE 'e%' ORDER BY COALESCE(queued_at, updated_at, created_at) ASC, created_at ASC, id ASC", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(e_order3, vec!["e0", "e2", "e1"], "late-arriving earlier queued_at must sort ahead of later queued_at");
        // Round 45:
        // (1) Wire ref-name path traversal is rejected!
        let bad_ref = layr_core::RefRecord {
            layer: "main".into(),
            name: "refs/tags/../../victim".into(),
            target_oid: "0000000000000000000000000000000000000001".into(),
            immutable: false,
            updated_at: 100,
        };
        assert!(
            protocol::apply_project_meta_checked(
                &repo_q40,
                &protocol::ProjectPushRequest { refs: vec![bad_ref], ..Default::default() },
                None,
                "test"
            )
            .is_err(),
            "wire must reject ref path traversal"
        );
        // (2) Malicious `queued_at = 0` is clamped >= `created_at * 1000`!
        let mut spoof = mk_chg("e_spoof", "queued", 900);
        spoof.queued_at = Some(0);
        protocol::apply_project_meta_checked(
            &repo_q40,
            &protocol::ProjectPushRequest { changes: vec![spoof], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        let spoof_q: i64 =
            repo_q40.db.query_opt("SELECT queued_at FROM changes WHERE id = 'e_spoof'", [], |r| r.get(0)).unwrap().unwrap();
        assert_eq!(spoof_q, 900_000, "malicious queued_at=0 must be clamped to created_at * 1000");
        // Round 46:
        // (1) Traversal `ChangeRecord.target_ref` is rejected on wire!
        let mut bad_chg = mk_chg("e_bad_ref", "queued", 950);
        bad_chg.target_ref = "refs/tags/../../victim".into();
        assert!(
            protocol::apply_project_meta_checked(
                &repo_q40,
                &protocol::ProjectPushRequest { changes: vec![bad_chg], ..Default::default() },
                None,
                "test"
            )
            .is_err(),
            "wire must reject traversal target_ref"
        );
        // (2) Crafted `i64::MAX` timestamps are clamped and never overflow SQLite INTEGER to REAL!
        let mut ovf = mk_chg("e_ovf", "queued", i64::MAX);
        ovf.queued_at = Some(i64::MAX);
        protocol::apply_project_meta_checked(
            &repo_q40,
            &protocol::ProjectPushRequest { changes: vec![ovf], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        let snap_after_ovf = protocol::read_project_meta_snapshot(&repo_q40, None, false)
            .expect("read_project_meta_snapshot must not fail after i64::MAX wire change");
        assert!(snap_after_ovf.changes.iter().any(|c| c.id == "e_ovf" && c.updated_at < i64::MAX));
        // (3) Commutative CRDT join: concurrent enqueue converges identically AND S3 merge never resurrects closed/overwrites merged!
        let mut cx_a = mk_chg("cx", "queued", 1000);
        cx_a.queued_at = Some(1_000_001);
        let mut cx_b = mk_chg("cx", "queued", 1000);
        cx_b.queued_at = Some(1_000_005);
        assert_eq!(protocol::merge_change_record(&cx_a, &cx_b).queued_at, protocol::merge_change_record(&cx_b, &cx_a).queued_at);
        let mut c_closed = mk_chg("cz", "closed", 1000);
        c_closed.queued_at = Some(1_000_001);
        let mut c_queued = mk_chg("cz", "queued", 1000);
        c_queued.queued_at = Some(1_000_001);
        assert_eq!(protocol::merge_change_record(&c_closed, &c_queued).status, "closed");
        assert_eq!(protocol::merge_change_record(&c_queued, &c_closed).status, "closed");
        // (4) Legacy v2.6.4 wire refs (`refs/heads/fix:login`, `env/prod`, `release-candidate`) and short `target_ref = "main"` remain pullable!
        let leg1 = layr_core::RefRecord {
            layer: "main".into(),
            name: "refs/heads/fix:login".into(),
            target_oid: "0000000000000000000000000000000000000001".into(),
            immutable: false,
            updated_at: 100,
        };
        let leg2 = layr_core::RefRecord {
            layer: "main".into(),
            name: "env/prod".into(),
            target_oid: "0000000000000000000000000000000000000001".into(),
            immutable: false,
            updated_at: 100,
        };
        let leg3 = layr_core::RefRecord {
            layer: "main".into(),
            name: "refs/heads/wip...".into(),
            target_oid: "0000000000000000000000000000000000000001".into(),
            immutable: false,
            updated_at: 100,
        };
        let mut leg_chg = mk_chg("e_leg_main", "open", 100);
        leg_chg.target_ref = "main".into();
        protocol::apply_project_meta_checked(
            &repo_q40,
            &protocol::ProjectPushRequest { refs: vec![leg1, leg2, leg3], changes: vec![leg_chg], ..Default::default() },
            None,
            "test",
        )
        .expect("v2.6.4 legacy ref names and short target_ref must remain pullable");
        assert!(layr_core::git::validate_strict_git_ref_name("refs/tags/x:refs/heads/main").is_err());
        assert!(layr_core::git::validate_strict_git_ref_name("refs/heads/wip...").is_err());
        // Round 48-51: two-register LWW semilattice (`status`/`updated_ms` + `expected_target_oid`/`expect_ms`):
        // (1) `merged` is strictly terminal (never resurrected even by a later requeue!).
        let mut m51 = mk_chg("r51_m", "merged", 1000);
        m51.updated_ms = 1_000_010;
        let mut q51 = mk_chg("r51_m", "queued", 1005);
        q51.updated_ms = 1_005_000;
        assert_eq!(protocol::merge_change_record(&m51, &q51).status, "merged", "merged must be strictly terminal");
        assert_eq!(protocol::merge_change_record(&q51, &m51).status, "merged", "merged must be strictly terminal (commuted)");
        // (2) Same-second v2.6.4 close (eff_ms = T*1000+999) beats v2.7 queued, while v2.7 requeue beats v2.7 close!
        let mut v27_q = mk_chg("r48_mix", "queued", 1000);
        v27_q.updated_ms = 1_000_050;
        v27_q.queued_at = Some(1_000_050);
        let v26_c = mk_chg("r48_mix", "closed", 1000);
        assert_eq!(
            protocol::merge_change_record(&v27_q, &v26_c).status,
            "closed",
            "same-second v2.6.4 close must beat v2.7 queued"
        );
        let mut v27_c = mk_chg("r48_same", "closed", 1000);
        v27_c.updated_ms = 1_000_060;
        assert_eq!(protocol::merge_change_record(&v27_q, &v27_c).status, "closed");
        let mut q_exp1 = mk_chg("r49_exp", "queued", 1000);
        q_exp1.updated_ms = 1_000_010;
        q_exp1.expect_ms = 1_000_010;
        q_exp1.expected_target_oid = Some("aaaa".into());
        let mut q_exp2 = mk_chg("r49_exp", "queued", 1000);
        q_exp2.updated_ms = 1_000_010;
        q_exp2.expect_ms = 1_000_020;
        q_exp2.expected_target_oid = Some("0000".into());
        assert_eq!(
            protocol::merge_change_record(&q_exp1, &q_exp2).expected_target_oid.as_deref(),
            Some("0000"),
            "newer expect_ms must win --expect revision"
        );
        // (3) 6-permutation associativity across `Some(OLD) + None + Some(NEW)` AND local `--expect` never dropped by incoming `None`!
        let mut p_a = mk_chg("r50_p", "queued", 1000);
        p_a.updated_ms = 1_000_100;
        p_a.expect_ms = 1_000_100;
        p_a.expected_target_oid = Some("ffff".into());
        let mut p_b = mk_chg("r50_p", "queued", 1000);
        p_b.updated_ms = 1_000_200;
        p_b.expected_target_oid = None;
        let mut p_c = mk_chg("r50_p", "queued", 1000);
        p_c.updated_ms = 1_000_150;
        p_c.expect_ms = 1_000_150;
        p_c.expected_target_oid = Some("1111".into());
        for (x, y, z) in [
            (&p_a, &p_b, &p_c),
            (&p_a, &p_c, &p_b),
            (&p_b, &p_a, &p_c),
            (&p_b, &p_c, &p_a),
            (&p_c, &p_a, &p_b),
            (&p_c, &p_b, &p_a),
        ] {
            let res = protocol::merge_change_record(&protocol::merge_change_record(x, y), z);
            assert_eq!(
                res.expected_target_oid.as_deref(),
                Some("1111"),
                "all 6 delivery orders must converge to newest --expect"
            );
        }
        // (4) Wire import: local queued change with Some(X) keeps Some(X) when newer queued with None arrives!
        let mut loc_exp = mk_chg("r51_keep", "queued", 1000);
        loc_exp.updated_ms = 1_000_010;
        loc_exp.expect_ms = 1_000_010;
        loc_exp.expected_target_oid = Some("deadbeef".into());
        let mut inc_none = mk_chg("r51_keep", "queued", 1005);
        inc_none.updated_ms = 1_005_000;
        inc_none.expected_target_oid = None;
        protocol::apply_project_meta_checked(
            &repo_q40,
            &protocol::ProjectPushRequest { changes: vec![loc_exp], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        protocol::apply_project_meta_checked(
            &repo_q40,
            &protocol::ProjectPushRequest { changes: vec![inc_none], ..Default::default() },
            None,
            "test",
        )
        .unwrap();
        let kept: Option<String> = repo_q40
            .db
            .query_opt("SELECT expected_target_oid FROM changes WHERE id = 'r51_keep'", [], |r| r.get(0))
            .unwrap()
            .unwrap();
        assert_eq!(kept.as_deref(), Some("deadbeef"), "incoming None must never erase local --expect CAS guard");
    }

    /// #497: refs received by sync. A push from a peer must not move a branch that a local
    /// line stands on to a divergent commit, must not move a branch back, and every ref that
    /// sync moves gets one `sync` op_log entry. Today's code moved all three with no entry.
    #[test]
    fn synced_refs_keep_lines_and_log_every_move() {
        let home = init_named_home("sync-refs", "studio-1");
        let repo = Repo::init(&home, "demo").unwrap();
        let snap = |line: &str, file: &str| {
            let dir = PathBuf::from(repo.get_line(line).unwrap().unwrap().path);
            fs::write(dir.join(file), format!("{file}\n")).unwrap();
            repo.commit(line, CommitOptions { message: file.into(), layer: Some("main".into()), ..Default::default() }).unwrap()
                [0]
            .oid
            .clone()
        };
        let base = snap("main", "base.txt");
        repo.line_new("side", Some(&base), None).unwrap();
        let x = snap("main", "x.txt"); // the local main line and refs/heads/main
        let y = snap("side", "y.txt"); // a sibling of x on base
        repo.set_ref("main", "refs/heads/mirror", &x, false).unwrap(); // no line holds it
        let peer = PeerRecord {
            peer_id: "p-remote".into(),
            name: "kukuka".into(),
            pub_sign: String::new(),
            pub_box: String::new(),
            caps: vec!["read".into(), "write".into()],
            added_at: 1,
        };
        let refs = |name: &str, oid: &str| protocol::ProjectPushRequest {
            refs: vec![layr_core::RefRecord {
                layer: "main".into(),
                name: name.into(),
                target_oid: oid.into(),
                immutable: false,
                updated_at: 2,
            }],
            ..Default::default()
        };
        let head = |name: &str| repo.get_ref("main", name).unwrap().unwrap().target_oid;
        let ops = || repo.op_log(100).unwrap().len();

        // Divergent push onto the ref of the local main line: refused, named, nothing moves.
        let before = ops();
        let resp = protocol::apply_project_meta_checked(&repo, &refs("refs/heads/main", &y), Some(&peer), "peer kukuka").unwrap();
        assert_eq!(resp.refused_refs.len(), 1, "{resp:?}");
        assert!(resp.refused_refs[0].contains("refs/heads/main") && resp.refused_refs[0].contains("line 'main'"), "{resp:?}");
        assert_eq!(head("refs/heads/main"), x);
        assert_eq!(ops(), before, "a refused ref writes no op entry");

        // A push that moves a branch back (the sender has not pulled yet): skipped, no error.
        let resp =
            protocol::apply_project_meta_checked(&repo, &refs("refs/heads/main", &base), Some(&peer), "peer kukuka").unwrap();
        assert_eq!((resp.skipped_refs, resp.refused_refs.len()), (1, 0), "{resp:?}");
        assert_eq!(head("refs/heads/main"), x);

        // A pull that is not a fast-forward: skipped, as before.
        let resp = protocol::apply_project_meta_checked(&repo, &refs("refs/heads/main", &y), None, "pull from b").unwrap();
        assert_eq!(resp.skipped_refs, 1, "{resp:?}");
        assert_eq!(head("refs/heads/main"), x);

        // A ref that no line holds is a mirror: a divergent move is written, with one op entry.
        let resp =
            protocol::apply_project_meta_checked(&repo, &refs("refs/heads/mirror", &y), Some(&peer), "peer kukuka").unwrap();
        assert!(resp.refused_refs.is_empty(), "{resp:?}");
        assert_eq!(head("refs/heads/mirror"), y);
        let last = &repo.op_log(1).unwrap()[0];
        assert_eq!(last.kind, "sync");
        assert!(
            last.summary.contains("peer kukuka")
                && last.summary.contains("refs/heads/mirror")
                && last.summary.contains(&y[..10])
                && last.summary.contains(&x[..10]),
            "{}",
            last.summary
        );
        assert!(repo.undo().unwrap_err().to_string().contains("peer sync"), "undo must not take back a sync");

        // Unchanged refs write no op entry.
        let before = ops();
        protocol::apply_project_meta_checked(&repo, &refs("refs/heads/mirror", &y), Some(&peer), "peer kukuka").unwrap();
        assert_eq!(ops(), before);

        // The line is already at the received (divergent) commit: the ref may follow it.
        repo.set_ref("main", "refs/heads/side", &x, false).unwrap();
        let resp = protocol::apply_project_meta_checked(&repo, &refs("refs/heads/side", &y), Some(&peer), "peer kukuka").unwrap();
        assert!(resp.refused_refs.is_empty(), "{resp:?}");
        assert_eq!(head("refs/heads/side"), y);
    }

    #[test]
    fn http_client_builds_with_empty_system_ca_store() {
        if std::env::var_os("LAYR_TEST_EMPTY_CA_CHILD").is_some() {
            assert!(!webpki_roots::TLS_SERVER_ROOTS.is_empty(), "webpki-roots bundle must be non-empty");
            let _ = MeteredHttpClient::default_client().expect("async http client must build without system CAs");
            return;
        }
        let empty_dir = std::env::temp_dir().join(format!("layr-empty-ca-{}-{}", std::process::id(), rand::random::<u32>()));
        let _ = fs::create_dir_all(&empty_dir);
        let missing = empty_dir.join("missing.pem");
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args(["--exact", "tests::http_client_builds_with_empty_system_ca_store", "--nocapture"])
            .env("LAYR_TEST_EMPTY_CA_CHILD", "1")
            .env("SSL_CERT_DIR", &empty_dir)
            .env("SSL_CERT_FILE", &missing)
            .output()
            .unwrap();
        let _ = fs::remove_dir_all(&empty_dir);
        assert!(
            out.status.success(),
            "child failed with empty CA store:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn seed_old_pack(pool: &ObjectPool) -> layr_objects::GitOid {
        let tmp = tmp_dir("source");
        let src = ObjectPool::open(&tmp).unwrap();
        let oid = src.put_git_object(GitObjKind::Blob, b"reused payload").unwrap();
        let report = pool.import_git_objects_packed(&src.git_objects_dir(), &[oid], &|_, _| false).unwrap();
        assert_eq!(report.packed, 1);
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        for entry in fs::read_dir(pool.git_objects_dir().join("pack")).unwrap() {
            fs::File::options().write(true).open(entry.unwrap().path()).unwrap().set_modified(old).unwrap();
        }
        oid
    }

    fn assert_pack_survives_grace(pool: &ObjectPool, oid: layr_objects::GitOid) {
        // Model the gap before publishing refs, with no live roots yet.
        let rep = pool
            .sweep_with_mark(std::time::Duration::from_secs(3600), || Ok((Default::default(), Default::default(), true, true)))
            .unwrap();
        assert_eq!(rep.git_packs_removed, 0, "{rep:?}");
        assert!(!pool.git_path(&oid).exists());
        assert_eq!(pool.get_git_object(&oid).unwrap().1, b"reused payload");
    }

    #[tokio::test]
    async fn peer_has_refreshes_old_pack() {
        let srv = init_named_home("has-server", "srv");
        let cli = init_named_home("has-client", "cli");
        let (server, _) = bind_and_pair(&srv, &cli, None, None, vec!["*".into()]).await;
        let client = PeerClient::new(server.http_url(), GlobalConfig::load_or_init(&cli).unwrap().peer).unwrap();
        let pool = ObjectPool::open(srv.join("objects")).unwrap();
        let oid = seed_old_pack(&pool);
        assert_eq!(client.has_objects(&[], &[oid]).await.unwrap().have_git, [oid.to_hex()]);
        assert_pack_survives_grace(&pool, oid);
        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn peer_pull_refreshes_old_pack() {
        let srv = init_named_home("pull-server", "srv");
        let cli = init_named_home("pull-client", "cli");
        let src = Repo::init(&srv, "demo").unwrap();
        let line = PathBuf::from(src.get_line("main").unwrap().unwrap().path);
        fs::write(line.join("file"), b"reused payload").unwrap();
        commit_layer(&src, "main", "add file", Some("main"));
        let (server, _) = bind_and_pair(&srv, &cli, Some("demo"), Some("demo"), vec![]).await;
        let dst = Repo::init(&cli, "demo").unwrap();
        let oid = seed_old_pack(&dst.pool);
        let report = sync_pull(&dst, "srv", None).unwrap();
        assert_eq!(report.transferred_git, 2, "only the commit and tree");
        assert_pack_survives_grace(&dst.pool, oid);
        server.shutdown();
    }

    #[tokio::test]
    async fn peer_gc_preserves_objects_pinned_by_has_batch_put_and_put_until_ttl_expires() {
        let home_srv = init_named_home("gc-pin-srv", "srv");
        let home_cli = init_named_home("gc-pin-cli", "cli");
        let (server, _outcome) = bind_and_pair(&home_srv, &home_cli, None, None, vec!["*".into()]).await;
        let cli_cfg = GlobalConfig::load_or_init(&home_cli).unwrap();
        let client = PeerClient::new(server.http_url(), cli_cfg.peer).unwrap();

        let srv_pool = ObjectPool::open(home_srv.join("objects")).unwrap();
        let cli_pool = ObjectPool::open(home_cli.join("objects")).unwrap();

        // Seed an old unreferenced blob + git object on the server (simulating reused chunks
        // whose previous cache_entries row was just pruned before an in-flight push finishes)
        // plus one unpinned orphan blob that GC must still sweep.
        let reused_blob = srv_pool.put_blob(b"reused-erofs-chunk-payload").unwrap();
        let reused_git = srv_pool.put_git_object(GitObjKind::Blob, b"reused-git-payload").unwrap();
        let orphan_blob = srv_pool.put_blob(b"genuinely-unreferenced-orphan").unwrap();

        // 1. Client probes server via POST /v2/objects/has -> server pins reported `have_*` IDs.
        let has = client.has_objects(&[reused_blob], &[reused_git]).await.unwrap();
        assert_eq!(has.have_blobs, vec![reused_blob.to_hex()]);
        assert_eq!(has.have_git, vec![reused_git.to_hex()]);

        // 2. Client uploads fresh blobs via batch-put and single PUT without committing project/push yet.
        let fresh_blob = cli_pool.put_blob(b"fresh-batch-put-chunk").unwrap();
        let fresh_frame = cli_pool.get_blob_raw_frame(&fresh_blob).unwrap();
        assert!(client.batch_put(&[(protocol::BATCH_KIND_BLOB, fresh_blob.to_hex(), fresh_frame)]).await.unwrap());
        let put_blob = cli_pool.put_blob(b"fresh-single-put-chunk").unwrap();
        let put_frame = cli_pool.get_blob_raw_frame(&put_blob).unwrap();
        client.put_blob(&put_blob, &put_frame, false).await.unwrap();

        // 3. Concurrent background GC runs with grace=0 while push has not yet committed metadata:
        //    all pinned objects survive; the unpinned orphan is deleted.
        let h = home_srv.to_path_buf();
        let rep = server
            .gc_coordinator()
            .run_exclusive(std::time::Duration::from_secs(1800), move |pb, pg| {
                Repo::gc_all_projects_with_pins(&h, std::time::Duration::ZERO, pb, pg)
            })
            .await
            .unwrap();
        assert_eq!(rep.deleted_objects, 1, "only the unpinned orphan must be swept: {rep:?}");
        assert!(!srv_pool.has_blob(&orphan_blob));
        assert!(srv_pool.has_blob(&reused_blob), "blob reported by /v2/objects/has must survive GC");
        assert!(srv_pool.has_git(&reused_git), "git oid reported by /v2/objects/has must survive GC");
        assert!(srv_pool.has_blob(&fresh_blob), "blob stored by batch-put must survive GC");
        assert!(srv_pool.has_blob(&put_blob), "blob stored by PUT must survive GC");

        // 4. Once pin TTL expires without metadata commit (aborted push), GC sweeps all four cleanly.
        let h2 = home_srv.to_path_buf();
        let rep2 = server
            .gc_coordinator()
            .run_exclusive(std::time::Duration::ZERO, move |pb, pg| {
                Repo::gc_all_projects_with_pins(&h2, std::time::Duration::ZERO, pb, pg)
            })
            .await
            .unwrap();
        assert_eq!(rep2.deleted_objects, 4, "expired uncommitted pins must be swept: {rep2:?}");
        assert!(!srv_pool.has_blob(&reused_blob));
        assert!(!srv_pool.has_git(&reused_git));
        assert!(!srv_pool.has_blob(&fresh_blob));
        assert!(!srv_pool.has_blob(&put_blob));
    }

    #[tokio::test]
    async fn store_policy_rejects_oversized_entry_and_serves_admin_endpoints() {
        let dir = std::env::temp_dir().join(format!("layr-net-policy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home_srv = dir.join("srv");
        let home_cli = dir.join("cli");
        let cfg_cli = GlobalConfig::load_or_init(&home_cli).unwrap();
        let _cfg_srv = GlobalConfig::load_or_init(&home_srv).unwrap();

        let srv_peers_db = open_home_peers_db(&home_srv).unwrap();
        register_peer(
            &srv_peers_db,
            &PeerRecord {
                peer_id: cfg_cli.peer.id.clone(),
                name: cfg_cli.peer.name.clone(),
                pub_sign: cfg_cli.peer.sign_public_b64.clone(),
                pub_box: cfg_cli.peer.box_public_b64.clone(),
                caps: vec!["read".into(), "write".into(), "layer:*".into()],
                added_at: now_unix(),
            },
        )
        .unwrap();

        let policy = StorePolicy { max_entry_bytes: 512, gc_grace_secs: 0, ..StorePolicy::default() };
        let server = PeerServer::bind_with_policy(&home_srv, "127.0.0.1:0", None, None, policy).await.unwrap();
        let client = PeerClient::new(server.http_url(), cfg_cli.peer.clone()).unwrap();

        // 1. Oversized cache entry (> 512B) is rejected with 413 Payload Too Large!
        let big_req = ProjectPushRequest {
            cache_entries: vec![CacheEntryRecord {
                commit_oid: "c1".into(),
                cache_name: "target-erofs".into(),
                os: "linux".into(),
                arch: "aarch64".into(),
                toolchain: "noop".into(),
                format: layr_core::db::CACHE_FORMAT_EROFS.into(),
                tree_id: layr_objects::ObjectId::ZERO,
                baseline_mtime: 100,
                bytes: 1024,
                created_at: 100,
                last_used_at: 100,
            }],
            ..Default::default()
        };
        let err = client.push_project_meta("demo", &big_req).await.unwrap_err();
        assert!(err.to_string().contains("413") || err.to_string().contains("max_entry_bytes"), "{err:#}");

        // 2. Entry within limit succeeds and shows up in GET /v2/admin/status with explicit format!
        let srv_pool = ObjectPool::open(home_srv.join("objects")).unwrap();
        let tree_blob = srv_pool.put_blob(b"valid-tree-blob").unwrap();
        let ok_req = ProjectPushRequest {
            cache_entries: vec![CacheEntryRecord {
                commit_oid: "c1".into(),
                cache_name: "target-erofs".into(),
                os: "linux".into(),
                arch: "aarch64".into(),
                toolchain: "rustc 1.100.0".into(),
                format: layr_core::db::CACHE_FORMAT_EROFS.into(),
                tree_id: tree_blob,
                baseline_mtime: 100,
                bytes: 256,
                created_at: 100,
                last_used_at: 100,
            }],
            ..Default::default()
        };
        let push_resp = client.push_project_meta("demo", &ok_req).await.unwrap();
        assert_eq!(push_resp.accepted_caches, 1);

        let st = client.admin_status().await.unwrap();
        let demo = st.projects.iter().find(|p| p.project == "demo").unwrap();
        assert_eq!(demo.total_cache_bytes, 256);
        assert_eq!(demo.caches.len(), 1);
        assert_eq!(demo.caches[0].format, "erofs");
        assert_eq!(demo.caches[0].toolchain, "rustc 1.100.0");

        // 3. POST /v2/admin/prune removes the entry and runs GC cleanly!
        let pruned = client
            .admin_prune(&AdminPruneRequest {
                project: "demo".into(),
                cache_name: Some("target-erofs".into()),
                run_gc: true,
                delete_project: false,
            })
            .await
            .unwrap();
        assert_eq!(pruned.pruned_entries, 1);
        assert!(!pruned.project_deleted);
        assert!(pruned.gc.is_some());

        let st_after = client.admin_status().await.unwrap();
        let demo_after = st_after.projects.iter().find(|p| p.project == "demo").unwrap();
        assert_eq!(demo_after.total_cache_bytes, 0);
        assert!(st_after.last_gc.is_some());

        // 4a. Non-admin peer cannot delete a project, and invalid project names like "." are rejected.
        let forbidden = client
            .admin_prune(&AdminPruneRequest { project: "demo".into(), cache_name: None, run_gc: false, delete_project: true })
            .await
            .unwrap_err();
        assert!(forbidden.to_string().contains("403") || forbidden.to_string().contains("admin"), "{forbidden:#}");
        let bad_proj = client
            .admin_prune(&AdminPruneRequest { project: ".".into(), cache_name: None, run_gc: false, delete_project: false })
            .await
            .unwrap_err();
        assert!(bad_proj.to_string().contains("400") || bad_proj.to_string().contains("invalid"), "{bad_proj:#}");

        // 4b. Admin peer with delete_project=true removes the retired project directory!
        register_peer(
            &srv_peers_db,
            &PeerRecord {
                peer_id: cfg_cli.peer.id.clone(),
                name: cfg_cli.peer.name.clone(),
                pub_sign: cfg_cli.peer.sign_public_b64.clone(),
                pub_box: cfg_cli.peer.box_public_b64.clone(),
                caps: vec!["read".into(), "write".into(), "admin".into(), "layer:*".into()],
                added_at: now_unix(),
            },
        )
        .unwrap();
        let del = client
            .admin_prune(&AdminPruneRequest { project: "demo".into(), cache_name: None, run_gc: true, delete_project: true })
            .await
            .unwrap();
        assert!(del.project_deleted);
        let st_deleted = client.admin_status().await.unwrap();
        assert!(st_deleted.projects.iter().all(|p| p.project != "demo"), "deleted project must vanish from admin status");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn nonblocking_gc_protects_pinned_and_concurrently_pushed_objects() {
        let dir = std::env::temp_dir().join(format!("layr-net-nbgc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home_srv = dir.join("srv");
        let _cfg_srv = GlobalConfig::load_or_init(&home_srv).unwrap();
        let srv_pool = ObjectPool::open(home_srv.join("objects")).unwrap();

        let gc = GcCoordinator::new();
        let pinned_blob = srv_pool.put_blob(b"pinned-by-has").unwrap();
        let orphan_blob = srv_pool.put_blob(b"dead-orphan").unwrap();
        gc.pin_objects(&[pinned_blob], &[]);

        // Non-blocking sweep deletes only the unpinned orphan while preserving the pinned blob.
        let rep =
            gc.run_nonblocking_sweep(&home_srv, std::time::Duration::ZERO, std::time::Duration::from_secs(1800)).await.unwrap();
        assert_eq!(rep.deleted_objects, 1, "only orphan should be swept: {rep:?}");
        assert!(srv_pool.has_blob(&pinned_blob));
        assert!(!srv_pool.has_blob(&orphan_blob));

        // Zero-dead fast path succeeds even while an HTTP handler holds a shared `read_owned()` guard!
        let _active_handler = gc.read_owned().await;
        let rep_empty =
            gc.run_nonblocking_sweep(&home_srv, std::time::Duration::ZERO, std::time::Duration::from_secs(1800)).await.unwrap();
        assert_eq!(rep_empty.deleted_objects, 0);
        assert_eq!(rep_empty.scanned_objects, 1);
        drop(_active_handler);

        // Expired pin is swept cleanly once TTL=0.
        let rep_final = gc.run_nonblocking_sweep(&home_srv, std::time::Duration::ZERO, std::time::Duration::ZERO).await.unwrap();
        assert_eq!(rep_final.deleted_objects, 1);
        assert!(!srv_pool.has_blob(&pinned_blob));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn nonblocking_gc_protects_packed_blobs_under_pins_and_concurrent_push() {
        let dir = std::env::temp_dir().join(format!("layr-net-pack-gc-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home_srv = dir.join("srv");
        let _cfg_srv = GlobalConfig::load_or_init(&home_srv).unwrap();
        let srv_pool = ObjectPool::open(home_srv.join("objects")).unwrap();

        let b_keep = srv_pool.put_blob(b"packed-keep-blob-11111111").unwrap();
        let b_race = srv_pool.put_blob(b"packed-race-blob-222222222222222222222222222222").unwrap();
        let live: std::collections::HashSet<_> = [b_keep, b_race].into_iter().collect();
        let compact = srv_pool.compact_loose_raw_blobs(&live, 0, 1).unwrap();
        assert_eq!(compact.packs_written, 1);

        // Case 1: b_race is pinned by an in-flight probe/upload; pack GC must keep it intact.
        let gc = GcCoordinator::new();
        gc.pin_objects(&[b_race], &[]);
        let rep = gc
            .run_nonblocking_sweep_with_pool(
                &home_srv,
                Some(&srv_pool),
                std::time::Duration::ZERO,
                std::time::Duration::from_secs(1800),
            )
            .await
            .unwrap();
        assert!(srv_pool.has_blob(&b_race), "pinned packed blob must survive GC: {rep:?}");
        assert_eq!(srv_pool.get_blob(&b_race).unwrap(), b"packed-race-blob-222222222222222222222222222222");

        // Case 2: concurrent read_owned() handler pins b_race and bumps push_epoch right before
        // pack unlink acquires the write lock — pack unlink must abort without losing b_race!
        let gc2 = GcCoordinator::new();
        let handler_guard = gc2.read_owned().await;
        let gc2_clone = std::sync::Arc::new(gc2);
        let sweep_gc = gc2_clone.clone();
        let sweep_home = home_srv.clone();
        let sweep_pool = srv_pool.clone();
        let sweep_task = tokio::spawn(async move {
            sweep_gc
                .run_nonblocking_sweep_with_pool(
                    &sweep_home,
                    Some(&sweep_pool),
                    std::time::Duration::ZERO,
                    std::time::Duration::from_secs(1800),
                )
                .await
                .unwrap()
        });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        gc2_clone.pin_objects(&[b_race], &[]);
        gc2_clone.note_metadata_commit();
        drop(handler_guard);
        let rep2 = sweep_task.await.unwrap();
        assert!(srv_pool.has_blob(&b_race), "concurrently pushed/pinned packed blob must survive GC: {rep2:?}");
        assert_eq!(srv_pool.get_blob(&b_race).unwrap(), b"packed-race-blob-222222222222222222222222222222");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn peer_sync_transfers_annotated_tag_objects_end_to_end() {
        let srv = init_named_home("ann-tag-srv", "srv");
        let cli_a = init_named_home("ann-tag-a", "a");
        let cli_b = init_named_home("ann-tag-b", "b");
        let repo_a = Repo::init(&cli_a, "demo").unwrap();
        let main_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        fs::write(main_a.join("f.txt"), "hello\n").unwrap();
        let c = repo_a.commit("main", CommitOptions { message: "base".into(), ..Default::default() }).unwrap();
        let c_oid = layr_objects::GitOid::from_hex(&c[0].oid).unwrap();
        let tag_body = format!("object {c_oid}\ntype commit\ntag v1.0\ntagger T <t@e> 1 +0000\n\nrelease\n");
        let tag_oid = repo_a.pool.put_git_object(GitObjKind::Tag, tag_body.as_bytes()).unwrap();
        repo_a.set_ref("main", "refs/tags/v1.0", &tag_oid.to_hex(), false).unwrap();

        let srv_repo = Repo::init(&srv, "demo").unwrap();
        let (server, _) = bind_and_pair(&srv, &cli_a, Some("demo"), Some("demo"), vec!["*".into()]).await;
        sync_push(&repo_a, "srv", Some(false)).unwrap();
        assert_eq!(srv_repo.pool.get_git_object(&tag_oid).unwrap().0, GitObjKind::Tag);

        let (server2, _) = bind_and_pair(&srv, &cli_b, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let repo_b = Repo::init(&cli_b, "demo").unwrap();
        sync_pull(&repo_b, "srv", Some(false)).unwrap();
        assert_eq!(repo_b.get_ref("main", "refs/tags/v1.0").unwrap().unwrap().target_oid, tag_oid.to_hex());
        assert_eq!(repo_b.pool.get_git_object(&tag_oid).unwrap().0, GitObjKind::Tag);
        assert_eq!(repo_b.resolve_exact_rev(None, "main", "v1.0").unwrap(), c[0].oid);
        server2.shutdown();
        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v22_client_downgrades_gracefully_against_legacy_v20_peer() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tmp_dir("v20-downgrade");
        let pool = ObjectPool::open(dir.join("pool")).unwrap();
        let b1 = pool.put_blob(b"hello-v20-blob").unwrap();
        let b1_frame = pool.get_blob_raw_frame(&b1).unwrap();
        let g1 = pool.put_git_object(GitObjKind::Blob, b"hello-v20-git").unwrap();
        let g1_raw = pool.get_git_raw(&g1).unwrap();
        let action_payload = b"compiled-object-bytes";
        let action_oid = ObjectPool::blob_object_id(action_payload).unwrap();

        let (has_json, bg_json, bp_v20, act_put_raw) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let (hj, bgj, bpv, apr) = (has_json.clone(), bg_json.clone(), bp_v20.clone(), act_put_raw.clone());
        let (b1_f, g1_r) = (b1_frame.clone(), g1_raw.clone());
        let peer = remote::mock_peer(move |req, body| match req {
            "POST /v2/objects/has" => {
                if body.starts_with(protocol::IDS_MAGIC) {
                    return (415, b"unsupported media type".to_vec());
                }
                hj.fetch_add(1, Ordering::Relaxed);
                let v: serde_json::Value = serde_json::from_slice(body).unwrap();
                (
                    200,
                    serde_json::json!({ "have_blobs": v["blobs"], "missing_blobs": [], "have_git": [], "missing_git": v["git"] })
                        .to_string()
                        .into_bytes(),
                )
            }
            "POST /v2/objects/batch-get" => {
                if body.starts_with(protocol::IDS_MAGIC) {
                    return (415, b"unsupported media type".to_vec());
                }
                bgj.fetch_add(1, Ordering::Relaxed);
                let wire = protocol::encode_batch_frames(&[
                    (protocol::BATCH_KIND_BLOB, b1.to_hex(), b1_f.clone()),
                    (protocol::BATCH_KIND_GIT, g1.to_hex(), g1_r.clone()),
                ]);
                (200, wire)
            }
            "POST /v2/objects/batch-put" => {
                let Ok(frames) = protocol::decode_batch_frames(body) else { return (415, b"no zstd".to_vec()) };
                if frames.iter().any(|(k, ..)| *k == protocol::BATCH_KIND_GIT_RAW) {
                    return (400, b"unknown kind 3".to_vec());
                }
                bpv.fetch_add(1, Ordering::Relaxed);
                (200, b"{\"stored_blobs\":1,\"stored_git\":1,\"skipped\":0}".to_vec())
            }
            r if r.starts_with("PUT /v2/projects/demo/action/") => {
                if body.starts_with(protocol::BATCH_MAGIC) {
                    return (415, b"no action bundle".to_vec());
                }
                apr.fetch_add(1, Ordering::Relaxed);
                (200, b"{\"stored\":true}".to_vec())
            }
            _ => (404, Vec::new()),
        });

        // Probe `/has` against a v2.0 peer (no `x-layr-proto` header): succeeds via JSON.
        let (mb, mg, held) = peer.has_objects_missing(&[b1], &[g1]).await.unwrap();
        assert_eq!((mb, mg, held), (vec![], vec![g1], 1));
        assert!(!peer.is_v22());
        assert_eq!(has_json.load(Ordering::Relaxed), 1);

        // `batch_get` uses JSON and decodes Kind-1/Kind-2 frames.
        let (frames, absent) = peer.batch_get(&[b1], &[g1]).await.unwrap().unwrap();
        assert!(absent.is_empty() && frames.len() == 2);
        assert_eq!(bg_json.load(Ordering::Relaxed), 1);

        // `batch_put` with Kind-3 returns `Ok(false)` on 400 (triggering single/v2.0 fallback),
        // while Kind-1/2 succeeds cleanly.
        assert!(!peer.batch_put(&[(protocol::BATCH_KIND_GIT_RAW, g1.to_hex(), vec![3, b'x'])]).await.unwrap());
        assert!(
            peer.batch_put(&[
                (protocol::BATCH_KIND_BLOB, b1.to_hex(), b1_frame),
                (protocol::BATCH_KIND_GIT, g1.to_hex(), g1_raw)
            ])
            .await
            .unwrap()
        );
        assert_eq!(bp_v20.load(Ordering::Relaxed), 1);

        // `put_action` succeeds via raw body against v2.0 server.
        peer.put_action("demo", "cc:test", &action_oid, action_payload).await.unwrap();
        assert_eq!(act_put_raw.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_v20_client_interoperates_with_v22_peer_server() {
        let srv = init_named_home("v20-cli-srv", "srv");
        let cli = init_named_home("v20-cli-a", "a");
        let repo_srv = Repo::init(&srv, "demo").unwrap();
        let main_srv = PathBuf::from(repo_srv.get_line("main").unwrap().unwrap().path);
        fs::write(main_srv.join("f.txt"), "hello-from-v22\n").unwrap();
        commit_layer(&repo_srv, "main", "init", None);
        let blob_id = repo_srv.pool.put_blob(b"legacy-v20-blob").unwrap();
        let (server, _) = bind_and_pair(&srv, &cli, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let cli_cfg = GlobalConfig::load_or_init(&cli).unwrap();
        let http = MeteredHttpClient::default_client().unwrap();

        // Helper sending raw signed v2.0 requests (no Accept-Encoding: zstd, no LID1, no LBP1 Accept).
        let send_v20 = |method: &str, path: &str, body: Vec<u8>, ct: Option<&str>, extra: &[(&str, &str)]| {
            let auth = sign_request(&cli_cfg.peer, method, path, &body).unwrap();
            let url = format!("{}{path}", server.http_url());
            let mut hdrs: Vec<(String, String)> =
                vec![(HEADER_PEER.into(), auth.peer_id), (HEADER_TS.into(), auth.ts), (HEADER_SIG.into(), auth.sig)];
            if let Some(c) = ct {
                hdrs.push(("content-type".into(), c.into()));
            }
            for &(k, v) in extra {
                hdrs.push((k.into(), v.into()));
            }
            let http = http.clone();
            let m: http::Method = method.parse().unwrap();
            async move {
                let refs: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                http.send_test(m, &url, &refs, body).await
            }
        };

        // 1. JSON /objects/has
        let has_body = serde_json::to_vec(&ObjectsHasRequest { blobs: vec![blob_id.to_hex()], git: vec![] }).unwrap();
        let r_has = send_v20("POST", "/v2/objects/has", has_body, Some("application/json"), &[]).await.unwrap();
        assert_eq!(r_has.status(), http::StatusCode::OK);
        assert_eq!(r_has.header(protocol::HEADER_PROTO).unwrap(), protocol::PROTO_VERSION);
        let has_json: ObjectsHasResponse = r_has.json().await.unwrap();
        assert_eq!(has_json.have_blobs, vec![blob_id.to_hex()]);

        // 2. JSON /objects/batch-get -> Kind-1/2 LBP1 without zstd
        let bg_body = serde_json::to_vec(&ObjectsHasRequest { blobs: vec![blob_id.to_hex()], git: vec![] }).unwrap();
        let r_bg = send_v20("POST", "/v2/objects/batch-get", bg_body, Some("application/json"), &[]).await.unwrap();
        assert_eq!(r_bg.status(), http::StatusCode::OK);
        assert!(r_bg.header("content-encoding").is_none());
        let frames = protocol::decode_batch_frames(&r_bg.bytes().await.unwrap()).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, protocol::BATCH_KIND_BLOB);

        // 3. Raw v2.0 PUT & GET /action/{key}
        let act_data = b"legacy-action-payload";
        let act_oid = ObjectPool::blob_object_id(act_data).unwrap();
        let act_hex = act_oid.to_hex();
        let r_put = send_v20(
            "PUT",
            "/v2/projects/demo/action/cc:v20",
            act_data.to_vec(),
            Some("application/octet-stream"),
            &[(protocol::HEADER_OBJECT_ID, &act_hex)],
        )
        .await
        .unwrap();
        assert_eq!(r_put.status(), http::StatusCode::OK);
        let r_get = send_v20("GET", "/v2/projects/demo/action/cc:v20", vec![], None, &[]).await.unwrap();
        assert_eq!(r_get.status(), http::StatusCode::OK);
        assert_eq!(r_get.header("content-type").unwrap(), "application/octet-stream");
        assert_eq!(r_get.bytes().await.unwrap().as_slice(), act_data);

        // 4. Plain v2.0 GET /meta without `have` or `Accept-Encoding: zstd`
        let r_meta = send_v20("GET", "/v2/projects/demo/meta?include_caches=1", vec![], None, &[]).await.unwrap();
        assert_eq!(r_meta.status(), http::StatusCode::OK);
        assert!(r_meta.header("content-encoding").is_none());
        let snap: ProjectMetaSnapshot = r_meta.json().await.unwrap();
        assert_eq!(snap.commits.len(), 1);
        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v22_security_and_wire_edge_cases() {
        use layr_objects::ObjectId;
        let srv = init_named_home("v22-sec-srv", "srv");
        let cli = init_named_home("v22-sec-cli", "cli");
        let (server, _) = bind_and_pair(&srv, &cli, None, None, vec!["*".into()]).await;
        let cli_cfg = GlobalConfig::load_or_init(&cli).unwrap();
        let http = MeteredHttpClient::default_client().unwrap();

        // Bug 3: Forged `raw_len > 64 MiB` inside LBP1 batch-put is rejected with 400 pre-allocation.
        let mut bad_frame = Vec::from(&b"RAW1"[..]);
        bad_frame.extend_from_slice(&(protocol::MAX_NETWORK_FRAME_RAW_LEN + 1).to_le_bytes());
        bad_frame.extend_from_slice(&[0u8; 16]);
        let bad_wire = protocol::encode_batch_frames(&[(protocol::BATCH_KIND_BLOB, ObjectId::ZERO.to_hex(), bad_frame)]);
        let auth = sign_request(&cli_cfg.peer, "POST", "/v2/objects/batch-put", &bad_wire).unwrap();
        let r_bad = http
            .send_test(
                http::Method::POST,
                &format!("{}/v2/objects/batch-put", server.http_url()),
                &[
                    (HEADER_PEER, auth.peer_id.as_str()),
                    (HEADER_TS, auth.ts.as_str()),
                    (HEADER_SIG, auth.sig.as_str()),
                    ("content-type", protocol::BATCH_MEDIA_TYPE),
                ],
                bad_wire,
            )
            .await
            .unwrap();
        assert_eq!(r_bad.status(), http::StatusCode::BAD_REQUEST);

        // Bug 4a: Unknown peer rejected with 401 before body read.
        let r_unk = http
            .send_test(
                http::Method::POST,
                &format!("{}/v2/objects/has", server.http_url()),
                &[(HEADER_PEER, "unknown-peer-id")],
                b"{}".to_vec(),
            )
            .await
            .unwrap();
        assert_eq!(r_unk.status(), http::StatusCode::UNAUTHORIZED);

        // Bug 4b: Oversized `/v2/pair` body (> 64 KiB) rejected with 413 Payload Too Large.
        let r_big_pair = http
            .send_test(http::Method::POST, &format!("{}/v2/pair", server.http_url()), &[], vec![b'a'; 70 * 1024])
            .await
            .unwrap();
        assert_eq!(r_big_pair.status(), http::StatusCode::PAYLOAD_TOO_LARGE);

        // Bug 6: `Tree::decode` rejects path traversal and multi-segment names.
        let mut bad_tree = layr_objects::Tree::default();
        bad_tree.entries.insert(
            "../evil".into(),
            layr_objects::TreeEntry {
                name: "../evil".into(),
                kind: layr_objects::EntryKind::File,
                mode: 0o644,
                size: 0,
                mtime: 0,
                mtime_nsec: 0,
                epoch_mtime: false,
                object_id: Some(ObjectId::ZERO),
                git_oid: None,
                symlink_target: None,
            },
        );
        assert!(layr_objects::Tree::decode(&bad_tree.encode().unwrap()).is_err());

        // Bug 2: Corrupt read-through blob frame is rejected BEFORE disk write, and private blobs keep 0600.
        let dir = tmp_dir("v22-bug2");
        let src_pool = ObjectPool::open(dir.join("src")).unwrap();
        let dst_pool = ObjectPool::open(dir.join("dst")).unwrap();
        let key = layr_objects::LayerKey::generate();
        let priv_id = src_pool.put_private_object(&key, "sec", "blob", b"top-secret").unwrap();
        let good_frame = src_pool.get_blob_raw_frame(&priv_id).unwrap();
        let bad_id = ObjectId::hash_tagged(b"RAW1", b"corrupt-target");
        let mut corrupted = good_frame.clone();
        *corrupted.last_mut().unwrap() ^= 0xFF;

        struct TestFetcher(ObjectId, Vec<u8>, ObjectId, Vec<u8>);
        impl layr_objects::ReadThroughFetcher for TestFetcher {
            fn fetch_blob(&self, id: &ObjectId) -> anyhow::Result<Option<Vec<u8>>> {
                if *id == self.0 {
                    Ok(Some(self.1.clone()))
                } else if *id == self.2 {
                    Ok(Some(self.3.clone()))
                } else {
                    Ok(None)
                }
            }
            fn fetch_git(&self, _: &layr_objects::GitOid) -> anyhow::Result<Option<Vec<u8>>> {
                Ok(None)
            }
        }
        let wired = dst_pool.with_fetcher(Arc::new(TestFetcher(priv_id, good_frame, bad_id, corrupted)));
        assert!(wired.get_blob(&bad_id).is_err());
        assert!(!wired.blob_path(&bad_id).exists(), "corrupt read-through frame must never be written to disk");
        assert_eq!(wired.get_private_object(&key, "sec", "blob", &priv_id).unwrap(), b"top-secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(wired.blob_path(&priv_id)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "private read-through blob must preserve 0600 mode");
        }
        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v22_incremental_cursor_invalidation_chunked_cache_and_409_recovery() {
        let srv = init_named_home("v22-cur-srv", "srv");
        let cli_a = init_named_home("v22-cur-a", "a");
        let cli_b = init_named_home("v22-cur-b", "b");
        let repo_a = Repo::init(&cli_a, "demo").unwrap();
        let main_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        fs::write(main_a.join("f.txt"), "v1\n").unwrap();
        let c1 = commit_layer(&repo_a, "main", "c1", None)[0].oid.clone();

        // Save a >1 MiB chunked build-cache tree on A (exercises Bug 1 + FastCDC).
        let cache_src = tmp_dir("v22-cur-cache");
        let mut big = vec![0u8; 1_500_000];
        blake3::Hasher::new().update(b"big-cache-payload").finalize_xof().fill(&mut big);
        fs::write(cache_src.join("big.rlib"), &big).unwrap();
        let (tree_id, bytes) = repo_a.pool.ingest_dir_as_cache_tree(&cache_src).unwrap();
        repo_a.db.write(|tx| {
            tx.execute(
                "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at) VALUES(?1,'cargo','linux','x86_64','rustc',?2,0,?3,100,100)",
                rusqlite::params![c1, tree_id.to_hex(), bytes as i64],
            )?;
            Ok(())
        }).unwrap();

        let (server, _) = bind_and_pair(&srv, &cli_a, Some("demo"), Some("demo"), vec!["*".into()]).await;
        sync_push(&repo_a, "srv", Some(true)).unwrap();

        let (server2, _) = bind_and_pair(&srv, &cli_b, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let repo_b = Repo::init(&cli_b, "demo").unwrap();
        // Pull metadata only (on-demand caches) -> saves cursor.
        let r1 = sync_pull(&repo_b, "srv", Some(false)).unwrap();
        assert!(r1.synced_commits >= 1);
        // Idle pull hits 304 Not Modified -> 0 commits, 0 objects!
        let r_idle = sync_pull(&repo_b, "srv", Some(false)).unwrap();
        assert_eq!((r_idle.synced_commits, r_idle.transferred_blobs, r_idle.transferred_git), (0, 0, 0));

        // Switching to `--caches` (`Some(true)`) invalidates cursor & pulls ALL >1 MiB chunks (Bug 1!).
        let r_caches = sync_pull(&repo_b, "srv", Some(true)).unwrap();
        assert!(r_caches.transferred_blobs >= 3, "expected tree + manifest + FastCDC chunks, got {r_caches:?}");
        let restored = tmp_dir("v22-cur-restore");
        repo_b.pool.checkout_cache_tree(&tree_id, &restored).unwrap();
        assert_eq!(fs::read(restored.join("big.rlib")).unwrap(), big);

        // Delta push 409 recovery: make c2 on A, wipe server refs/objects so c1 is unreachable,
        // push must recover automatically from 409 with a full push!
        fs::write(main_a.join("f.txt"), "v2\n").unwrap();
        let c2 = commit_layer(&repo_a, "main", "c2", None)[0].oid.clone();
        // Test the server 409 guard directly via `check_push_parents_reachable` + real HTTP 409 -> retry.
        let srv_repo = Repo::open(&srv, "demo").unwrap();
        // Keep c1 in commits table only as an orphan (delete ref) so GET /meta sees no ref -> common=[],
        // and explicitly test 409 by sending a delta push whose parent is missing from server refs!
        let cli_a_cfg = GlobalConfig::load_or_init(&cli_a).unwrap();
        let client_a = PeerClient::new(server.http_url(), cli_a_cfg.peer).unwrap();
        let full_snap = read_project_meta_snapshot(&repo_a, None, false).unwrap();
        let mut delta_only = ProjectPushRequest {
            commits: full_snap.commits.into_iter().filter(|c| c.oid == c2).collect(),
            refs: full_snap.refs,
            delta: true,
            ..Default::default()
        };
        // Delete c1 from server refs so c1 is unreachable on server -> 409 Conflict!
        srv_repo
            .db
            .write(|tx| {
                tx.execute("DELETE FROM refs", [])?;
                Ok(())
            })
            .unwrap();
        let err = client_a.push_project_meta("demo", &delta_only).await.unwrap_err().to_string();
        assert!(err.contains("409") && err.contains("delta push parent commit"), "expected 409 parent error, got: {err}");
        // Full push recovers cleanly!
        delta_only.commits = read_project_meta_snapshot(&repo_a, None, false).unwrap().commits;
        let rep = sync_push(&repo_a, "srv", Some(false)).unwrap();
        assert_eq!(rep.pushed_ref_oids.get("refs/heads/main").map(String::as_str), Some(c2.as_str()));
        server2.shutdown();
        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v22_action_bundle_and_s3_conditional_merge_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let srv = init_named_home("v22-act-srv", "srv");
        let cli = init_named_home("v22-act-cli", "cli");
        let _ = Repo::init(&srv, "demo").unwrap();
        let (server, _) = bind_and_pair(&srv, &cli, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let cli_cfg = GlobalConfig::load_or_init(&cli).unwrap();
        let client = PeerClient::new(server.http_url(), cli_cfg.peer).unwrap();
        // Learn v2.2 via /health.
        let _ = client.health().await.unwrap();
        assert!(client.is_v22());
        // Action PUT + GET for >1 MiB chunked payload via LBP1 bundle.
        let mut big_action = vec![0u8; 1_200_000];
        blake3::Hasher::new().update(b"layr-cc-big").finalize_xof().fill(&mut big_action);
        let oid = ObjectPool::blob_object_id(&big_action).unwrap();
        client.put_action("demo", "cc:big", &oid, &big_action).await.unwrap();
        let (got_oid, got_bytes) = client.get_action("demo", "cc:big").await.unwrap().unwrap();
        assert_eq!(got_oid, oid);
        assert_eq!(got_bytes, big_action);
        server.shutdown();

        // S3 conditional PUT (If-Match -> 412 -> retry succeeds on 2nd attempt).
        let puts = Arc::new(AtomicUsize::new(0));
        let p_c = puts.clone();
        let state_meta = Arc::new(std::sync::Mutex::new((
            serde_json::to_vec(&ProjectMetaSnapshot { project: "s3p".into(), ..Default::default() }).unwrap(),
            "\"etag-v1\"".to_string(),
        )));
        let sm = state_meta.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let (p_c, sm) = (p_c.clone(), sm.clone());
                tokio::spawn(async move {
                    use http_body_util::{BodyExt, Full};
                    let svc = hyper::service::service_fn(move |req: http::Request<hyper::body::Incoming>| {
                        let (p_c, sm) = (p_c.clone(), sm.clone());
                        async move {
                            let m = req.method().clone();
                            let path = req.uri().path().to_string();
                            let if_match = req.headers().get("if-match").and_then(|v| v.to_str().ok()).map(str::to_string);
                            let body = req.into_body().collect().await.unwrap().to_bytes();
                            let mut resp = http::Response::new(Full::new(bytes::Bytes::new()));
                            if path.ends_with("/meta.json") {
                                if m == http::Method::GET {
                                    let (b, et) = sm.lock().unwrap().clone();
                                    resp.headers_mut().insert("etag", et.parse().unwrap());
                                    *resp.body_mut() = Full::new(bytes::Bytes::from(b));
                                } else if m == http::Method::PUT {
                                    let n = p_c.fetch_add(1, Ordering::Relaxed);
                                    if n == 0 {
                                        *resp.status_mut() = http::StatusCode::PRECONDITION_FAILED;
                                        sm.lock().unwrap().1 = "\"etag-v2\"".into();
                                    } else {
                                        assert_eq!(if_match.as_deref(), Some("\"etag-v2\""));
                                        sm.lock().unwrap().0 = body.to_vec();
                                    }
                                }
                            } else if m == http::Method::HEAD {
                                *resp.status_mut() = http::StatusCode::NOT_FOUND;
                            }
                            Ok::<_, !>(resp)
                        }
                    });
                    let _ = hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        let cli_s3 = init_named_home("v22-s3-cas", "s3cli");
        let repo = Repo::init(&cli_s3, "s3p").unwrap();
        let main = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main.join("x.txt"), "cas\n").unwrap();
        commit_layer(&repo, "main", "cas", None);
        let mut cfg = GlobalConfig::load_or_init(&cli_s3).unwrap();
        cfg.remotes.insert(
            "bkt".into(),
            RemotePolicyConfig {
                url: format!("s3://testbkt?endpoint=http://{addr}"),
                priority: 1,
                caches: CacheSyncPolicy::Never,
                layers: vec!["main".into()],
                peer_id: None,
                auth_token: Some("tok".into()),
                sync: SyncMode::Manual,
            },
        );
        cfg.save(&cli_s3).unwrap();
        sync_push(&repo, "bkt", Some(false)).unwrap();
        assert_eq!(puts.load(Ordering::Relaxed), 2, "expected 412 conflict followed by retry with updated ETag");
        mock.abort();
    }

    fn rr_line(repo: &Repo) -> PathBuf {
        PathBuf::from(repo.get_line("main").unwrap().unwrap().path)
    }
    fn rr_attach(repo: &Repo, target: &str, blobs: Vec<String>) {
        let peer = &repo.global_cfg.peer;
        let payload = serde_json::json!({"state":"approve"});
        let msg = Repo::canonical_attachment_sign_bytes("commit", target, "approval", &peer.id, &payload, &blobs, 1000).unwrap();
        let sig = peer.sign_bytes(&msg).unwrap();
        repo.db
            .write(|tx| {
                layr_core::db::insert_attachment_ignore_tx(
                    tx,
                    "att-1",
                    "commit",
                    target,
                    "approval",
                    &peer.id,
                    &sig,
                    &payload.to_string(),
                    &serde_json::to_string(&blobs).unwrap(),
                    1000,
                )?;
                Ok(())
            })
            .unwrap();
    }
    fn rr_count(repo: &Repo, sql: &str) -> i64 {
        repo.db.read(|c| Ok(c.query_row(sql, [], |r| r.get(0))?)).unwrap()
    }
    fn rr_cache(repo: &Repo, commit: &str, name: &str, seed: &str, used: i64) -> layr_objects::ObjectId {
        let src = tmp_dir("rr-cache");
        fs::write(src.join("a.bin"), format!("payload-{seed}")).unwrap();
        let (tree, bytes) = repo.pool.ingest_dir_as_cache_tree(&src).unwrap();
        repo.db
            .write(|tx| {
                tx.execute(
                    "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at) VALUES(?1,?2,'linux','x86_64','rustc',?3,0,?4,100,?5)",
                    rusqlite::params![commit, name, tree.to_hex(), bytes as i64, used],
                )?;
                Ok(())
            })
            .unwrap();
        tree
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v22_push_after_private_key_rotation_succeeds() {
        let (srv, a) = (init_named_home("rr1s", "srv"), init_named_home("rr1a", "a"));
        let repo_a = Repo::init(&a, "demo").unwrap();
        repo_a.create_private_layer("private", vec![".env*".into()]).unwrap();
        let m = rr_line(&repo_a);
        fs::write(m.join("f.txt"), "1\n").unwrap();
        fs::write(m.join(".env.prod"), "S=1\n").unwrap();
        commit_layer(&repo_a, "main", "pub", Some("main"));
        commit_layer(&repo_a, "main", "sec", Some("private"));
        let (server, _) = bind_and_pair(&srv, &a, Some("demo"), Some("demo"), vec!["*".into(), "private".into()]).await;
        sync_push(&repo_a, "srv", Some(false)).unwrap();
        rotate_private_layer_key(&repo_a, "private").unwrap();
        fs::write(m.join("f.txt"), "2\n").unwrap();
        commit_layer(&repo_a, "main", "pub2", Some("main"));
        let r = sync_push(&repo_a, "srv", Some(false));
        server.shutdown();
        r.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v22_new_approval_on_already_pulled_commit_is_retained() {
        let (srv, a, b) = (init_named_home("rr2s", "srv"), init_named_home("rr2a", "a"), init_named_home("rr2b", "b"));
        let repo_a = Repo::init(&a, "demo").unwrap();
        fs::write(rr_line(&repo_a).join("f.txt"), "1\n").unwrap();
        let c1 = commit_layer(&repo_a, "main", "c1", None)[0].oid.clone();
        let (s1, _) = bind_and_pair(&srv, &a, Some("demo"), Some("demo"), vec!["*".into()]).await;
        sync_push(&repo_a, "srv", Some(false)).unwrap();
        let (s2, _) = bind_and_pair(&srv, &b, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let repo_b = Repo::init(&b, "demo").unwrap();
        sync_pull(&repo_b, "srv", Some(false)).unwrap();
        sync_pull(&repo_b, "srv", Some(false)).unwrap();
        rr_attach(&repo_a, &c1, vec![]);
        sync_push(&repo_a, "srv", Some(false)).unwrap();
        let on_srv = rr_count(&Repo::open(&srv, "demo").unwrap(), "SELECT count(*) FROM attachments");
        let r = sync_pull(&repo_b, "srv", Some(false)).unwrap();
        let on_b = rr_count(&repo_b, "SELECT count(*) FROM attachments");
        s1.shutdown();
        s2.shutdown();
        assert_eq!((on_srv, on_b), (1, 1), "(server, client) attachments; {r:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v22_push_skips_missing_attachment_and_ondemand_cache_blobs() {
        let (srv, a, b) = (init_named_home("rr3s", "srv"), init_named_home("rr3a", "a"), init_named_home("rr3b", "b"));
        let repo_a = Repo::init(&a, "demo").unwrap();
        fs::write(rr_line(&repo_a).join("f.txt"), "1\n").unwrap();
        let c1 = commit_layer(&repo_a, "main", "c1", None)[0].oid.clone();
        rr_attach(&repo_a, &c1, vec![layr_objects::ObjectId::hash_tagged(b"RAW1", b"never-held").to_hex()]);
        rr_cache(&repo_a, &c1, "cargo", "x", 100);
        let (s1, _) = bind_and_pair(&srv, &a, Some("demo"), Some("demo"), vec!["*".into()]).await;
        sync_push(&repo_a, "srv", Some(true)).unwrap();
        let (s2, _) = bind_and_pair(&srv, &b, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let mut cfg = GlobalConfig::load_or_init(&b).unwrap();
        cfg.remotes.get_mut("srv").unwrap().caches = CacheSyncPolicy::OnDemand;
        cfg.save(&b).unwrap();
        let repo_b = Repo::init(&b, "demo").unwrap();
        sync_pull(&repo_b, "srv", None).unwrap();
        let r = sync_push(&repo_b, "srv", Some(true));
        s1.shutdown();
        s2.shutdown();
        r.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v22_push_from_shallow_history_succeeds() {
        let (srv, a) = (init_named_home("rr4s", "srv"), init_named_home("rr4a", "a"));
        let repo_a = Repo::init(&a, "demo").unwrap();
        let m = rr_line(&repo_a);
        fs::write(m.join("f.txt"), "1\n").unwrap();
        let absent = layr_objects::GitOid::from_hex("1111111111111111111111111111111111111111").unwrap();
        let mut files = BTreeMap::new();
        files.insert("f.txt".to_string(), layr_core::FlatFile { mode: 0o644, bytes: b"1\n".to_vec(), symlink: false, mtime: 1 });
        let c = repo_a.create_main_commit(&files, vec![absent], "shallow tip", "x", "x@x", None, None).unwrap();
        repo_a.set_ref("main", "refs/heads/main", &c.oid, false).unwrap();
        let (s1, _) = bind_and_pair(&srv, &a, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let r = sync_push(&repo_a, "srv", Some(false));
        s1.shutdown();
        r.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v22_incomplete_pull_heals_and_pruned_caches_rehydrate() {
        let (srv, a, b) = (init_named_home("rr9s", "srv"), init_named_home("rr9a", "a"), init_named_home("rr9b", "b"));
        let repo_s = Repo::init(&srv, "demo").unwrap();
        fs::write(rr_line(&repo_s).join("f.txt"), "unique-rr9\n").unwrap();
        let c1 = commit_layer(&repo_s, "main", "c1", None)[0].oid.clone();
        rr_cache(&repo_s, &c1, "cargo", "x", 100);
        let blob = layr_objects::git_codec::git_hash(GitObjKind::Blob, b"unique-rr9\n");
        let p = repo_s.pool.git_path(&blob);
        let hidden = p.with_extension("hidden");
        fs::rename(&p, &hidden).unwrap();
        let (s1, _) = bind_and_pair(&srv, &b, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let repo_b = Repo::init(&b, "demo").unwrap();
        sync_pull(&repo_b, "srv", Some(true)).unwrap();
        assert!(!repo_b.pool.has_git(&blob));
        fs::rename(&hidden, &p).unwrap();
        sync_pull(&repo_b, "srv", Some(true)).unwrap();
        assert!(repo_b.pool.has_git(&blob), "recovered blob must be fetched because incomplete pull did not save cursor");
        // Local cache prune invalidates cursor so `pull --caches` restores entries.
        repo_b
            .db
            .write(|tx| {
                tx.execute("DELETE FROM cache_entries", [])?;
                Ok(())
            })
            .unwrap();
        sync_pull(&repo_b, "srv", Some(true)).unwrap();
        assert_eq!(rr_count(&repo_b, "SELECT count(*) FROM cache_entries"), 1);
        let _ = a;
        s1.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v22_canonical_digest_stable_on_cache_reorder_and_public_get_rejects_body() {
        let (srv, a) = (init_named_home("rr15s", "srv"), init_named_home("rr15a", "a"));
        let repo = Repo::init(&a, "demo").unwrap();
        fs::write(rr_line(&repo).join("f.txt"), "1\n").unwrap();
        let c1 = commit_layer(&repo, "main", "c1", None)[0].oid.clone();
        rr_cache(&repo, &c1, "cargo", "x", 100);
        rr_cache(&repo, &c1, "node", "y", 200);
        let (s1, _) = bind_and_pair(&srv, &a, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let mut cfg = GlobalConfig::load_or_init(&a).unwrap();
        cfg.remotes.get_mut("srv").unwrap().caches = CacheSyncPolicy::Auto;
        cfg.save(&a).unwrap();
        let repo = Repo::open(&a, "demo").unwrap();
        let d1 = push_snapshot_digest(&repo, "srv", &Default::default()).unwrap();
        repo.db
            .write(|tx| {
                tx.execute("UPDATE cache_entries SET last_used_at=300 WHERE cache_name='cargo'", [])?;
                Ok(())
            })
            .unwrap();
        let d2 = push_snapshot_digest(&repo, "srv", &Default::default()).unwrap();
        assert_eq!(d1, d2, "digest must stay invariant to last_used_at reorder");
        let http = MeteredHttpClient::default_client().unwrap();
        let r = http.send_test(http::Method::GET, &format!("{}/v2/health", s1.http_url()), &[], vec![0u8; 4096]).await.unwrap();
        assert_eq!(r.status(), http::StatusCode::PAYLOAD_TOO_LARGE);
        s1.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v22_push_incompressible_git_blob_over_128_mib() {
        let (srv, a) = (init_named_home("rr13bs", "srv"), init_named_home("rr13ba", "a"));
        let repo_a = Repo::init(&a, "demo").unwrap();
        let mut big = vec![0u8; 130 << 20];
        blake3::Hasher::new().update(b"rr13b").finalize_xof().fill(&mut big);
        fs::write(rr_line(&repo_a).join("big.bin"), &big).unwrap();
        commit_layer(&repo_a, "main", "c1", None);
        let (s1, _) = bind_and_pair(&srv, &a, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let r = sync_push(&repo_a, "srv", Some(false));
        s1.shutdown();
        r.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v22_recheck_large_git_blob_pull_s3_409_submodules_streaming_and_delta_refs() {
        // B1: Compressible Git blob >128 MiB next to small files pushes & pulls via single GET fallback.
        let (srv, a, b) = (init_named_home("zz10s", "srv"), init_named_home("zz10a", "a"), init_named_home("zz10b", "b"));
        let repo_a = Repo::init(&a, "demo").unwrap();
        let line = rr_line(&repo_a);
        fs::write(line.join("big.sql"), b"INSERT INTO t VALUES (1);\n".repeat((140 << 20) / 26)).unwrap();
        for i in 0..6 {
            fs::write(line.join(format!("small-{i}.txt")), format!("{i}\n")).unwrap();
        }
        commit_layer(&repo_a, "main", "c1", None);
        let (s1, _) = bind_and_pair(&srv, &a, Some("demo"), Some("demo"), vec!["*".into()]).await;
        sync_push(&repo_a, "srv", Some(false)).unwrap();
        let (s2, _) = bind_and_pair(&srv, &b, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let repo_b = Repo::init(&b, "demo").unwrap();
        sync_pull(&repo_b, "srv", Some(false)).unwrap();

        // P2-2: Delta push with no commits whose ref targets a missing commit returns 409.
        let c_a = PeerClient::new(s1.http_url(), GlobalConfig::load_or_init(&a).unwrap().peer).unwrap();
        let mut rf = repo_a.get_ref("main", "refs/heads/main").unwrap().unwrap();
        rf.name = "refs/heads/feat".into();
        rf.target_oid = "2222222222222222222222222222222222222222".into();
        let err = c_a
            .push_project_meta("demo", &ProjectPushRequest { refs: vec![rf], delta: true, ..Default::default() })
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("409"), "expected 409 on dangling delta ref, got: {err}");
        s1.shutdown();
        s2.shutdown();

        // B5: Unconditional S3 PUT receiving 409 must return Err.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ep = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut s, _)) = l.accept() {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 409 Conflict\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        let t = RemoteTransport::S3 { bucket: "b".into(), prefix: "".into(), endpoint: Some(ep), local_dir: None };
        let s3 = S3Store::from_transport(&t, Some("tok".into())).unwrap();
        assert!(s3.put_bytes_async("objects/blobs/aa/aa", b"x".to_vec()).await.is_err());

        // B3: Single-object fallback stores each blob on arrival instead of buffering the whole wave.
        let home = init_named_home("zz4", "x");
        let repo = Repo::init(&home, "demo").unwrap();
        let keep = tmp_dir("zz4src");
        let src = ObjectPool::open(keep.join("p")).unwrap();
        let blobs: Vec<String> = (0..40u64)
            .map(|i| {
                let mut buf = vec![0u8; 32 * 1024];
                blake3::Hasher::new().update(&i.to_le_bytes()).finalize_xof().fill(&mut buf);
                src.put_blob(&buf).unwrap().to_hex()
            })
            .collect();
        let (seen, stored_at_last) =
            (Arc::new(std::sync::atomic::AtomicUsize::new(0)), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let (s, m, p, sp, ids) = (seen.clone(), stored_at_last.clone(), repo.pool.clone(), src.clone(), blobs.clone());
        let peer = remote::mock_peer(move |req, _| {
            let Some(h) = req.strip_prefix("GET /v2/objects/blob/") else { return (404, Vec::new()) };
            if s.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == 40 {
                std::thread::sleep(std::time::Duration::from_millis(200));
                let cnt = ids.iter().filter(|h| p.has_blob(&layr_objects::ObjectId::from_hex(h).unwrap())).count();
                m.store(cnt, std::sync::atomic::Ordering::SeqCst);
            }
            (200, sp.get_blob_raw_frame(&layr_objects::ObjectId::from_hex(h).unwrap()).unwrap())
        });
        let snap = ProjectMetaSnapshot {
            project: "demo".into(),
            attachments: vec![AttachmentRecord {
                id: "a".into(),
                target_kind: "commit".into(),
                target_id: "c".into(),
                kind: "k".into(),
                author_peer: "p".into(),
                signature: "s".into(),
                payload_json: "{}".into(),
                blobs,
                created_at: 1,
            }],
            ..Default::default()
        };
        tokio::task::spawn_blocking(move || {
            transfer::pull_missing_objects_parallel(
                &repo,
                &snap,
                false,
                transfer::ObjectBackend::Peer(peer),
                false,
                &std::collections::HashSet::new(),
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert!(stored_at_last.load(std::sync::atomic::Ordering::SeqCst) >= 20, "single GETs must stream-store");

        // P2-3: Submodule gitlinks (mode 160000) do not prevent saving sync cursor.
        let (srv_s, a_s, b_s) = (init_named_home("zz3s", "srv"), init_named_home("zz3a", "a"), init_named_home("zz3b", "b"));
        let g = tmp_dir("zz3g");
        let git = |args: &[&str]| {
            let o = std::process::Command::new("git")
                .current_dir(&*g)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(o.status.success());
        };
        git(&["init", "-q", "-b", "main"]);
        fs::write(g.join("f.txt"), "1\n").unwrap();
        git(&["add", "."]);
        git(&["update-index", "--add", "--cacheinfo", "160000,1111111111111111111111111111111111111111,sub"]);
        git(&["commit", "-qm", "c1"]);
        let repo_as = Repo::init(&a_s, "demo").unwrap();
        repo_as.fetch_from_git_remote_stats(None, g.to_str().unwrap(), "main").unwrap();
        let (s3, _) = bind_and_pair(&srv_s, &a_s, Some("demo"), Some("demo"), vec!["*".into()]).await;
        sync_push(&repo_as, "srv", Some(false)).unwrap();
        let (s4, _) = bind_and_pair(&srv_s, &b_s, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let repo_bs = Repo::init(&b_s, "demo").unwrap();
        sync_pull(&repo_bs, "srv", Some(false)).unwrap();
        assert_eq!(fs::read_dir(repo_bs.project_dir.join("sync_cursors")).map(|d| d.count()).unwrap_or(0), 1);
        s3.shutdown();
        s4.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fetch_batched_adapts_chunk_size_to_reply_yield_and_stops_redundant_loads() {
        for (n, cap_per_reply, max_batch_ids, expect_singles) in [(40usize, 1usize, 40usize, 39usize), (100, 4, 196, 0)] {
            let home = init_named_home(&format!("yield_{cap_per_reply}"), "x");
            let repo = Repo::init(&home, "demo").unwrap();
            let keep = tmp_dir(&format!("yield_src_{cap_per_reply}"));
            let src = layr_objects::ObjectPool::open(keep.join("p")).unwrap();
            let blobs: Vec<String> =
                (0..n).map(|i| src.put_blob(format!("midsize-{cap_per_reply}-{i:04}").as_bytes()).unwrap().to_hex()).collect();
            let (batch_ids_loaded, single_gets) =
                (Arc::new(std::sync::atomic::AtomicUsize::new(0)), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
            let (bl, sg, sp) = (batch_ids_loaded.clone(), single_gets.clone(), src.clone());
            let peer = remote::mock_peer(move |req, body| {
                if req == "POST /v2/objects/batch-get" {
                    let ids: Vec<layr_objects::ObjectId> = if body.starts_with(b"LID1") {
                        wire::decode_lid1(body, wire::MAX_BATCH_GET_IDS).unwrap().0
                    } else {
                        serde_json::from_slice::<protocol::ObjectsHasRequest>(body)
                            .unwrap()
                            .blobs
                            .iter()
                            .map(|h| layr_objects::ObjectId::from_hex(h).unwrap())
                            .collect()
                    };
                    bl.fetch_add(ids.len(), std::sync::atomic::Ordering::SeqCst);
                    let frames: Vec<_> = ids
                        .into_iter()
                        .take(cap_per_reply)
                        .map(|id| (wire::BATCH_KIND_BLOB, id.to_hex(), sp.get_blob_raw_frame(&id).unwrap()))
                        .collect();
                    return (200, wire::encode_batch_frames(&frames));
                }
                if let Some(h) = req.strip_prefix("GET /v2/objects/blob/") {
                    sg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    return (200, sp.get_blob_raw_frame(&layr_objects::ObjectId::from_hex(h).unwrap()).unwrap());
                }
                (404, Vec::new())
            });
            let snap = ProjectMetaSnapshot {
                project: "demo".into(),
                attachments: vec![AttachmentRecord {
                    id: "a".into(),
                    target_kind: "commit".into(),
                    target_id: "c".into(),
                    kind: "k".into(),
                    author_peer: "p".into(),
                    signature: "s".into(),
                    payload_json: "{}".into(),
                    blobs: blobs.clone(),
                    created_at: 1,
                }],
                ..Default::default()
            };
            let pool = repo.pool.clone();
            let pulled = tokio::task::spawn_blocking(move || {
                transfer::pull_missing_objects_parallel(
                    &repo,
                    &snap,
                    false,
                    transfer::ObjectBackend::Peer(peer),
                    false,
                    &std::collections::HashSet::new(),
                )
            })
            .await
            .unwrap()
            .unwrap();
            assert_eq!(pulled.blobs, n);
            assert_eq!(pulled.missing, 0);
            assert!(blobs.iter().all(|h| pool.has_blob(&layr_objects::ObjectId::from_hex(h).unwrap())));
            let loaded = batch_ids_loaded.load(std::sync::atomic::Ordering::SeqCst);
            let singles = single_gets.load(std::sync::atomic::Ordering::SeqCst);
            assert!(loaded <= max_batch_ids, "cap={cap_per_reply}: server inspected {loaded} batch IDs (max {max_batch_ids})");
            assert_eq!(singles, expect_singles, "cap={cap_per_reply}: unexpected single-GET count");
        }
    }

    #[tokio::test]
    async fn wide_multi_branch_push_keeps_small_has_bypass_and_fetch_only_reuses_have() {
        let dir = std::env::temp_dir().join(format!("layr-net-wide-have-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (home_srv, home_cli) = (dir.join("srv"), dir.join("cli"));
        let _cfg_srv = GlobalConfig::load_or_init(&home_srv).unwrap();
        let cfg_cli = GlobalConfig::load_or_init(&home_cli).unwrap();
        register_peer(
            &open_home_peers_db(&home_srv).unwrap(),
            &PeerRecord {
                peer_id: cfg_cli.peer.id.clone(),
                name: "cli".into(),
                pub_sign: cfg_cli.peer.sign_public_b64.clone(),
                pub_box: cfg_cli.peer.box_public_b64.clone(),
                caps: vec!["read".into(), "write".into(), "layer:*".into()],
                added_at: now_unix(),
            },
        )
        .unwrap();
        let srv_repo = Repo::init(&home_srv, "wide").unwrap();
        let srv_main = std::path::PathBuf::from(&srv_repo.get_line("main").unwrap().unwrap().path);
        std::fs::write(srv_main.join("base.txt"), "base\n").unwrap();
        srv_repo.commit("main", CommitOptions { message: "base".into(), ..Default::default() }).unwrap();
        // Create 110 branches (> MAX_HAVE_OIDS = 96) so depth-first starvation would overflow `have`.
        for i in 0..110 {
            let bn = format!("b-{i:03}");
            let lr = srv_repo.line_fork("main", &bn).unwrap();
            std::fs::write(std::path::PathBuf::from(&lr.path).join(format!("f{i}.txt")), format!("v{i}\n")).unwrap();
            srv_repo.commit(&bn, CommitOptions { message: format!("c{i}"), ..Default::default() }).unwrap();
            srv_repo.line_delete(&bn, true).unwrap();
        }
        let server = PeerServer::bind(&home_srv, "127.0.0.1:0", None, None).await.unwrap();
        let url = server.peer_url();
        let (hc, u1) = (home_cli.clone(), url.clone());
        tokio::task::spawn_blocking(move || {
            let repo = Repo::init(&hc, "wide").unwrap();
            let mut rcfg = repo.load_project_local_config().unwrap();
            rcfg.remotes.insert(
                "hub".into(),
                RemotePolicyConfig {
                    url: u1,
                    priority: 50,
                    caches: CacheSyncPolicy::OnDemand,
                    layers: vec!["*".into()],
                    peer_id: None,
                    auth_token: None,
                    sync: SyncMode::Manual,
                },
            );
            repo.save_repo_config(&rcfg).unwrap();
            sync_pull(&repo, "hub", Some(false)).unwrap();

            // 1. Create 50 abandoned/undone local commits, then push a 1-line leaf commit on a 110-branch repo:
            // unreachable commits must be pruned from push so small-push skips `/v2/objects/has` (<= 3 requests)!
            let scrap = repo.line_fork("main", "scrap").unwrap();
            for i in 0..50 {
                std::fs::write(std::path::PathBuf::from(&scrap.path).join("scrap.txt"), format!("abandoned-{i}\n")).unwrap();
                repo.commit("scrap", CommitOptions { message: format!("abandoned-{i}"), amend: i > 0, ..Default::default() })
                    .unwrap();
            }
            repo.line_delete("scrap", true).unwrap();
            repo.delete_ref("main", "refs/heads/scrap").unwrap();
            let lr = repo.line_fork("main", "leaf").unwrap();
            std::fs::write(std::path::PathBuf::from(&lr.path).join("leaf.txt"), "leaf\n").unwrap();
            repo.commit("leaf", CommitOptions { message: "leaf edit".into(), ..Default::default() }).unwrap();
            let before = layr_objects::cost::snapshot();
            let ops_before = layr_objects::cost::net_ops_snapshot();
            let rep = sync_push(&repo, "hub", Some(false)).unwrap();
            assert_eq!(rep.synced_commits, 1);
            let after = layr_objects::cost::snapshot();
            let reqs = after.get(layr_objects::cost::Cost::NetRequests) - before.get(layr_objects::cost::Cost::NetRequests);
            let new_ops: std::collections::BTreeSet<_> =
                layr_objects::cost::net_ops_snapshot().difference(&ops_before).cloned().collect();
            assert!(reqs <= 3, "expected <= 3 requests on 110-branch 1-commit push, got reqs={reqs} new_ops={new_ops:?}");
            assert!(!new_ops.contains("peer/has"), "small 1-commit push on 110-branch repo should bypass /has: {new_ops:?}");

            // 2. Server advances `main`; `pull --fetch-only` reuses `have` (delta, not full 110-commit meta),
            // then `pull` fast-forwards `main` without stale 304, then repeat `pull` gets 304 (0 bytes)!
            let srv_r = Repo::open(&home_srv, "wide").unwrap();
            std::fs::write(srv_main.join("base.txt"), "base-2\n").unwrap();
            let new_main = srv_r.commit("main", CommitOptions { message: "srv-advance".into(), ..Default::default() }).unwrap()
                [0]
            .oid
            .clone();
            let fetched = sync_fetch(&repo, "hub", Some(false)).unwrap();
            assert_eq!(fetched.synced_commits, 1, "fetch-only after pull must negotiate delta via have: {fetched:?}");
            assert_ne!(repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid, new_main);
            let pulled = sync_pull(&repo, "hub", Some(false)).unwrap();
            assert_eq!(
                repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid,
                new_main,
                "pull must fast-forward after fetch-only: {pulled:?}"
            );
            let before_idle = layr_objects::cost::snapshot();
            let idle = sync_pull(&repo, "hub", Some(false)).unwrap();
            assert_eq!(idle.synced_commits, 0);
            let after_idle = layr_objects::cost::snapshot();
            assert_eq!(
                after_idle.get(layr_objects::cost::Cost::NetBytesReceived)
                    - before_idle.get(layr_objects::cost::Cost::NetBytesReceived),
                0
            );
        })
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn review_line(repo: &Repo) -> PathBuf {
        PathBuf::from(repo.get_line("main").unwrap().unwrap().path)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetch_only_after_pull_and_diverged_pull_update_tracking_ref() {
        let (srv, b) = (init_named_home("rv1s", "srv"), init_named_home("rv1b", "b"));
        let repo_s = Repo::init(&srv, "demo").unwrap();
        fs::write(review_line(&repo_s).join("f.txt"), "1\n").unwrap();
        commit_layer(&repo_s, "main", "c1", None);
        let (s, _) = bind_and_pair(&srv, &b, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let repo_b = Repo::init(&b, "demo").unwrap();
        sync_pull(&repo_b, "srv", Some(false)).unwrap();
        fs::write(review_line(&repo_s).join("f.txt"), "2\n").unwrap();
        let c2 = commit_layer(&repo_s, "main", "c2", None)[0].oid.clone();
        // Normal pull, then immediate fetch-only against unchanged metadata must populate refs/remotes/srv/main.
        sync_pull(&repo_b, "srv", Some(false)).unwrap();
        sync_fetch(&repo_b, "srv", Some(false)).unwrap();
        assert_eq!(repo_b.get_ref("main", "refs/remotes/srv/main").unwrap().map(|r| r.target_oid), Some(c2));
        // Diverged local main + server advance: pull skips main, immediate fetch-only updates tracking ref.
        fs::write(review_line(&repo_b).join("b.txt"), "b\n").unwrap();
        let _ = repo_b.commit("main", CommitOptions { message: "local".into(), ..Default::default() });
        fs::write(review_line(&repo_s).join("f.txt"), "3\n").unwrap();
        let c3 = commit_layer(&repo_s, "main", "c3", None)[0].oid.clone();
        sync_pull(&repo_b, "srv", Some(false)).unwrap();
        sync_fetch(&repo_b, "srv", Some(false)).unwrap();
        assert_eq!(repo_b.get_ref("main", "refs/remotes/srv/main").unwrap().map(|r| r.target_oid), Some(c3));
        s.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn layer_grant_after_first_pull_hydrates_old_private_blobs() {
        let (srv, b) = (init_named_home("rv2s", "srv"), init_named_home("rv2b", "b"));
        let repo_s = Repo::init(&srv, "demo").unwrap();
        repo_s.create_private_layer("private", vec![".env*".into()]).unwrap();
        let m = review_line(&repo_s);
        fs::write(m.join("f.txt"), "1\n").unwrap();
        fs::write(m.join(".env"), "SECRET=1\n").unwrap();
        commit_layer(&repo_s, "main", "pub", Some("main"));
        let sec = commit_layer(&repo_s, "main", "sec", Some("private"))[0].oid.clone();
        let (s, _) = bind_and_pair(&srv, &b, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let mut cfg = GlobalConfig::load_or_init(&b).unwrap();
        cfg.remotes.get_mut("srv").unwrap().layers = vec!["*".into()];
        cfg.save(&b).unwrap();
        let hdb = open_home_peers_db(&srv).unwrap();
        grant_caps(&hdb, &cfg.peer.id, &["layer:*".into()]).unwrap();
        let repo_b = Repo::init(&b, "demo").unwrap();
        sync_pull(&repo_b, "srv", Some(false)).unwrap();
        repo_s.grant_layer_to_peer("private", &cfg.peer.id, &cfg.peer.box_public_bytes().unwrap()).unwrap();
        sync_pull(&repo_b, "srv", Some(false)).unwrap();
        let c = repo_b.get_commit(&sec).unwrap().expect("commit row");
        let files = repo_b.read_commit_files(&c).expect("private files must hydrate after grant");
        s.shutdown();
        assert_eq!(files[".env"].bytes, b"SECRET=1\n");
    }

    #[test]
    fn lazy_clone_from_s3_with_private_layer_can_push_and_s3_412_preserves_advanced_branch() {
        let (a, b) = (init_named_home("rv3a", "a"), init_named_home("rv3b", "b"));
        let repo_a = Repo::init(&a, "demo").unwrap();
        repo_a.create_private_layer("private", vec![".env*".into()]).unwrap();
        let m = review_line(&repo_a);
        fs::write(m.join("f.txt"), "1\n").unwrap();
        fs::write(m.join(".env"), "SECRET=1\n").unwrap();
        let c1 = commit_layer(&repo_a, "main", "pub", Some("main"))[0].oid.clone();
        commit_layer(&repo_a, "main", "sec", Some("private"));
        let bcfg = GlobalConfig::load_or_init(&b).unwrap();
        repo_a.grant_layer_to_peer("private", &bcfg.peer.id, &bcfg.peer.box_public_bytes().unwrap()).unwrap();
        let s3_dir = tmp_dir("rv3-s3");
        let pol = |url: String| RemotePolicyConfig {
            url,
            priority: 10,
            caches: CacheSyncPolicy::OnDemand,
            layers: vec!["*".into()],
            peer_id: None,
            auth_token: None,
            sync: SyncMode::Manual,
        };
        let url = format!("s3+file://{}", s3_dir.display());
        let mut cfg_a = repo_a.load_project_local_config().unwrap();
        cfg_a.remotes.insert("s3".into(), pol(url.clone()));
        cfg_a.save(&repo_a.project_dir).unwrap();
        sync_push(&repo_a, "s3", None).unwrap();
        lazy_clone_project(&b, "demo", "s3", Some(&url), 10).unwrap();
        let mut repo_b = Repo::open(&b, "demo").unwrap();
        repo_b.pool = repo_b.pool.clone().with_fetcher(Arc::new(ReadThroughCascade::from_repo(&repo_b).unwrap()));
        sync_push(&repo_b, "s3", None).expect("push from lazy S3 clone with private layer");
        // Writer A advances `main` to c2 and pushes; Writer B (still at c1) creates a branch and pushes:
        // ancestry-aware merge must keep A's c2 on `main` and add B's branch without rewinding `main`.
        fs::write(m.join("f.txt"), "2\n").unwrap();
        let c2 = commit_layer(&repo_a, "main", "pub2", Some("main"))[0].oid.clone();
        sync_push(&repo_a, "s3", None).unwrap();
        repo_b.set_ref("main", "refs/heads/side-b", &c1, false).unwrap();
        sync_push(&repo_b, "s3", None).unwrap();
        let s3 = S3Store::from_transport(&RemoteTransport::parse(&url).unwrap(), None).unwrap();
        let meta = s3.get_project_meta("demo").unwrap().unwrap();
        let main_ref = meta.refs.iter().find(|r| r.layer == "main" && r.name == "refs/heads/main").unwrap();
        let side_ref = meta.refs.iter().find(|r| r.layer == "main" && r.name == "refs/heads/side-b").unwrap();
        assert_eq!(main_ref.target_oid, c2, "S3 merge must never rewind concurrently advanced main");
        assert_eq!(side_ref.target_oid, c1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn orphan_attachment_pruned_layer_expect_tag_repeat_and_zstd_run_work() {
        let (srv, a) = (init_named_home("rv4s", "srv"), init_named_home("rv4a", "a"));
        let repo_a = Repo::init(&a, "demo").unwrap();
        repo_a.create_private_layer("private", vec![".env*".into()]).unwrap();
        fs::write(review_line(&repo_a).join("f.txt"), "1\n").unwrap();
        let c1 = commit_layer(&repo_a, "main", "c1", Some("main"))[0].oid.clone();
        let peer = repo_a.global_cfg.peer.clone();
        let orphan_blob = repo_a.pool.put_blob(b"orphan log").unwrap().to_hex();
        let payload = serde_json::json!({"state":"approve"});
        let msg = Repo::canonical_attachment_sign_bytes(
            "commit",
            &c1,
            "approval",
            &peer.id,
            &payload,
            std::slice::from_ref(&orphan_blob),
            1000,
        )
        .unwrap();
        let sig = peer.sign_bytes(&msg).unwrap();
        repo_a
            .db
            .write(|tx| {
                layr_core::db::insert_attachment_ignore_tx(
                    tx,
                    "att-orphan",
                    "commit",
                    &c1,
                    "approval",
                    &peer.id,
                    &sig,
                    &payload.to_string(),
                    &serde_json::to_string(std::slice::from_ref(&orphan_blob)).unwrap(),
                    1000,
                )?;
                Ok(())
            })
            .unwrap();
        // Amend c1 away so att-orphan targets a pruned commit; add private commit + annotated tag.
        fs::write(review_line(&repo_a).join("f.txt"), "2\n").unwrap();
        let c2 = repo_a.commit("main", CommitOptions { message: "c2-amend".into(), amend: true, ..Default::default() }).unwrap()
            [0]
        .oid
        .clone();
        fs::write(review_line(&repo_a).join(".env"), "K=V\n").unwrap();
        commit_layer(&repo_a, "main", "priv", Some("private"));
        let tag_oid = repo_a
            .pool
            .put_git_object(
                GitObjKind::Tag,
                format!("object {c2}\ntype commit\ntag v1\ntagger A <a@b> 1 +0000\n\nrel\n").as_bytes(),
            )
            .unwrap();
        repo_a.set_ref("main", "refs/tags/v1", &tag_oid.to_hex(), true).unwrap();

        let handler: RemoteRunHandler = Arc::new(|_req| {
            Ok(RemoteRunResponse {
                runner_peer_id: "srv".into(),
                exit_code: 0,
                duration_ms: 1,
                stdout: "ok".into(),
                stderr: String::new(),
                check_attachment: None,
                updated_caches: Vec::new(),
                skipped_caches: Vec::new(),
            })
        });
        let st = Arc::new(PeerPairState::generate(600, vec!["*".into()], Some("demo".into())));
        let code = st.code().to_string();
        let server = PeerServer::bind(srv.to_path_buf(), "127.0.0.1:0", Some(st), Some(handler)).await.unwrap();
        let url = format!("http://{}", server.local_addr());
        let pair = pair_with_peer(&a, Some("demo"), &url, &code, vec!["*".into()]).unwrap();
        let rname = pair.remote_name;
        let mut acfg = GlobalConfig::load_or_init(&a).unwrap();
        acfg.remotes.get_mut(&rname).unwrap().layers = vec!["*".into()];
        acfg.save(&a).unwrap();
        let hdb = open_home_peers_db(&srv).unwrap();
        grant_caps(&hdb, &acfg.peer.id, &["layer:*".into()]).unwrap();

        let r1 = sync_push(&repo_a, &rname, Some(false)).unwrap();
        assert!(r1.transferred_git >= 1);
        let srv_repo = Repo::open(&srv, "demo").unwrap();
        let att_cnt: i64 = srv_repo.db.read(|c| Ok(c.query_row("SELECT count(*) FROM attachments", [], |r| r.get(0))?)).unwrap();
        assert_eq!(att_cnt, 0, "attachment on pruned commit must not be sent");
        assert!(!srv_repo.pool.has_blob(&layr_objects::ObjectId::from_hex(&orphan_blob).unwrap()));

        // Repeat push with annotated tag uploads 0 Git objects.
        let r2 = sync_push(&repo_a, &rname, Some(false)).unwrap();
        assert_eq!(r2.transferred_git, 0, "repeat push with annotated tag must upload 0 git objects: {r2:?}");

        // Layer-restricted --expect push (`--layer private --expect <main>`) must match remote main.
        fs::write(review_line(&repo_a).join(".env"), "K=V2\n").unwrap();
        commit_layer(&repo_a, "main", "priv2", Some("private"));
        let r3 = sync_push_with_options(
            &repo_a,
            &rname,
            PushOptions {
                explicit_layers: Some(&["private".into()]),
                include_caches: Some(false),
                expected_target_oid: Some(&c2),
                ..Default::default()
            },
        )
        .expect("layer-restricted --expect push must query main");
        assert!(r3.transferred_blobs >= 1);

        // Large (>256B) v2.2 zstd-compressed /run and /admin/prune requests must succeed without 400 downgrade.
        let client = PeerClient::new(url, repo_a.global_cfg.peer.clone()).unwrap();
        let _ = client.health().await.unwrap();
        let mut big_env = BTreeMap::new();
        big_env.insert("PAD".into(), "A".repeat(512));
        let run_resp = client
            .remote_run(
                "demo",
                &RemoteRunRequest {
                    project: "demo".into(),
                    commit_oid: c2,
                    layers: BTreeMap::new(),
                    command: vec!["true".into()],
                    check_name: None,
                    env: big_env,
                    save_caches: false,
                    requester_peer_id: None,
                },
            )
            .await
            .expect("zstd-compressed /run must succeed");
        assert_eq!(run_resp.exit_code, 0);
        let prune_resp = client
            .admin_prune(&AdminPruneRequest {
                project: "demo".into(),
                cache_name: Some("x".repeat(400)),
                delete_project: false,
                run_gc: false,
            })
            .await
            .expect("zstd-compressed /admin/prune must succeed");
        assert_eq!(prune_resp.pruned_entries, 0);
        server.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn metered_http_client_counts_every_redirect_hop() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        layr_objects::cost::enable();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let hits_bg = hits.clone();
        tokio::spawn(async move {
            for hop in 0..4u64 {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                hits_bg.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let reply = if hop < 3 {
                    format!("HTTP/1.1 302 Found\r\nLocation: /step/{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", hop + 1)
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string()
                };
                let _ = s.write_all(reply.as_bytes()).await;
            }
        });
        let before = layr_objects::cost::snapshot().get(layr_objects::cost::Cost::NetRequests);
        let client = MeteredHttpClient::default_client().unwrap();
        let resp = client
            .send(layr_objects::cost::net_op::peer::HEALTH, http::Method::GET, &format!("http://{addr}/step/0"), &[], Vec::new())
            .await
            .unwrap();
        assert_eq!(resp.text().await.unwrap(), "ok");
        let after = layr_objects::cost::snapshot().get(layr_objects::cost::Cost::NetRequests);
        assert_eq!(hits.load(std::sync::atomic::Ordering::Relaxed), 4);
        assert!(after - before >= 4, "every redirect hop must increment NetRequests (delta={})", after - before);
    }

    #[test]
    fn s3_push_divergence_amend_rotate_and_lazy_2m_private_and_git_hydration() {
        #[cfg(unix)]
        use layr_objects::{ObjectId, Tree};
        #[cfg(unix)]
        use std::collections::HashSet;
        let (home_a, home_b, home_c) =
            (init_named_home("s3sig-a", "a"), init_named_home("s3sig-b", "b"), init_named_home("s3sig-c", "c"));
        let (s3a_dir, s3b_dir) = (tmp_dir("s3sig-s3a"), tmp_dir("s3sig-s3b"));
        let s3a_url = format!("s3+file://{}", s3a_dir.display());
        let s3b_url = format!("s3+file://{}", s3b_dir.display());
        let pol = |url: String| RemotePolicyConfig {
            url,
            priority: 10,
            caches: CacheSyncPolicy::Never,
            layers: vec!["*".into()],
            peer_id: None,
            auth_token: None,
            sync: SyncMode::Manual,
        };

        let repo_a = Repo::init(&home_a, "p").unwrap();
        let main_a = review_line(&repo_a);
        fs::write(main_a.join("a.txt"), "v1\n").unwrap();
        commit_layer(&repo_a, "main", "c1", Some("main"));
        repo_a.create_private_layer("priv", vec!["sec/**".into()]).unwrap();
        fs::create_dir_all(main_a.join("sec")).unwrap();
        // 2 MiB encrypted private file (triggers CHK1 chunking).
        let big_secret: Vec<u8> = (0usize..(2 << 20)).map(|i| (i.wrapping_mul(31) & 0xff) as u8).collect();
        fs::write(main_a.join("sec/big.bin"), &big_secret).unwrap();
        commit_layer(&repo_a, "main", "p1", Some("priv"));

        let mut cfg_a = GlobalConfig::load_or_init(&home_a).unwrap();
        cfg_a.remotes.insert("s3a".into(), pol(s3a_url.clone()));
        cfg_a.save(&home_a).unwrap();
        sync_push(&repo_a, "s3a", Some(false)).unwrap();

        // 1. Local `snap --amend` on main + push to S3 MUST succeed and advance the remote ref.
        fs::write(main_a.join("a.txt"), "v1-amended\n").unwrap();
        let amended =
            repo_a.commit("main", CommitOptions { message: "c1-amend".into(), amend: true, ..Default::default() }).unwrap();
        let amended_oid = amended[0].oid.clone();
        let r_amend = sync_push(&repo_a, "s3a", Some(false)).unwrap();
        assert_eq!(r_amend.pushed_ref_oids.get("refs/heads/main"), Some(&amended_oid));
        let s3a = S3Store::from_transport(&RemoteTransport::parse(&s3a_url).unwrap(), None).unwrap();
        let meta1 = s3a.get_project_meta("p").unwrap().unwrap();
        assert_eq!(
            meta1.refs.iter().find(|r| r.layer == "main" && r.name == "refs/heads/main").map(|r| r.target_oid.as_str()),
            Some(amended_oid.as_str())
        );

        // 2. Rotate private key + amend private layer + push to S3 MUST advance private ref.
        let mut cfg_c = GlobalConfig::load_or_init(&home_c).unwrap();
        cfg_c.remotes.insert("s3a".into(), pol(s3a_url.clone()));
        cfg_c.remotes.insert("s3b".into(), pol(s3b_url.clone()));
        cfg_c.save(&home_c).unwrap();
        let hdb_a = open_home_peers_db(&home_a).unwrap();
        let rec_c = layr_core::PeerRecord {
            peer_id: cfg_c.peer.id.clone(),
            name: "c".into(),
            pub_sign: cfg_c.peer.sign_public_b64.clone(),
            pub_box: cfg_c.peer.box_public_b64.clone(),
            caps: vec!["read".into(), "write".into(), "layer:priv".into()],
            added_at: layr_core::now_unix(),
        };
        register_peer(&hdb_a, &rec_c).unwrap();
        repo_a.grant_layer_to_peer("priv", &cfg_c.peer.id, &cfg_c.peer.box_public_bytes().unwrap()).unwrap();
        rotate_private_layer_key(&repo_a, "priv").unwrap();
        let p2 = repo_a
            .commit(
                "main",
                CommitOptions { message: "p2-rot".into(), layer: Some("priv".into()), amend: true, ..Default::default() },
            )
            .unwrap();
        let p2_oid = p2[0].oid.clone();
        sync_push(&repo_a, "s3a", Some(false)).unwrap();
        let meta2 = s3a.get_project_meta("p").unwrap().unwrap();
        assert_eq!(
            meta2.refs.iter().find(|r| r.layer == "priv" && r.name.ends_with("/heads/main")).map(|r| r.target_oid.as_str()),
            Some(p2_oid.as_str())
        );

        // 3. Divergent push from another writer MUST fail (never silently preserve old head with exit 0).
        let mut cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        cfg_b.remotes.insert("s3a".into(), pol(s3a_url.clone()));
        cfg_b.save(&home_b).unwrap();
        let repo_b = Repo::init(&home_b, "p").unwrap();
        sync_pull(&repo_b, "s3a", Some(false)).unwrap();
        fs::write(main_a.join("a.txt"), "writer-a\n").unwrap();
        let a_next_oid = commit_layer(&repo_a, "main", "a-next", Some("main"))[0].oid.clone();
        sync_push(&repo_a, "s3a", Some(false)).unwrap();
        let mut b_files = std::collections::BTreeMap::new();
        b_files.insert(
            "a.txt".into(),
            layr_core::FlatFile { mode: 0o644, bytes: b"writer-b\n".to_vec(), symlink: false, mtime: layr_core::now_unix() },
        );
        let b_div = repo_b
            .create_main_commit(
                &b_files,
                vec![layr_objects::GitOid::from_hex(&amended_oid).unwrap()],
                "b-div",
                "b",
                "b@layr.local",
                None,
                None,
            )
            .unwrap();
        repo_b.set_ref("main", "refs/heads/main", &b_div.oid, false).unwrap();
        let err = sync_push(&repo_b, "s3a", Some(false)).unwrap_err();
        assert!(err.to_string().contains("refused"), "divergent S3 push must be refused: {err:#}");
        let meta3 = s3a.get_project_meta("p").unwrap().unwrap();
        assert_eq!(
            meta3.refs.iter().find(|r| r.layer == "main" && r.name == "refs/heads/main").map(|r| r.target_oid.as_str()),
            Some(a_next_oid.as_str())
        );

        // 4. Lazy S3 clone pushing to a second empty S3 remote hydrates BOTH 2 MiB encrypted private
        //    chunks (stored mode 0600 on Unix!) AND Git objects via ReadThroughCascade.
        lazy_clone_project(&home_c, "p", "s3a", Some(&s3a_url), 10).unwrap();
        let mut repo_c = Repo::open(&home_c, "p").unwrap();
        repo_c.pool = repo_c.pool.clone().with_fetcher(Arc::new(ReadThroughCascade::from_repo(&repo_c).unwrap()));
        sync_push(&repo_c, "s3b", Some(false)).unwrap();
        let s3b = S3Store::from_transport(&RemoteTransport::parse(&s3b_url).unwrap(), None).unwrap();
        let meta_b = s3b.get_project_meta("p").unwrap().unwrap();
        assert_eq!(
            meta_b.refs.iter().find(|r| r.layer == "priv" && r.name.ends_with("/heads/main")).map(|r| r.target_oid.as_str()),
            Some(p2_oid.as_str())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p2_id = ObjectId::from_hex(&p2_oid).unwrap();
            let mut priv_blobs = HashSet::new();
            repo_c.pool.collect_blob_closure(&p2_id, &mut priv_blobs).unwrap();
            let p2_commit_tree = meta_b.commits.iter().find(|c| c.oid == p2_oid).unwrap().tree_id.clone();
            let tree_id = ObjectId::from_hex(&p2_commit_tree).unwrap();
            let priv_key = repo_c.layer_keys().unwrap().remove("priv").unwrap();
            let tree_bytes = repo_c.pool.get_private_object(&priv_key, "priv", "tree", &tree_id).unwrap();
            let tree = Tree::decode(&tree_bytes).unwrap();
            let big_id = tree.entries["sec/big.bin"].object_id.unwrap();
            repo_c.pool.collect_blob_closure(&big_id, &mut priv_blobs).unwrap();
            assert!(priv_blobs.len() >= 3, "2 MiB private file must hydrate manifest + multiple chunks");
            for bid in priv_blobs {
                let mode = fs::metadata(repo_c.pool.blob_path(&bid)).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "hydrated private blob {bid} must be 0600, got {mode:o}");
            }
        }
        let _ = fs::remove_dir_all(&s3a_dir);
        let _ = fs::remove_dir_all(&s3b_dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn incomplete_pull_clears_cursor_and_since_ts_filters_last_used_at() {
        use layr_objects::{GitOid, Tree};
        let (srv_home, cli_home) = (init_named_home("cur-s", "srv"), init_named_home("cur-c", "cli"));
        let srv_repo = Repo::init(&srv_home, "demo").unwrap();
        let main_s = review_line(&srv_repo);
        fs::write(main_s.join("f.txt"), "v1\n").unwrap();
        let c1_oid = commit_layer(&srv_repo, "main", "c1", Some("main"))[0].oid.clone();
        // Seed one cache entry with old created_at=100 but recent last_used_at=9_000_000_000.
        let tree_id = srv_repo.pool.put_blob(&Tree::default().encode().unwrap()).unwrap();
        srv_repo
            .db
            .write(|c| {
                c.execute(
                    "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at)
                     VALUES(?1, 'cargo', 'linux', 'x86_64', 'tc1', ?2, 0, 10, 100, 9000000000)",
                    rusqlite::params![c1_oid, tree_id.to_hex()],
                )?;
                Ok(())
            })
            .unwrap();
        let (server, _) = bind_and_pair(&srv_home, &cli_home, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let cli_cfg = GlobalConfig::load_or_init(&cli_home).unwrap();
        let cli_repo = Repo::init(&cli_home, "demo").unwrap();

        // 1. Legacy `since_ts` must filter cache_entries by `last_used_at`, not `created_at`.
        let path_q = "/v2/projects/demo/meta?include_caches=1&since_ts=5000000000";
        let auth = sign_request(&cli_cfg.peer, "GET", path_q, b"").unwrap();
        let http = MeteredHttpClient::default_client().unwrap();
        let resp = http
            .send_test(
                http::Method::GET,
                &format!("{}{path_q}", server.http_url()),
                &[("x-layr-peer", &auth.peer_id), ("x-layr-ts", &auth.ts), ("x-layr-sig", &auth.sig)],
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), http::StatusCode::OK);
        let snap_since: ProjectMetaSnapshot = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
        assert_eq!(snap_since.cache_entries.len(), 1, "since_ts must retain entries with last_used_at >= ts");

        // 2. Clean pull saves cursor; then server adds a commit with a missing git blob -> incomplete pull
        //    must clear the earlier saved cursor so once the blob is restored the next pull fetches it.
        let r1 = sync_pull_if_changed(&cli_repo, "srv", Some(false), None).unwrap();
        assert!(matches!(r1, PullOutcome::Pulled { .. }));
        assert!(negotiate::load_cursor(&cli_repo, "srv", &server.peer_url()).unwrap().is_some());

        fs::write(main_s.join("missing.txt"), "restore-me\n").unwrap();
        let c2 = commit_layer(&srv_repo, "main", "c2", Some("main"));
        let tree_oid = GitOid::from_hex(&c2[0].tree_id).unwrap();
        let (_, tree_raw) = srv_repo.pool.get_git_object(&tree_oid).unwrap();
        let blob_oid = layr_objects::decode_git_tree_with(layr_objects::GitHashAlgo::Sha1, &tree_raw)
            .unwrap()
            .into_iter()
            .find(|e| e.name == "missing.txt")
            .unwrap()
            .oid;
        let blob_path = srv_repo.pool.git_path(&blob_oid);
        let saved_blob = fs::read(&blob_path).unwrap();
        fs::remove_file(&blob_path).unwrap();

        let _ = sync_pull_if_changed(&cli_repo, "srv", Some(false), None);
        assert!(
            negotiate::load_cursor(&cli_repo, "srv", &server.peer_url()).unwrap().is_none(),
            "incomplete pull must invalidate any earlier saved cursor"
        );

        // Restore the missing object on server: next pull MUST fetch it instead of returning 304.
        fs::write(&blob_path, &saved_blob).unwrap();
        let r3 = sync_pull_if_changed(&cli_repo, "srv", Some(false), None).unwrap();
        assert!(matches!(r3, PullOutcome::Pulled { .. }), "pull after restore must not return stale 304");
        assert!(cli_repo.pool.has_git(&blob_oid), "restored blob must be downloaded on retry");

        server.shutdown();
    }

    #[test]
    fn stale_handle_and_concurrent_first_pushes_sha1_vs_sha256_never_mix() {
        use base64::Engine as _;
        use layr_objects::{GitHashAlgo, GitObjKind};
        use std::sync::{Arc, Barrier};

        let seq = std::sync::atomic::AtomicU64::new(0);
        let mk_home = |label: &str| {
            let n = seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("layr2-net-{label}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            p
        };

        let make_push_req = |algo: GitHashAlgo, tag: &str| -> ProjectPushRequest {
            let blob_oid = layr_objects::git_hash_with(algo, GitObjKind::Blob, tag.as_bytes());
            let tree_raw = layr_objects::encode_git_tree(&[layr_objects::GitTreeEntry {
                mode: 0o100644,
                name: "f.txt".into(),
                oid: blob_oid,
            }]);
            let tree_oid = layr_objects::git_hash_with(algo, GitObjKind::Tree, &tree_raw);
            let commit_raw = format!("tree {tree_oid}\nauthor t <t@e> 1 +0000\ncommitter t <t@e> 1 +0000\n\n{tag}\n");
            let commit_oid = layr_objects::git_hash_with(algo, GitObjKind::Commit, commit_raw.as_bytes());
            ProjectPushRequest {
                commits: vec![protocol::WireCommitRecord {
                    oid: commit_oid.to_hex(),
                    layer: "main".into(),
                    change_id: format!("chg-{tag}"),
                    parents: vec![],
                    tree_id: tree_oid.to_hex(),
                    on_base: None,
                    author: "t <t@e>".into(),
                    message_blob_b64: base64::engine::general_purpose::STANDARD.encode(tag.as_bytes()),
                    has_conflicts: false,
                    conflict_paths: vec![],
                    timestamp: 1,
                    raw_git_b64: Some(base64::engine::general_purpose::STANDARD.encode(commit_raw.as_bytes())),
                }],
                refs: vec![layr_core::RefRecord {
                    layer: "main".into(),
                    name: "refs/heads/main".into(),
                    target_oid: commit_oid.to_hex(),
                    immutable: false,
                    updated_at: 1,
                }],
                git_hash_algo: (algo == GitHashAlgo::Sha256).then(|| "sha256".into()),
                ..Default::default()
            }
        };

        let assert_unmixed = |home: &std::path::Path, proj: &str| {
            let check = Repo::open(home, proj).unwrap();
            let algo = check.git_hash_algo();
            let expected_len = algo.hex_len();
            let snap = protocol::read_project_meta_snapshot(&check, None, false).unwrap();
            assert!(!snap.commits.is_empty(), "winner must have stored a commit");
            assert!(
                snap.commits.iter().all(|c| c.oid.len() == expected_len && c.tree_id.len() == expected_len),
                "mixed commit lengths in {proj}: algo={algo}, commits={:?}",
                snap.commits.iter().map(|c| &c.oid).collect::<Vec<_>>()
            );
            assert!(
                snap.refs.iter().all(|r| r.target_oid.len() == expected_len),
                "mixed ref lengths in {proj}: algo={algo}, refs={:?}",
                snap.refs.iter().map(|r| &r.target_oid).collect::<Vec<_>>()
            );
            let mut vis = std::collections::BTreeMap::new();
            for l in &snap.layers {
                vis.insert(l.name.clone(), l.visibility.clone());
            }
            let inferred =
                remote::infer_and_validate_git_algo(snap.git_hash_algo.as_deref(), &vis, &snap.commits, &snap.refs, None)
                    .expect("exported snapshot must never contain mixed hash algorithms");
            assert_eq!(inferred, Some(algo));
        };

        // 1. Stale handle opened before SHA-256 switch must refuse both peer push and local commit/ref writes.
        let stale_home = mk_home("stale-handle-256");
        let _init = Repo::init(&stale_home, "demo").unwrap();
        let h_stale = Repo::open(&stale_home, "demo").unwrap();
        let h_stale_local = Repo::open(&stale_home, "demo").unwrap();
        let h_stale_ref = Repo::open(&stale_home, "demo").unwrap();
        let h_256 = Repo::open(&stale_home, "demo").unwrap();
        assert_eq!(h_stale.git_hash_algo(), GitHashAlgo::Sha1);
        assert_eq!(h_stale_local.git_hash_algo(), GitHashAlgo::Sha1);

        let req256 = make_push_req(GitHashAlgo::Sha256, "first-256");
        let req1 = make_push_req(GitHashAlgo::Sha1, "late-sha1");
        protocol::apply_project_meta_opts(&h_256, &req256, None, "push256", true, true).unwrap();
        let stale_err = protocol::apply_project_meta_opts(&h_stale, &req1, None, "push1", true, true);
        assert!(stale_err.is_err(), "stale SHA-1 handle must reject push after SHA-256 switch");
        assert!(
            h_stale_local
                .create_main_commit(&std::collections::BTreeMap::new(), vec![], "stale local", "t", "t@e", None, Some(2))
                .is_err(),
            "stale SHA-1 handle must reject local commit after SHA-256 switch"
        );
        assert!(
            h_stale_ref.set_ref("main", "refs/tags/stale", &req1.commits[0].oid, false).is_err(),
            "stale SHA-1 handle must reject ref write after SHA-256 switch"
        );
        assert_unmixed(&stale_home, "demo");
        let _ = fs::remove_dir_all(&stale_home);

        // 2. Forced overlapping concurrent first pushes (SHA-1 vs SHA-256) across 40 rounds.
        for round in 0..40 {
            let home = mk_home(&format!("race-256-{round}"));
            let _init = Repo::init(&home, "race").unwrap();
            let h1 = Repo::open(&home, "race").unwrap();
            let h2 = Repo::open(&home, "race").unwrap();
            let req_a = make_push_req(GitHashAlgo::Sha1, &format!("r{round}-sha1"));
            let req_b = make_push_req(GitHashAlgo::Sha256, &format!("r{round}-sha256"));
            let barrier = Arc::new(Barrier::new(2));
            let b1 = barrier.clone();
            let t1 = std::thread::spawn(move || {
                b1.wait();
                protocol::apply_project_meta_opts(&h1, &req_a, None, "t1", true, true).is_ok()
            });
            let t2 = std::thread::spawn(move || {
                barrier.wait();
                protocol::apply_project_meta_opts(&h2, &req_b, None, "t2", true, true).is_ok()
            });
            let (ok1, ok2) = (t1.join().unwrap(), t2.join().unwrap());
            assert_eq!(
                usize::from(ok1) + usize::from(ok2),
                1,
                "round {round}: exactly one concurrent first push must win (ok1={ok1}, ok2={ok2})"
            );
            assert_unmixed(&home, "race");
            let _ = fs::remove_dir_all(&home);
        }
    }

    #[test]
    fn apply_project_meta_rejects_forged_git_commit_conflict_markers_and_bad_layer_fields() {
        use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
        use layr_core::{LayerRecord, LayerVisibility};
        let home = std::env::temp_dir().join(format!("layr-net-meta-harden-{}", rand::random::<u64>()));
        let _ = fs::remove_dir_all(&home);
        let repo = Repo::init(&home, "demo").unwrap();

        // 1. Forged WireCommitRecord parents/tree mismatch against real Git commit is rejected.
        let empty_tree = repo.pool.put_git_object(GitObjKind::Tree, b"").unwrap();
        let raw_commit = layr_objects::encode_git_commit(&layr_objects::GitCommitData {
            tree: empty_tree,
            parents: vec![],
            author_name: "t".into(),
            author_email: "t@e".into(),
            timestamp: 100,
            tz_offset: "+0000".into(),
            change_id: None,
            message: "clean\n".into(),
        });
        let real_oid = repo.pool.put_git_object(GitObjKind::Commit, &raw_commit).unwrap();
        let forged_req = ProjectPushRequest {
            commits: vec![WireCommitRecord {
                oid: real_oid.to_hex(),
                layer: "main".into(),
                change_id: "chg1".into(),
                parents: vec!["1111111111111111111111111111111111111111".into()],
                tree_id: empty_tree.to_hex(),
                on_base: None,
                author: "t <t@e>".into(),
                message_blob_b64: B64.encode(b"clean\n"),
                has_conflicts: false,
                conflict_paths: vec![],
                timestamp: 100,
                raw_git_b64: Some(B64.encode(&raw_commit)),
            }],
            ..Default::default()
        };
        assert!(protocol::apply_project_meta_checked(&repo, &forged_req, None, "test").is_err());

        // 2. Protected ref rejects commit with conflict markers in tree even when wire has_conflicts == false.
        repo.protect_ref("refs/heads/main", vec![], false).unwrap();
        let bad_blob = repo.pool.put_git_object(GitObjKind::Blob, b"<<<<<<< ours\na\n=======\nb\n>>>>>>> theirs\n").unwrap();
        let bad_tree = repo
            .pool
            .put_git_object(
                GitObjKind::Tree,
                &layr_objects::encode_git_tree(&[layr_objects::GitTreeEntry {
                    mode: 0o100644,
                    name: "f.txt".into(),
                    oid: bad_blob,
                }]),
            )
            .unwrap();
        let bad_raw = layr_objects::encode_git_commit(&layr_objects::GitCommitData {
            tree: bad_tree,
            parents: vec![],
            author_name: "t".into(),
            author_email: "t@e".into(),
            timestamp: 101,
            tz_offset: "+0000".into(),
            change_id: None,
            message: "spoofed clean\n".into(),
        });
        let bad_oid = repo.pool.put_git_object(GitObjKind::Commit, &bad_raw).unwrap();
        let spoof_req = ProjectPushRequest {
            commits: vec![WireCommitRecord {
                oid: bad_oid.to_hex(),
                layer: "main".into(),
                change_id: "chg2".into(),
                parents: vec![],
                tree_id: bad_tree.to_hex(),
                on_base: None,
                author: "t <t@e>".into(),
                message_blob_b64: B64.encode(b"spoofed clean\n"),
                has_conflicts: false,
                conflict_paths: vec![],
                timestamp: 101,
                raw_git_b64: Some(B64.encode(&bad_raw)),
            }],
            refs: vec![layr_core::RefRecord {
                layer: "main".into(),
                name: "refs/heads/main".into(),
                target_oid: bad_oid.to_hex(),
                immutable: false,
                updated_at: 101,
            }],
            ..Default::default()
        };
        assert!(protocol::apply_project_meta_checked(&repo, &spoof_req, None, "test").is_err());

        // 3. NUL in layer path and invalid key_id are rejected.
        for bad_layer in [
            LayerRecord {
                name: "sec".into(),
                visibility: LayerVisibility::Private,
                key_id: Some("0123456789abcdef".into()),
                wrapped_keys: vec![],
                paths: vec!["sec\0/**".into()],
                remote_url: None,
                created_at: 1,
            },
            LayerRecord {
                name: "sec".into(),
                visibility: LayerVisibility::Private,
                key_id: Some("bad:kid".into()),
                wrapped_keys: vec![],
                paths: vec!["sec/**".into()],
                remote_url: None,
                created_at: 1,
            },
        ] {
            let req = ProjectPushRequest { layers: vec![bad_layer], ..Default::default() };
            assert!(protocol::apply_project_meta_checked(&repo, &req, None, "test").is_err());
        }

        let _ = fs::remove_dir_all(&home);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pull_reconciles_mirror_refs_safely_preserving_local_native_and_oplog() {
        let (hub_h, peer_h) = (init_named_home("rec-hub", "hub"), init_named_home("rec-peer", "peer"));
        let hub = Repo::init(&hub_h, "demo").unwrap();
        let m_hub = review_line(&hub);
        fs::write(m_hub.join("base.txt"), "base\n").unwrap();
        let c0 = commit_layer(&hub, "main", "base", None)[0].oid.clone();

        // Create branches on hub: deleted, rewritten, owned, protected, D/F topic, and one matching a pre-existing local branch.
        for b in ["feat-del", "feat-rew", "feat-own", "feat-prot", "feat-native", "topic", "preexist"] {
            let l = hub.line_new(b, Some(&c0), None).unwrap();
            fs::write(Path::new(&l.path).join(format!("{b}.txt")), "v1\n").unwrap();
            commit_layer(&hub, b, &format!("{b} v1"), None);
        }
        let c1_rew = hub.get_ref("main", "refs/heads/feat-rew").unwrap().unwrap().target_oid;
        let c1_own = hub.get_ref("main", "refs/heads/feat-own").unwrap().unwrap().target_oid;
        let c1_prot = hub.get_ref("main", "refs/heads/feat-prot").unwrap().unwrap().target_oid;
        let c1_pre = hub.get_ref("main", "refs/heads/preexist").unwrap().unwrap().target_oid;

        let (srv, _) = bind_and_pair(&hub_h, &peer_h, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let peer = Repo::init(&peer_h, "demo").unwrap();
        // Pre-create `preexist` locally BEFORE first pull (must NOT become hub-owned mirror even if OID matches).
        sync_fetch(&peer, "hub", Some(false)).unwrap();
        peer.set_ref("main", "refs/heads/preexist", &c1_pre, false).unwrap();
        // Seed an unrelated native Git tracking ref in common.git.
        let status = std::process::Command::new("git")
            .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/remotes/upstream/feature", &c0])
            .status()
            .unwrap();
        assert!(status.success());

        // First real pull creates mirror refs for hub's branches (except preexist which already existed locally).
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert!(peer.get_ref("main", "refs/heads/feat-del").unwrap().is_some());
        assert_eq!(peer.get_ref("main", "refs/heads/feat-rew").unwrap().unwrap().target_oid, c1_rew);

        // On peer: own feat-own, protect feat-prot, create local-only, and natively move feat-native in common.git.
        peer.delete_ref("main", "refs/heads/feat-own").unwrap();
        peer.line_new("feat-own", Some(&c1_own), None).unwrap();
        peer.protect_ref("refs/heads/feat-prot", vec!["fast".into()], false).unwrap();
        peer.set_ref("main", "refs/heads/local-only", &c0, false).unwrap();
        let nat = std::process::Command::new("git")
            .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/heads/feat-native", &c0])
            .status()
            .unwrap();
        assert!(nat.success());

        // Interleave a fetch-only pull to confirm saved mirror tracking survives fetch-only.
        sync_fetch(&peer, "hub", Some(false)).unwrap();

        // On hub: delete feat-del, feat-prot, preexist, topic; create topic/child (D/F transition); amend feat-rew, feat-own, feat-native.
        for b in ["feat-del", "feat-prot", "preexist", "topic"] {
            hub.line_delete(b, true).unwrap();
        }
        let tc = hub.line_new("topic-child-src", Some(&c0), None).unwrap();
        fs::write(Path::new(&tc.path).join("tc.txt"), "child\n").unwrap();
        let c_tc = commit_layer(&hub, "topic-child-src", "topic child", None)[0].oid.clone();
        hub.line_delete("topic-child-src", true).unwrap();
        hub.set_ref("main", "refs/heads/topic/child", &c_tc, false).unwrap();
        fs::write(Path::new(&hub.get_line("feat-rew").unwrap().unwrap().path).join("feat-rew.txt"), "v2\n").unwrap();
        let c2_rew =
            hub.commit("feat-rew", CommitOptions { message: "rew v2".into(), amend: true, ..Default::default() }).unwrap()[0]
                .oid
                .clone();
        fs::write(Path::new(&hub.get_line("feat-own").unwrap().unwrap().path).join("feat-own.txt"), "v2\n").unwrap();
        let _c2_own =
            hub.commit("feat-own", CommitOptions { message: "own v2".into(), amend: true, ..Default::default() }).unwrap()[0]
                .oid
                .clone();
        fs::write(Path::new(&hub.get_line("feat-native").unwrap().unwrap().path).join("feat-native.txt"), "v2\n").unwrap();
        let _c2_nat =
            hub.commit("feat-native", CommitOptions { message: "nat v2".into(), amend: true, ..Default::default() }).unwrap()[0]
                .oid
                .clone();

        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert!(peer.get_ref("main", "refs/heads/feat-del").unwrap().is_none(), "vanished mirror ref must be pruned");
        assert!(peer.get_ref("main", "refs/heads/topic").unwrap().is_none(), "D/F replaced topic must be pruned");
        assert_eq!(peer.get_ref("main", "refs/heads/topic/child").unwrap().unwrap().target_oid, c_tc);
        assert_eq!(peer.get_ref("main", "refs/heads/feat-rew").unwrap().unwrap().target_oid, c2_rew);
        assert_eq!(peer.get_ref("main", "refs/heads/feat-own").unwrap().unwrap().target_oid, c1_own);
        assert_eq!(peer.get_ref("main", "refs/heads/feat-prot").unwrap().unwrap().target_oid, c1_prot);
        assert_eq!(
            peer.get_ref("main", "refs/heads/preexist").unwrap().unwrap().target_oid,
            c1_pre,
            "pre-existing local ref must survive"
        );
        assert_eq!(peer.get_ref("main", "refs/heads/local-only").unwrap().unwrap().target_oid, c0);

        // Native Git checks: feat-native preserved at c0, unrelated upstream/feature preserved, topic/child published.
        let git_rev = |r: &str| {
            String::from_utf8(
                std::process::Command::new("git")
                    .args(["--git-dir", &peer.common_git().to_string_lossy(), "rev-parse", "--verify", r])
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap()
            .trim()
            .to_string()
        };
        assert_eq!(git_rev("refs/heads/feat-native"), c0, "native Git divergence must not be overwritten");
        assert_eq!(git_rev("refs/remotes/upstream/feature"), c0, "unrelated tracking ref must stay intact");
        assert_eq!(git_rev("refs/heads/topic/child"), c_tc, "D/F replacement must publish in common.git");

        // op_log must record the reconciliation so a local commit followed by undo works cleanly!
        let (last_kind, last_sum): (String, String) = peer
            .db
            .read(|c| {
                Ok(c.query_row("SELECT kind, summary FROM op_log ORDER BY seq DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?)))?)
            })
            .unwrap();
        assert_eq!(last_kind, "sync");
        assert!(last_sum.contains("deleted"), "sync op_log must record deletions: {last_sum}");
        let l_after = peer.line_new("after-sync", Some(&c0), None).unwrap();
        fs::write(Path::new(&l_after.path).join("after_sync.txt"), "ok\n").unwrap();
        let _ = commit_layer(&peer, "after-sync", "after sync", None);
        peer.undo().expect("undo after reconciled sync must not fail with refs diverged");
        peer.line_delete("after-sync", true).unwrap();

        // Delete feat-own on peer and run an ORDINARY push: pruned feat-del must NOT resurrect on hub!
        peer.line_delete("feat-own", true).unwrap();
        sync_push(&peer, "hub", Some(false)).unwrap();
        assert!(hub.get_ref("main", "refs/heads/feat-del").unwrap().is_none(), "ordinary push must not resurrect pruned mirror");

        // Sign-off regressions:
        // (a) Locally deleted+recreated branch at same OID loses mirror ownership and survives remote deletion.
        hub.set_ref("main", "refs/heads/recreated", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        peer.delete_ref("main", "refs/heads/recreated").unwrap();
        peer.set_ref("main", "refs/heads/recreated", &c0, false).unwrap();
        hub.delete_ref("main", "refs/heads/recreated").unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(peer.get_ref("main", "refs/heads/recreated").unwrap().unwrap().target_oid, c0);

        // (b) Pre-existing native Git branch with matching OID is never overwritten on fast-forward or deleted on remote delete.
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/heads/native-pre", &c0])
                .status()
                .unwrap()
                .success()
        );
        hub.set_ref("main", "refs/heads/native-pre", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        hub.set_ref("main", "refs/heads/native-pre", &c2_rew, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/native-pre"), c0, "pre-existing native Git ref must not be overwritten on FF");
        hub.delete_ref("main", "refs/heads/native-pre").unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/native-pre"), c0, "pre-existing native Git ref must not be deleted");

        // (b2) Independently advanced native Git branch stays preserved after remote catches up and then deletes it.
        hub.set_ref("main", "refs/heads/nat-adv", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/heads/nat-adv", &c2_rew])
                .status()
                .unwrap()
                .success()
        );
        hub.set_ref("main", "refs/heads/nat-adv", &c2_rew, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        hub.delete_ref("main", "refs/heads/nat-adv").unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/nat-adv"), c2_rew, "independently advanced native Git ref must survive catch-up+delete");

        // (b3) Linked Git worktree branch advanced independently stays preserved after remote catch-up, worktree removal, and delete.
        hub.set_ref("main", "refs/heads/wt-nat", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        let wt_dir = peer_h.join("native-wt");
        assert!(
            std::process::Command::new("git")
                .args(
                    ["--git-dir", &peer.common_git().to_string_lossy(), "worktree", "add", &wt_dir.to_string_lossy(), "wt-nat",]
                )
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/heads/wt-nat", &c2_rew])
                .status()
                .unwrap()
                .success()
        );
        // Full refresh before pull must NOT claim the unverified native commit `c2_rew` as pending.
        peer.refresh_line_git("main").unwrap();
        hub.set_ref("main", "refs/heads/wt-nat", &c2_rew, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert!(
            std::process::Command::new("git")
                .args([
                    "--git-dir",
                    &peer.common_git().to_string_lossy(),
                    "worktree",
                    "remove",
                    "--force",
                    &wt_dir.to_string_lossy(),
                ])
                .status()
                .unwrap()
                .success()
        );
        hub.delete_ref("main", "refs/heads/wt-nat").unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/wt-nat"), c2_rew, "native linked worktree branch must survive catch-up+removal+delete");

        // (b4) Protected native branch stays preserved across `layr undo` and a second remote alias.
        let l_undo = peer.line_new("u-line", Some(&c0), None).unwrap();
        fs::write(Path::new(&l_undo.path).join("undo_me.txt"), "u\n").unwrap();
        let _ = commit_layer(&peer, &l_undo.name, "unrelated commit to undo", None);
        peer.undo().unwrap();
        peer.line_delete(&l_undo.name, true).unwrap();
        assert_eq!(git_rev("refs/heads/native-pre"), c0, "undo must not overwrite protected native Git ref");
        assert_eq!(git_rev("refs/heads/wt-nat"), c2_rew, "undo must not overwrite native worktree ref");
        let mut pcfg = GlobalConfig::load_or_init(&peer_h).unwrap();
        let hub_pol = pcfg.remotes["hub"].clone();
        pcfg.remotes.insert("hub2".into(), hub_pol);
        pcfg.save(&peer_h).unwrap();
        hub.set_ref("main", "refs/heads/native-pre", &c0, false).unwrap();
        sync_pull(&peer, "hub2", Some(false)).unwrap();
        hub.set_ref("main", "refs/heads/native-pre", &c2_rew, false).unwrap();
        sync_pull(&peer, "hub2", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/native-pre"), c0, "second remote alias must honor project-wide native Git ownership");

        // (b5) Linked worktree pending repair coordinates across remote aliases (both diverged and untouched).
        hub.set_ref("main", "refs/heads/wt-div", &c0, false).unwrap();
        hub.set_ref("main", "refs/heads/wt-clean", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        let wt_div = peer_h.join("wt-div");
        let wt_clean = peer_h.join("wt-clean");
        for (br, dir) in [("wt-div", &wt_div), ("wt-clean", &wt_clean)] {
            assert!(
                std::process::Command::new("git")
                    .args(["--git-dir", &peer.common_git().to_string_lossy(), "worktree", "add", &dir.to_string_lossy(), br,])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        fs::write(m_hub.join("wt2.txt"), "2\n").unwrap();
        let c_wt2 = commit_layer(&hub, "main", "wt2", None)[0].oid.clone();
        hub.set_ref("main", "refs/heads/wt-div", &c_wt2, false).unwrap();
        hub.set_ref("main", "refs/heads/wt-clean", &c_wt2, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        // Independently advance wt-div to c_wt2 (leaving wt-clean untouched at c0), advance remote to c_wt3, pull via hub2.
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/heads/wt-div", &c_wt2])
                .status()
                .unwrap()
                .success()
        );
        fs::write(m_hub.join("wt3.txt"), "3\n").unwrap();
        let c_wt3 = commit_layer(&hub, "main", "wt3", None)[0].oid.clone();
        hub.set_ref("main", "refs/heads/wt-div", &c_wt3, false).unwrap();
        hub.set_ref("main", "refs/heads/wt-clean", &c_wt3, false).unwrap();
        // Full Git refresh (`all == true`) while linked worktrees are mounted must preserve both
        // diverged native detection AND untouched pending repairs!
        peer.refresh_line_git("main").unwrap();
        sync_pull(&peer, "hub2", Some(false)).unwrap();
        for dir in [&wt_div, &wt_clean] {
            assert!(
                std::process::Command::new("git")
                    .args([
                        "--git-dir",
                        &peer.common_git().to_string_lossy(),
                        "worktree",
                        "remove",
                        "--force",
                        &dir.to_string_lossy(),
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        sync_pull(&peer, "hub2", Some(false)).unwrap();
        assert_eq!(
            git_rev("refs/heads/wt-div"),
            c_wt2,
            "independently advanced worktree branch must stay protected across aliases"
        );
        assert_eq!(git_rev("refs/heads/wt-clean"), c_wt3, "untouched worktree mirror must publish once worktree is removed");

        // (b6) Unrelated undo neither corrupts pending repairs nor overwrites an independently advanced mirror.
        hub.set_ref("main", "refs/heads/pend-undo", &c0, false).unwrap();
        hub.set_ref("main", "refs/heads/adv-undo", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        let lock_pu = peer.common_git().join("refs/heads/pend-undo.lock");
        fs::write(&lock_pu, "").unwrap();
        hub.set_ref("main", "refs/heads/pend-undo", &c_wt2, false).unwrap();
        assert!(sync_pull(&peer, "hub", Some(false)).is_err());
        fs::remove_file(&lock_pu).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/heads/adv-undo", &c_wt2])
                .status()
                .unwrap()
                .success()
        );
        let lu2 = peer.line_new("u-line2", Some(&c0), None).unwrap();
        fs::write(Path::new(&lu2.path).join("u2.txt"), "u2\n").unwrap();
        let _ = commit_layer(&peer, &lu2.name, "u2", None);
        peer.undo().unwrap();
        peer.line_delete(&lu2.name, true).unwrap();
        assert_eq!(git_rev("refs/heads/adv-undo"), c_wt2, "unrelated undo must not overwrite independently advanced mirror");
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/pend-undo"), c_wt2);
        hub.set_ref("main", "refs/heads/pend-undo", &c_wt3, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/pend-undo"), c_wt3, "pending repair must stay owned after unrelated undo");

        // (b7) Untouched linked-worktree mirror survives `set_ref` + `undo`, then publishes after worktree removal;
        // non-branch CAS mismatches and pre-existing native tags never leave stuck pending entries.
        hub.set_ref("main", "refs/heads/wt-undo", &c0, false).unwrap();
        hub.set_ref("main", "refs/remotes/upstream/track", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        let wt_u = peer_h.join("wt-undo");
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "worktree", "add", &wt_u.to_string_lossy(), "wt-undo",])
                .status()
                .unwrap()
                .success()
        );
        peer.set_ref("main", "refs/heads/wt-undo", &c_wt2, false).unwrap();
        peer.undo().unwrap();
        assert!(
            std::process::Command::new("git")
                .args([
                    "--git-dir",
                    &peer.common_git().to_string_lossy(),
                    "worktree",
                    "remove",
                    "--force",
                    &wt_u.to_string_lossy(),
                ])
                .status()
                .unwrap()
                .success()
        );
        hub.set_ref("main", "refs/heads/wt-undo", &c_wt3, false).unwrap();
        // Diverge tracking ref and pre-create matching native tag: neither may leave pending state stuck.
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/remotes/upstream/track", &c_wt2])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/tags/pre-tag", &c0])
                .status()
                .unwrap()
                .success()
        );
        hub.set_ref("main", "refs/remotes/upstream/track", &c_wt3, false).unwrap();
        hub.set_ref("main", "refs/tags/pre-tag", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/wt-undo"), c_wt3, "untouched worktree mirror must not be marked native by set_ref+undo");
        assert!(!peer.has_pending_git_refs().unwrap(), "non-branch CAS mismatches and pre-existing tags must not stick pending");
        // Retargeting the remote mutable tag must NOT overwrite the pre-existing native tag.
        hub.set_ref("main", "refs/tags/pre-tag", &c_wt3, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/tags/pre-tag"), c0, "pre-existing native tag must survive remote retarget");
        assert!(!peer.has_pending_git_refs().unwrap());
        // Transient lock during local `set_ref` must queue pending repair so the next `set_ref` publishes cleanly.
        peer.set_ref("main", "refs/heads/lock-set", &c0, false).unwrap();
        assert_eq!(git_rev("refs/heads/lock-set"), c0);
        let lock_ls = peer.common_git().join("refs/heads/lock-set.lock");
        fs::write(&lock_ls, "").unwrap();
        peer.set_ref("main", "refs/heads/lock-set", &c_wt2, false).unwrap();
        fs::remove_file(&lock_ls).unwrap();
        peer.set_ref("main", "refs/heads/lock-set", &c_wt3, false).unwrap();
        assert_eq!(git_rev("refs/heads/lock-set"), c_wt3, "transient lock on set_ref must not permanently disable publication");

        // (b8) Initial `set_ref` under `.lock`, refresh after worktree removal & tag divergence, and absent-prune retry.
        let lock_init = peer.common_git().join("refs/heads/init-lock.lock");
        fs::write(&lock_init, "").unwrap();
        peer.set_ref("main", "refs/heads/init-lock", &c0, false).unwrap();
        fs::remove_file(&lock_init).unwrap();
        peer.set_ref("main", "refs/heads/init-lock", &c_wt2, false).unwrap();
        assert_eq!(git_rev("refs/heads/init-lock"), c_wt2, "initial set_ref under lock must recover on next set_ref");

        // Full refresh after worktree removal or native tag move must preserve the native commit (never reset to SQLite OID).
        hub.set_ref("main", "refs/heads/wt-ref2", &c0, false).unwrap();
        hub.set_ref("main", "refs/tags/div-tag", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        let wt_r2 = peer_h.join("wt-ref2");
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "worktree", "add", &wt_r2.to_string_lossy(), "wt-ref2"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/heads/wt-ref2", &c_wt2])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/tags/div-tag", &c_wt2])
                .status()
                .unwrap()
                .success()
        );
        peer.refresh_line_git("main").unwrap();
        assert!(
            std::process::Command::new("git")
                .args([
                    "--git-dir",
                    &peer.common_git().to_string_lossy(),
                    "worktree",
                    "remove",
                    "--force",
                    &wt_r2.to_string_lossy()
                ])
                .status()
                .unwrap()
                .success()
        );
        peer.refresh_line_git("main").unwrap();
        assert_eq!(git_rev("refs/heads/wt-ref2"), c_wt2, "refresh after worktree removal must preserve native branch");
        assert_eq!(git_rev("refs/tags/div-tag"), c_wt2, "refresh must preserve diverged native tag");
        hub.set_ref("main", "refs/heads/wt-ref2", &c_wt2, false).unwrap();
        hub.set_ref("main", "refs/tags/div-tag", &c_wt3, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        hub.delete_ref("main", "refs/heads/wt-ref2").unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/wt-ref2"), c_wt2, "preserved native branch must survive catch-up+delete");
        assert_eq!(git_rev("refs/tags/div-tag"), c_wt2, "preserved native tag must survive remote retarget");

        // Already-absent mirrored branch deleted remotely (including checked out in a linked worktree or under a checked-out
        // parent) must clear pending deletion immediately so a recreated native branch is never deleted on retry.
        hub.set_ref("main", "refs/heads/abs-del", &c0, false).unwrap();
        hub.set_ref("main", "refs/heads/abs-wt", &c0, false).unwrap();
        hub.set_ref("main", "refs/heads/abs-blk", &c0, false).unwrap();
        hub.set_ref("main", "refs/heads/co-par/child", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        let wt_abs = peer_h.join("wt-abs");
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "worktree", "add", &wt_abs.to_string_lossy(), "abs-wt"])
                .status()
                .unwrap()
                .success()
        );
        for d in ["refs/heads/abs-del", "refs/heads/abs-wt", "refs/heads/co-par/child"] {
            assert!(
                std::process::Command::new("git")
                    .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "-d", d])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let wt_par = peer_h.join("wt-co-par");
        assert!(
            std::process::Command::new("git")
                .args([
                    "--git-dir",
                    &peer.common_git().to_string_lossy(),
                    "worktree",
                    "add",
                    "-b",
                    "co-par",
                    &wt_par.to_string_lossy(),
                    &c0,
                ])
                .status()
                .unwrap()
                .success()
        );
        let lock_ab = peer.common_git().join("refs/heads/abs-blk.lock");
        fs::write(&lock_ab, "").unwrap();
        for d in ["refs/heads/abs-del", "refs/heads/abs-wt", "refs/heads/co-par/child"] {
            hub.delete_ref("main", d).unwrap();
        }
        hub.set_ref("main", "refs/heads/abs-blk", &c_wt2, false).unwrap();
        assert!(sync_pull(&peer, "hub", Some(false)).is_err());
        for wt in [&wt_abs, &wt_par] {
            assert!(
                std::process::Command::new("git")
                    .args([
                        "--git-dir",
                        &peer.common_git().to_string_lossy(),
                        "worktree",
                        "remove",
                        "--force",
                        &wt.to_string_lossy()
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "-d", "refs/heads/co-par"])
                .status()
                .unwrap()
                .success()
        );
        for r in ["refs/heads/abs-del", "refs/heads/abs-wt", "refs/heads/co-par/child"] {
            assert!(
                std::process::Command::new("git")
                    .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", r, &c0])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        fs::remove_file(&lock_ab).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        for r in ["refs/heads/abs-del", "refs/heads/abs-wt", "refs/heads/co-par/child"] {
            assert_eq!(git_rev(r), c0, "retry must not delete recreated native branch {r}");
        }
        assert_eq!(git_rev("refs/heads/abs-blk"), c_wt2);

        // Deferred initial `set_ref` blocked by native D/F conflict must publish once conflict is removed.
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/heads/df-nat", &c0])
                .status()
                .unwrap()
                .success()
        );
        peer.set_ref("main", "refs/heads/df-nat/child", &c_wt2, false).unwrap();
        assert!(git_rev("refs/heads/df-nat/child").is_empty());
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "-d", "refs/heads/df-nat"])
                .status()
                .unwrap()
                .success()
        );
        peer.refresh_line_git("main").unwrap();
        assert_eq!(git_rev("refs/heads/df-nat/child"), c_wt2, "deferred initial set_ref must publish on refresh");

        // (c) Native Git deletion is respected on full refresh and when remote advances.
        hub.set_ref("main", "refs/heads/nat-del", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "-d", "refs/heads/nat-del"])
                .status()
                .unwrap()
                .success()
        );
        peer.refresh_line_git("main").unwrap();
        assert!(git_rev("refs/heads/nat-del").is_empty(), "refresh must not resurrect natively deleted branch");
        hub.set_ref("main", "refs/heads/nat-del", &c2_rew, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert!(git_rev("refs/heads/nat-del").is_empty(), "independent native Git deletion must not be recreated");

        // (d) Single D/F-conflicting Git ref (`fix` vs `fix/foo`) skips ONLY the conflicting ref and still advances `main` + other refs.
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/heads/fix", &c0])
                .status()
                .unwrap()
                .success()
        );
        hub.set_ref("main", "refs/heads/fix/foo", &c0, false).unwrap();
        fs::write(m_hub.join("df_advance.txt"), "ok\n").unwrap();
        let c_df = commit_layer(&hub, "main", "advance main despite df", None)[0].oid.clone();
        hub.set_ref("main", "refs/heads/other-ok", &c_df, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).expect("D/F conflict on one ref must not break pull");
        assert_eq!(peer.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid, c_df, "main ref must advance");
        assert_eq!(git_rev("refs/heads/other-ok"), c_df, "non-conflicting Git ref must still publish");
        assert_eq!(git_rev("refs/heads/fix"), c0, "local fix must be preserved");
        // Removing local `fix` allows the queued pending `fix/foo` to publish on next pull.
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "-d", "refs/heads/fix"])
                .status()
                .unwrap()
                .success()
        );
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/fix/foo"), c0, "pending D/F ref must publish once conflict clears");

        // (d2) Checked-out line D/F conflict queues pending repair and publishes once the line closes.
        let l_df = peer.line_new("df-co", Some(&c0), None).unwrap();
        hub.set_ref("main", "refs/heads/df-co/sub", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert!(git_rev("refs/heads/df-co/sub").is_empty());
        peer.line_delete(&l_df.name, true).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/df-co/sub"), c0, "checked-out D/F child must publish after line closes");

        // (f) Pending Git repair after lock failure handles update->delete and delete->recreate (same & new OID).
        hub.set_ref("main", "refs/heads/pend-u2d", &c0, false).unwrap();
        hub.set_ref("main", "refs/heads/pend-d2r", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/pend-u2d"), c0);
        assert_eq!(git_rev("refs/heads/pend-d2r"), c0);
        let lock_u2d = peer.common_git().join("refs/heads/pend-u2d.lock");
        let lock_d2r = peer.common_git().join("refs/heads/pend-d2r.lock");
        fs::write(&lock_u2d, "").unwrap();
        fs::write(&lock_d2r, "").unwrap();
        hub.set_ref("main", "refs/heads/pend-u2d", &c2_rew, false).unwrap();
        hub.delete_ref("main", "refs/heads/pend-d2r").unwrap();
        assert!(sync_pull(&peer, "hub", Some(false)).is_err(), "lock failure must surface and queue pending_git");
        fs::remove_file(&lock_u2d).unwrap();
        fs::remove_file(&lock_d2r).unwrap();
        hub.delete_ref("main", "refs/heads/pend-u2d").unwrap();
        hub.set_ref("main", "refs/heads/pend-d2r", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert!(git_rev("refs/heads/pend-u2d").is_empty(), "pending update->delete must remove Git ref");
        assert_eq!(git_rev("refs/heads/pend-d2r"), c0, "pending delete->recreate matching OID must keep ref");
        // Recreated `pend-d2r` must retain mirror ownership so subsequent remote delete cleans it up!
        hub.delete_ref("main", "refs/heads/pend-d2r").unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert!(git_rev("refs/heads/pend-d2r").is_empty(), "recreated ref after lock failure must remain owned mirror");

        // (f2) Partial D/F publication (delete phase 1 succeeds, create phase 2 fails on lock) drops completed delete from pending_git.
        hub.set_ref("main", "refs/heads/df-part", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/df-part"), c0);
        let lock_other = peer.common_git().join("refs/heads/df-other.lock");
        fs::write(&lock_other, "").unwrap();
        hub.delete_ref("main", "refs/heads/df-part").unwrap();
        hub.set_ref("main", "refs/heads/df-part/child", &c0, false).unwrap();
        hub.set_ref("main", "refs/heads/df-other", &c0, false).unwrap();
        assert!(sync_pull(&peer, "hub", Some(false)).is_err(), "phase-2 lock failure must surface");
        assert!(git_rev("refs/heads/df-part").is_empty(), "phase-1 delete already completed");
        fs::remove_file(&lock_other).unwrap();
        // Recreating a native Git branch at `df-part` after phase-1 deletion must NOT be deleted on retry.
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/heads/df-part", &c0])
                .status()
                .unwrap()
                .success()
        );
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/df-part"), c0, "retry must not delete recreated native ref after phase-1 delete");
        assert_eq!(git_rev("refs/heads/df-other"), c0);

        // (g) Incomplete pull preserves native Git CAS, deletes removed mirrors (no resurrection), AND keeps FF provenance.
        hub.set_ref("main", "refs/heads/inc-ff", &c0, false).unwrap();
        hub.set_ref("main", "refs/heads/inc-del", &c0, false).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/inc-ff"), c0);
        assert_eq!(git_rev("refs/heads/inc-del"), c0);
        // Independent native Git branch in peer common.git (at c2_rew) while hub will publish c0.
        assert!(
            std::process::Command::new("git")
                .args(["--git-dir", &peer.common_git().to_string_lossy(), "update-ref", "refs/heads/inc-nat", &c2_rew])
                .status()
                .unwrap()
                .success()
        );
        hub.set_ref("main", "refs/heads/inc-nat", &c0, false).unwrap();
        hub.set_ref("main", "refs/heads/inc-ff", &c_df, false).unwrap();
        hub.delete_ref("main", "refs/heads/inc-del").unwrap();
        // Create a commit with a missing blob on hub so the pull has `objects.missing > 0` (`complete == false`).
        fs::write(m_hub.join("drop_blob.txt"), "unique-missing-blob-payload-inc\n").unwrap();
        let c_miss = commit_layer(&hub, "main", "miss blob", None)[0].oid.clone();
        hub.set_ref("main", "refs/heads/inc-miss", &c_miss, false).unwrap();
        let blob_hex = layr_objects::git_hash_with(
            hub.git_hash_algo(),
            layr_objects::GitObjKind::Blob,
            b"unique-missing-blob-payload-inc\n",
        )
        .to_hex();
        let blob_path = hub_h.join("objects/git").join(&blob_hex[..2]).join(&blob_hex[2..]);
        let saved_blob = fs::read(&blob_path).unwrap();
        fs::remove_file(&blob_path).unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert_eq!(git_rev("refs/heads/inc-nat"), c2_rew, "incomplete pull must not bypass native Git CAS");
        assert_eq!(git_rev("refs/heads/inc-ff"), c_df, "incomplete pull must still publish fast-forwarded mirror");
        assert!(
            peer.get_ref("main", "refs/heads/inc-del").unwrap().is_none(),
            "incomplete pull must still delete removed mirror"
        );
        assert!(git_rev("refs/heads/inc-del").is_empty());
        // Restore missing blob, delete `inc-ff` on hub, and verify pull cleans it up (provenance kept!).
        fs::write(&blob_path, &saved_blob).unwrap();
        hub.delete_ref("main", "refs/heads/inc-ff").unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        assert!(peer.get_ref("main", "refs/heads/inc-ff").unwrap().is_none(), "fast-forwarded mirror must retain provenance");
        assert!(git_rev("refs/heads/inc-ff").is_empty());

        // (h) Unwritable cursor dir (pull + fetch-only), unreadable cursor file, and unreadable packed-refs all fail closed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let cdir = peer.project_dir.join("sync_cursors");
            hub.set_ref("main", "refs/heads/cur-perm", &c0, false).unwrap();
            let orig_mode = fs::metadata(&cdir).unwrap().permissions().mode();
            fs::set_permissions(&cdir, fs::Permissions::from_mode(0o500)).unwrap();
            let perm_res = sync_pull(&peer, "hub", Some(false));
            let fetch_res = sync_fetch(&peer, "hub", Some(false));
            fs::set_permissions(&cdir, fs::Permissions::from_mode(orig_mode)).unwrap();
            assert!(perm_res.is_err(), "unwritable cursor dir must fail pull loudly");
            assert!(fetch_res.is_err(), "unwritable cursor dir must fail fetch-only BEFORE mutating metadata");
            assert!(
                peer.get_ref("main", "refs/heads/cur-perm").unwrap().is_none(),
                "meta.sqlite must stay untouched on cursor error"
            );
            assert!(
                peer.get_ref("main", "refs/remotes/hub/cur-perm").unwrap().is_none(),
                "fetch-only must not write tracking refs when cursor dir is unwritable"
            );
            // Unreadable cursor file inside a writable dir must fail closed (never reset to empty default).
            let cfiles: Vec<_> = fs::read_dir(&cdir)
                .unwrap()
                .map(|e| {
                    let p = e.unwrap().path();
                    let m = fs::metadata(&p).unwrap().permissions().mode();
                    fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).unwrap();
                    (p, m)
                })
                .collect();
            let unread_res = sync_pull(&peer, "hub", Some(false));
            for (p, m) in cfiles {
                fs::set_permissions(&p, fs::Permissions::from_mode(m)).unwrap();
            }
            assert!(unread_res.is_err(), "unreadable cursor file must fail closed");
            // Unreadable packed-refs must fail closed without permanently detaching newly incoming branches.
            let packed = peer.common_git().join("packed-refs");
            fs::write(&packed, "# pack-refs with: peeled fully-peeled sorted\n").unwrap();
            fs::set_permissions(&packed, fs::Permissions::from_mode(0o000)).unwrap();
            let packed_res = sync_pull(&peer, "hub", Some(false));
            fs::set_permissions(&packed, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(packed_res.is_err(), "unreadable packed-refs must fail closed");
            sync_pull(&peer, "hub", Some(false)).unwrap();
            assert_eq!(git_rev("refs/heads/cur-perm"), c0, "cur-perm must publish cleanly once packed-refs is readable");
            hub.delete_ref("main", "refs/heads/cur-perm").unwrap();
            sync_pull(&peer, "hub", Some(false)).unwrap();
            assert!(peer.get_ref("main", "refs/heads/cur-perm").unwrap().is_none());
        }

        // (e) Lazy clone establishes initial mirror provenance AND pending Git entries so fast-forwards & tags publish on first hydrated pull.
        srv.shutdown();
        hub.set_ref("main", "refs/heads/lazy-del", &c0, false).unwrap();
        hub.set_ref("main", "refs/heads/lazy-ff", &c0, false).unwrap();
        hub.set_ref("main", "refs/tags/lazy-tag", &c0, false).unwrap();
        let lazy_h = init_named_home("mr-lazy", "lazy");
        let (srv2, _) = bind_and_pair(&hub_h, &lazy_h, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let lazy_url = format!("peer://{}", srv2.local_addr());
        lazy_clone_project(&lazy_h, "demo", "hub", Some(&lazy_url), 10).unwrap();
        let lazy_repo = Repo::open(&lazy_h, "demo").unwrap();
        assert!(lazy_repo.get_ref("main", "refs/heads/lazy-del").unwrap().is_some());
        // Pulling an unrelated hydrated remote must succeed even while hub's lazy-cloned branches stay unhydrated.
        let hub2_h = init_named_home("mr-hub2", "hub2");
        let hub2 = Repo::init(&hub2_h, "demo").unwrap();
        let m_hub2 = review_line(&hub2);
        fs::write(m_hub2.join("other_base.txt"), "other\n").unwrap();
        let c_other = commit_layer(&hub2, "main", "other base", None)[0].oid.clone();
        hub2.set_ref("main", "refs/heads/other-only", &c_other, false).unwrap();
        let (srv_other, _) = bind_and_pair(&hub2_h, &lazy_h, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let other_url = format!("peer://{}", srv_other.local_addr());
        let mut lcfg = GlobalConfig::load_or_init(&lazy_h).unwrap();
        lcfg.remotes.insert("other".into(), RemotePolicyConfig { url: other_url, ..Default::default() });
        lcfg.save(&lazy_h).unwrap();
        sync_pull(&lazy_repo, "other", Some(false)).expect("unhydrated lazy-clone refs must not block unrelated remote pull");
        let lazy_git_other = String::from_utf8(
            std::process::Command::new("git")
                .args(["--git-dir", &lazy_repo.common_git().to_string_lossy(), "rev-parse", "--verify", "refs/heads/other-only"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(lazy_git_other.trim(), c_other, "unrelated remote branch must publish cleanly to Git");
        srv_other.shutdown();
        let _ = fs::remove_dir_all(&hub2_h);

        hub.delete_ref("main", "refs/heads/lazy-del").unwrap();
        hub.set_ref("main", "refs/heads/lazy-ff", &c_df, false).unwrap();
        sync_pull(&lazy_repo, "hub", Some(false)).unwrap();
        assert!(
            lazy_repo.get_ref("main", "refs/heads/lazy-del").unwrap().is_none(),
            "lazy clone must track initial mirror provenance"
        );
        let lazy_git_ff = String::from_utf8(
            std::process::Command::new("git")
                .args(["--git-dir", &lazy_repo.common_git().to_string_lossy(), "rev-parse", "--verify", "refs/heads/lazy-ff"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(lazy_git_ff.trim(), c_df, "lazy clone fast-forward must publish initially absent Git branch");
        lazy_repo.refresh_line_git("main").unwrap();
        let lazy_git_tag = String::from_utf8(
            std::process::Command::new("git")
                .args(["--git-dir", &lazy_repo.common_git().to_string_lossy(), "rev-parse", "--verify", "refs/tags/lazy-tag"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(lazy_git_tag.trim(), c0, "lazy-cloned tag must publish after hydration and survive refresh");
        sync_push(&lazy_repo, "hub", Some(false)).unwrap();
        assert!(hub.get_ref("main", "refs/heads/lazy-del").unwrap().is_none(), "lazy clone push must not resurrect deleted ref");

        srv2.shutdown();
        let _ = (fs::remove_dir_all(&hub_h), fs::remove_dir_all(&peer_h), fs::remove_dir_all(&lazy_h));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commits_only_push_sends_unref_commit_without_refs_or_attachments_and_rejects_git() {
        let (hub_h, peer_h) = (init_named_home("co-hub", "hub"), init_named_home("co-peer", "peer"));
        let hub = Repo::init(&hub_h, "demo").unwrap();
        let m_hub = review_line(&hub);
        fs::write(m_hub.join("base.txt"), "base\n").unwrap();
        let c0 = commit_layer(&hub, "main", "base", None)[0].oid.clone();
        let l_div = hub.line_new("div", Some(&c0), None).unwrap();
        fs::write(Path::new(&l_div.path).join("d.txt"), "hub\n").unwrap();
        commit_layer(&hub, "div", "hub div", None);

        let (srv, _) = bind_and_pair(&hub_h, &peer_h, Some("demo"), Some("demo"), vec!["*".into()]).await;
        let peer = Repo::init(&peer_h, "demo").unwrap();
        sync_pull(&peer, "hub", Some(false)).unwrap();
        // Diverge `div` locally on peer.
        peer.delete_ref("main", "refs/heads/div").unwrap();
        let p_div = peer.line_new("div", Some(&c0), None).unwrap();
        fs::write(Path::new(&p_div.path).join("d.txt"), "peer\n").unwrap();
        commit_layer(&peer, "div", "peer div", None);
        // Add an unrelated signed review attachment on peer that must NOT leak in commits_only mode.
        let att_blob = peer.pool.put_blob(b"unrelated-review-note").unwrap();
        let payload = serde_json::json!({ "body": "unrelated" });
        let sig = peer.global_cfg.peer.sign_bytes(b"att").unwrap();
        let att = crate::AttachmentRecord {
            id: "att-unref-1".into(),
            target_kind: "change".into(),
            target_id: "chg-1".into(),
            kind: "comment".into(),
            author_peer: peer.global_cfg.peer.id.clone(),
            signature: sig,
            payload_json: serde_json::to_string(&payload).unwrap(),
            blobs: vec![att_blob.to_hex()],
            created_at: 1,
        };
        peer.db
            .write(|tx| {
                att.insert_ignore_tx(tx)?;
                Ok(())
            })
            .unwrap();

        // Create a commit and delete its line so `run_oid` is truly unreferenced!
        let scratch = peer.line_new("scratch-run", Some(&c0), None).unwrap();
        fs::write(Path::new(&scratch.path).join("run.txt"), "only-commit\n").unwrap();
        let run_oid = commit_layer(&peer, "scratch-run", "unref run commit", None)[0].oid.clone();
        peer.line_delete("scratch-run", true).unwrap();
        assert!(peer.get_ref("main", "refs/heads/scratch-run").unwrap().is_none());

        sync_push_with_options(
            &peer,
            "hub",
            PushOptions {
                include_caches: Some(false),
                extra_roots: std::slice::from_ref(&run_oid),
                commits_only: true,
                ..Default::default()
            },
        )
        .expect("commits_only push must succeed despite diverged unrelated branch");
        assert!(hub.get_commit(&run_oid).unwrap().is_some(), "unref commit must land on hub");
        let hub_atts: i64 = hub.db.read(|c| Ok(c.query_row("SELECT COUNT(*) FROM attachments", [], |r| r.get(0))?)).unwrap();
        assert_eq!(hub_atts, 0, "commits_only must not transfer unrelated attachments");

        // Git transport must reject commits_only before any network/Git writes.
        let bare = tmp_dir("co-git-bare");
        assert!(std::process::Command::new("git").args(["init", "--bare", "-q"]).arg(&bare).status().unwrap().success());
        let mut cfg = GlobalConfig::load_or_init(&peer_h).unwrap();
        cfg.remotes.insert("origin".into(), RemotePolicyConfig { url: bare.display().to_string(), ..Default::default() });
        cfg.save(&peer_h).unwrap();
        let peer2 = Repo::open(&peer_h, "demo").unwrap();
        let git_err = sync_push_with_options(
            &peer2,
            "origin",
            PushOptions { extra_roots: std::slice::from_ref(&run_oid), commits_only: true, ..Default::default() },
        )
        .unwrap_err();
        assert!(git_err.to_string().contains("Git transport"), "{git_err:#}");

        srv.shutdown();
        let _ = (fs::remove_dir_all(&hub_h), fs::remove_dir_all(&peer_h), fs::remove_dir_all(&bare));
    }

    #[test]
    fn s3_pull_preserves_synced_refs_for_local_rewrite_after_pull() {
        let (a, s3_dir) = (init_named_home("s3rw-a", "a"), tmp_dir("s3rw-bucket"));
        let _repo = Repo::init(&a, "demo").unwrap();
        let url = format!("s3+file://{}", s3_dir.display());
        let mut cfg = GlobalConfig::load_or_init(&a).unwrap();
        cfg.remotes.insert("s3".into(), RemotePolicyConfig { url, ..Default::default() });
        cfg.save(&a).unwrap();
        let repo = Repo::open(&a, "demo").unwrap();
        let m = review_line(&repo);
        fs::write(m.join("f.txt"), "v0\n").unwrap();
        let c0 = commit_layer(&repo, "main", "base", None)[0].oid.clone();
        let feat = repo.line_new("feat", Some(&c0), None).unwrap();
        fs::write(Path::new(&feat.path).join("f.txt"), "v1\n").unwrap();
        commit_layer(&repo, "feat", "v1", None);
        sync_push(&repo, "s3", Some(false)).unwrap();
        // Amend locally, pull unchanged S3, then push the intentional local rewrite -> must succeed!
        fs::write(Path::new(&feat.path).join("f.txt"), "v2\n").unwrap();
        let c2 = repo.commit("feat", CommitOptions { message: "v2".into(), amend: true, ..Default::default() }).unwrap()[0]
            .oid
            .clone();
        sync_pull(&repo, "s3", Some(false)).unwrap();
        sync_push(&repo, "s3", Some(false)).expect("pull must preserve S3 synced_refs so local rewrite push succeeds");
        let s3 =
            S3Store::from_transport(&RemoteTransport::parse(&format!("s3+file://{}", s3_dir.display())).unwrap(), None).unwrap();
        let meta = s3.get_project_meta("demo").unwrap().unwrap();
        assert_eq!(meta.refs.iter().find(|r| r.name == "refs/heads/feat").unwrap().target_oid, c2);
        let _ = (fs::remove_dir_all(&a), fs::remove_dir_all(&s3_dir));
    }

    #[test]
    fn repeat_peer_push_skips_remote_attachments_and_reuses_peers_db() {
        let (hub_h, peer_h) = (init_named_home("b077-hub", "hub"), init_named_home("b077-peer", "peer"));
        let hub = Repo::init(&hub_h, "demo").unwrap();
        let _ = Repo::init(&peer_h, "demo").unwrap();
        let peer_cfg = GlobalConfig::load_or_init(&peer_h).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let srv = rt.block_on(PeerServer::bind(&hub_h, "127.0.0.1:0", None, None)).unwrap();
        let url = format!("http://{}", srv.local_addr());
        let hub_peers = open_home_peers_db(&hub_h).unwrap();
        register_peer(
            &hub_peers,
            &PeerRecord {
                peer_id: peer_cfg.peer.id.clone(),
                name: peer_cfg.peer.name.clone(),
                pub_sign: peer_cfg.peer.sign_public_b64.clone(),
                pub_box: peer_cfg.peer.box_public_b64.clone(),
                caps: vec!["read".into(), "write".into(), "layer:*".into()],
                added_at: 1,
            },
        )
        .unwrap();
        let mut pcfg = peer_cfg.clone();
        pcfg.remotes
            .insert("hub".into(), RemotePolicyConfig { url: url.clone(), caches: CacheSyncPolicy::Never, ..Default::default() });
        pcfg.save(&peer_h).unwrap();
        let peer = Repo::open(&peer_h, "demo").unwrap();

        let m = review_line(&peer);
        fs::write(m.join("f.txt"), "hello\n").unwrap();
        let c0 = commit_layer(&peer, "main", "init", None)[0].oid.clone();
        let blob_id = peer.pool.put_blob(b"attachment-blob-payload-b077").unwrap();
        let att = AttachmentRecord {
            id: "att-b077".into(),
            target_kind: "commit".into(),
            target_id: c0,
            kind: "check".into(),
            author_peer: peer_cfg.peer.id.clone(),
            signature: "sig".into(),
            payload_json: serde_json::json!({ "check": "fast", "exit_code": 0 }).to_string(),
            blobs: vec![blob_id.to_hex()],
            created_at: 1,
        };
        peer.db.write(|tx| att.insert_ignore_tx(tx)).unwrap();

        let rep1 = sync_push(&peer, "hub", Some(false)).unwrap();
        assert!(rep1.transferred_blobs >= 1, "initial push must upload attachment blob: {rep1:?}");
        assert!(hub.pool.has_blob(&blob_id));

        // B077: repeat identical push must transfer 0 blobs and 0 git objects (skips already-remote attachment).
        let rep2 = sync_push(&peer, "hub", Some(false)).unwrap();
        assert_eq!(rep2.transferred_blobs, 0, "repeat push must skip remote attachment blobs: {rep2:?}");
        assert_eq!(rep2.transferred_git, 0, "repeat push must skip remote git objects: {rep2:?}");

        // Lazy-cloned hub holding attachment metadata WITHOUT the blob must still receive it on push.
        let blob_path = hub_h.join("objects/blobs").join(blob_id.bucket()).join(blob_id.to_hex());
        fs::remove_file(&blob_path).unwrap();
        assert!(!hub.pool.has_blob(&blob_id));
        let rep3 = sync_push(&peer, "hub", Some(false)).unwrap();
        assert!(rep3.transferred_blobs >= 1, "push must repair missing attachment blob on lazy peer: {rep3:?}");
        assert!(hub.pool.has_blob(&blob_id), "missing attachment blob must be uploaded");

        // Mid-upload peer revocation must be rejected (401) and must NOT store the uploaded blob.
        let mid_payload = b"revoked-mid-upload-payload-0123456789abcdef";
        let mid_id = peer.pool.put_blob(mid_payload).unwrap();
        let mid_frame = peer.pool.get_blob_raw_frame(&mid_id).unwrap();
        let put_path = format!("/v2/objects/blob/{}", mid_id.to_hex());
        let auth = sign_request(&peer_cfg.peer, "PUT", &put_path, &mid_frame).unwrap();
        {
            use std::io::{Read, Write};
            let mut tcp = std::net::TcpStream::connect(srv.local_addr()).unwrap();
            let split = mid_frame.len() / 2;
            let head = format!(
                "PUT {put_path} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\nConnection: close\r\n\r\n",
                srv.local_addr(),
                mid_frame.len(),
                HEADER_PEER,
                auth.peer_id,
                HEADER_TS,
                auth.ts,
                HEADER_SIG,
                auth.sig,
            );
            tcp.write_all(head.as_bytes()).unwrap();
            tcp.write_all(&mid_frame[..split]).unwrap();
            tcp.flush().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
            revoke_peer(&hub_peers, &peer_cfg.peer.id).unwrap();
            tcp.write_all(&mid_frame[split..]).unwrap();
            tcp.flush().unwrap();
            let mut resp = String::new();
            let _ = tcp.read_to_string(&mut resp);
            assert!(resp.starts_with("HTTP/1.1 401"), "mid-upload revoked peer must get 401, got: {resp}");
            assert!(!hub.pool.has_blob(&mid_id), "revoked peer's blob must not be stored");
        }

        // Subsequent push from revoked peer also fails with 401 immediately.
        let err = sync_push(&peer, "hub", Some(false)).unwrap_err();
        assert!(err.to_string().contains("401") || err.to_string().contains("unknown peer"), "revoked peer must fail: {err:#}");

        srv.shutdown();
        let _ = (fs::remove_dir_all(&hub_h), fs::remove_dir_all(&peer_h));
    }

    #[test]
    fn s3_push_reuses_preflight_meta_and_retries_on_concurrent_update() {
        use layr_core::RefRecord;
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let rt = tokio::runtime::Runtime::new().unwrap();
        let gets = Arc::new(AtomicUsize::new(0));
        let puts = Arc::new(AtomicUsize::new(0));
        let inject_412 = Arc::new(AtomicBool::new(false));
        let injected_ref: Arc<std::sync::Mutex<Option<RefRecord>>> = Arc::new(std::sync::Mutex::new(None));
        let meta_state = Arc::new(std::sync::Mutex::new((
            serde_json::to_vec(&ProjectMetaSnapshot { project: "demo".into(), ..Default::default() }).unwrap(),
            "\"etag-1\"".to_string(),
        )));
        let blobs = Arc::new(std::sync::Mutex::new(HashMap::<String, Vec<u8>>::new()));
        let (addr, mock) = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (gets, puts, inject_412, injected_ref, meta_state, blobs) =
                (gets.clone(), puts.clone(), inject_412.clone(), injected_ref.clone(), meta_state.clone(), blobs.clone());
            let h = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else { break };
                    let (gets, puts, inject_412, injected_ref, meta_state, blobs) =
                        (gets.clone(), puts.clone(), inject_412.clone(), injected_ref.clone(), meta_state.clone(), blobs.clone());
                    tokio::spawn(async move {
                        use http_body_util::{BodyExt, Full};
                        let svc = hyper::service::service_fn(move |req: http::Request<hyper::body::Incoming>| {
                            let (gets, puts, inject_412, injected_ref, meta_state, blobs) = (
                                gets.clone(),
                                puts.clone(),
                                inject_412.clone(),
                                injected_ref.clone(),
                                meta_state.clone(),
                                blobs.clone(),
                            );
                            async move {
                                let m = req.method().clone();
                                let path = req.uri().path().to_string();
                                let if_match = req.headers().get("if-match").and_then(|v| v.to_str().ok()).map(str::to_string);
                                let body = req.into_body().collect().await.unwrap().to_bytes();
                                let mut resp = http::Response::new(Full::new(bytes::Bytes::new()));
                                if path.ends_with("/meta.json") {
                                    if m == http::Method::GET {
                                        gets.fetch_add(1, Ordering::Relaxed);
                                        let (b, et) = meta_state.lock().unwrap().clone();
                                        resp.headers_mut().insert("etag", et.parse().unwrap());
                                        *resp.body_mut() = Full::new(bytes::Bytes::from(b));
                                    } else if m == http::Method::PUT {
                                        puts.fetch_add(1, Ordering::Relaxed);
                                        let mut st = meta_state.lock().unwrap();
                                        if inject_412.swap(false, Ordering::SeqCst) {
                                            if let Some(rr) = injected_ref.lock().unwrap().take() {
                                                let mut snap: ProjectMetaSnapshot = serde_json::from_slice(&st.0).unwrap();
                                                snap.refs.push(rr);
                                                st.0 = serde_json::to_vec(&snap).unwrap();
                                            }
                                            st.1 = "\"etag-conflict\"".into();
                                            *resp.status_mut() = http::StatusCode::PRECONDITION_FAILED;
                                        } else if if_match.as_deref() != Some(st.1.as_str()) {
                                            *resp.status_mut() = http::StatusCode::PRECONDITION_FAILED;
                                        } else {
                                            st.0 = body.to_vec();
                                            st.1 = format!("\"etag-{}\"", puts.load(Ordering::Relaxed) + 1);
                                        }
                                    }
                                } else if m == http::Method::HEAD {
                                    if !blobs.lock().unwrap().contains_key(&path) {
                                        *resp.status_mut() = http::StatusCode::NOT_FOUND;
                                    }
                                } else if m == http::Method::PUT {
                                    blobs.lock().unwrap().insert(path, body.to_vec());
                                } else if m == http::Method::GET {
                                    if let Some(b) = blobs.lock().unwrap().get(&path).cloned() {
                                        *resp.body_mut() = Full::new(bytes::Bytes::from(b));
                                    } else {
                                        *resp.status_mut() = http::StatusCode::NOT_FOUND;
                                    }
                                }
                                Ok::<_, !>(resp)
                            }
                        });
                        let _ = hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                            .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
                            .await;
                    });
                }
            });
            (addr, h)
        });

        let a = init_named_home("s3cas-a", "a");
        let _ = Repo::init(&a, "demo").unwrap();
        let url = format!("s3://testbkt?endpoint=http://{addr}");
        let mut cfg = GlobalConfig::load_or_init(&a).unwrap();
        cfg.remotes.insert(
            "s3".into(),
            RemotePolicyConfig { url, caches: CacheSyncPolicy::Never, auth_token: Some("tok".into()), ..Default::default() },
        );
        cfg.save(&a).unwrap();
        let ra = Repo::open(&a, "demo").unwrap();
        fs::write(review_line(&ra).join("a.txt"), "a1\n").unwrap();
        let ca = commit_layer(&ra, "main", "a1", None)[0].oid.clone();

        // 1. Uncontended push reuses preflight meta.json: exactly 1 GET and 1 PUT.
        sync_push(&ra, "s3", Some(false)).unwrap();
        assert_eq!(gets.load(Ordering::Relaxed), 1, "uncontended S3 push must reuse preflight GET");
        assert_eq!(puts.load(Ordering::Relaxed), 1, "uncontended S3 push must do 1 PUT");

        // 2. Contended push with real 412 injects concurrent `b-feat`, re-fetches once (2 GETs, 2 PUTs),
        //    and preserves BOTH `a-feat` and `b-feat`.
        gets.store(0, Ordering::Relaxed);
        puts.store(0, Ordering::Relaxed);
        *injected_ref.lock().unwrap() = Some(RefRecord {
            layer: "main".into(),
            name: "refs/heads/b-feat".into(),
            target_oid: ca.clone(),
            immutable: false,
            updated_at: now_unix(),
        });
        inject_412.store(true, Ordering::SeqCst);
        let la = ra.line_new("a-feat", Some(&ca), None).unwrap();
        fs::write(Path::new(&la.path).join("a2.txt"), "a2\n").unwrap();
        let ca2 = commit_layer(&ra, "a-feat", "a2", None)[0].oid.clone();
        sync_push(&ra, "s3", Some(false)).unwrap();
        assert_eq!(gets.load(Ordering::Relaxed), 2, "412 retry must re-fetch meta.json once");
        assert_eq!(puts.load(Ordering::Relaxed), 2, "412 retry must PUT twice");
        let final_meta: ProjectMetaSnapshot = serde_json::from_slice(&meta_state.lock().unwrap().0).unwrap();
        assert_eq!(final_meta.refs.iter().find(|r| r.name == "refs/heads/a-feat").unwrap().target_oid, ca2);
        assert_eq!(final_meta.refs.iter().find(|r| r.name == "refs/heads/b-feat").unwrap().target_oid, ca);

        mock.abort();
        let _ = fs::remove_dir_all(&a);
    }
}
