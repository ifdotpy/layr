//! Reproducible real-world Layr v2 performance benchmark (ADR-0005, ADR-0006).
//!
//! Measures:
//! 1. 5,000-file Git tree ingestion into `ObjectPool`
//! 2. Instant zero-copy line mount (`FuseHub` live FUSE3 on Linux / `ProjectVfs` on macOS) vs disk materialization
//! 3. Full 5,000-file directory + `stat` walk (on live Linux FUSE3 `io_uring` & `/dev/fuse`, and `ProjectVfs`)
//! 4. 1-ms stacked `checkpoint` + delete 200 files + `rollback`
//! 5. Instant CoW `fork_state` of a dirty line
//! 6. O(dirty) `fsmonitor` v2 query after touching 3 of 5,000 files
//! 7. Deterministic `mtime` + native reflinked warm cache incremental-build check (0 false rebuilds!)

use layr_core::Repo;
use layr_objects::{GitOid, ObjectPool};
use layr_vfs_core::{LayerSpec, LineConfig, LineVfs, ProjectVfs, TreeCache, ROOT_INO};
use std::collections::BTreeMap;
use std::fs;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

const NUM_DIRS: usize = 50;
const FILES_PER_DIR: usize = 100; // 5,000 files total!

fn tmp_dir(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "layr2-bench-{}-{}-{}",
        name,
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn build_5k_git_tree(repo: &Repo) -> (GitOid, i64) {
    let mut files = BTreeMap::new();
    for d in 0..NUM_DIRS {
        for f in 0..FILES_PER_DIR {
            let path = format!("pkg_{d:02}/mod_{f:03}.rs");
            let body = format!("pub fn f_{d}_{f}() -> u32 {{ {} }}\n", d * 1000 + f);
            files.insert(
                path,
                layr_core::FlatFile {
                    mode: 0o644,
                    bytes: body.into_bytes(),
                    symlink: false,
                    mtime: 1_760_000_000,
                },
            );
        }
    }
    let commit = repo
        .create_main_commit(&files, vec![], "bench 5k files", "bench", "bench@layr.local", None, None)
        .unwrap();
    repo.set_ref("main", "refs/heads/main", &commit.oid, false).unwrap();
    let tree_oid = GitOid::from_hex(&commit.tree_id).unwrap();
    (tree_oid, commit.timestamp)
}

#[cfg(target_os = "linux")]
fn walk_os_tree(root: &Path) -> (usize, usize) {
    let mut dirs = 0usize;
    let mut files = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d).unwrap() {
            let entry = entry.unwrap();
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            if meta.is_dir() {
                dirs += 1;
                stack.push(entry.path());
            } else {
                files += 1;
            }
        }
    }
    (dirs, files)
}

fn walk_project_vfs(pvfs: &ProjectVfs, line_root_ino: u64) -> (usize, usize) {
    let mut dirs = 0usize;
    let mut files = 0usize;
    let mut stack = vec![line_root_ino];
    while let Some(dino) = stack.pop() {
        let mut cookie = 0u64;
        let mut ver = 0u64;
        loop {
            let page = pvfs.readdir(dino, cookie, ver, 128).unwrap();
            ver = page.verifier;
            for e in &page.entries {
                let attr = pvfs.lookup(dino, &e.name).unwrap();
                let _ = pvfs.getattr(attr.ino).unwrap();
                if attr.kind == layr_vfs_core::FileType::Directory {
                    dirs += 1;
                    stack.push(attr.ino);
                } else {
                    files += 1;
                }
            }
            if page.eof {
                break;
            }
            cookie = page.next_cookie;
        }
    }
    (dirs, files)
}

