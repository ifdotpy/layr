//! `layr-net`: Cryptographic `Peer` identity, 1-command LAN pairing, HTTP/1.1+HTTP/2 peer
//! protocol (including `--on <peer>` remote run), unified `Remote` mesh (`peer://`, `layr://`,
//! `s3://`, `git://`), and priority-ordered `ReadThroughCascade` (ADR-0007, ADR-0008).

pub mod cascade;
pub mod pairing;
pub mod peer;
pub mod protocol;
pub mod remote;
pub mod s3_sigv4;

pub use cascade::{CascadeStats, PeerActionCache, ReadThroughCascade};
pub use pairing::{
    caps_for_role, generate_pair_code, handle_pair_request, pair_with_peer, pair_with_peer_async,
    ConsumedPairGrant, PairGrantedLayer, PairOutcome, PairRequest, PairResponse, PeerPairState,
    DEFAULT_PAIR_TTL_SECS,
};
pub use peer::{
    canonical_request_payload, decode_box_public, derive_peer_id, find_peer_in_home, get_peer,
    grant_caps, has_cap, has_layer_cap, list_peers, open_home_peers_db, register_peer,
    register_peer_in_home, remove_peer, revoke_caps, revoke_peer, rotate_private_layer_key,
    sign_request, validate_peer_record, verify_request_sig, LayerKeyRotationReport,
    RequestAuthHeaders, HEADER_PEER, HEADER_SIG, HEADER_TS, MAX_CLOCK_SKEW_SECS,
};
pub use protocol::{
    read_project_meta_snapshot, validate_raw_blob_frame, ActionCacheRecord, AttachmentRecord,
    CacheEntryRecord, ChangeRecord, HealthResponse, ObjectsHasRequest, ObjectsHasResponse,
    PeerClient, PeerServer, ProjectMetaSnapshot, ProjectPushRequest, ProjectPushResponse,
    RemoteRunHandler, RemoteRunRequest, RemoteRunResponse, WireCommitRecord,
    MAX_NETWORK_FRAME_RAW_LEN,
};
pub use remote::{
    effective_remotes, lazy_clone_project, prune_meta_snapshot_caches, resolve_remote_policy,
    stream_fetch_and_warm_cache, sync_pull, sync_pull_git_layers, sync_push,
    sync_push_git_layers, sync_push_layers, sync_push_tags, sync_push_with_expect,
    sync_push_with_options, GitLayerSyncReport, LazyCloneReport, RemoteTransport, S3Store,
    StreamWarmReport, SyncReport,
};

#[cfg(test)]
mod tests {
    use super::*;
    use layr_core::{
        now_unix, verify_peer_signature, CacheSyncPolicy, CommitOptions, GlobalConfig, PeerRecord,
        RemotePolicyConfig, Repo, SyncMode,
    };
    use layr_objects::{GitObjKind, ObjectPool};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;

    fn tmp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "layr2-net-{}-{}-{}",
            name,
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn init_named_home(name: &str, peer_name: &str) -> PathBuf {
        let home = tmp_dir(name);
        let mut cfg = GlobalConfig::load_or_init(&home).unwrap();
        cfg.peer.name = peer_name.to_string();
        cfg.peer.email = format!("{peer_name}@layr.local");
        cfg.save(&home).unwrap();
        home
    }

    #[test]
    fn transport_url_parsing_covers_all_four_transports() {
        assert_eq!(
            RemoteTransport::parse("peer://10.0.0.2:7700").unwrap(),
            RemoteTransport::Peer {
                base_url: "http://10.0.0.2:7700".to_string()
            }
        );
        assert_eq!(
            RemoteTransport::parse("http://127.0.0.1:8080/").unwrap(),
            RemoteTransport::Peer {
                base_url: "http://127.0.0.1:8080".to_string()
            }
        );
        assert_eq!(
            RemoteTransport::parse("layr://cloud.layr.dev").unwrap(),
            RemoteTransport::LayrCloud {
                base_url: "https://cloud.layr.dev".to_string()
            }
        );
        assert_eq!(
            RemoteTransport::parse("layr://127.0.0.1:9000").unwrap(),
            RemoteTransport::LayrCloud {
                base_url: "http://127.0.0.1:9000".to_string()
            }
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
            RemoteTransport::Git {
                url: "https://github.com/org/repo".to_string()
            }
        );
        assert_eq!(
            RemoteTransport::parse("git://git.internal/app.git").unwrap(),
            RemoteTransport::Git {
                url: "git://git.internal/app.git".to_string()
            }
        );
        assert_eq!(
            RemoteTransport::parse("/tmp/bare-repo.git").unwrap(),
            RemoteTransport::Git {
                url: "/tmp/bare-repo.git".to_string()
            }
        );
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
            added_at: now_unix(),
        };
        register_peer(&repo.db, &rec_b).unwrap();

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
        verify_request_sig(
            &upgraded,
            "POST",
            "/v2/objects/has",
            &headers.ts,
            b"{\"blobs\":[]}",
            &headers.sig,
        )
        .unwrap();

