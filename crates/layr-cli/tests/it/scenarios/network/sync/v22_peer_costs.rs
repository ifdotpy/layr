use anyhow::Result;
use layr_core::{CacheSyncPolicy, GlobalConfig, RemotePolicyConfig, Repo, SyncMode};
use layr_net::{DEFAULT_PAIR_TTL_SECS, PeerPairState, PeerServer, pair_with_peer_async};
use layr_objects::cost::Cost;
use layr_testkit::{Sandbox, assert_cost};
use std::fs;
use std::sync::Arc;

use crate::support::layr_bin;

/// Peer v2.2 sync enforces O(1) idle pull (304), O(1) 1-line push across 5x history, and batched cache fetch.
#[test]
fn peer_v22_sync_and_ondemand_cache_cost_contracts() -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let sb_srv = Sandbox::new("v22-cost-srv")?;
    let sb_a = Sandbox::new("v22-cost-a")?;
    let sb_b = Sandbox::new("v22-cost-b")?;

    let _ = GlobalConfig::load_or_init(sb_srv.home())?;
    let _ = GlobalConfig::load_or_init(sb_a.home())?;
    let _ = GlobalConfig::load_or_init(sb_b.home())?;

    let pair_a = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec!["*".into()], Some("demo".into())));
    let code_a = pair_a.code();
    let server = rt.block_on(PeerServer::bind(sb_srv.home(), "127.0.0.1:0", Some(pair_a), None))?;
    let url = server.peer_url();
    rt.block_on(pair_with_peer_async(sb_a.home(), Some("demo"), &server.local_addr().to_string(), &code_a, vec!["*".into()]))?;

    // Register peer B in server trust store & configure both clients with `caches = on-demand`.
    let pair_b = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec!["*".into()], Some("demo".into())));
    let code_b = pair_b.code();
    let server_b = rt.block_on(PeerServer::bind(sb_srv.home(), "127.0.0.1:0", Some(pair_b), None))?;
    rt.block_on(pair_with_peer_async(sb_b.home(), Some("demo"), &server_b.local_addr().to_string(), &code_b, vec!["*".into()]))?;
    server_b.shutdown();

    for sb in [&sb_a, &sb_b] {
        let mut cfg = GlobalConfig::load_or_init(sb.home())?;
        cfg.remotes.insert(
            "hub".into(),
            RemotePolicyConfig {
                url: url.clone(),
                priority: 1,
                caches: CacheSyncPolicy::OnDemand,
                layers: vec!["*".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        cfg.save(sb.home())?;
    }

    // Seed 30 commits on A and push to hub.
    sb_a.layr(layr_bin(), None, ["new", "demo"]).ok()?;
    let main_a = sb_a.home().join("projects/demo/lines/main");
    for i in 0..30 {
        fs::write(main_a.join("counter.txt"), format!("v{i}\n"))?;
        sb_a.layr(layr_bin(), Some(&main_a), ["snap", "-m", &format!("c{i}")]).ok()?;
    }
    sb_a.layr(layr_bin(), Some(&main_a), ["push", "hub"]).ok()?;

    // B initializes project, pulls once (hydrates + saves cursor), then runs idle pull -> 304!
    sb_b.layr(layr_bin(), None, ["new", "demo"]).ok()?;
    let main_b = sb_b.home().join("projects/demo/lines/main");
    sb_b.layr(layr_bin(), Some(&main_b), ["pull", "hub", "--fetch-only"]).ok()?;
    let (_, c_idle) = sb_b.layr(layr_bin(), Some(&main_b), ["pull", "hub", "--fetch-only"]).measure()?;
    assert_cost!(c_idle, { NetRequests == 1, NetBytesReceived == 0, ObjectReads == 0 });

    // 1-line push at 30 commits.
    fs::write(main_a.join("counter.txt"), "v30-edit\n")?;
    sb_a.layr(layr_bin(), Some(&main_a), ["snap", "-m", "small-30"]).ok()?;
    let (_, c_push30) = sb_a.layr(layr_bin(), Some(&main_a), ["push", "hub"]).measure()?;
    assert_cost!(c_push30, { NetRequests <= 3, NetBytesSent <= 12_000 });

    // Add 120 more commits (150 total = 5x history), push, then measure a 1-line push: stays O(1)!
    for i in 31..150 {
        fs::write(main_a.join("counter.txt"), format!("v{i}\n"))?;
        sb_a.layr(layr_bin(), Some(&main_a), ["snap", "-m", &format!("c{i}")]).ok()?;
    }
    sb_a.layr(layr_bin(), Some(&main_a), ["push", "hub"]).ok()?;
    fs::write(main_a.join("counter.txt"), "v150-edit\n")?;
    sb_a.layr(layr_bin(), Some(&main_a), ["snap", "-m", "small-150"]).ok()?;
    // 1-line push at 150 commits stays O(1) in requests, bytes, hashing, and transcoding.
    let (_, c_push150) = sb_a.layr(layr_bin(), Some(&main_a), ["push", "hub"]).measure()?;
    assert_cost!(c_push150, { NetRequests <= 3, NetBytesSent <= 12_000, ObjectBytesHashed <= 65_536, ObjectBytesTranscoded <= 65_536 });
    assert!(
        c_push150.get(Cost::ObjectReads) <= c_push30.get(Cost::ObjectReads).saturating_mul(2).max(16),
        "1-line push ObjectReads must stay O(1) across 5x history: 30={} vs 150={}",
        c_push30.get(Cost::ObjectReads),
        c_push150.get(Cost::ObjectReads)
    );

    // B catches up to commit 150 via Kind-3 pack-per-batch receive, then pulls the 50-file cache.
    let (_, c_catchup) = sb_b.layr(layr_bin(), Some(&main_b), ["pull", "hub", "--fetch-only"]).measure()?;
    assert_cost!(c_catchup, { GitPacksWritten >= 1, NetRequests <= 8 });
    assert_eq!(c_catchup.get(Cost::NetObjectsReceived), c_catchup.get(Cost::ObjectsWritten));

    // Seed a 50-file build cache on A + push `--caches`, then pull `--caches` on B and verify
    // batched transfer with zero duplicate downloads (`NetObjectsReceived == ObjectsWritten`).
    let repo_a = Repo::open(sb_a.home(), "demo")?;
    let head = repo_a.get_ref("main", "refs/heads/main")?.unwrap().target_oid;
    let cache_dir = sb_a.dir().join("cache-src");
    fs::create_dir_all(&cache_dir)?;
    for i in 0..50 {
        fs::write(cache_dir.join(format!("obj-{i:02}.o")), format!("artifact-content-{i:04}-padding"))?;
    }
    let (tree_id, bytes) = repo_a.pool.ingest_dir_as_cache_tree(&cache_dir)?;
    repo_a.db.write(|tx| {
        tx.execute(
            "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at) VALUES(?1,'cargo','linux','x86_64','rustc',?2,0,?3,200,200)",
            rusqlite::params![head, tree_id.to_hex(), bytes as i64],
        )?;
        Ok(())
    })?;
    sb_a.layr(layr_bin(), Some(&main_a), ["push", "hub", "--caches"]).ok()?;

    let (_, c_cache_pull) = sb_b.layr(layr_bin(), Some(&main_b), ["pull", "hub", "--caches"]).measure()?;
    assert_cost!(c_cache_pull, { NetRequests <= 5, NetObjectsReceived <= 55 });
    assert_eq!(c_cache_pull.get(Cost::NetObjectsReceived), c_cache_pull.get(Cost::ObjectsWritten));
    let out_dir = sb_b.dir().join("restored-cache");
    Repo::open(sb_b.home(), "demo")?.pool.checkout_cache_tree(&tree_id, &out_dir)?;
    assert_eq!(fs::read_to_string(out_dir.join("obj-49.o"))?, "artifact-content-0049-padding");

    server.shutdown();
    Ok(())
}
