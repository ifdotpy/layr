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
    BlockBackend, ChunkStats, ChunkedBlockDevice, CowBlockDevice, RemoteChunkFetcher,
};
pub use client::{node_freeze, node_health, node_mount, node_unmount, DEFAULT_NODE_SOCKET};
pub use daemon::{
    run_node_daemon, FreezeRequest, FreezeResponse, MountRequest, MountResponse, NodeDaemonConfig,
    NodeHealthResponse, UnmountRequest,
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
}
