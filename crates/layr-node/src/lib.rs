#![cfg_attr(test, allow(clippy::disallowed_methods))]
//! `layr-node`: Cluster node runtime for:
//! - Phase 1: Instant `<100ms` CoW mounts (`EROFS + NBD + overlayfs`, writable 64 KiB block-CoW
//!   `ext4` for `PGDATA`, and 32-byte `freeze` handoff)
//! - Phase 2: Zero-Docker `layr image compose` + `containerd` `layr-snapshotter`
//! - Phase 3: Sound VFS memoization (`layr memo run` with `ENOENT` + Ed25519 attestation) &
//!   instant crash-state snapshots (`layr debug freeze` / `restore`).

pub mod block_store;
pub mod client;
#[cfg_attr(not(unix), allow(dead_code))]
pub mod daemon;
pub mod debug;
#[cfg_attr(not(unix), allow(dead_code))]
pub mod engine;
pub mod erofs;
pub mod image;
pub mod memo;
pub mod nbd;
#[cfg_attr(not(unix), allow(dead_code))]
pub mod snapshotter;
pub mod ublk;

pub use block_store::{
    BlockBackend, ChunkStats, ChunkedBlockDevice, CowBlockDevice, FetchTier, HOTSET_MAX_CHUNKS, HOTSET_RECORD_WINDOW,
    HotsetRecorder, RemoteChunkFetcher, hotset_file_path, load_hotset_indices, save_hotset_indices,
};
pub use client::{
    DEFAULT_NODE_SOCKET, node_freeze, node_health, node_lease_info, node_leases, node_mount, node_ro_acquire, node_ro_release,
    node_unmount,
};
pub use daemon::{
    DaemonState, FreezeRequest, FreezeResponse, LeaseQueryRequest, MountLeaseInfo, MountRequest, MountResponse, NodeDaemonConfig,
    NodeHealthResponse, PROMETHEUS_CONTENT_TYPE, UnmountRequest, build_overlay_lowerdirs, is_mountable_image_entry,
    run_node_daemon, spawn_metrics_server,
};
pub use debug::{
    DebugFreezeReport, DebugFreezeSpec, DebugRestoreReport, DebugSnapshotBody, DebugSnapshotManifest, debug_freeze, debug_restore,
};
pub use engine::{NodeImageEngine, RoLeaseRequest, RoLeaseResponse, RoReleaseRequest};
pub use erofs::{
    BlockImageKind, BlockImageManifest, DEFAULT_CACHE_CHUNK_SIZE, DEFAULT_IMAGE_CHUNK_SIZE, ErofsBuildReport, IMAGE_ENTRY_EROFS,
    IMAGE_ENTRY_EXT4, IMAGE_ENTRY_MANIFEST, build_erofs_tree_to_pool, build_erofs_tree_to_pool_filtered,
    build_raw_ext4_tree_to_pool, extract_erofs_bytes,
};
pub use image::{
    ANNO_LAYR_PEER, ANNO_LAYR_PROJECT, ANNO_LAYR_S3, ANNO_LAYR_TOTAL_BYTES, ANNO_LAYR_TREE_ID, ImageComposeReport,
    ImageComposeSpec, build_layr_oci_artifacts, compose_and_publish_image,
};
pub use memo::{
    ExternalVfsTrace, MemoRunReport, MemoRunSpec, VfsAttestation, VfsAttestationBody, run_memoized, run_memoized_with_vfs_trace,
    verify_attestation_against_workspace,
};
#[cfg(unix)]
pub use nbd::serve_nbd_stream;
pub use nbd::{AttachedNbd, NbdServer, attach_nbd, ensure_nbd_module};
pub use snapshotter::{SnapshotterConfig, run_snapshotter_server, run_snapshotter_server_with_engine};
pub use ublk::{
    BlockBackendMode, UBLK_IO_COMMIT_AND_FETCH_REQ, UBLK_IO_FETCH_REQ, UBLK_U_CMD_ADD_DEV, UBLK_U_CMD_DEL_DEV,
    UBLK_U_CMD_SET_PARAMS, UBLK_U_CMD_START_DEV, UBLK_U_CMD_STOP_DEV, UblkParamBasic, UblkParamDevt, UblkParamDiscard,
    UblkParams, UblkServer, UblksrvCtrlCmd, UblksrvCtrlDevInfo, UblksrvIoCmd, UblksrvIoDesc, handle_ublk_io_request,
    is_ublk_fallback_error, resolve_block_backend, ublk_available,
};

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::erofs::verify_erofs_bytes;
    use layr_objects::{ObjectPool, Tree};
    use std::{
        fs,
        io::{Read, Write},
        os::unix::net::UnixStream,
        path::PathBuf,
        sync::Arc,
    };

    fn tmp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "layr-node-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn test_node_cfg(dir: &std::path::Path) -> NodeDaemonConfig {
        NodeDaemonConfig {
            socket_path: dir.join("node.sock"),
            data_root: dir.join("data"),
            mount_root: dir.join("mounts"),
            layr_home: dir.join("home"),
            ..NodeDaemonConfig::default()
        }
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
        assert!(manifest_bytes.len() < 2048, "OCI manifest must be <2 KiB, got {} bytes", manifest_bytes.len());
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
                "cat input.txt; test -f override.toml && echo HAS_OVERRIDE || echo NO_OVERRIDE".into(),
            ],
            env_keys: vec![],
            exclude_prefixes: vec![".git".into()],
            remote_url: None,
            cache_failures: false,
            no_cache: false,
            extra_inputs: vec!["input.txt".into()],
            extra_env: vec![],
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

        // 2b. Round 45: identical inputs in a DIFFERENT workspace (e.g. another line) MUST HIT
        //     and attestation MUST NOT leak plaintext local workspace paths!
        let ws_fork = dir.join("ws-fork");
        fs::create_dir_all(&ws_fork).unwrap();
        fs::write(ws_fork.join("input.txt"), b"v1").unwrap();
        fs::write(ws_fork.join("unrelated.txt"), b"zzz").unwrap();
        let mut fork_spec = spec.clone();
        fork_spec.workspace = ws_fork;
        let r2_fork = run_memoized(&home, &fork_spec).unwrap();
        assert!(r2_fork.hit && r2_fork.stdout == r1.stdout, "identical inputs must HIT across lines/workspaces");
        let att_raw = fs::read_to_string(home.join("memo_cache").join(format!("att-{}.json", r1.attestation_id))).unwrap();
        assert!(
            !att_raw.contains("phase3-memo") && !att_raw.contains("__LAYR_MEMO_WORKSPACE"),
            "attestation must not leak local workspace path"
        );

        // 3. Modify read input -> MUST MISS!
        fs::write(ws.join("input.txt"), b"v2").unwrap();
        let r3 = run_memoized(&home, &spec).unwrap();
        assert!(!r3.hit, "expected memo miss after modifying input.txt");
        assert!(r3.stdout.contains("v2"));

        // 4. Directly verify ENOENT negative-lookup soundness + Ed25519 tamper rejection!
        let att_path = home.join("memo_cache").join(format!("att-{}.json", r3.attestation_id));
        let mut att: VfsAttestation = serde_json::from_slice(&fs::read(&att_path).unwrap()).unwrap();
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
        assert!(sig_err.contains("signature") || sig_err.contains("FAILED"), "unexpected sig err: {sig_err}");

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
        let rrep = debug_restore(&home, &pool, "fieldview", &frep.state_id, &out_dir, None, None, false).unwrap();
        assert!(rrep.signature_verified);
        assert_eq!(rrep.extracted_files, 2);
        assert_eq!(fs::read_to_string(out_dir.join("state/logs/panic.log")).unwrap(), "thread panicked at sql.rs:42\n");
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
            let payload: Vec<u8> = (0..(64 * 1024)).map(|b| ((b + i * 31) % 251) as u8).collect();
            fs::write(src.join(format!("blob_{i:02}.bin")), &payload).unwrap();
        }

        let data_root = dir.join("node-data");
        let pool = ObjectPool::open(data_root.join("objects")).unwrap();
        let rep = build_erofs_tree_to_pool(&src, 1_796_500_000, 1001, 1001, DEFAULT_IMAGE_CHUNK_SIZE, None, &pool).unwrap();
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
            assert!(!name.contains(".tmp.") && !name.starts_with(".layr-"), "stray temp file left behind: {name}");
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
        assert_eq!(stats2.hotset_prefetched_chunks.load(std::sync::atomic::Ordering::Relaxed), 3);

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
        let cap_rec = HotsetRecorder::with_window("cap-test-tree", data_root.clone(), HOTSET_RECORD_WINDOW);
        for i in 0..(HOTSET_MAX_CHUNKS + 250) {
            cap_rec.record(i);
        }
        assert!(!cap_rec.is_recording());
        assert_eq!(cap_rec.recorded_indices().len(), HOTSET_MAX_CHUNKS);
        assert_eq!(load_hotset_indices(&cap_rec.path()).unwrap().len(), HOTSET_MAX_CHUNKS);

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
        .with_hotset_window(win_tree, data_root.clone(), std::time::Duration::from_millis(25));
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

        let cfg = test_node_cfg(&dir);
        assert_eq!(cfg.metrics_listen, None);

        let state = Arc::new(DaemonState::new(cfg.clone(), rt.handle().clone()).unwrap());
        let stats = state.engine().stats();
        stats.mem_hits.store(7, Ordering::Relaxed);
        stats.nvme_hits.store(11, Ordering::Relaxed);
        stats.record_remote_hit(FetchTier::Peer, 4096);
        stats.record_remote_hit(FetchTier::Peer, 8192);
        stats.record_remote_hit(FetchTier::S3, 16384);
        stats.hotset_prefetched_chunks.store(42, Ordering::Relaxed);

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
        let with_mounts = state.engine().stats().render_prometheus_metrics(3);
        assert!(with_mounts.contains("layr_node_mounts_active 3\n"));

        // Verify optional TCP metrics_listen server serves GET /metrics & GET /health (and rejects /v1/mount).
        rt.block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (addr, handle) = spawn_metrics_server("127.0.0.1:0", state.clone()).await.unwrap();
            let raw_req = |method: &str, path: &str| {
                let wire = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
                async move {
                    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
                    s.write_all(wire.as_bytes()).await.unwrap();
                    let mut buf = Vec::new();
                    s.read_to_end(&mut buf).await.unwrap();
                    String::from_utf8(buf).unwrap()
                }
            };
            let m = raw_req("GET", "/metrics").await;
            assert!(m.starts_with("HTTP/1.1 200"));
            assert!(m.to_ascii_lowercase().contains(&format!("content-type: {PROMETHEUS_CONTENT_TYPE}")));
            assert_eq!(m.split_once("\r\n\r\n").unwrap().1, rendered);

            let h = raw_req("GET", "/health").await;
            assert!(h.starts_with("HTTP/1.1 200"));
            let health_json: NodeHealthResponse = serde_json::from_str(h.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(health_json.status, "ok");
            assert_eq!(health_json.hotset_prefetched_chunks, 42);

            let f = raw_req("POST", "/v1/mount").await;
            assert!(f.starts_with("HTTP/1.1 404"));

            handle.abort();
        });

        // Verify GET /metrics over the Unix socket HTTP server returns 200 OK + Prometheus Content-Type.
        rt.block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let (mut cli, srv) = tokio::net::UnixStream::pair().unwrap();
            let st = state.clone();
            let srv_task = tokio::spawn(async move {
                let io = hyper_util::rt::TokioIo::new(srv);
                let svc = hyper::service::service_fn(move |req| crate::daemon::handle_http(req, st.clone()));
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, svc).await;
            });

            cli.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
            let mut raw = String::new();
            cli.read_to_string(&mut raw).await.unwrap();

            assert!(raw.starts_with("HTTP/1.1 200 OK\r\n"), "unexpected response: {raw}");
            assert!(
                raw.to_ascii_lowercase().contains(&format!("content-type: {PROMETHEUS_CONTENT_TYPE}")),
                "missing Prometheus content-type header in: {raw}"
            );
            assert!(raw.ends_with(&rendered));

            let _ = srv_task.await;
        });

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave2_ublk_abi_sizes_backend_mode_resolution_and_io_dispatch() {
        use std::{mem::size_of, str::FromStr};

        // 1. Verify exact Linux kernel ublk_cmd.h ABI sizes!
        assert_eq!(size_of::<UblksrvIoDesc>(), 24);
        assert_eq!(size_of::<UblksrvCtrlCmd>(), 32);
        assert_eq!(size_of::<UblksrvIoCmd>(), 16);
        assert_eq!(size_of::<UblksrvCtrlDevInfo>(), 64);
        assert_eq!(size_of::<UblkParams>(), 80);

        // 2. Verify BlockBackendMode parsing, display, serde, and resolution.
        assert_eq!(BlockBackendMode::default(), BlockBackendMode::Auto);
        assert_eq!(BlockBackendMode::Auto.as_str(), "auto");
        assert_eq!(BlockBackendMode::Ublk.as_str(), "ublk");
        assert_eq!(BlockBackendMode::Nbd.as_str(), "nbd");
        assert_eq!(BlockBackendMode::from_str("AUTO").unwrap(), BlockBackendMode::Auto);
        assert_eq!(BlockBackendMode::from_str("ublk").unwrap(), BlockBackendMode::Ublk);
        assert_eq!(BlockBackendMode::from_str("nbd").unwrap(), BlockBackendMode::Nbd);
        assert!(BlockBackendMode::from_str("iscsi").is_err());

        assert_eq!(serde_json::to_string(&BlockBackendMode::Ublk).unwrap(), "\"ublk\"");
        assert_eq!(serde_json::from_str::<BlockBackendMode>("\"nbd\"").unwrap(), BlockBackendMode::Nbd);

        assert_eq!(ublk::resolve_block_backend_with(BlockBackendMode::Auto, true), BlockBackendMode::Ublk);
        assert_eq!(ublk::resolve_block_backend_with(BlockBackendMode::Auto, false), BlockBackendMode::Nbd);
        assert_eq!(ublk::resolve_block_backend_with(BlockBackendMode::Ublk, false), BlockBackendMode::Ublk);
        assert_eq!(ublk::resolve_block_backend_with(BlockBackendMode::Nbd, true), BlockBackendMode::Nbd);
        assert_eq!(
            resolve_block_backend(BlockBackendMode::Auto),
            if ublk_available() { BlockBackendMode::Ublk } else { BlockBackendMode::Nbd }
        );

        // 3. Verify graceful fallback error classification (ENOSYS / EPERM / ENOENT).
        for code in [libc::ENOSYS, libc::EPERM, libc::ENOENT] {
            let err = anyhow::Error::new(std::io::Error::from_raw_os_error(code)).context("open ublk");
            assert!(is_ublk_fallback_error(&err), "errno {code} must trigger NBD fallback");
        }
        let non_fallback = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::EIO)).context("io fail");
        assert!(!is_ublk_fallback_error(&non_fallback));

        // 4. Verify UblkParams + handle_ublk_io_request against ChunkedBlockDevice & CowBlockDevice!
        let dir = tmp_dir("ublk-io");
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("hello.txt"), b"hello-ublk-block").unwrap();
        let pool = ObjectPool::open(dir.join("pool")).unwrap();
        let rep = build_erofs_tree_to_pool(&src, 1_796_500_000, 1000, 1000, DEFAULT_IMAGE_CHUNK_SIZE, None, &pool).unwrap();
        let tree = Tree::decode(&pool.get_blob(&rep.tree_id).unwrap()).unwrap();
        let img_oid = tree.entries.get(IMAGE_ENTRY_EROFS).unwrap().object_id.unwrap();
        let cm = pool.get_chunk_manifest(&img_oid).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ro_dev = Arc::new(ChunkedBlockDevice::new(
            rep.manifest.clone(),
            cm.chunks,
            pool,
            RemoteChunkFetcher::None,
            rt.handle().clone(),
            16,
            Arc::new(ChunkStats::default()),
        ));

        let ro_params = UblkParams::for_backend(ro_dev.total_bytes(), true, 512 * 1024);
        assert_eq!(ro_params.len, size_of::<UblkParams>() as u32);
        assert_eq!(ro_params.basic.attrs & ublk::UBLK_ATTR_READ_ONLY, ublk::UBLK_ATTR_READ_ONLY);

        let mut buf = vec![0u8; 4096];
        let read_desc = UblksrvIoDesc {
            op_flags: ublk::UBLK_IO_OP_READ as u32,
            nr_sectors: 8, // 4096 bytes
            start_sector: 0,
            addr: 0,
        };
        assert_eq!(handle_ublk_io_request(ro_dev.as_ref(), &read_desc, &mut buf), 4096);
        let write_desc = UblksrvIoDesc { op_flags: ublk::UBLK_IO_OP_WRITE as u32, nr_sectors: 1, start_sector: 0, addr: 0 };
        assert_eq!(handle_ublk_io_request(ro_dev.as_ref(), &write_desc, &mut buf), -libc::EROFS);

        let cow = Arc::new(CowBlockDevice::create(ro_dev, dir.join("cow.blk")).unwrap());
        let rw_params = UblkParams::for_backend(cow.total_bytes(), false, 512 * 1024);
        assert_eq!(rw_params.basic.attrs & ublk::UBLK_ATTR_READ_ONLY, 0);
        let mut wbuf = vec![0xABu8; 512];
        assert_eq!(handle_ublk_io_request(cow.as_ref(), &write_desc, &mut wbuf), 512);
        let mut rbuf = vec![0u8; 512];
        let read1 = UblksrvIoDesc { op_flags: ublk::UBLK_IO_OP_READ as u32, nr_sectors: 1, start_sector: 0, addr: 0 };
        assert_eq!(handle_ublk_io_request(cow.as_ref(), &read1, &mut rbuf), 512);
        assert_eq!(rbuf, wbuf);

        // 5. Verify NodeHealthResponse reports resolved block_backend.
        let cfg = NodeDaemonConfig { block_backend: BlockBackendMode::Nbd, ..test_node_cfg(&dir) };
        let st = DaemonState::new(cfg, rt.handle().clone()).unwrap();
        assert_eq!(st.handle_health().block_backend, "nbd");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave2_overlay_lowerdirs_precedence_and_from_state_materialization() {
        use std::path::Path;

        // 1. Verify exact precedence: from_state_dir -> extra_lowers -> base_lower.
        let base = Path::new("/run/layr/mounts/ro/main-target");
        let state = Path::new("/var/lib/layr/node/states/pr-123-state");
        let extra1 = Path::new("/run/layr/mounts/ro/delta-a").to_path_buf();
        let extra2 = Path::new("/run/layr/mounts/ro/delta-b").to_path_buf();

        let stacked = build_overlay_lowerdirs(base, Some(state), &[extra1.clone(), extra2.clone()]);
        assert_eq!(stacked, vec![state.to_path_buf(), extra1.clone(), extra2.clone(), base.to_path_buf()]);

        let without_state = build_overlay_lowerdirs(base, None, std::slice::from_ref(&extra1));
        assert_eq!(without_state, vec![extra1.clone(), base.to_path_buf()]);

        // Duplicates are deduplicated keeping highest-precedence position.
        let deduped = build_overlay_lowerdirs(base, Some(state), &[state.to_path_buf(), extra1.clone(), base.to_path_buf()]);
        assert_eq!(deduped, vec![state.to_path_buf(), extra1, base.to_path_buf()]);

        // Verify MountRequest serde with and without `from_state` and `volatile`.
        let legacy_json = r#"{"project":"p","pod_id":"pod-1"}"#;
        let legacy_req: MountRequest = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy_req.from_state, None);
        assert!(!legacy_req.volatile);
        let pr_json = r#"{"project":"p","pod_id":"pod-2","from_state":"deadbeef","volatile":true}"#;
        let pr_req: MountRequest = serde_json::from_str(pr_json).unwrap();
        assert_eq!(pr_req.from_state.as_deref(), Some("deadbeef"));
        assert!(pr_req.volatile);

        // 2. Verify DaemonState::resolve_from_state_dir materializes both EROFS & cache Tree states!
        let dir = tmp_dir("from-state");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let cfg = test_node_cfg(&dir);
        let state_daemon = DaemonState::new(cfg.clone(), rt.handle().clone()).unwrap();
        // Volatile disposable pods must refuse `freeze`.
        state_daemon.insert_test_volatile_pod_mount("vol-pod", dir.join("vol-upper"));
        let freeze_err = state_daemon.freeze_for_test("vol-pod").unwrap_err();
        assert!(freeze_err.to_string().contains("cannot freeze volatile"), "{freeze_err:#}");

        // 2a. Frozen EROFS delta tree (`node freeze` format)
        let pr_upper = dir.join("pr-upper");
        fs::create_dir_all(pr_upper.join("debug/deps")).unwrap();
        fs::write(pr_upper.join("debug/deps/libapp.rlib"), b"pr-compiled-rlib").unwrap();
        let erofs_rep =
            build_erofs_tree_to_pool(&pr_upper, 1_796_500_000, 1000, 1000, DEFAULT_IMAGE_CHUNK_SIZE, None, state_daemon.pool())
                .unwrap();
        let erofs_state_id = erofs_rep.tree_id.to_hex();
        let mat_dir = state_daemon.resolve_from_state_dir(&erofs_state_id, None, None).unwrap();
        assert_eq!(mat_dir, cfg.data_root.join("states").join(&erofs_state_id));
        assert_eq!(fs::read(mat_dir.join("debug/deps/libapp.rlib")).unwrap(), b"pr-compiled-rlib");
        // Second resolution is an immediate local cache hit.
        let mat_dir2 = state_daemon.resolve_from_state_dir(&erofs_state_id, None, None).unwrap();
        assert_eq!(mat_dir2, mat_dir);

        // 2b. Standard Layr cache Tree (`layr snap --artifact --format tree` format)
        let tree_src = dir.join("tree-artifact");
        fs::create_dir_all(tree_src.join("bin")).unwrap();
        fs::write(tree_src.join("bin/server"), b"elf-binary-payload").unwrap();
        let (cache_tree_id, _) = state_daemon.pool().ingest_dir_as_cache_tree(&tree_src).unwrap();
        let tree_state_id = cache_tree_id.to_hex();
        let tree_mat_dir = state_daemon.resolve_from_state_dir(&tree_state_id, None, None).unwrap();
        assert_eq!(fs::read(tree_mat_dir.join("bin/server")).unwrap(), b"elf-binary-payload");

        // Verify no stray staging directories remain under `<data_root>/states`.
        for entry in fs::read_dir(cfg.data_root.join("states")).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.starts_with(".tmp-"), "stray staging dir left behind: {name}");
        }

        // Reject path traversal in state_id.
        assert!(state_daemon.resolve_from_state_dir("../escape", None, None).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave2_memo_vfs_native_trace_hit_miss_and_enoent_invalidation() {
        use std::{
            collections::BTreeSet,
            sync::atomic::{AtomicUsize, Ordering},
        };

        let dir = tmp_dir("wave2-memo-vfs");
        let home = dir.join("home");
        let ws = dir.join("ws");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/input.txt"), b"v1").unwrap();
        fs::write(ws.join("unrelated.txt"), b"ignored").unwrap();

        let spec = MemoRunSpec {
            project: "demo".into(),
            name: "vfs-native-check".into(),
            workspace: ws.clone(),
            command: vec!["cargo".into(), "test".into(), "--lib".into()],
            env_keys: vec![],
            exclude_prefixes: vec![".git".into()],
            remote_url: None,
            cache_failures: false,
            no_cache: false,
            extra_inputs: vec![],
            extra_env: vec![],
        };

        let invocations = Arc::new(AtomicUsize::new(0));
        let ws_for_cb = ws.clone();
        let inv_for_cb = invocations.clone();
        let provider = move || -> anyhow::Result<(i32, Vec<u8>, Vec<u8>, ExternalVfsTrace)> {
            let n = inv_for_cb.fetch_add(1, Ordering::SeqCst) + 1;
            let content = fs::read_to_string(ws_for_cb.join("src/input.txt"))?;
            let has_override = ws_for_cb.join("override.toml").exists();
            let mut trace = ExternalVfsTrace {
                read_files: BTreeSet::from(["src/input.txt".to_string()]),
                enoent_paths: BTreeSet::new(),
                read_dirs: BTreeSet::from(["src".to_string()]),
            };
            if has_override {
                trace.read_files.insert("override.toml".to_string());
            } else {
                trace.enoent_paths.insert("override.toml".to_string());
            }
            let out = format!("run={n} input={content} override={has_override}\n");
            Ok((0, out.into_bytes(), Vec::new(), trace))
        };

        // 1. First run -> cold MISS, executes closure once, records read + ENOENT + dir.
        let r1 = run_memoized_with_vfs_trace(&home, &spec, Some(&provider)).unwrap();
        assert!(!r1.hit);
        assert!(r1.attestation_verified);
        assert_eq!(r1.trace_backend, "vfs-native");
        assert_eq!(r1.read_file_count, 1);
        assert_eq!(r1.negative_path_count, 1);
        assert_eq!(r1.dir_count, 1);
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
        assert_eq!(r1.stdout, "run=1 input=v1 override=false\n");

        // 2. Second run unchanged -> instant HIT without executing closure!
        let r2 = run_memoized_with_vfs_trace(&home, &spec, Some(&provider)).unwrap();
        assert!(r2.hit, "expected instant cache HIT");
        assert!(r2.attestation_verified);
        assert_eq!(r2.trace_backend, "vfs-native");
        assert_eq!(r2.stdout, r1.stdout);
        assert_eq!(invocations.load(Ordering::SeqCst), 1, "provider closure MUST NOT run on cache HIT");

        // 3. Modifying an untraced file outside watched dir still HITs!
        fs::write(ws.join("unrelated.txt"), b"changed-but-untraced").unwrap();
        let r3 = run_memoized_with_vfs_trace(&home, &spec, Some(&provider)).unwrap();
        assert!(r3.hit, "untraced file change must not invalidate VFS-native memo");
        assert_eq!(invocations.load(Ordering::SeqCst), 1);

        // 4. Creating previously-missing ENOENT file `override.toml` MUST invalidate -> MISS!
        fs::write(ws.join("override.toml"), b"enabled = true\n").unwrap();
        let r4 = run_memoized_with_vfs_trace(&home, &spec, Some(&provider)).unwrap();
        assert!(!r4.hit, "creating previously-ENOENT file MUST produce a cache MISS");
        assert!(
            r4.miss_reason.as_deref().unwrap_or("").contains("ENOENT path now exists"),
            "unexpected miss reason: {:?}",
            r4.miss_reason
        );
        assert_eq!(invocations.load(Ordering::SeqCst), 2);
        assert_eq!(r4.stdout, "run=2 input=v1 override=true\n");

        // 5. Re-running with `override.toml` intact HITs the newly recorded attestation!
        let r5 = run_memoized_with_vfs_trace(&home, &spec, Some(&provider)).unwrap();
        assert!(r5.hit);
        assert_eq!(r5.stdout, r4.stdout);
        assert_eq!(invocations.load(Ordering::SeqCst), 2);

        // 6. Modifying traced `src/input.txt` MUST invalidate -> MISS!
        fs::write(ws.join("src/input.txt"), b"v2").unwrap();
        let r6 = run_memoized_with_vfs_trace(&home, &spec, Some(&provider)).unwrap();
        assert!(!r6.hit);
        assert_eq!(invocations.load(Ordering::SeqCst), 3);
        assert_eq!(r6.stdout, "run=3 input=v2 override=true\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn from_state_erofs_detection_state_dir_pruning_and_lazy_hotset_window() {
        let dir = tmp_dir("v253-universal");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let cfg = test_node_cfg(&dir);
        let state = DaemonState::new(cfg.clone(), rt.handle().clone()).unwrap();

        // 1. EROFS tree -> `resolve_from_state_erofs_tree_id` returns `Some(tree_id)` for lazy NBD mount.
        let src = dir.join("erofs-src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("bin.rlib"), vec![0xABu8; 4096]).unwrap();
        let rep = build_erofs_tree_to_pool(&src, 1_700_000_000, 1000, 1000, 64 * 1024, None, state.pool()).unwrap();
        let resolved = state.resolve_from_state_erofs_tree_id(&rep.tree_id.to_hex(), None, None).unwrap();
        assert_eq!(resolved, Some(rep.tree_id));

        // 2. Plain non-EROFS Tree -> returns `None` (falls back to `resolve_from_state_dir`).
        let mut plain_tree = layr_objects::Tree::default();
        let file_oid = state.pool().put_blob(b"hello").unwrap();
        plain_tree.entries.insert(
            "hello.txt".to_string(),
            layr_objects::TreeEntry {
                name: "hello.txt".to_string(),
                kind: layr_objects::EntryKind::File,
                mode: 0o644,
                size: 5,
                mtime: 0,
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(file_oid),
                symlink_target: None,
            },
        );
        let plain_oid = state.pool().put_blob(&plain_tree.encode().unwrap()).unwrap();
        let resolved_plain = state.resolve_from_state_erofs_tree_id(&plain_oid.to_hex(), None, None).unwrap();
        assert_eq!(resolved_plain, None);

        // 3. `prune_old_state_dirs` keeps newest `max_keep` dirs and ignores `.tmp-*` staging dirs.
        let states_root = dir.join("states-gc");
        fs::create_dir_all(states_root.join(".tmp-staging")).unwrap();
        for i in 0..5 {
            fs::create_dir_all(states_root.join(format!("state-{i}"))).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        crate::daemon::prune_old_state_dirs(&states_root, 2, &Default::default());
        assert!(states_root.join(".tmp-staging").is_dir());
        let kept: Vec<String> = fs::read_dir(&states_root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| !n.starts_with(".tmp-"))
            .collect();
        assert_eq!(kept.len(), 2);

        // 4. Lazy hot-set window does NOT expire during idle pre-build setup before first access.
        let encoded = crate::block_store::encode_hotset_indices(&[7, 2, 7, 9]);
        assert_eq!(crate::block_store::decode_hotset_indices(&encoded).unwrap(), vec![7, 2, 9]);
        let rec = Arc::new(HotsetRecorder::with_window("lazy-tree", dir.join("data"), std::time::Duration::from_millis(40)));
        std::thread::sleep(std::time::Duration::from_millis(70));
        assert!(rec.is_recording(), "window must stay open until first chunk access");
        rec.record(42);
        rec.record(99);
        assert_eq!(rec.recorded_indices(), vec![42, 99]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn erofs_freeze_filter_skips_untouched_copyups_and_health_uses_cached_disk_stats() {
        let dir = tmp_dir("filter-health");
        let upper = dir.join("upper");
        fs::create_dir_all(upper.join("build/pkg-1")).unwrap();
        let untouched = upper.join("build/pkg-1/build-script-build");
        let modified = upper.join("build/pkg-1/output");
        fs::write(&untouched, b"old-copyup").unwrap();
        fs::write(&modified, b"new-artifact").unwrap();

        let cutoff = 1_700_000_000i64;
        #[cfg(unix)]
        {
            let set_mtime = |p: &std::path::Path, secs: i64| {
                let cpath = std::ffi::CString::new(p.to_string_lossy().as_bytes()).unwrap();
                let ts = [
                    libc::timespec { tv_sec: secs as libc::time_t, tv_nsec: 0 },
                    libc::timespec { tv_sec: secs as libc::time_t, tv_nsec: 0 },
                ];
                unsafe {
                    assert_eq!(libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), ts.as_ptr(), 0), 0);
                }
            };
            set_mtime(&untouched, cutoff);
            set_mtime(&modified, cutoff + 10);
        }

        let pool = ObjectPool::open(dir.join("pool")).unwrap();
        let rep =
            build_erofs_tree_to_pool_filtered(&upper, cutoff + 20, 1000, 1000, 64 * 1024, None, Some(cutoff), &pool).unwrap();
        #[cfg(unix)]
        {
            assert_eq!(rep.manifest.file_count, 1, "untouched copy-up at cutoff mtime must be skipped, modified file kept");
            let tree = Tree::decode(&pool.get_blob(&rep.tree_id).unwrap()).unwrap();
            let img_oid = tree.entries.get(IMAGE_ENTRY_EROFS).unwrap().object_id.unwrap();
            let cm = pool.get_chunk_manifest(&img_oid).unwrap();
            let mut img_bytes = Vec::with_capacity(rep.manifest.total_bytes as usize);
            for chunk in &cm.chunks {
                img_bytes.extend_from_slice(&pool.get_blob(chunk).unwrap());
            }
            img_bytes.truncate(rep.manifest.total_bytes as usize);
            let out_dir = dir.join("extracted");
            extract_erofs_bytes(&img_bytes, &out_dir).unwrap();
            assert!(!out_dir.join("build/pkg-1/build-script-build").exists());
            assert_eq!(fs::read(out_dir.join("build/pkg-1/output")).unwrap(), b"new-artifact");
        }

        // Verify `DaemonState::refresh_nvme_pool_bytes` populates cached `handle_health().nvme_pool_bytes`.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let cfg = NodeDaemonConfig {
            socket_path: dir.join("api.sock"),
            data_root: dir.join("node-data"),
            mem_cache_mb: 16,
            block_backend: BlockBackendMode::Nbd,
            ..test_node_cfg(&dir)
        };
        let state = DaemonState::new(cfg, rt.handle().clone()).unwrap();
        assert_eq!(state.handle_health().nvme_pool_bytes, 0);
        state.pool().put_blob(&vec![7u8; 4096]).unwrap();
        state.refresh_nvme_pool_bytes();
        assert!(state.handle_health().nvme_pool_bytes > 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lhs2_cross_tree_hotset_resolves_shifted_offsets_and_rehashed_rlibs() {
        let dir = tmp_dir("lhs2-cross-tree");
        let pool = ObjectPool::open(dir.join("pool")).unwrap();
        let chunk_size = 64 * 1024;

        // Tree A (previous main commit)
        let src_a = dir.join("tree-a");
        fs::create_dir_all(src_a.join("debug/deps")).unwrap();
        fs::write(src_a.join("debug/deps/libserde-1111222233334444.rlib"), vec![1u8; 96 * 1024]).unwrap();
        fs::write(src_a.join("debug/deps/libfieldview_backend-0123456789abcdef.rlib"), vec![2u8; 96 * 1024]).unwrap();
        let rep_a = build_erofs_tree_to_pool(&src_a, 1_700_000_000, 1000, 1000, chunk_size, None, &pool).unwrap();
        let tree_a = Tree::decode(&pool.get_blob(&rep_a.tree_id).unwrap()).unwrap();
        let cm_a = pool.get_chunk_manifest(&tree_a.entries[IMAGE_ENTRY_EROFS].object_id.unwrap()).unwrap();
        let mut meta_a = Vec::new();
        for oid in cm_a.chunks.iter().take(rep_a.manifest.metadata_chunks) {
            meta_a.extend_from_slice(&pool.get_blob(oid).unwrap());
        }
        let ranges_a = crate::erofs::erofs_file_chunk_ranges(&meta_a, chunk_size).unwrap();
        assert_eq!(ranges_a.len(), 2);

        // Simulate recording chunk indices from Tree A for both files
        let recorded_a: Vec<u32> = ranges_a.iter().map(|(_, first, _)| *first).collect();
        let hot_paths = crate::block_store::map_chunks_to_hotset_paths(&recorded_a, &ranges_a);
        assert_eq!(hot_paths.len(), 2);
        let wire = crate::block_store::encode_hotset_paths(&hot_paths);
        let decoded = crate::block_store::decode_hotset_paths(&wire).unwrap();
        assert_eq!(decoded, hot_paths);

        // Tree B (new main commit): adds a 200 KiB padding file shifting offsets AND changes
        // libfieldview_backend's 16-hex Cargo metadata hash!
        let src_b = dir.join("tree-b");
        fs::create_dir_all(src_b.join("debug/deps")).unwrap();
        fs::write(src_b.join("debug/deps/libaaa_new_dep-9999888877776666.rlib"), vec![9u8; 200 * 1024]).unwrap();
        fs::write(src_b.join("debug/deps/libserde-1111222233334444.rlib"), vec![1u8; 96 * 1024]).unwrap();
        fs::write(src_b.join("debug/deps/libfieldview_backend-fedcba9876543210.rlib"), vec![3u8; 96 * 1024]).unwrap();
        let rep_b = build_erofs_tree_to_pool(&src_b, 1_700_000_100, 1000, 1000, chunk_size, None, &pool).unwrap();
        let tree_b = Tree::decode(&pool.get_blob(&rep_b.tree_id).unwrap()).unwrap();
        let cm_b = pool.get_chunk_manifest(&tree_b.entries[IMAGE_ENTRY_EROFS].object_id.unwrap()).unwrap();
        let mut meta_b = Vec::new();
        for oid in cm_b.chunks.iter().take(rep_b.manifest.metadata_chunks) {
            meta_b.extend_from_slice(&pool.get_blob(oid).unwrap());
        }
        let ranges_b = crate::erofs::erofs_file_chunk_ranges(&meta_b, chunk_size).unwrap();
        assert_eq!(ranges_b.len(), 3);

        let resolved_b = crate::block_store::resolve_hotset_paths_to_chunks(&decoded, &ranges_b);
        let serde_b = ranges_b.iter().find(|(p, _, _)| p.contains("libserde")).unwrap();
        let backend_b = ranges_b.iter().find(|(p, _, _)| p.contains("libfieldview_backend")).unwrap();
        let padding_b = ranges_b.iter().find(|(p, _, _)| p.contains("libaaa_new_dep")).unwrap();
        assert!(resolved_b.contains(&serde_b.1), "exact path must resolve to new chunk index");
        assert!(resolved_b.contains(&backend_b.1), "rehashed workspace rlib must resolve via canonical stem");
        assert!(
            !resolved_b.contains(&padding_b.1) || padding_b.1 == serde_b.1 || padding_b.1 == backend_b.1,
            "unrelated new crate chunks should not be selected unless sharing a chunk boundary"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mountable_image_entry_decouples_format_from_toolchain() {
        let mk = |name: &str, format: &str, tc: &str| layr_net::CacheEntryRecord {
            commit_oid: "c1".into(),
            cache_name: name.into(),
            os: "linux".into(),
            arch: "aarch64".into(),
            toolchain: tc.into(),
            format: format.into(),
            tree_id: layr_objects::ObjectId::ZERO,
            baseline_mtime: 100,
            bytes: 1024,
            created_at: 100,
            last_used_at: 100,
        };
        let raw_noop = layr_cache::PlatformKey::for_adapter("noop").toolchain;
        // Clean EROFS image with real compiler toolchain is mountable without requiring adapter=noop!
        assert!(is_mountable_image_entry(&mk("target-erofs", "erofs", "rustc 1.100.0"), "target-erofs", &raw_noop, None));
        assert!(is_mountable_image_entry(
            &mk("target-erofs", "erofs", "rustc 1.100.0"),
            "target-erofs",
            &raw_noop,
            Some("rustc 1.100.0")
        ));
        assert!(!is_mountable_image_entry(
            &mk("target-erofs", "erofs", "rustc 1.100.0"),
            "target-erofs",
            &raw_noop,
            Some("rustc 1.99.0")
        ));
        // Obligation-bearing v3/ entries are ALWAYS rejected by name.
        assert!(!is_mountable_image_entry(&mk("target-erofs", "erofs", "v3/rustc 1.100.0"), "target-erofs", &raw_noop, None));
        // Plain directory trees with non-noop toolchain are rejected; legacy noop rows stay compatible.
        assert!(!is_mountable_image_entry(&mk("target", "tree", "rustc 1.100.0"), "target", &raw_noop, None));
        assert!(is_mountable_image_entry(&mk("target-erofs", "tree", &raw_noop), "target-erofs", &raw_noop, None));
    }

    #[test]
    fn daemon_draining_and_lease_endpoints_work_over_unix_http() {
        let dir = tmp_dir("daemon-drain");
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let mut cfg = test_node_cfg(&dir);
        let sock = PathBuf::from(format!("/tmp/layr-drain-{}.sock", std::process::id()));
        let _ = fs::remove_file(&sock);
        cfg.socket_path = sock.clone();
        let state = Arc::new(DaemonState::new(cfg, rt.handle().clone()).unwrap());

        let srv_state = state.clone();
        let srv_sock = sock.clone();
        let server = rt.spawn(async move {
            let listener = tokio::net::UnixListener::bind(&srv_sock).unwrap();
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let st = srv_state.clone();
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(move |req| crate::daemon::handle_http(req, st.clone()));
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let h = node_health(&sock).unwrap();
        assert_eq!(h.status, "ok");
        assert!(!h.draining);
        assert!(h.raw_images_by_name);
        assert!(node_leases(&sock).unwrap().is_empty());
        assert!(node_lease_info(&sock, &LeaseQueryRequest { pod_id: Some("missing".into()), path: None }).unwrap().is_none());

        // Enter drain mode -> health returns 503 and /v1/mount rejects new mounts.
        state.begin_drain();
        assert!(state.handle_health().draining);
        assert!(node_health(&sock).is_err());
        let m_err =
            node_mount(&sock, &MountRequest { project: "p".into(), pod_id: "p1".into(), ..MountRequest::default() }).unwrap_err();
        assert!(m_err.to_string().contains("draining"), "{m_err:#}");

        server.abort();
        let _ = fs::remove_file(&sock);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn memo_disappeared_traced_input_fails_closed_without_stale_hit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tmp_dir("memo-vanished-input");
        let home = dir.join("home");
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let spec = MemoRunSpec {
            project: "p".into(),
            name: "vanish".into(),
            workspace: ws.clone(),
            command: vec!["fake".into()],
            env_keys: vec![],
            exclude_prefixes: vec![],
            remote_url: None,
            cache_failures: false,
            no_cache: false,
            extra_inputs: vec![],
            extra_env: vec![],
        };
        let ephem = ws.join("ephemeral.txt");
        fs::write(&ephem, b"v1").unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let ws_ref = ws.clone();
        let provider = move || -> anyhow::Result<(i32, Vec<u8>, Vec<u8>, ExternalVfsTrace)> {
            let n = calls_ref.fetch_add(1, Ordering::SeqCst) + 1;
            let p = ws_ref.join("ephemeral.txt");
            let val = fs::read_to_string(&p).unwrap_or_default();
            if n == 1 {
                // Traced input disappears before memo hashes it -> must NOT cache a soundless attestation!
                fs::remove_file(&p).unwrap();
            }
            let mut tr = ExternalVfsTrace::default();
            tr.read_files.insert("ephemeral.txt".into());
            Ok((0, format!("run={n} val={val}").into_bytes(), Vec::new(), tr))
        };
        let r1 = run_memoized_with_vfs_trace(&home, &spec, Some(&provider)).unwrap();
        assert!(!r1.hit);
        assert_eq!(r1.stdout, "run=1 val=v1");
        fs::write(&ephem, b"v2").unwrap();
        let r2 = run_memoized_with_vfs_trace(&home, &spec, Some(&provider)).unwrap();
        assert!(!r2.hit, "recreating vanished traced input with new content must NOT hit stale cache");
        assert_eq!(r2.stdout, "run=2 val=v2");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunked_device_retries_transient_peer_errors_without_eio() {
        use http_body_util::{BodyExt, Full};
        use hyper::{Response, StatusCode, body::Bytes};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tmp_dir("peer-retry-no-eio");
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let src_pool = ObjectPool::open(dir.join("src-pool")).unwrap();
        let src_dir = dir.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let payload = vec![0x5Au8; 16 * 1024];
        fs::write(src_dir.join("hello.bin"), &payload).unwrap();
        let rep = build_erofs_tree_to_pool(&src_dir, 1_796_500_000, 1000, 1000, 64 * 1024, None, &src_pool).unwrap();
        let cm = src_pool.get_chunk_manifest(&rep.image_oid).unwrap();
        let mut frames_map = std::collections::HashMap::new();
        for oid in &cm.chunks {
            frames_map.insert(oid.to_hex(), src_pool.get_blob_raw_frame(oid).unwrap());
        }

        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = attempts.clone();
        let frames_srv = Arc::new(frames_map);

        let (addr, server) = rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else { break };
                    let attempts = attempts_srv.clone();
                    let frames = frames_srv.clone();
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let attempts = attempts.clone();
                            let frames = frames.clone();
                            async move {
                                let path = req.uri().path().to_string();
                                let _ = req.into_body().collect().await;
                                let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                                if n <= 2 {
                                    return Ok::<_, hyper::Error>(
                                        Response::builder()
                                            .status(StatusCode::SERVICE_UNAVAILABLE)
                                            .body(Full::new(Bytes::from_static(b"peer restarting")))
                                            .unwrap(),
                                    );
                                }
                                if let Some(hex) = path.strip_prefix("/v2/objects/blob/")
                                    && let Some(raw) = frames.get(hex)
                                {
                                    return Ok(Response::builder()
                                        .status(StatusCode::OK)
                                        .body(Full::new(Bytes::copy_from_slice(raw)))
                                        .unwrap());
                                }
                                Ok(Response::builder().status(StatusCode::NOT_FOUND).body(Full::new(Bytes::new())).unwrap())
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
                            .await;
                    });
                }
            });
            (addr, handle)
        });

        let client_home = dir.join("home");
        let client_pool = ObjectPool::open(dir.join("client-pool")).unwrap();
        let fetcher = RemoteChunkFetcher::from_urls(&client_home, Some(&format!("http://{addr}")), None).unwrap();
        let dev = ChunkedBlockDevice::new(
            rep.manifest.clone(),
            cm.chunks,
            client_pool,
            fetcher,
            rt.handle().clone(),
            8,
            Arc::new(ChunkStats::default()),
        );

        let mut img = vec![0u8; rep.manifest.total_bytes as usize];
        dev.read_at(0, &mut img).expect("transient 503s must retry cleanly without EIO");
        assert_eq!(verify_erofs_bytes(&img, "hello.bin").unwrap(), payload);
        assert!(attempts.load(Ordering::SeqCst) >= 3, "expected at least 3 peer attempts");

        server.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn erofs_ro_unmount_preserves_shared_ro_mount_directory() {
        let dir = tmp_dir("erofs-ro-unmount");
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let cfg = test_node_cfg(&dir);
        let shared_ro = cfg.mount_root.join("ro").join("deadbeef");
        fs::create_dir_all(&shared_ro).unwrap();
        fs::write(shared_ro.join("sentinel"), b"keep").unwrap();

        let state = DaemonState::new(cfg, rt.handle().clone()).unwrap();
        state.insert_test_ro_pod_mount("pod-ro-1", shared_ro.clone());
        assert!(state.unmount_for_test("pod-ro-1").unwrap());
        assert!(shared_ro.join("sentinel").is_file(), "unmounting an erofs-ro lease must not delete the shared RO mount dir");

        let _ = fs::remove_dir_all(&dir);
    }

    /// Regression for Tokio blocking-pool deadlock: 512+ concurrent `spawn_block_read` demand reads
    /// across 4+ devices must never wedge `ChunkIo::fetch_batch` chunk decoding.
    #[test]
    fn concurrent_cold_block_reads_across_four_devices_do_not_deadlock_blocking_pool() {
        use bytes::Bytes;
        use http::{Response, StatusCode};
        use http_body_util::{BodyExt, Full};
        use hyper::{body::Incoming, service::service_fn};
        use std::{
            collections::HashMap,
            sync::atomic::{AtomicUsize, Ordering},
        };

        let dir = tmp_dir("ublk-blocking-pool-deadlock");
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        let chunk_size = 64 * 1024;
        // 130 chunks (> 8 MiB) so 4 devices x 128 reads = 512 simultaneous cold demand reads.
        let payload: Vec<u8> = (0..(130 * chunk_size)).map(|i| ((i / 251) ^ (i % 199)) as u8).collect();
        fs::write(src.join("big.bin"), &payload).unwrap();

        let src_pool = ObjectPool::open(dir.join("src-pool")).unwrap();
        let rep = build_erofs_tree_to_pool(&src, 1_700_000_000, 1000, 1000, chunk_size, None, &src_pool).unwrap();
        let tree = Tree::decode(&src_pool.get_blob(&rep.tree_id).unwrap()).unwrap();
        let img_oid = tree.entries[IMAGE_ENTRY_EROFS].object_id.unwrap();
        let cm = src_pool.get_chunk_manifest(&img_oid).unwrap();
        assert!(cm.chunks.len() >= 128);

        let mut frames = HashMap::new();
        for oid in &cm.chunks {
            frames.insert(oid.to_hex(), src_pool.get_blob_raw_frame(oid).unwrap());
        }
        let frames = Arc::new(frames);

        // Constrain max_blocking_threads to 16 and connect via `localhost` (forcing reqwest DNS
        // onto Tokio's blocking pool) so 4 x 128 = 512 simultaneous cold demand reads prove
        // `spawn_block_read` never starves Tokio's blocking pool for DNS or chunk decoding.
        let rt =
            tokio::runtime::Builder::new_multi_thread().worker_threads(4).max_blocking_threads(16).enable_all().build().unwrap();
        let (addr, server) = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("localhost:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let frames = frames.clone();
            let handle = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let frames = frames.clone();
                    tokio::spawn(async move {
                        let svc = service_fn(move |req: http::Request<Incoming>| {
                            let frames = frames.clone();
                            async move {
                                let path = req.uri().path().to_string();
                                let _ = req.into_body().collect().await;
                                // Slight delay ensures all blocking threads park waiting on fetch_batch.
                                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                                if let Some(hex) = path.strip_prefix("/v2/objects/blob/")
                                    && let Some(raw) = frames.get(hex)
                                {
                                    return Ok::<_, hyper::Error>(
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .body(Full::new(Bytes::copy_from_slice(raw)))
                                            .unwrap(),
                                    );
                                }
                                Ok(Response::builder().status(StatusCode::NOT_FOUND).body(Full::new(Bytes::new())).unwrap())
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
                            .await;
                    });
                }
            });
            (addr, handle)
        });

        let client_home = dir.join("home");
        let completed = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let total_reads = 4 * 128;
        for dev_i in 0..4usize {
            let pool = ObjectPool::open(dir.join(format!("client-pool-{dev_i}"))).unwrap();
            let fetcher =
                RemoteChunkFetcher::from_urls(&client_home, Some(&format!("http://localhost:{}", addr.port())), None).unwrap();
            let dev: Arc<dyn BlockBackend> = Arc::new(ChunkedBlockDevice::new(
                rep.manifest.clone(),
                cm.chunks.clone(),
                pool,
                fetcher,
                rt.handle().clone(),
                16,
                Arc::new(ChunkStats::default()),
            ));
            for c in 0..128usize {
                let done = completed.clone();
                let tx = done_tx.clone();
                dev.clone().dispatch_read(
                    (c * chunk_size) as u64,
                    vec![0u8; 4096],
                    4096,
                    Box::new(move |res, _buf| {
                        res.unwrap();
                        if done.fetch_add(1, Ordering::SeqCst) + 1 == total_reads {
                            let _ = tx.send(());
                        }
                    }),
                );
            }
        }
        drop(done_tx);
        done_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap_or_else(|_| {
            panic!(
                "blocking-pool deadlock: only {}/{total_reads} concurrent cold reads completed",
                completed.load(Ordering::SeqCst)
            )
        });
        assert_eq!(completed.load(Ordering::SeqCst), total_reads);

        // Silent-peer isolation: 128 reads parked on an unresponsive peer on device A must NEVER
        // stall a local/warm read on device B (zero blocking threads held by parked remote misses).
        let (silent_addr, _silent_srv) = rt.block_on(async {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let a = l.local_addr().unwrap();
            let h = tokio::spawn(async move {
                let mut conns = vec![];
                while let Ok((s, _)) = l.accept().await {
                    conns.push(s);
                }
            });
            (a, h)
        });
        let silent_dev: Arc<dyn BlockBackend> = Arc::new(ChunkedBlockDevice::new(
            rep.manifest.clone(),
            cm.chunks.clone(),
            ObjectPool::open(dir.join("silent-pool")).unwrap(),
            RemoteChunkFetcher::from_urls(&client_home, Some(&format!("http://{silent_addr}")), None).unwrap(),
            rt.handle().clone(),
            16,
            Arc::new(ChunkStats::default()),
        ));
        for c in 0..128usize {
            silent_dev.clone().dispatch_read((c * chunk_size) as u64, vec![0u8; 4096], 4096, Box::new(|_, _| {}));
        }
        let local_dev: Arc<dyn BlockBackend> = Arc::new(ChunkedBlockDevice::new(
            rep.manifest.clone(),
            cm.chunks.clone(),
            src_pool,
            RemoteChunkFetcher::None,
            rt.handle().clone(),
            16,
            Arc::new(ChunkStats::default()),
        ));
        let (ltx, lrx) = std::sync::mpsc::channel();
        local_dev.dispatch_read(
            0,
            vec![0u8; 4096],
            4096,
            Box::new(move |res, _| {
                let _ = ltx.send(res.is_ok());
            }),
        );
        assert!(
            lrx.recv_timeout(std::time::Duration::from_secs(2)).expect("local device must not stall behind silent peer"),
            "local device read must succeed"
        );

        _silent_srv.abort();
        server.abort();
        let _ = fs::remove_dir_all(&dir);
    }
}