        // Tampered body must fail Ed25519 signature verification!
        assert!(verify_request_sig(
            &upgraded,
            "POST",
            "/v2/objects/has",
            &headers.ts,
            b"{\"blobs\":[\"tampered\"]}",
            &headers.sig,
        )
        .is_err());

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&peer_b_home);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_pairing_transfers_private_key_and_consumes_one_time_code() {
        let home_a = init_named_home("pair-a", "studio-1");
        let home_b = init_named_home("pair-b", "studio-2");
        let home_c = init_named_home("pair-c", "intruder");

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        repo_a
            .create_private_layer("private", vec![".env*".into(), "secrets/**".into()])
            .unwrap();
        let key_a = repo_a.layer_keys().unwrap().remove("private").unwrap();

        let pair_state = Arc::new(PeerPairState::generate(
            DEFAULT_PAIR_TTL_SECS,
            vec!["private".into()],
            Some("demo".into()),
        ));
        let code = pair_state.code();

        let server = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state.clone()), None)
            .await
            .unwrap();
        let addr = server.local_addr().to_string();

        // Health endpoint works before pairing
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let client_b = PeerClient::new(server.http_url(), cfg_b.peer.clone()).unwrap();
        let health = client_b.health().await.unwrap();
        assert_eq!(health.name, "studio-1");

        // Unpaired peer MUST be rejected on authenticated endpoints
        assert!(client_b.has_objects(&[], &[]).await.is_err());

        // 1-command LAN pairing transfers wrapped private layer key
        let outcome = pair_with_peer_async(
            &home_b,
            Some("demo"),
            &addr,
            &code,
            vec!["private".into()],
        )
        .await
        .unwrap();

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
        let replay = pair_with_peer_async(
            &home_c,
            Some("demo"),
            &addr,
            &code,
            vec!["private".into()],
        )
        .await;
        assert!(replay.is_err(), "reused one-time pairing code must be rejected");

        server.shutdown();
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
        let _ = fs::remove_dir_all(&home_c);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_delta_sync_push_and_pull_main_and_encrypted_private() {
        let home_a = init_named_home("sync-a", "studio-1");
        let home_b = init_named_home("sync-b", "studio-2");

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        repo_a
            .create_private_layer("private", vec![".env*".into()])
            .unwrap();

        // Create both a canonical Git `main` commit and an encrypted `private` commit on Host A
        let main_dir_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir_a.join("hello.txt"), "hello from studio-1\n").unwrap();
        fs::write(main_dir_a.join(".env.prod"), "DB_PASS=ultra_secret_42\n").unwrap();

        let pub_c1 = repo_a
            .commit(
                "main",
                CommitOptions {
                    message: "init public".into(),
                    layer: Some("main".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let priv_c1 = repo_a
            .commit(
                "main",
                CommitOptions {
                    message: "init secret".into(),
                    layer: Some("private".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let pair_state = Arc::new(PeerPairState::generate(
            DEFAULT_PAIR_TTL_SECS,
            vec!["private".into()],
            Some("demo".into()),
        ));
        let code = pair_state.code();
        let server_a = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), None)
            .await
            .unwrap();

        // Pair Host B with Host A
        pair_with_peer_async(
            &home_b,
            Some("demo"),
            &server_a.local_addr().to_string(),
            &code,
            vec!["private".into()],
        )
        .await
        .unwrap();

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
            layr_core::FlatFile {
                mode: 0o644,
                bytes: b"hello from studio-2\n".to_vec(),
                symlink: false,
                mtime: now_unix(),
            },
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
        repo_b
            .set_ref("main", "refs/heads/main", &pub_c2.oid, false)
            .unwrap();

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
        repo_b
            .set_ref("private", "refs/heads/private", &priv_c2.oid, false)
            .unwrap();

        // Push Host B -> Host A and verify DELTA transfer (already-present objects skipped via /v2/objects/has!)
        let push_rep = sync_push(&repo_b, "studio-1", None).unwrap();
        assert!(
            push_rep.skipped_existing_objects >= 6,
            "expected delta transfer to skip existing objects, got {:?}",
            push_rep
        );
        assert!(push_rep.transferred_git >= 3); // new commit, tree, blob (not hello.txt!)
        assert!(push_rep.transferred_blobs >= 3);

        // Second identical push transfers ZERO objects!
        let push_rep_2 = sync_push(&repo_b, "studio-1", None).unwrap();
        assert_eq!(push_rep_2.transferred_git, 0);
        assert_eq!(push_rep_2.transferred_blobs, 0);

        // Verify Host A received and decrypted Host B's commits!
        let a_pub2 = repo_a.get_commit(&pub_c2.oid).unwrap().unwrap();
        assert_eq!(repo_a.read_commit_files(&a_pub2).unwrap()["from_b.txt"].bytes, b"hello from studio-2\n");
        let a_priv2 = repo_a.get_commit(&priv_c2.oid).unwrap().unwrap();
        assert_eq!(a_priv2.message, "rotate secret on studio-2");
        assert_eq!(
            repo_a.read_commit_files(&a_priv2).unwrap()[".env.prod"].bytes,
            b"DB_PASS=rotated_on_studio_2\n"
        );

        server_a.shutdown();
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
    }


    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_through_cascade_fetches_missing_chunks_and_git_from_live_peer() {
        let home_a = init_named_home("cascade-a", "studio-1");
        let home_b = init_named_home("cascade-b", "studio-2");

        let pool_a = ObjectPool::open(home_a.join("objects")).unwrap();
        // Store a > 2 MiB multi-chunk blob (`CHK1` manifest + 3 chunks) and a Git blob on Host A
        let big_payload: Vec<u8> = (0..(2 * 1024 * 1024 + 1337))
            .map(|i| ((i * 31 + 7) % 251) as u8)
            .collect();
        let big_id = pool_a.put_blob(&big_payload).unwrap();
        let git_oid = pool_a.put_git_object(GitObjKind::Blob, b"cascade-git-blob\n").unwrap();

        let pair_state = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec![], None));
        let code = pair_state.code();
        let server_a = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), None)
            .await
            .unwrap();

        pair_with_peer_async(&home_b, None, &server_a.local_addr().to_string(), &code, vec![])
            .await
            .unwrap();

        // Add an unreachable higher-priority peer (priority 5) + a lower-priority S3 remote (priority 20)
        // to verify ascending priority ordering and automatic fallthrough!
        // Bind and immediately drop a local port so `offline-peer` fails fast with ECONNREFUSED
        // on both macOS and WSL2/Linux (where port 1 may blackhole SYN packets).
        let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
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
            vec![
                ("offline-peer".to_string(), 5),
                ("studio-1".to_string(), 10),
                ("local-s3".to_string(), 20),
            ]
        );

        let pool_b = ObjectPool::open(home_b.join("objects"))
            .unwrap()
            .with_fetcher(cascade.clone());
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
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
    }


    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_remote_run_endpoint_roundtrip_with_signed_check_attachment() {
        let home_a = init_named_home("run-a", "linux-builder");
        let home_b = init_named_home("run-b", "mac-studio");
        let _repo_a = Repo::init(&home_a, "demo").unwrap();

        let cfg_a = GlobalConfig::load_or_init(&home_a).unwrap();
        let runner_peer = cfg_a.peer.clone();

        let handler: RemoteRunHandler = Arc::new(move |req: RemoteRunRequest| {
            let start = std::time::Instant::now();
            let output = Command::new(&req.command[0])
                .args(&req.command[1..])
                .envs(&req.env)
                .output()?;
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
                    target_id: req.commit_oid,
                    kind: "check".to_string(),
                    author_peer: runner_peer.id.clone(),
                    signature: sig,
                    payload_json,
                    blobs: vec![],
                    created_at: now_unix(),
                }),
                updated_caches: vec![],
            })
        });

        let pair_state = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec![], None));
        let code = pair_state.code();
        let server = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), Some(handler))
            .await
            .unwrap();

        pair_with_peer_async(
            &home_b,
            Some("demo"),
            &server.local_addr().to_string(),
            &code,
            vec![],
        )
        .await
        .unwrap();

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
                    command: vec![
                        "sh".into(),
                        "-c".into(),
                        "echo stdout:$LAYR_TEST_TOKEN && echo stderr:warn >&2".into(),
                    ],
                    check_name: Some("fast".into()),
                    env,
                    save_caches: true,
                    requester_peer_id: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.exit_code, 0);
        assert_eq!(resp.stdout.trim(), "stdout:ok-42");
        assert_eq!(resp.stderr.trim(), "stderr:warn");
        assert_eq!(resp.runner_peer_id, cfg_a.peer.id);

        let att = resp.check_attachment.expect("expected signed check attachment");
        assert!(verify_peer_signature(
            &cfg_a.peer.sign_public_b64,
            att.payload_json.as_bytes(),
            &att.signature,
        )
        .unwrap());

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
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
    }

    #[test]
    fn unified_remote_git_push_and_pull_enforces_zero_leak_for_private_layer() {
        let home_a = init_named_home("git-zero-leak-a", "dev-a");
        let home_b = init_named_home("git-zero-leak-b", "dev-b");
        let bare = tmp_dir("bare-git-remote");
        assert!(Command::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap()
            .success());

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        repo_a
            .create_private_layer("private", vec![".env*".into(), "secrets/**".into()])
            .unwrap();

        let main_dir = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("README.md"), "# Public Layr Repo\n").unwrap();
        fs::write(main_dir.join(".env.local"), "AWS_SECRET=NEVER_LEAK_THIS\n").unwrap();

        let pub_c = repo_a
            .commit(
                "main",
                CommitOptions {
                    message: "add README".into(),
                    layer: Some("main".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let _priv_c = repo_a
            .commit(
                "main",
                CommitOptions {
                    message: "add local secret".into(),
                    layer: Some("private".into()),
                    ..Default::default()
                },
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
        let refuse = sync_push_layers(&repo_a, "origin", Some(&["private".into()]), None);
        assert!(refuse.is_err(), "explicit push of private layer to git remote must fail");

        // Normal `sync_push` pushes `main` ONLY and filters `private`!
        let rep = sync_push(&repo_a, "origin", None).unwrap();
        assert_eq!(rep.transport, "git");
        assert_eq!(rep.synced_refs, 1);
        assert_eq!(rep.synced_caches, 0);
        assert!(rep.filtered_layers.contains(&"private".to_string()));

        // Verify canonical Git SHA-1 parity AND zero private file leakage in the bare repo!
        let rev_parse = Command::new("git")
            .arg("--git-dir")
            .arg(&bare)
            .args(["rev-parse", "refs/heads/main"])
            .output()
            .unwrap();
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
        let pulled = repo_b.get_commit(&pub_c[0].oid).unwrap().unwrap();
        assert_eq!(repo_b.read_commit_files(&pulled).unwrap()["README.md"].bytes, b"# Public Layr Repo\n");

        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
        let _ = fs::remove_dir_all(&bare);
    }

    #[test]
    fn zero_knowledge_s3_remote_syncs_encrypted_private_and_caches() {
        let home_a = init_named_home("s3-a", "studio-1");
        let home_b = init_named_home("s3-b", "studio-2");
        let s3_dir = tmp_dir("s3-bucket");

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        repo_a
            .create_private_layer("private", vec![".env*".into()])
            .unwrap();

        // Authorize peer B to decrypt `private` layer
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        repo_a
            .grant_layer_to_peer("private", &cfg_b.peer.id, &cfg_b.peer.box_public_bytes().unwrap())
            .unwrap();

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
        let mut stack = vec![s3_dir.clone()];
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
        assert_eq!(
            repo_b.read_commit_files(&b_priv).unwrap()[".env"].bytes,
            b"TOKEN=s3_zero_knowledge_secret\n"
        );

        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
        let _ = fs::remove_dir_all(&s3_dir);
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
        let server_a = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), None)
            .await
            .unwrap();

        // Exercise synchronous `pair_with_peer` wrapper
        let addr = server_a.local_addr().to_string();
        let outcome = pair_with_peer(&home_b, Some("demo"), &addr, &code, vec![]).unwrap();
        assert!(outcome.unlocked_layers.is_empty());

        let repo_b = Repo::init(&home_b, "demo").unwrap();
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let client_b = PeerClient::new(server_a.http_url(), cfg_b.peer.clone()).unwrap();

        // 1. Corrupt hash on PUT /v2/objects/blob/{id} MUST be rejected!
        let fake_id = layr_objects::ObjectId::hash_bytes(b"real");
        assert!(
            client_b.put_blob(&fake_id, b"corrupt-frame", false).await.is_err(),
            "corrupt blob frame must be rejected"
        );
        // Corrupt hash on PUT /v2/objects/git/{oid} MUST be rejected!
        let fake_git = layr_objects::git_hash(GitObjKind::Blob, b"real");
        assert!(
            client_b.put_git(&fake_git, b"not-valid-zlib-git").await.is_err(),
            "corrupt git object must be rejected"
        );

        // 2. Peer B creates a local private layer and attempts to push it without `layer:private` cap -> MUST fail!
        repo_b
            .create_private_layer("private", vec![".env*".into()])
            .unwrap();
        let mut priv_files = BTreeMap::new();
        priv_files.insert(
            ".env".into(),
            layr_core::FlatFile {
                mode: 0o600,
                bytes: b"SECRET=1".to_vec(),
                symlink: false,
                mtime: now,
            },
        );
        let _priv_b = repo_b
            .create_private_commit("private", &priv_files, vec![], None, "secret", "studio-2", None)
            .unwrap();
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
        assert!(
            !repo_b.pool.has_blob(&cache_tree_id),
            "OnDemand policy must not eagerly download cache blobs"
        );

        // Explicit `include_caches_override = Some(true)` pulls the warm cache tree eagerly!
        let pull_eager = sync_pull(&repo_b, "studio-1", Some(true)).unwrap();
        assert!(pull_eager.transferred_blobs >= 2); // tree + artifact.o
        assert!(repo_b.pool.has_blob(&cache_tree_id));
        let cache_out = tmp_dir("cache-out");
        repo_b.pool.checkout_cache_tree(&cache_tree_id, &cache_out).unwrap();
        assert_eq!(
            fs::read(cache_out.join("artifact.o")).unwrap(),
            b"compiled-object-bytes-12345"
        );

        server_a.shutdown();
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
        let _ = fs::remove_dir_all(&cache_src);
        let _ = fs::remove_dir_all(&cache_out);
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
        let c1 = repo_a
            .commit("main", CommitOptions { message: "20 files".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap();
        let tree_oid = layr_objects::GitOid::from_hex(&c1[0].tree_id).unwrap();

        let pair_state = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec![], Some("bigapp".into())));
        let code = pair_state.code();
        let server_a = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), None)
            .await
            .unwrap();
        let pair = pair_with_peer_async(&home_b, None, &server_a.local_addr().to_string(), &code, vec![])
            .await
            .unwrap();

        // Lazy clone downloads metadata ONLY (0 blobs/git objects transferred!)
        let rep = lazy_clone_project(&home_b, "bigapp", &pair.remote_name, None, 10).unwrap();
        assert_eq!(rep.blobs_downloaded, 0);
        assert_eq!(rep.commits_synced, 1);
        assert_eq!(rep.main_oid.as_deref(), Some(c1[0].oid.as_str()));

        // Verify local ObjectPool on laptop-1 has ZERO git tree/blob objects yet!
        let cascade = Arc::new(ReadThroughCascade::from_home(&home_b).unwrap());
        let pool_b = ObjectPool::open(home_b.join("objects"))
            .unwrap()
            .with_fetcher(cascade.clone());
        assert!(!pool_b.has_git(&tree_oid), "lazy clone must NOT eagerly download tree objects!");

        // Now read the tree transparently via ReadThroughCascade -> streams on demand over LAN!
        let (kind, raw_tree) = pool_b.get_git_object(&tree_oid).unwrap();
        assert_eq!(kind, GitObjKind::Tree);
        assert!(!raw_tree.is_empty());
        assert!(cascade.stats().git_hits >= 1);

        server_a.shutdown();
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
    }

    #[test]
    fn git_backed_stacked_access_layers_isolated_push_and_graceful_partial_pull() {
        let home_a = init_named_home("git-layers-a", "owner");
        let home_b = init_named_home("git-layers-b", "client-acme");
        let bare_main = tmp_dir("bare-main");
        let bare_internal = tmp_dir("bare-internal");
        let bare_acme = tmp_dir("bare-acme");
        for b in [&bare_main, &bare_internal, &bare_acme] {
            assert!(Command::new("git")
                .args(["init", "--bare", b.to_str().unwrap()])
                .status()
                .unwrap()
                .success());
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
            .create_git_layer(
                "internal",
                vec!["internal/**".into()],
                Some(bare_internal.to_string_lossy().to_string()),
            )
            .unwrap();
        repo_a
            .create_git_layer(
                "client-acme",
                vec!["clients/acme/**".into()],
                Some(bare_acme.to_string_lossy().to_string()),
            )
            .unwrap();

        fs::write(main_a.join("README.md"), "# Public Core\n").unwrap();
        fs::create_dir_all(main_a.join("internal")).unwrap();
        fs::write(main_a.join("internal/roadmap.md"), "Secret 2027 roadmap\n").unwrap();
        fs::create_dir_all(main_a.join("clients/acme")).unwrap();
        fs::write(main_a.join("clients/acme/config.toml"), "tenant = 'acme'\n").unwrap();

        // Commit-message leak guard MUST refuse mixing across ANY distinct access layers!
        assert!(
            repo_a
                .commit("main", CommitOptions { message: "mixed leak".into(), ..Default::default() })
                .is_err(),
            "leak guard must refuse mixing main + internal + client-acme"
        );

        let main_c = repo_a
            .commit(
                "main",
                CommitOptions {
                    message: "init core".into(),
                    layer: Some("main".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let internal_c = repo_a
            .commit(
                "main",
                CommitOptions {
                    message: "add internal roadmap".into(),
                    layer: Some("internal".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let acme_c = repo_a
            .commit(
                "main",
                CommitOptions {
                    message: "add acme config".into(),
                    layer: Some("client-acme".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        // Upper Git layers record downward-only Layr-Base pointer + canonical 40-char Git SHA-1!
        assert_eq!(internal_c[0].oid.len(), 40);
        assert_eq!(
            internal_c[0].on_base.map(|g| g.to_hex()),
            Some(main_c[0].oid.clone())
        );
        assert!(internal_c[0].message.contains(&format!("Layr-Base: {}", main_c[0].oid)));
        assert_eq!(acme_c[0].oid.len(), 40);

        // Push main to `bare_main` (resolved from project-local layr.toml, NOT global config!)
        let main_push = sync_push(&repo_a, "origin", None).unwrap();
        assert_eq!(main_push.transport, "git");
        assert!(main_push.filtered_layers.contains(&"internal".to_string()));
        assert!(main_push.filtered_layers.contains(&"client-acme".to_string()));

        // Push upper Git layers to their respective dedicated bare Git repos
        let gl_push = sync_push_git_layers(&repo_a, None, "main").unwrap();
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
        assert!(String::from_utf8_lossy(&log_internal.stdout)
            .contains(&format!("Layr-Base: {}", main_c[0].oid)));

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
            repo_b.db.write(|tx| {
                tx.execute(
                    "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'main'",
                    rusqlite::params![serde_json::to_string(&line_b.layer_heads)?],
                )?;
                Ok(())
            }).unwrap();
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
        assert_eq!(
            fs::read_to_string(main_b.join("clients/acme/config.toml")).unwrap(),
            "tenant = 'acme'\n"
        );
        assert!(
            !main_b.join("internal/roadmap.md").exists(),
            "unauthorized layer file must not exist on partial client!"
        );

        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
        let _ = fs::remove_dir_all(&bare_main);
        let _ = fs::remove_dir_all(&bare_acme);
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
        let commit_oid = repo_src
            .commit(
                "main",
                CommitOptions {
                    message: "init".into(),
                    ..Default::default()
                },
            )
            .unwrap()[0]
            .oid
            .clone();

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

        let push_rep = tokio::task::spawn_blocking(move || sync_push(&repo_src, "peer", None))
            .await
            .unwrap()
            .unwrap();
        assert!(
            push_rep.transferred_blobs >= 701,
            "expected >=701 blobs pushed, got {}",
            push_rep.transferred_blobs
        );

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
        assert!(
            pull_rep.transferred_blobs >= 701,
            "expected >=701 blobs pulled, got {}",
            pull_rep.transferred_blobs
        );

        let out_dir = home_dst.join("checked-out");
        repo_dst.pool.checkout_cache_tree(&tree_id, &out_dir).unwrap();
        assert_eq!(
            fs::read_to_string(out_dir.join("obj-0699.rlib")).unwrap(),
            format!("artifact-0699-{}", "x".repeat(512))
        );

        server.shutdown();
        let _ = fs::remove_dir_all(&home_srv);
        let _ = fs::remove_dir_all(&home_src);
        let _ = fs::remove_dir_all(&home_dst);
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
            assert!(st.success(), "git {:?} failed", args);
        };
        run_git(&["init", "-q", "-b", "main"]);
        fs::create_dir_all(git_ws.join("src")).unwrap();
        fs::write(git_ws.join("src/unchanged.rs"), "pub fn a() -> u32 { 1 }\n").unwrap();
        fs::write(git_ws.join("src/changed.rs"), "pub fn b() -> u32 { 2 }\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "base main commit"]);
        let main_oid = String::from_utf8(
            Command::new("git")
                .arg("-C")
                .arg(&git_ws)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        // Advance git_ws to a PR commit P1 editing only `src/changed.rs`.
        fs::write(git_ws.join("src/changed.rs"), "pub fn b() -> u32 { 99 }\n").unwrap();
        run_git(&["add", "src/changed.rs"]);
        run_git(&["commit", "-q", "-m", "pr edit"]);

        // Start PeerServer and authorize src + cli peers.
        let srv_db = open_home_peers_db(&home_srv).unwrap();
        for (h, caps) in [
            (&home_src, vec!["read".into(), "write".into()]),
            (&home_cli, vec!["read".into()]),
        ] {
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
        let server = PeerServer::bind(&home_srv, "127.0.0.1:0", None, None)
            .await
            .unwrap();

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
            adapter: "cargo".to_string(),
            baseline_mtime: old_baseline,
            lockfile_hash: None,
        }
        .save(&target_fixture)
        .unwrap();
        fs::write(
            target_fixture.join("debug/deps/app.d"),
            format!("{old_root}/target/debug/deps/app: {old_root}/src/unchanged.rs\n"),
        )
        .unwrap();
        fs::write(
            target_fixture.join("debug/.fingerprint/app-1234/invoked.timestamp"),
            "ts",
        )
        .unwrap();
        let big_payload: Vec<u8> = (0..(4 * 1024 * 1024 + 321_000))
            .map(|i| ((i * 31) & 0xff) as u8)
            .collect();
        fs::write(target_fixture.join("debug/deps/libbig.rlib"), &big_payload).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            "libbig.rlib",
            target_fixture.join("debug/deps/libbig_alias.rlib"),
        )
        .unwrap();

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
        tokio::task::spawn_blocking(move || sync_push(&repo_src, "peer", Some(true)))
            .await
            .unwrap()
            .unwrap();

        // Stream-fetch directly into `git_ws/target` from fresh `home_cli` (no `layr init`!).
        let peer_url = server.peer_url();
        let home_cli_cl = home_cli.clone();
        let git_ws_cl = git_ws.clone();
        let rep = tokio::task::spawn_blocking(move || {
            stream_fetch_and_warm_cache(
                &home_cli_cl,
                "stream-proj",
                &peer_url,
                None,
                &git_ws_cl,
                "target",
                "target",
                "cargo",
                false,
            )
        })
        .await
        .unwrap()
        .unwrap();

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
        assert_eq!(
            fs::read_link(git_ws.join("target/debug/deps/libbig_alias.rlib"))
                .unwrap()
                .to_str()
                .unwrap(),
            "libbig.rlib"
        );

        // Verify Cargo `.d` path relocation rewrote `/old/ci/build` -> canonical `git_ws`.
        let canon_ws = fs::canonicalize(&git_ws).unwrap();
        let dep_text = fs::read_to_string(git_ws.join("target/debug/deps/app.d")).unwrap();
        assert!(
            dep_text.contains(&canon_ws.to_string_lossy().to_string()),
            "expected relocated dep-info path, got: {dep_text}"
        );
        assert!(!dep_text.contains(old_root));

        // Verify Git-native mtime sync: unchanged.rs <= baseline, changed.rs > baseline!
        let meta = layr_cache::CacheOriginMeta::load(&git_ws.join("target"))
            .unwrap()
            .unwrap();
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

        server.shutdown();
        let _ = fs::remove_dir_all(&home_srv);
        let _ = fs::remove_dir_all(&home_src);
        let _ = fs::remove_dir_all(&home_cli);
        let _ = fs::remove_dir_all(&git_ws);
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
                    tree_id: "ct1".into(),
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
                    tree_id: "ct2".into(),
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
                    tree_id: "ct3".into(),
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
                    tree_id: "ct4".into(),
                    baseline_mtime: 100,
                    bytes: 15,
                    created_at: 100,
                    last_used_at: 100,
                },
            ],
            action_cache: vec![],
            changes: vec![],
            attachments: vec![],
        };
        prune_meta_snapshot_caches(&mut snap, 1);
        assert_eq!(snap.cache_entries.len(), 2);
        assert!(snap
            .cache_entries
            .iter()
            .any(|e| e.commit_oid == "c3" && e.arch == "aarch64"));
        assert!(snap
            .cache_entries
            .iter()
            .any(|e| e.commit_oid == "c1" && e.arch == "x86_64"));
        // c2 is no longer referenced by refs or cache_entries so it is pruned too!
        assert!(!snap.commits.iter().any(|c| c.oid == "c2"));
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

        let server = PeerServer::bind(&home_srv, "127.0.0.1:0", None, None)
            .await
            .unwrap();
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
        let args_a = vec![
            cc.clone(),
            "-c".into(),
            src.to_string_lossy().to_string(),
            "-o".into(),
            out_a.to_string_lossy().to_string(),
        ];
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
        assert!(
            matches!(res_b, ActionExecOutcome::Hit { .. }),
            "expected remote peer hit on Peer B, got {res_b:?}"
        );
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
        let args_c2 = vec![
            cc,
            "-c".into(),
            src2.to_string_lossy().to_string(),
            "-o".into(),
            out_c2.to_string_lossy().to_string(),
        ];
        let res_c2 = ActionCache::exec_compiler_detailed_with_remote(
            &repo_c.pool,
            &repo_c.db,
            &args_c2,
            Some(&rem_c as &dyn ActionCacheRemote),
        )
        .unwrap();
        assert!(matches!(res_c2, ActionExecOutcome::Miss { exit_code: 0, .. }));
        assert!(out_c2.is_file());
        let notice = rem_c
            .last_degraded_notice()
            .expect("expected visible degraded-mode diagnostic when peer is offline");
        assert!(notice.contains("layr-cc: peer_degraded peer=wsl "), "{notice}");
        assert!(notice.contains("falling back to local cache"), "{notice}");
        let c_stats = ActionCache::stats(&repo_c.db).unwrap();
        assert!(
            c_stats.remote_errors >= 1,
            "expected remote_errors >= 1 after offline peer fallback, got {c_stats:?}"
        );

        let _ = fs::remove_dir_all(&home_srv);
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
        let _ = fs::remove_dir_all(&home_c);
        let _ = fs::remove_dir_all(&work);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn meta_snapshot_is_lean_without_action_cache_and_supports_since_ts() {
        let home_srv = tmp_dir("meta-lean-srv");
        let repo_srv = Repo::init(&home_srv, "proj").unwrap();
        let main_dir = PathBuf::from(repo_srv.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("hello.txt"), b"hi\n").unwrap();
        repo_srv
            .commit(
                "main",
                CommitOptions {
                    message: "init".into(),
                    ..Default::default()
                },
            )
            .unwrap();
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

        let server = PeerServer::bind(&home_srv, "127.0.0.1:0", None, None)
            .await
            .unwrap();
        let client = PeerClient::new(
            format!("http://{}", server.local_addr()),
            repo_srv.global_cfg.peer.clone(),
        )
        .unwrap();
        let snap_full = client
            .get_project_meta("proj", None, true)
            .await
            .unwrap();
        assert!(
            snap_full.action_cache.is_empty(),
            "ProjectMetaSnapshot must exclude action_cache rows to keep push/pull lean"
        );
        assert!(!snap_full.commits.is_empty());

        let snap_future = client
            .get_project_meta_since("proj", None, true, Some(4_000_000_000))
            .await
            .unwrap();
        assert!(
            snap_future.commits.is_empty(),
            "since_ts cursor must filter out older commits"
        );

        server.shutdown();
        let _ = fs::remove_dir_all(&home_srv);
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

        let server = PeerServer::bind(&home, "127.0.0.1:0", None, None)
            .await
            .unwrap();
        let client = PeerClient::new(server.http_url(), repo.global_cfg.peer.clone()).unwrap();

        // Exercise live server traffic: health + action miss + action put + action hit.
        let _ = client.health().await.unwrap();
        assert!(client.get_action("demo", "cc:missing_key").await.unwrap().is_none());
        let action_payload = b"compiled-object-bytes-1234567890";
        let action_oid = repo.pool.put_blob(action_payload).unwrap();
        client
            .put_action("demo", "cc:hit_key", &action_oid, action_payload)
            .await
            .unwrap();
        let fetched = client.get_action("demo", "cc:hit_key").await.unwrap();
        assert!(fetched.is_some());

        // Scrape unauthenticated GET /metrics directly via reqwest to inspect Content-Type + body.
        let http = reqwest::Client::new();
        let resp = http
            .get(format!("{}/metrics", server.http_url()))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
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
        let _ = fs::remove_dir_all(&home);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn revoke_caps_and_revoke_peer_immediately_block_peer_server_requests() {
        let home_a = init_named_home("revoke-a", "studio-a");
        let home_b = init_named_home("revoke-b", "studio-b");
        let _repo_a = Repo::init(&home_a, "demo").unwrap();

        let pair_state = Arc::new(PeerPairState::generate(
            DEFAULT_PAIR_TTL_SECS,
            vec![],
            Some("demo".into()),
        ));
        let code = pair_state.code();
        let server = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), None)
            .await
            .unwrap();

        pair_with_peer_async(
            &home_b,
            Some("demo"),
            &server.local_addr().to_string(),
            &code,
            vec![],
        )
        .await
        .unwrap();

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

        // Revoke `write` from peer B -> returns remaining caps without `write`.
        let remaining = revoke_caps(&home_db, &cfg_b.peer.id, &["write".into()]).unwrap();
        assert!(remaining.contains(&"read".to_string()));
        assert!(!remaining.contains(&"write".to_string()));

        // PeerServer immediately rejects write with 403 Forbidden while read still succeeds!
        let blob_id_2 = pool_b.put_blob(b"blocked-write-payload").unwrap();
        let raw_frame_2 = pool_b.get_blob_raw_frame(&blob_id_2).unwrap();
        let write_err = client_b
            .put_blob(&blob_id_2, &raw_frame_2, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            write_err.contains("403"),
            "expected 403 Forbidden after revoking write cap, got: {write_err}"
        );
        client_b.has_objects(&[blob_id], &[]).await.unwrap();

        // Revoke peer B completely -> returns true, then false on repeat.
        assert!(revoke_peer(&home_db, &cfg_b.peer.id).unwrap());
        assert!(!revoke_peer(&home_db, &cfg_b.peer.id).unwrap());

        // PeerServer immediately rejects ALL requests from peer B with 401 Unauthorized!
        let read_err = client_b
            .has_objects(&[blob_id], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(
            read_err.contains("401"),
            "expected 401 Unauthorized after revoking peer, got: {read_err}"
        );

        server.shutdown();
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
    }

    #[test]
    fn rotate_private_layer_key_replaces_active_key_archives_old_and_tracks_peers() {
        let home_a = init_named_home("rot-a", "studio-a");
        let home_keep = init_named_home("rot-keep", "studio-keep");
        let home_drop = init_named_home("rot-drop", "studio-drop");

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        repo_a
            .create_private_layer("private", vec![".env*".into()])
            .unwrap();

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
            repo_a
                .grant_layer_to_peer(
                    "private",
                    &cfg.peer.id,
                    &cfg.peer.box_public_bytes().unwrap(),
                )
                .unwrap();
        }

        // Revoke `layer:private` from `studio-drop`, then rotate the key.
        revoke_caps(&home_db, &cfg_drop.peer.id, &["layer:private".into()]).unwrap();
        let rep = rotate_private_layer_key(&repo_a, "private").unwrap();

        assert_eq!(rep.layer, "private");
        assert_eq!(rep.old_key_id, old_key.key_id());
        assert_ne!(rep.new_key_id, rep.old_key_id);
        assert_eq!(rep.archived_key_count, 1);
        assert_eq!(
            rep.history_path,
            repo_a.project_dir.join("keys").join("private.history.json")
        );
        assert_eq!(rep.authorized_peers, vec![cfg_keep.peer.id.clone()]);
        assert_eq!(rep.revoked_peers, vec![cfg_drop.peer.id.clone()]);

        // Active key in `repo_a.layer_keys()` is brand-new and 32 bytes.
        let new_key = repo_a.layer_keys().unwrap().remove("private").unwrap();
        assert_ne!(new_key, old_key);
        assert_eq!(new_key.key_id(), rep.new_key_id);

        // History file archives the exact prior base64 key.
        let archived: Vec<String> =
            serde_json::from_str(&fs::read_to_string(&rep.history_path).unwrap()).unwrap();
        assert_eq!(archived, vec![old_key.to_base64()]);

        // `studio-keep` can unwrap the new key; `studio-drop` was stripped from wrapped_keys.
        let layer_rec = repo_a
            .list_layers()
            .unwrap()
            .into_iter()
            .find(|l| l.name == "private")
            .unwrap();
        assert!(layer_rec
            .wrapped_keys
            .iter()
            .all(|wk| wk.peer_id != cfg_drop.peer.id));
        let keep_wk = layer_rec
            .wrapped_keys
            .iter()
            .find(|wk| wk.peer_id == cfg_keep.peer.id)
            .expect("authorized peer should receive wrapped copy of rotated key");
        let unwrapped_keep = layr_objects::unwrap_layer_key(
            keep_wk,
            "private",
            &cfg_keep.peer.box_secret_bytes().unwrap(),
        )
        .unwrap();
        assert_eq!(unwrapped_keep, new_key);

        // Second rotation appends to history without overwriting the first archived key.
        let rep2 = rotate_private_layer_key(&repo_a, "private").unwrap();
        assert_eq!(rep2.archived_key_count, 2);
        let archived2: Vec<String> =
            serde_json::from_str(&fs::read_to_string(&rep2.history_path).unwrap()).unwrap();
        assert_eq!(archived2, vec![old_key.to_base64(), new_key.to_base64()]);

        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_keep);
        let _ = fs::remove_dir_all(&home_drop);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn role_based_invite_pairing_contributor_grants_only_read_write_and_no_private_layers() {
        assert_eq!(caps_for_role("reader").unwrap(), vec!["read"]);
        assert_eq!(caps_for_role("contributor").unwrap(), vec!["read", "write"]);
        assert_eq!(
            caps_for_role("admin").unwrap(),
            vec!["read", "write", "run"]
        );
        assert!(caps_for_role("superuser").is_err());

        let home_a = init_named_home("role-pair-a", "studio-a");
        let home_b = init_named_home("role-pair-b", "studio-contrib");
        let home_r = init_named_home("role-pair-r", "studio-reader");

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        repo_a
            .create_private_layer("private", vec![".env*".into()])
            .unwrap();

        let contributor_caps = caps_for_role("contributor").unwrap();
        let pair_state = Arc::new(PeerPairState::generate_with_caps(
            DEFAULT_PAIR_TTL_SECS,
            contributor_caps,
            vec![],
            Some("demo".into()),
        ));
        let code = pair_state.code();

        let server = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), None)
            .await
            .unwrap();

        // Contributor tries to request `private` layer during pairing — must NOT be unlocked!
        let outcome = pair_with_peer_async(
            &home_b,
            Some("demo"),
            &server.local_addr().to_string(),
            &code,
            vec!["private".into()],
        )
        .await
        .unwrap();
        assert!(
            outcome.unlocked_layers.is_empty(),
            "contributor invite without private layer must not unlock private layers"
        );
        assert_eq!(
            outcome.remote_policy.layers,
            vec!["main".to_string()]
        );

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
        assert!(
            run_err.contains("403"),
            "contributor must be denied remote_run with 403, got: {run_err}"
        );

        let snap = client_b
            .get_project_meta("demo", Some(&["main".into(), "private".into()]), true)
            .await
            .unwrap();
        assert_eq!(
            snap.layers.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(),
            vec!["main"]
        );

        // Also verify `reader` role grants ONLY `read` and blocks `put_blob` with 403!
        server.shutdown();
        let reader_state = Arc::new(PeerPairState::generate_with_caps(
            DEFAULT_PAIR_TTL_SECS,
            caps_for_role("reader").unwrap(),
            vec![],
            Some("demo".into()),
        ));
        let reader_code = reader_state.code();
        let server2 = PeerServer::bind(&home_a, "127.0.0.1:0", Some(reader_state), None)
            .await
            .unwrap();
        pair_with_peer_async(
            &home_r,
            Some("demo"),
            &server2.local_addr().to_string(),
            &reader_code,
            vec!["private".into()],
        )
        .await
        .unwrap();
        let cfg_r = GlobalConfig::load_or_init(&home_r).unwrap();
        let registered_r = get_peer(&home_db, &cfg_r.peer.id).unwrap().unwrap();
        assert_eq!(registered_r.caps, vec!["read".to_string()]);
        let client_r = PeerClient::new(server2.http_url(), cfg_r.peer.clone()).unwrap();
        client_r.has_objects(&[blob_id], &[]).await.unwrap();
        let reader_write_err = client_r
            .put_blob(&blob_id, &frame, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            reader_write_err.contains("403"),
            "reader must be denied put_blob with 403, got: {reader_write_err}"
        );

        server2.shutdown();
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
        let _ = fs::remove_dir_all(&home_r);
    }

    #[tokio::test]
    async fn asset_layer_e2ee_zero_leak_and_pairing_preserves_visibility() {
        let home_a = tmp_dir("asset-a");
        let home_b = tmp_dir("asset-b");
        let bare = tmp_dir("asset-bare-git");
        let _ = fs::remove_dir_all(&bare);
        fs::create_dir_all(&bare).unwrap();
        assert!(Command::new("git")
            .args(["init", "--bare", "-b", "main"])
            .current_dir(&bare)
            .status()
            .unwrap()
            .success());

        let repo_a = Repo::init(&home_a, "studio").unwrap();
        let main_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        fs::write(main_a.join("README.md"), "public\n").unwrap();
        repo_a
            .commit(
                "main",
                CommitOptions {
                    message: "init".into(),
                    ..Default::default()
                },
            )
            .unwrap();

        repo_a
            .create_asset_layer("assets", vec!["assets/**".into()], Some(16))
            .unwrap();
        fs::create_dir_all(main_a.join("assets")).unwrap();
        fs::write(main_a.join("assets/model.glb"), b"SECRET-ASSET-BYTES").unwrap();
        repo_a
            .commit(
                "main",
                CommitOptions {
                    message: "add hero asset".into(),
                    layer: Some("assets".into()),
                    ..Default::default()
                },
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
        let explicit_err = sync_push_layers(&repo_a, "github", Some(&["assets".into()]), None)
            .unwrap_err()
            .to_string();
        assert!(
            explicit_err.contains("zero-leak"),
            "explicit push of asset layer to git remote must fail zero-leak guard: {explicit_err}"
        );

        // 2. Pairing with `layer:assets` grants wrapped key AND preserves `LayerVisibility::Asset`!
        let pair_state = Arc::new(PeerPairState::generate(
            DEFAULT_PAIR_TTL_SECS,
            vec!["assets".into()],
            Some("studio".into()),
        ));
        let code = pair_state.code();
        let server = PeerServer::bind(&home_a, "127.0.0.1:0", Some(pair_state), None)
            .await
            .unwrap();
        let outcome = pair_with_peer_async(
            &home_b,
            Some("studio"),
            &server.local_addr().to_string(),
            &code,
            vec!["assets".into()],
        )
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
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
        let _ = fs::remove_dir_all(&bare);
    }
}