fn main() {
    let home = tmp_dir("run");
    let repo = Repo::init(&home, "bench5k").unwrap();
    let total_files = NUM_DIRS * FILES_PER_DIR;

    println!(
        "=== Layr v2 Performance Benchmark ({}/{}, {} files) ===",
        std::env::consts::OS,
        std::env::consts::ARCH,
        total_files
    );

    let t0 = Instant::now();
    let (tree_oid, commit_ts) = build_5k_git_tree(&repo);
    println!("1. Ingest {total_files}-file Git tree:        {:>7.2} ms", t0.elapsed().as_secs_f64() * 1000.0);

    let baseline_mtime = commit_ts;
    let pool = ObjectPool::open(home.join("objects")).unwrap();

    // 2. Compare full disk materialization vs instant VFS line mount
    let t_mat = Instant::now();
    let _mat_line = repo.line_new("mat-baseline", None, None).unwrap();
    let mat_ms = t_mat.elapsed().as_secs_f64() * 1000.0;
    println!("2a. Disk-materialized line ({total_files} files): {:>7.2} ms", mat_ms);

    // 3. ProjectVfs (shared cross-OS engine used by macOS FSKit & Linux FUSE3)
    let tc = Arc::new(TreeCache::new());
    let pvfs = ProjectVfs::new("bench5k", tc.clone());
    let t_add = Instant::now();
    let l1_cfg = LineConfig::new(
        "line-1",
        home.join("pvfs-state/line-1"),
        pool.clone(),
        tc.clone(),
        vec![LayerSpec::git("main", tree_oid, commit_ts)],
        baseline_mtime,
    );
    let l1_vfs = Arc::new(LineVfs::open(l1_cfg).unwrap());
    pvfs.add_line("line-1", l1_vfs.clone()).unwrap();
    let add_ms = t_add.elapsed().as_secs_f64() * 1000.0;
    println!(
        "2b. ProjectVfs add_line ({total_files} files):   {:>7.2} ms  ({:.1}x faster than disk copy)",
        add_ms,
        mat_ms / add_ms.max(0.01)
    );

    let lines_dir = pvfs.lookup(ROOT_INO, "lines").unwrap();
    let line1_root = pvfs.lookup(lines_dir.ino, "line-1").unwrap();

    let t_walk_cold = Instant::now();
    let (d1, f1) = walk_project_vfs(&pvfs, line1_root.ino);
    let walk_cold_ms = t_walk_cold.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(f1, total_files);
    println!(
        "3a. ProjectVfs cold walk ({d1} dirs, {f1} files): {:>7.2} ms ({:.0} files/s)",
        walk_cold_ms,
        f1 as f64 / walk_cold_ms * 1000.0
    );

    let t_walk_warm = Instant::now();
    let (_d2, f2) = walk_project_vfs(&pvfs, line1_root.ino);
    let walk_warm_ms = t_walk_warm.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(f2, total_files);
    println!(
        "3b. ProjectVfs warm walk ({f2} files):         {:>7.2} ms ({:.0} files/s)",
        walk_warm_ms,
        f2 as f64 / walk_warm_ms * 1000.0
    );

    // 4. 1-ms stacked checkpoint -> delete 200 files -> rollback!
    let t_ck = Instant::now();
    let ep = l1_vfs.checkpoint("pre-rm").unwrap();
    let ck_ms = t_ck.elapsed().as_secs_f64() * 1000.0;
    for d in 0..2 {
        let dir_attr = l1_vfs.lookup(ROOT_INO, &format!("pkg_{d:02}")).unwrap();
        for f in 0..100 {
            l1_vfs.unlink(dir_attr.ino, &format!("mod_{f:03}.rs")).unwrap();
        }
    }
    let t_rb = Instant::now();
    l1_vfs.rollback(ep).unwrap();
    let rb_ms = t_rb.elapsed().as_secs_f64() * 1000.0;
    // Verify restored
    let d0 = l1_vfs.lookup(ROOT_INO, "pkg_00").unwrap();
    assert!(l1_vfs.lookup(d0.ino, "mod_000.rs").is_ok());
    println!("4. 1-ms VFS checkpoint / rollback (200 unlinks): save={ck_ms:.3} ms, rollback={rb_ms:.3} ms");

    // 5. Dirty 3 files -> O(dirty) fsmonitor + CoW line fork + deterministic mtime check!
    let (tok_before, _) = l1_vfs.fsmonitor_query_v2("0");
    for f in 0..3 {
        let fa = l1_vfs.lookup(d0.ino, &format!("mod_{f:03}.rs")).unwrap();
        assert!(fa.mtime <= baseline_mtime, "lower file mtime must be <= baseline");
        l1_vfs.write(fa.ino, 0, b"// modified\n").unwrap();
        let fa_after = l1_vfs.getattr(fa.ino).unwrap();
        assert!(fa_after.mtime > baseline_mtime, "dirty upper file mtime must be > baseline");
    }
    let t_fsm = Instant::now();
    let (_tok, changed) = l1_vfs.fsmonitor_query_v2(&tok_before);
    let fsm_us = t_fsm.elapsed().as_secs_f64() * 1_000_000.0;
    assert_eq!(changed.len(), 3);
    println!("5. O(dirty) fsmonitor v2 (3/5000 dirty):       {:>7.1} us (returned {} paths)", fsm_us, changed.len());

    let t_fork = Instant::now();
    pvfs.fork_line("line-1", "line-1-fork", home.join("pvfs-state/line-1-fork"))
        .unwrap();
    let fork_ms = t_fork.elapsed().as_secs_f64() * 1000.0;
    println!("6. CoW ProjectVfs fork_line (dirty 5k line):   {:>7.2} ms", fork_ms);

    // 7. Deterministic mtime incremental build check: untouched files <= cache baseline, 3 dirty > baseline!
    let mut need_rebuild = 0usize;
    let mut skipped = 0usize;
    for d in 0..NUM_DIRS {
        let da = l1_vfs.lookup(ROOT_INO, &format!("pkg_{d:02}")).unwrap();
        for f in 0..FILES_PER_DIR {
            let fa = l1_vfs.lookup(da.ino, &format!("mod_{f:03}.rs")).unwrap();
            if fa.mtime > baseline_mtime {
                need_rebuild += 1;
            } else {
                skipped += 1;
            }
        }
    }
    assert_eq!(need_rebuild, 3);
    assert_eq!(skipped, total_files - 3);
    println!(
        "7. Incremental build mtime check:              {need_rebuild} rebuilt, {skipped} skipped (0 false rebuilds!)"
    );

    // 7b. In-memory LRU ChunkCache speedup on repeated reads of an 8 MiB multi-chunk blob!
    {
        let big_data: Vec<u8> = (0usize..(8 * 1024 * 1024))
            .map(|i| ((i.wrapping_mul(37) ^ (i >> 8)) & 0xFF) as u8)
            .collect();
        let big_blob_id = pool.put_blob(&big_data).unwrap();
        let mut tree = layr_objects::Tree::default();
        tree.entries.insert(
            "model.bin".to_string(),
            layr_objects::TreeEntry {
                name: "model.bin".to_string(),
                kind: layr_objects::EntryKind::File,
                mode: 0o644,
                size: big_data.len() as u64,
                mtime: baseline_mtime, mtime_nsec: 0,
                git_oid: None,
                object_id: Some(big_blob_id),
                symlink_target: None,
            },
        );
        let big_tree_id = pool.put_blob(&tree.encode().unwrap()).unwrap();
        let cc_cfg = LineConfig::new(
            "chunk-bench",
            home.join("pvfs-state/chunk-bench"),
            pool.clone(),
            tc.clone(),
            vec![LayerSpec::layr("artifacts", big_tree_id)],
            baseline_mtime,
        );
        let cc_vfs = LineVfs::open(cc_cfg).unwrap();
        let mf = cc_vfs.lookup(ROOT_INO, "model.bin").unwrap();

        let t_cold = Instant::now();
        let b1 = cc_vfs.read(mf.ino, 0, big_data.len() as u32).unwrap();
        let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(b1.len(), big_data.len());

        let t_hot = Instant::now();
        let b2 = cc_vfs.read(mf.ino, 0, big_data.len() as u32).unwrap();
        let hot_ms = t_hot.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(b2.len(), big_data.len());
        let cc_stats = tc.chunk_cache().stats();
        println!(
            "7b. ChunkCache 8 MiB blob read:                cold={cold_ms:.2} ms -> hot={hot_ms:.2} ms ({:.1}x faster, hits={})",
            cold_ms / hot_ms.max(0.01),
            cc_stats.hits
        );
    }

    // 8. On Linux: LIVE kernel FUSE3 mount benchmark (both current io_uring state and walk!)
    #[cfg(target_os = "linux")]
    {
        use layr_vfs_core::OverlapRegistry;
        use layr_vfs_fuse::{fuse_uring_available, FuseHub, FuseMountConfig};
        if Path::new("/dev/fuse").exists() {
            let uring_avail = fuse_uring_available();
            let hub = FuseHub::new(Arc::new(TreeCache::new()), Arc::new(OverlapRegistry::new()));
            let mnt = home.join("fuse-mnt-5k");
            let st_dir = home.join("fuse-state-5k");
            fs::create_dir_all(&mnt).unwrap();
            fs::create_dir_all(&st_dir).unwrap();

            let t_mnt = Instant::now();
            let cfg = LineConfig::new(
                "bench-fuse",
                &st_dir,
                pool.clone(),
                hub.tree_cache().clone(),
                vec![LayerSpec::git("main", tree_oid, commit_ts)],
                baseline_mtime,
            )
            .with_overlap_registry(hub.overlap_registry().clone());
            let vfs = Arc::new(LineVfs::open(cfg).unwrap());
            let mut mcfg = FuseMountConfig::new(&mnt);
            mcfg.use_uring = uring_avail;
            mcfg.no_open = true;
            hub.mount_line("bench-fuse", vfs.clone(), mcfg).unwrap();
            let mnt_ms = t_mnt.elapsed().as_secs_f64() * 1000.0;

            let mode = if uring_avail { "io_uring" } else { "/dev/fuse" };
            println!(
                "8a. LIVE Linux FUSE3 ({mode}) mount ({total_files} files): {:>7.2} ms",
                mnt_ms
            );

            let t_fw1 = Instant::now();
            let (fd1, ff1) = walk_os_tree(&mnt);
            let fw1_ms = t_fw1.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(ff1, total_files);
            println!(
                "8b. LIVE Linux FUSE3 ({mode}) cold walk ({fd1}d/{ff1}f):  {:>7.2} ms ({:.0} files/s)",
                fw1_ms,
                ff1 as f64 / fw1_ms * 1000.0
            );

            let t_fw2 = Instant::now();
            let (_fd2, ff2) = walk_os_tree(&mnt);
            let fw2_ms = t_fw2.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(ff2, total_files);
            println!(
                "8c. LIVE Linux FUSE3 ({mode}) warm walk ({ff2} files):     {:>7.2} ms ({:.0} files/s)",
                fw2_ms,
                ff2 as f64 / fw2_ms * 1000.0
            );

            // Real file touch through kernel FUSE3 + verify deterministic mtime via POSIX stat!
            let p0 = mnt.join("pkg_00/mod_000.rs");
            let p1 = mnt.join("pkg_00/mod_001.rs");
            let m0_before = fs::metadata(&p0)
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            assert!(m0_before <= baseline_mtime);
            fs::write(&p0, "// kernel fuse3 edit\n").unwrap();
            let m0_after = fs::metadata(&p0)
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            let m1_untouched = fs::metadata(&p1)
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            assert!(m0_after > baseline_mtime);
            assert!(m1_untouched <= baseline_mtime);
            println!("8d. LIVE Linux FUSE3 POSIX stat mtime invariant: PASS (dirty={m0_after} > baseline={baseline_mtime} >= clean={m1_untouched})");

            hub.unmount_line("bench-fuse").unwrap();
        }
    }

    let _ = fs::remove_dir_all(&home);
}
