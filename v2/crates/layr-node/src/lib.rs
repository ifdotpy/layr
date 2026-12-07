//! `layr-node`: Cluster node runtime for:
//! - Phase 1: Instant `<100ms` CoW mounts (`EROFS + NBD + overlayfs`, writable 64 KiB block-CoW
//!   `ext4` for `PGDATA`, and 32-byte `freeze` handoff)
//! - Phase 2: Zero-Docker `layr image compose` + `containerd` `layr-snapshotter`
//! - Phase 3: Sound VFS memoization (`layr memo run` with `ENOENT` + Ed25519 attestation) &
//!   instant crash-state snapshots (`layr debug freeze` / `restore`).

pub mod block_store;
pub mod client;
pub mod daemon;
pub mod debug;
pub mod erofs;
pub mod image;
pub mod memo;
pub mod nbd;
pub mod snapshotter;

pub use block_store::{
    hotset_file_path, load_hotset_indices, save_hotset_indices, BlockBackend, ChunkStats,
    ChunkedBlockDevice, CowBlockDevice, FetchTier, HotsetRecorder, RemoteChunkFetcher,
    HOTSET_MAX_CHUNKS, HOTSET_RECORD_WINDOW,
};
pub use client::{node_freeze, node_health, node_mount, node_unmount, DEFAULT_NODE_SOCKET};
pub use daemon::{
    run_node_daemon, spawn_metrics_server, DaemonState, FreezeRequest, FreezeResponse,
    MountRequest, MountResponse, NodeDaemonConfig, NodeHealthResponse, UnmountRequest,
    PROMETHEUS_CONTENT_TYPE,
};
pub use debug::{
    debug_freeze, debug_restore, DebugFreezeReport, DebugFreezeSpec, DebugRestoreReport,
    DebugSnapshotBody, DebugSnapshotManifest,
};
pub use erofs::{
    build_erofs_tree_to_pool, build_raw_ext4_tree_to_pool, extract_erofs_bytes, verify_erofs_bytes,
    BlockImageKind, BlockImageManifest, ErofsBuildReport, DEFAULT_CACHE_CHUNK_SIZE,
    DEFAULT_IMAGE_CHUNK_SIZE, IMAGE_ENTRY_EROFS, IMAGE_ENTRY_EXT4, IMAGE_ENTRY_MANIFEST,
};
pub use image::{
    build_layr_oci_artifacts, compose_and_publish_image, ImageComposeReport, ImageComposeSpec,
    ANNO_LAYR_PEER, ANNO_LAYR_PROJECT, ANNO_LAYR_S3, ANNO_LAYR_TOTAL_BYTES, ANNO_LAYR_TREE_ID,
};
pub use memo::{
    run_memoized, verify_attestation_against_workspace, MemoRunReport, MemoRunSpec, VfsAttestation,
    VfsAttestationBody,
};
pub use nbd::{attach_nbd, ensure_nbd_module, serve_nbd_stream, AttachedNbd};
pub use snapshotter::{run_snapshotter_server, SnapshotterConfig};

#[cfg(test)]
mod tests {
    use super::*;
    use layr_objects::{ObjectPool, Tree};
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn tmp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "layr-node-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn erofs_roundtrip_large_dir_symlink_and_chunked_nbd_read() {
        let dir = tmp_dir("erofs-nbd");
        let src = dir.join("src");
        fs::create_dir_all(src.join("deps")).unwrap();
        fs::create_dir_all(src.join("nested/deep")).unwrap();

        // Populate 200 files so directory blocks span multiple 4 KiB pages + large multi-chunk file.
        for i in 0..200 {
            let fname = format!("libcrate_{i:04}-abcdef0123456789.rmeta");
            fs::write(src.join("deps").join(fname), format!("payload-{i}")).unwrap();
        }
        let big_payload: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
        fs::write(src.join("nested/deep/big.rlib"), &big_payload).unwrap();
        fs::write(src.join("empty.txt"), b"").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("nested/deep/big.rlib", src.join("link.rlib")).unwrap();

        let pool = ObjectPool::open(dir.join("pool")).unwrap();
        let baseline = 1_796_500_000i64;
        let rep = build_erofs_tree_to_pool(
            &src,
            baseline,
            1001,
            1001,
            DEFAULT_IMAGE_CHUNK_SIZE,
            Some("/home/runner/_work/fieldview/fieldview".to_string()),
            &pool,
        )
        .unwrap();

        assert!(rep.manifest.total_bytes >= 150 * 1024);
        assert!(rep.chunk_count >= 3);
        assert_eq!(rep.manifest.baseline_mtime, baseline);
        assert!(rep.manifest.hot_data_chunks >= rep.manifest.metadata_chunks);

        // Reassemble via ChunkedBlockDevice (simulating lazy paging) and verify every file!
        let tree = Tree::decode(&pool.get_blob(&rep.tree_id).unwrap()).unwrap();
        let img_oid = tree.entries.get(IMAGE_ENTRY_EROFS).unwrap().object_id.unwrap();
        let cm = pool.get_chunk_manifest(&img_oid).unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let dev = Arc::new(ChunkedBlockDevice::new(
            rep.manifest.clone(),
            cm.chunks,
            pool.clone(),
            RemoteChunkFetcher::None,
            rt.handle().clone(),
            32,
            Arc::new(ChunkStats::default()),
        ));

        let mut full_img = vec![0u8; rep.manifest.total_bytes as usize];
        dev.read_at(0, &mut full_img).unwrap();

        assert_eq!(verify_erofs_bytes(&full_img, "deps/libcrate_0000-abcdef0123456789.rmeta").unwrap(), b"payload-0");
        assert_eq!(verify_erofs_bytes(&full_img, "deps/libcrate_0199-abcdef0123456789.rmeta").unwrap(), b"payload-199");
        assert_eq!(verify_erofs_bytes(&full_img, "nested/deep/big.rlib").unwrap(), big_payload);
        assert_eq!(verify_erofs_bytes(&full_img, "empty.txt").unwrap(), b"");
        #[cfg(unix)]
        assert_eq!(verify_erofs_bytes(&full_img, "link.rlib").unwrap(), b"nested/deep/big.rlib");

        // Now test writable 64 KiB CowBlockDevice over NBD wire protocol!
        let cow = Arc::new(CowBlockDevice::create(dev, dir.join("pod.cow")).unwrap());
        let (mut cli, srv) = UnixStream::pair().unwrap();
        let cow_srv = cow.clone();
        let handle = std::thread::spawn(move || serve_nbd_stream(srv, cow_srv).unwrap());

        // Write 16 bytes at offset 65536 (block 1) and verify readback + single dirty block!
        let marker = b"POSTGRES-WAL-OK!";
        let mut wreq = [0u8; 28];
        wreq[0..4].copy_from_slice(&nbd::NBD_REQUEST_MAGIC.to_be_bytes());
        wreq[6..8].copy_from_slice(&nbd::NBD_CMD_WRITE.to_be_bytes());
        wreq[8..16].copy_from_slice(&1u64.to_be_bytes());
        wreq[16..24].copy_from_slice(&65536u64.to_be_bytes());
        wreq[24..28].copy_from_slice(&(marker.len() as u32).to_be_bytes());
        cli.write_all(&wreq).unwrap();
        cli.write_all(marker).unwrap();
        let mut rep_hdr = [0u8; 16];
        cli.read_exact(&mut rep_hdr).unwrap();
        assert_eq!(u32::from_be_bytes(rep_hdr[0..4].try_into().unwrap()), nbd::NBD_REPLY_MAGIC);
        assert_eq!(u32::from_be_bytes(rep_hdr[4..8].try_into().unwrap()), 0);
        assert_eq!(cow.dirty_block_count(), 1);

        // Read back the modified 16 bytes over NBD
        let mut rreq = [0u8; 28];
        rreq[0..4].copy_from_slice(&nbd::NBD_REQUEST_MAGIC.to_be_bytes());
        rreq[6..8].copy_from_slice(&nbd::NBD_CMD_READ.to_be_bytes());
        rreq[8..16].copy_from_slice(&2u64.to_be_bytes());
        rreq[16..24].copy_from_slice(&65536u64.to_be_bytes());
        rreq[24..28].copy_from_slice(&(marker.len() as u32).to_be_bytes());
        cli.write_all(&rreq).unwrap();
        cli.read_exact(&mut rep_hdr).unwrap();
        assert_eq!(u32::from_be_bytes(rep_hdr[4..8].try_into().unwrap()), 0);
        let mut got = [0u8; 16];
        cli.read_exact(&mut got).unwrap();
        assert_eq!(&got, marker);

        // Send NBD_CMD_DISC
        let mut dreq = [0u8; 28];
        dreq[0..4].copy_from_slice(&nbd::NBD_REQUEST_MAGIC.to_be_bytes());
        dreq[6..8].copy_from_slice(&nbd::NBD_CMD_DISC.to_be_bytes());
        cli.write_all(&dreq).unwrap();
        handle.join().unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn phase2_image_compose_oci_manifest_and_extract_roundtrip() {
        let dir = tmp_dir("phase2-img");
        let layer1 = dir.join("layer1");
        let layer2 = dir.join("layer2");
        fs::create_dir_all(layer1.join("usr/bin")).unwrap();
        fs::create_dir_all(layer2.join("app")).unwrap();
        fs::write(layer1.join("usr/bin/hello"), b"#!/bin/sh\necho hi\n").unwrap();
        fs::write(layer2.join("app/config.json"), b"{\"ok\":true}").unwrap();

        let home = dir.join("home");
        let pool = ObjectPool::open(home.join("objects")).unwrap();
        let mut spec = ImageComposeSpec {
            layers: vec![layer1, layer2],
            project: "fieldview".into(),
            arch: "arm64".into(),
            os: "linux".into(),
            entrypoint: vec!["/usr/bin/hello".into()],
            cmd: vec![],
            env: vec!["RUST_LOG=info".into()],
            workdir: "/app".into(),
            user: "1001:1001".into(),
            peer_url: None,
            s3_url: None,
            oci_ref: None,
            oci_auth_token: None,
        };
        let rep = compose_and_publish_image(&home, &pool, &spec).unwrap();
        assert!(rep.file_count >= 2);
        assert!(rep.chunk_count >= 1);

        spec.peer_url = Some("peer://layr-cache:7420".into());
        let (layer_gz, _ld, _cfg, _cd, manifest_bytes, _md) =
            build_layr_oci_artifacts(&spec, &rep.tree_id, rep.total_bytes).unwrap();
        assert!(layer_gz.len() < 256, "stub layer must be tiny, got {}", layer_gz.len());
        assert!(
            manifest_bytes.len() < 2048,
            "OCI manifest must be <2 KiB, got {} bytes",
            manifest_bytes.len()
        );
        let manifest_str = String::from_utf8(manifest_bytes).unwrap();
        assert!(manifest_str.contains(ANNO_LAYR_TREE_ID));
        assert!(manifest_str.contains(&rep.tree_id));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn phase3_memo_run_ed25519_hit_miss_and_enoent_soundness() {
        let dir = tmp_dir("phase3-memo");
        let home = dir.join("home");
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("input.txt"), b"v1").unwrap();
        fs::write(ws.join("unrelated.txt"), b"zzz").unwrap();

        let spec = MemoRunSpec {
            project: "demo".into(),
            name: "unit-check".into(),
            workspace: ws.clone(),
            command: vec![
                "sh".into(),
                "-c".into(),
                "cat input.txt; test -f override.toml && echo HAS_OVERRIDE || echo NO_OVERRIDE"
                    .into(),
            ],
            env_keys: vec![],
            exclude_prefixes: vec![".git".into()],
            remote_url: None,
            cache_failures: false,
            no_cache: false,
            extra_inputs: vec!["input.txt".into()],
        };

        // 1. Cold run -> MISS + signs Ed25519 attestation
        let r1 = run_memoized(&home, &spec).unwrap();
        assert!(!r1.hit);
        assert_eq!(r1.exit_code, 0);
        assert!(r1.stdout.contains("v1"));
        assert!(r1.stdout.contains("NO_OVERRIDE"));

        // 2. Re-run unchanged -> HIT with verified Ed25519 attestation!
        let r2 = run_memoized(&home, &spec).unwrap();
        assert!(r2.hit, "expected memo hit on identical workspace");
        assert!(r2.attestation_verified);
        assert_eq!(r2.exit_code, 0);
        assert_eq!(r2.stdout, r1.stdout);

        // 3. Modify read input -> MUST MISS!
        fs::write(ws.join("input.txt"), b"v2").unwrap();
        let r3 = run_memoized(&home, &spec).unwrap();
        assert!(!r3.hit, "expected memo miss after modifying input.txt");
        assert!(r3.stdout.contains("v2"));

        // 4. Directly verify ENOENT negative-lookup soundness + Ed25519 tamper rejection!
        let att_path = home
            .join("memo_cache")
            .join(format!("att-{}.json", r3.attestation_id));
        let mut att: VfsAttestation =
            serde_json::from_slice(&fs::read(&att_path).unwrap()).unwrap();
        // Re-sign with explicit negative path `override.toml` (tests ENOENT logic on macOS & Linux)
        let cfg = layr_core::GlobalConfig::load_or_init(&home).unwrap();
        att.body.negative_paths = vec!["override.toml".into()];
        let canon = serde_json::to_vec(&att.body).unwrap();
        att.signature = cfg.peer.sign_bytes(&canon).unwrap();
        assert!(verify_attestation_against_workspace(&ws, &att).is_ok());

        // Creating previously-ENOENT `override.toml` MUST invalidate attestation!
        fs::write(ws.join("override.toml"), b"override=true").unwrap();
        let err = verify_attestation_against_workspace(&ws, &att).unwrap_err();
        assert!(err.contains("ENOENT path now exists"), "unexpected err: {err}");
        fs::remove_file(ws.join("override.toml")).unwrap();

        // Tampering signature MUST fail verification!
        att.signature = "AAAA".into();
        let sig_err = verify_attestation_against_workspace(&ws, &att).unwrap_err();
        assert!(
            sig_err.contains("signature") || sig_err.contains("FAILED"),
            "unexpected sig err: {sig_err}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn phase3_debug_freeze_and_restore_roundtrip() {
        let dir = tmp_dir("phase3-debug");
        let home = dir.join("home");
        let crash_dir = dir.join("crash-artifacts");
        fs::create_dir_all(crash_dir.join("logs")).unwrap();
        fs::write(crash_dir.join("logs/panic.log"), b"thread panicked at sql.rs:42\n").unwrap();
        fs::write(crash_dir.join("core.txt"), b"register dump").unwrap();

        let pool = ObjectPool::open(home.join("objects")).unwrap();
        let frep = debug_freeze(
            &home,
            &pool,
            &DebugFreezeSpec {
                project: "fieldview".into(),
                pod_id: Some("runner-xyz".into()),
                node_socket: None,
                capture_dir: Some(crash_dir),
                workspace: None,
                command: Some("cargo test -p backend".into()),
                exit_code: Some(101),
                notes: Some("flaky pg test".into()),
                remote_url: None,
            },
        )
        .unwrap();
        assert_eq!(frep.state_id.len(), 64);
        assert!(frep.file_count >= 2);

        let out_dir = dir.join("restored");
        let rrep = debug_restore(
            &home,
            &pool,
            "fieldview",
            &frep.state_id,
            &out_dir,
            None,
            None,
            false,
        )
        .unwrap();
        assert!(rrep.signature_verified);
        assert_eq!(rrep.extracted_files, 2);
        assert_eq!(
            fs::read_to_string(out_dir.join("state/logs/panic.log")).unwrap(),
            "thread panicked at sql.rs:42\n"
        );
        assert_eq!(rrep.metadata.exit_code, Some(101));
        assert!(out_dir.join("DEBUG_META.json").is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hotset_record_persist_reload_and_prefetch_enqueues_exact_chunks() {
        let dir = tmp_dir("hotset");
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        // Create enough data (> 6 x 64 KiB chunks) so we have distinct cold data chunks beyond metadata.
        for i in 0..8 {
            let payload: Vec<u8> = (0..(64 * 1024))
                .map(|b| ((b + i * 31) % 251) as u8)
                .collect();
            fs::write(src.join(format!("blob_{i:02}.bin")), &payload).unwrap();
        }

        let data_root = dir.join("node-data");
        let pool = ObjectPool::open(data_root.join("objects")).unwrap();
        let rep = build_erofs_tree_to_pool(
            &src,
            1_796_500_000,
            1001,
            1001,
            DEFAULT_IMAGE_CHUNK_SIZE,
            None,
            &pool,
        )
        .unwrap();
        assert!(rep.chunk_count >= 8, "expected >= 8 chunks, got {}", rep.chunk_count);

        let tree = Tree::decode(&pool.get_blob(&rep.tree_id).unwrap()).unwrap();
        let img_oid = tree.entries.get(IMAGE_ENTRY_EROFS).unwrap().object_id.unwrap();
        let cm = pool.get_chunk_manifest(&img_oid).unwrap();
        let tree_hex = rep.tree_id.to_hex();

        let rt = tokio::runtime::Runtime::new().unwrap();

        // Mount #1: access specific non-sequential chunks (with duplicates) during learning window.
        let stats1 = Arc::new(ChunkStats::default());
        let dev1 = ChunkedBlockDevice::new(
            rep.manifest.clone(),
            cm.chunks.clone(),
            pool.clone(),
            RemoteChunkFetcher::None,
            rt.handle().clone(),
            32,
            stats1,
        )
        .with_hotset(tree_hex.clone(), data_root.clone());

        let _ = dev1.load_chunk(5).unwrap();
        let _ = dev1.load_chunk(2).unwrap();
        let _ = dev1.load_chunk(7).unwrap();
        let _ = dev1.load_chunk(2).unwrap(); // duplicate should not be recorded twice
        let flushed = dev1.flush_hotset().unwrap();
        assert_eq!(flushed, 3);

        // Recording after flush/close must be ignored.
        dev1.record_chunk_access(4);
        assert_eq!(dev1.flush_hotset().unwrap(), 3);

        let hs_path = hotset_file_path(&data_root, &tree_hex);
        assert!(hs_path.is_file(), "expected hotset file at {}", hs_path.display());
        assert_eq!(load_hotset_indices(&hs_path).unwrap(), vec![5, 2, 7]);
        // Ensure atomic tmp+rename left no stray .tmp files.
        let hotset_dir = hs_path.parent().unwrap();
        for entry in fs::read_dir(hotset_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.contains(".tmp."), "stray temp file left behind: {name}");
        }

        // Mount #2: fresh device with cold RAM LRU loads learned hotset and enqueues exact chunks.
        let stats2 = Arc::new(ChunkStats::default());
        let dev2 = ChunkedBlockDevice::new(
            rep.manifest.clone(),
            cm.chunks.clone(),
            pool.clone(),
            RemoteChunkFetcher::None,
            rt.handle().clone(),
            32,
            stats2.clone(),
        )
        .with_hotset(tree_hex.clone(), data_root.clone());

        assert_eq!(dev2.load_learned_hotset().unwrap(), vec![5, 2, 7]);
        let enqueued = dev2.prefetch_hot_chunks();
        assert_eq!(enqueued, vec![5, 2, 7]);
        assert_eq!(
            stats2
                .hotset_prefetched_chunks
                .load(std::sync::atomic::Ordering::Relaxed),
            3
        );

        // Wait briefly for the async NVMe->RAM warm task to populate the LRU for learned chunks.
        rt.block_on(async {
            for _ in 0..50 {
                if dev2.is_chunk_in_ram(5) && dev2.is_chunk_in_ram(2) && dev2.is_chunk_in_ram(7) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        assert!(dev2.is_chunk_in_ram(5));
        assert!(dev2.is_chunk_in_ram(2));
        assert!(dev2.is_chunk_in_ram(7));

        // Verify the 4096 unique chunk cap in HotsetRecorder.
        let cap_rec = HotsetRecorder::new("cap-test-tree", data_root.clone());
        for i in 0..(HOTSET_MAX_CHUNKS + 250) {
            cap_rec.record(i);
        }
        assert!(!cap_rec.is_recording());
        assert_eq!(cap_rec.recorded_indices().len(), HOTSET_MAX_CHUNKS);
        assert_eq!(
            load_hotset_indices(&cap_rec.path()).unwrap().len(),
            HOTSET_MAX_CHUNKS
        );

        // Verify background timer auto-persists hotset when the recording window closes.
        let win_tree = "window-auto-flush-tree";
        let dev_win = ChunkedBlockDevice::new(
            rep.manifest.clone(),
            cm.chunks,
            pool,
            RemoteChunkFetcher::None,
            rt.handle().clone(),
            32,
            Arc::new(ChunkStats::default()),
        )
        .with_hotset_window(
            win_tree,
            data_root.clone(),
            std::time::Duration::from_millis(25),
        );
        dev_win.record_chunk_access(1);
        dev_win.record_chunk_access(3);
        let win_path = hotset_file_path(&data_root, win_tree);
        rt.block_on(async {
            for _ in 0..50 {
                if win_path.is_file() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        assert_eq!(load_hotset_indices(&win_path).unwrap(), vec![1, 3]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prometheus_metrics_render_and_http_endpoints() {
        use std::sync::atomic::Ordering;

        let dir = tmp_dir("prom-metrics");
        let rt = tokio::runtime::Runtime::new().unwrap();

        let cfg = NodeDaemonConfig {
            socket_path: dir.join("node.sock"),
            data_root: dir.join("data"),
            mount_root: dir.join("mounts"),
            layr_home: dir.join("home"),
            ..NodeDaemonConfig::default()
        };
        assert_eq!(cfg.metrics_listen, None);

        let state = Arc::new(DaemonState::new(cfg.clone(), rt.handle().clone()).unwrap());
        state.stats().mem_hits.store(7, Ordering::Relaxed);
        state.stats().nvme_hits.store(11, Ordering::Relaxed);
        state.stats().record_remote_hit(FetchTier::Peer, 4096);
        state.stats().record_remote_hit(FetchTier::Peer, 8192);
        state.stats().record_remote_hit(FetchTier::S3, 16384);
        state
            .stats()
            .hotset_prefetched_chunks
            .store(42, Ordering::Relaxed);

        let rendered = state.render_prometheus_metrics();
        assert!(rendered.contains("# HELP layr_node_chunk_hits_total "));
        assert!(rendered.contains("# TYPE layr_node_chunk_hits_total counter\n"));
        assert!(rendered.contains("layr_node_chunk_hits_total{tier=\"ram\"} 7\n"));
        assert!(rendered.contains("layr_node_chunk_hits_total{tier=\"nvme\"} 11\n"));
        assert!(rendered.contains("layr_node_chunk_hits_total{tier=\"peer\"} 2\n"));
        assert!(rendered.contains("layr_node_chunk_hits_total{tier=\"s3\"} 1\n"));
        assert!(rendered.contains("# TYPE layr_node_bytes_fetched_total counter\n"));
        assert!(rendered.contains("layr_node_bytes_fetched_total 28672\n"));
        assert!(rendered.contains("# TYPE layr_node_mounts_active gauge\n"));
        assert!(rendered.contains("layr_node_mounts_active 0\n"));
        assert!(rendered.contains("# TYPE layr_node_hotset_prefetched_chunks_total counter\n"));
        assert!(rendered.contains("layr_node_hotset_prefetched_chunks_total 42\n"));

        // Verify gauge formatting with non-zero active mount count.
        let with_mounts = state.stats().render_prometheus_metrics(3);
        assert!(with_mounts.contains("layr_node_mounts_active 3\n"));

        // Verify optional TCP metrics_listen server serves GET /metrics & GET /health (and rejects /v1/mount).
        rt.block_on(async {
            let (addr, handle) = spawn_metrics_server("127.0.0.1:0", state.clone())
                .await
                .unwrap();

            let client = reqwest::Client::new();
            let resp = client
                .get(format!("http://{addr}/metrics"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::OK);
            assert_eq!(
                resp.headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok()),
                Some(PROMETHEUS_CONTENT_TYPE)
            );
            let body = resp.text().await.unwrap();
            assert_eq!(body, rendered);

            let health_resp = client
                .get(format!("http://{addr}/health"))
                .send()
                .await
                .unwrap();
            assert_eq!(health_resp.status(), reqwest::StatusCode::OK);
            let health_json: NodeHealthResponse = health_resp.json().await.unwrap();
            assert_eq!(health_json.status, "ok");
            assert_eq!(health_json.hotset_prefetched_chunks, 42);

            let forbidden_resp = client
                .post(format!("http://{addr}/v1/mount"))
                .send()
                .await
                .unwrap();
            assert_eq!(forbidden_resp.status(), reqwest::StatusCode::NOT_FOUND);

            handle.abort();
        });

        // Verify GET /metrics over the Unix socket HTTP server returns 200 OK + Prometheus Content-Type.
        rt.block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let (mut cli, srv) = tokio::net::UnixStream::pair().unwrap();
            let st = state.clone();
            let srv_task = tokio::spawn(async move {
                let io = hyper_util::rt::TokioIo::new(srv);
                let svc = hyper::service::service_fn(move |req| {
                    crate::daemon::handle_http(req, st.clone())
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });

            cli.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut raw = String::new();
            cli.read_to_string(&mut raw).await.unwrap();

            assert!(raw.starts_with("HTTP/1.1 200 OK\r\n"), "unexpected response: {raw}");
            assert!(
                raw.to_ascii_lowercase()
                    .contains(&format!("content-type: {}", PROMETHEUS_CONTENT_TYPE)),
                "missing Prometheus content-type header in: {raw}"
            );
            assert!(raw.ends_with(&rendered));

            let _ = srv_task.await;
        });

        let _ = fs::remove_dir_all(&dir);
    }
}
