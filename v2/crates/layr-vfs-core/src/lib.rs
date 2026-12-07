//! `layr-vfs-core`: platform-independent LayrFS core shared by macOS FSKit,
//! Linux FUSE, and Windows ProjFS adapters (ADR-0005).

pub mod access_log;
pub mod chunk_cache;
pub mod epoch;
pub mod fd_cache;
pub mod inode;
pub mod journal;
pub mod mtime;
pub mod overlap;
pub mod project_vfs;
pub mod readdir;
pub mod tree_cache;
pub mod types;
pub mod vfs;

pub use access_log::{VfsAccessRecorder, VfsAccessTrace};
pub use chunk_cache::{
    AssetBudgetStats, AssetEvictionStats, AssetHydrationBudget, ChunkCache, ChunkCacheKey,
    ChunkCacheStats, DEFAULT_CHUNK_CACHE_BYTES,
};
pub use epoch::{EpochInfo, EpochManager, OverlaySnapshot};
pub use fd_cache::{FdCache, FdCacheStats, FdMode, DEFAULT_FD_CACHE_CAPACITY};
pub use inode::{DirState, Inode, InodeInit, InodeSlab, LowerDirBinding, LowerRef};
pub use journal::{JournalOp, MetadataJournal};
pub use mtime::{wall_clock_now, MtimePolicy};
pub use overlap::{DirtyEventCallback, FsMonitorLog, OverlapRegistry};
pub use project_vfs::{
    decode_global_ino, encode_global_ino, ProjectVfs, LINES_DIR_INO, PROJECT_ROOT_INO,
    RUNS_DIR_INO,
};
pub use readdir::{DirEntry, ReaddirCache, ReaddirPage, DEFAULT_READDIR_CACHE_CAPACITY};
pub use tree_cache::{LowerTreeRef, TreeCache, TreeCacheStats, TreeKey};
pub use types::{
    FileAttr, FileType, InvalidationTarget, LayerSource, LayerSpec, SetAttr, StatFs, VfsError,
    VfsResult, WritePolicy, ROOT_INO,
};
pub use vfs::{LineConfig, LineVfs};

#[cfg(test)]
mod tests {
    use super::*;
    use layr_objects::{
        encode_git_tree, EntryKind, GitObjKind, GitOid, GitTreeEntry, LayerKey, ObjectId,
        ObjectPool, ReadThroughFetcher, Tree, TreeEntry,
    };
    use std::collections::{BTreeMap, HashSet};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    fn tmp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "layr-vfs-core-{}-{}-{}",
            tag,
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn build_sample_git_main(pool: &ObjectPool) -> GitOid {
        let readme_oid = pool
            .put_git_object(GitObjKind::Blob, b"hello from canonical main\n")
            .unwrap();
        let lib_oid = pool
            .put_git_object(GitObjKind::Blob, b"pub fn answer() -> i32 { 42 }\n")
            .unwrap();
        let shared_oid = pool
            .put_git_object(GitObjKind::Blob, b"public config\n")
            .unwrap();
        let link_oid = pool
            .put_git_object(GitObjKind::Blob, b"README.md")
            .unwrap();

        let src_tree_bytes = encode_git_tree(&[GitTreeEntry {
            mode: 0o100644,
            name: "lib.rs".into(),
            oid: lib_oid,
        }]);
        let src_tree_oid = pool
            .put_git_object(GitObjKind::Tree, &src_tree_bytes)
            .unwrap();

        let root_tree_bytes = encode_git_tree(&[
            GitTreeEntry {
                mode: 0o100644,
                name: "README.md".into(),
                oid: readme_oid,
            },
            GitTreeEntry {
                mode: 0o100644,
                name: "config.toml".into(),
                oid: shared_oid,
            },
            GitTreeEntry {
                mode: 0o120000,
                name: "readme_link".into(),
                oid: link_oid,
            },
            GitTreeEntry {
                mode: 0o040000,
                name: "src".into(),
                oid: src_tree_oid,
            },
        ]);
        pool.put_git_object(GitObjKind::Tree, &root_tree_bytes)
            .unwrap()
    }

    fn build_sample_private_layer(pool: &ObjectPool, key: &LayerKey) -> ObjectId {
        let secret_bytes = b"API_KEY=super-secret-value\n";
        let secret_id = pool
            .put_private_object(key, "private", "blob", secret_bytes)
            .unwrap();

        let override_cfg = b"private override config\n";
        let override_cfg_id = pool
            .put_private_object(key, "private", "blob", override_cfg)
            .unwrap();

        let extra_src = b"pub fn private_helper() {}\n";
        let extra_src_id = pool
            .put_private_object(key, "private", "blob", extra_src)
            .unwrap();

        // Private `src/` subtree merges with main's `src/`!
        let mut priv_src_entries = BTreeMap::new();
        priv_src_entries.insert(
            "secret.rs".into(),
            TreeEntry {
                name: "secret.rs".into(),
                kind: EntryKind::File,
                mode: 0o600,
                size: extra_src.len() as u64,
                mtime: 1_750_000_000,
                git_oid: None,
                object_id: Some(extra_src_id),
                symlink_target: None,
            },
        );
        let priv_src_tree = Tree {
            entries: priv_src_entries,
        };
        let priv_src_id = pool
            .put_private_object(key, "private", "tree", &priv_src_tree.encode().unwrap())
            .unwrap();

        let mut root_entries = BTreeMap::new();
        root_entries.insert(
            ".env.secret".into(),
            TreeEntry {
                name: ".env.secret".into(),
                kind: EntryKind::File,
                mode: 0o600,
                size: secret_bytes.len() as u64,
                mtime: 1_750_000_000,
                git_oid: None,
                object_id: Some(secret_id),
                symlink_target: None,
            },
        );
        root_entries.insert(
            "config.toml".into(),
            TreeEntry {
                name: "config.toml".into(),
                kind: EntryKind::File,
                mode: 0o644,
                size: override_cfg.len() as u64,
                mtime: 1_750_000_000,
                git_oid: None,
                object_id: Some(override_cfg_id),
                symlink_target: None,
            },
        );
        root_entries.insert(
            "src".into(),
            TreeEntry {
                name: "src".into(),
                kind: EntryKind::Dir,
                mode: 0o755,
                size: 0,
                mtime: 1_750_000_000,
                git_oid: None,
                object_id: Some(priv_src_id),
                symlink_target: None,
            },
        );
        let priv_root = Tree {
            entries: root_entries,
        };
        pool.put_private_object(key, "private", "tree", &priv_root.encode().unwrap())
            .unwrap()
    }

    #[test]
    fn stacked_main_git_and_encrypted_private_layer_resolution_and_shared_tree_cache() {
        let dir = tmp_dir("stacked");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);
        let priv_key = LayerKey::generate();
        let priv_root = build_sample_private_layer(&pool, &priv_key);

        let tree_cache = Arc::new(TreeCache::new());
        let layers = vec![
            LayerSpec::git("main", main_root, 1_700_000_000),
            LayerSpec::encrypted("private", priv_root, priv_key.clone()),
        ];

        let line1 = LineVfs::open(LineConfig::new(
            "line-1",
            dir.join("line1"),
            pool.clone(),
            tree_cache.clone(),
            layers.clone(),
            1_700_000_000,
        ))
        .unwrap();

        // Main file readable
        let readme = line1.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!(
            line1.read(readme.ino, 0, 1024).unwrap(),
            b"hello from canonical main\n"
        );
        // Git symlink readable
        let sym = line1.lookup(ROOT_INO, "readme_link").unwrap();
        assert_eq!(sym.kind, FileType::Symlink);
        assert_eq!(line1.readlink(sym.ino).unwrap(), "README.md");

        // Private encrypted file transparently decrypted
        let secret = line1.lookup(ROOT_INO, ".env.secret").unwrap();
        assert_eq!(
            line1.read(secret.ino, 0, 1024).unwrap(),
            b"API_KEY=super-secret-value\n"
        );

        // Private overrides main on colliding filename
        let cfg = line1.lookup(ROOT_INO, "config.toml").unwrap();
        assert_eq!(
            line1.read(cfg.ino, 0, 1024).unwrap(),
            b"private override config\n"
        );

        // Merged directory `src/` contains BOTH `lib.rs` (main) and `secret.rs` (private),
        // AND reports st_nlink == 1 (fixing GNU/BSD `find` leaf optimization)!
        let src = line1.lookup(ROOT_INO, "src").unwrap();
        assert_eq!(src.kind, FileType::Directory);
        assert_eq!(src.nlink, 1);
        let page = line1.readdir(src.ino, 0, 0, 64).unwrap();
        let names: Vec<String> = page.entries.iter().map(|e| e.name.clone()).collect();
        assert_eq!(names, vec!["lib.rs", "secret.rs"]);

        let misses_after_line1 = tree_cache.stats().tree_misses;

        // Second line shares the EXACT same Arc<TreeCache> -> ZERO extra tree decode misses!
        let line2 = LineVfs::open(LineConfig::new(
            "line-2",
            dir.join("line2"),
            pool.clone(),
            tree_cache.clone(),
            layers,
            1_700_000_000,
        ))
        .unwrap();
        let src2 = line2.lookup(ROOT_INO, "src").unwrap();
        let _ = line2.readdir(src2.ino, 0, 0, 64).unwrap();
        assert_eq!(tree_cache.stats().tree_misses, misses_after_line1);
        assert!(tree_cache.stats().tree_hits > 0);

        // Wrong key must NEVER hit cached encrypted tree!
        let wrong_key = LayerKey::generate();
        let bad_line = LineVfs::open(LineConfig::new(
            "bad",
            dir.join("bad"),
            pool,
            tree_cache,
            vec![LayerSpec::encrypted("private", priv_root, wrong_key)],
            1_700_000_000,
        ))
        .unwrap();
        assert!(bad_line.lookup(ROOT_INO, ".env.secret").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deterministic_mtime_lower_le_baseline_and_dirty_upper_gt_baseline() {
        let dir = tmp_dir("mtime");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);
        let priv_key = LayerKey::generate();
        // Private layer has entry mtime 1_750_000_000 > baseline 1_700_000_000
        let priv_root = build_sample_private_layer(&pool, &priv_key);
        let baseline = 1_700_000_000i64;

        let vfs = LineVfs::open(LineConfig::new(
            "mtime-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![
                LayerSpec::git("main", main_root, 1_720_000_000),
                LayerSpec::encrypted("private", priv_root, priv_key),
            ],
            baseline,
        ))
        .unwrap();

        // Both main (1_720_000_000) and private (1_750_000_000) unmodified lower files
        // MUST report deterministic mtime <= baseline!
        let readme = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert!(readme.mtime <= baseline);
        let secret = vfs.lookup(ROOT_INO, ".env.secret").unwrap();
        assert!(secret.mtime <= baseline);

        // Editing README.md promotes it to upper with real wall-clock mtime > baseline!
        vfs.write(readme.ino, 0, b"edited").unwrap();
        let dirty_attr = vfs.getattr(readme.ino).unwrap();
        assert!(dirty_attr.mtime > baseline);

        // Newly created upper file also has mtime > baseline
        let created = vfs.create(ROOT_INO, "new.rs", 0o644).unwrap();
        assert!(created.mtime > baseline);

        // Unmodified sibling STILL has mtime <= baseline
        assert!(vfs.getattr(secret.ino).unwrap().mtime <= baseline);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_unlink_during_multipage_readdir_rm_rf_550_files_zero_skips() {
        let dir = tmp_dir("rmrf");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();

        // Create a lower Git tree with 550 files inside `bulk/`
        let blob_oid = pool.put_git_object(GitObjKind::Blob, b"x").unwrap();
        let bulk_entries: Vec<GitTreeEntry> = (0..550)
            .map(|i| GitTreeEntry {
                mode: 0o100644,
                name: format!("file_{i:04}.txt"),
                oid: blob_oid,
            })
            .collect();
        let bulk_oid = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&bulk_entries))
            .unwrap();
        let root_oid = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry {
                    mode: 0o040000,
                    name: "bulk".into(),
                    oid: bulk_oid,
                }]),
            )
            .unwrap();

        let vfs = LineVfs::open(LineConfig::new(
            "rmrf-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", root_oid, 1_700_000_000)],
            1_700_000_000,
        ))
        .unwrap();

        // Also create 50 extra upper files inside `bulk/` -> 600 total files!
        let bulk = vfs.lookup(ROOT_INO, "bulk").unwrap();
        for i in 550..600 {
            vfs.create(bulk.ino, &format!("file_{i:04}.txt"), 0o644)
                .unwrap();
        }

        // Simulate `rm -rf bulk/`: paginate readdir with small page size (17) and
        // unlink EVERY returned entry BEFORE requesting the next page!
        let mut deleted = HashSet::new();
        let mut cookie = 0u64;
        let mut verifier = 0u64;
        loop {
            let page = vfs.readdir(bulk.ino, cookie, verifier, 17).unwrap();
            verifier = page.verifier;
            for entry in &page.entries {
                vfs.unlink(bulk.ino, &entry.name).unwrap();
                assert!(deleted.insert(entry.name.clone()), "duplicate entry!");
            }
            cookie = page.next_cookie;
            if page.eof {
                break;
            }
        }

        assert_eq!(deleted.len(), 600, "every single file must be visited and deleted");

        // Now `rmdir("bulk")` MUST succeed (zero skipped files, zero ENOTEMPTY)!
        vfs.rmdir(ROOT_INO, "bulk").unwrap();
        assert_eq!(vfs.lookup(ROOT_INO, "bulk"), Err(VfsError::NotFound));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forget_with_nlookup_gt_1_preserves_open_unlinked_file_until_final_forget() {
        let dir = tmp_dir("forget");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let vfs = LineVfs::open(LineConfig::new(
            "forget-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            Vec::new(),
            1_700_000_000,
        ))
        .unwrap();

        // create -> nlookup = 1
        let f = vfs.create(ROOT_INO, "open_unlinked.bin", 0o644).unwrap();
        vfs.write(f.ino, 0, b"precious open data").unwrap();
        // second lookup -> nlookup = 2
        let f2 = vfs.lookup(ROOT_INO, "open_unlinked.bin").unwrap();
        assert_eq!(f.ino, f2.ino);

        let backing_path = vfs.upper_file_path_for_ino(f.ino).unwrap();
        assert!(backing_path.is_file());

        // Unlink while open (nlookup == 2): name vanishes, inode & backing upper file SURVIVE!
        vfs.unlink(ROOT_INO, "open_unlinked.bin").unwrap();
        assert_eq!(
            vfs.lookup(ROOT_INO, "open_unlinked.bin"),
            Err(VfsError::NotFound)
        );
        assert!(!vfs.is_attached(f.ino));
        assert!(backing_path.is_file());
        assert_eq!(vfs.read(f.ino, 0, 64).unwrap(), b"precious open data");

        // Partial forget(1): nlookup drops 2 -> 1; file MUST STILL SURVIVE and be writable!
        vfs.forget(f.ino, 1);
        assert!(backing_path.is_file());
        vfs.write(f.ino, 18, b" + appended").unwrap();
        assert_eq!(
            vfs.read(f.ino, 0, 64).unwrap(),
            b"precious open data + appended"
        );

        // Final forget(1): nlookup drops 1 -> 0 AND detached -> upper file deleted & inode freed!
        vfs.forget(f.ino, 1);
        assert!(!backing_path.exists(), "upper file must be freed on final forget");
        assert_eq!(vfs.getattr(f.ino), Err(VfsError::NotFound));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncate_zero_does_not_copy_up_lower_blob() {
        let dir = tmp_dir("trunc0");
        let pool_src = ObjectPool::open(dir.join("remote-objects")).unwrap();
        let big_payload = vec![0xABu8; 256 * 1024];
        let big_id = pool_src.put_blob(&big_payload).unwrap();

        let mut entries = BTreeMap::new();
        entries.insert(
            "huge.bin".into(),
            TreeEntry {
                name: "huge.bin".into(),
                kind: EntryKind::File,
                mode: 0o644,
                size: big_payload.len() as u64,
                mtime: 1_700_000_000,
                git_oid: None,
                object_id: Some(big_id),
                symlink_target: None,
            },
        );
        let tree_id = pool_src.put_blob(&Tree { entries }.encode().unwrap()).unwrap();

        struct CountingFetcher {
            src: ObjectPool,
            big_id: ObjectId,
            big_fetches: AtomicUsize,
        }
        impl ReadThroughFetcher for CountingFetcher {
            fn fetch_blob(&self, id: &ObjectId) -> anyhow::Result<Option<Vec<u8>>> {
                if *id == self.big_id {
                    self.big_fetches.fetch_add(1, Ordering::SeqCst);
                }
                Ok(Some(self.src.get_blob_raw_frame(id)?))
            }
            fn fetch_git(&self, oid: &GitOid) -> anyhow::Result<Option<Vec<u8>>> {
                Ok(Some(self.src.get_git_raw(oid)?))
            }
        }

        let fetcher = Arc::new(CountingFetcher {
            src: pool_src,
            big_id,
            big_fetches: AtomicUsize::new(0),
        });
        let pool_local = ObjectPool::open(dir.join("local-objects"))
            .unwrap()
            .with_fetcher(fetcher.clone());

        let vfs = LineVfs::open(LineConfig::new(
            "trunc-line",
            dir.join("state"),
            pool_local,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::layr("base", tree_id)],
            1_700_000_000,
        ))
        .unwrap();

        let huge = vfs.lookup(ROOT_INO, "huge.bin").unwrap();
        assert_eq!(huge.size, 256 * 1024);

        // `truncate(0)` MUST NOT fetch or copy up `big_id`!
        let after = vfs
            .setattr(
                huge.ino,
                SetAttr {
                    size: Some(0),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(after.size, 0);
        assert_eq!(
            fetcher.big_fetches.load(Ordering::SeqCst),
            0,
            "truncate(0) must NEVER copy-up/fetch the old lower blob!"
        );
        assert!(vfs.read(huge.ino, 0, 64).unwrap().is_empty());

        // Subsequent write succeeds cleanly on the empty upper file
        vfs.write(huge.ino, 0, b"fresh").unwrap();
        assert_eq!(vfs.read(huge.ino, 0, 64).unwrap(), b"fresh");
        assert_eq!(fetcher.big_fetches.load(Ordering::SeqCst), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_up_inside_0555_lower_parent_dir_succeeds_while_preserving_logical_mode() {
        let dir = tmp_dir("mode0555");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();

        let mod_file_id = pool.put_blob(b"package mod\n").unwrap();
        let mut ro_entries = BTreeMap::new();
        ro_entries.insert(
            "go.mod".into(),
            TreeEntry {
                name: "go.mod".into(),
                kind: EntryKind::File,
                mode: 0o444, // read-only file too!
                size: 12,
                mtime: 1_700_000_000,
                git_oid: None,
                object_id: Some(mod_file_id),
                symlink_target: None,
            },
        );
        let ro_tree_id = pool
            .put_blob(&Tree { entries: ro_entries }.encode().unwrap())
            .unwrap();

        let mut root_entries = BTreeMap::new();
        root_entries.insert(
            "ro_vendor".into(),
            TreeEntry {
                name: "ro_vendor".into(),
                kind: EntryKind::Dir,
                mode: 0o555, // read-only directory!
                size: 0,
                mtime: 1_700_000_000,
                git_oid: None,
                object_id: Some(ro_tree_id),
                symlink_target: None,
            },
        );
        let root_id = pool
            .put_blob(
                &Tree {
                    entries: root_entries,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();

        let vfs = LineVfs::open(LineConfig::new(
            "ro-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::layr("base", root_id)],
            1_700_000_000,
        ))
        .unwrap();

        let ro_dir = vfs.lookup(ROOT_INO, "ro_vendor").unwrap();
        assert_eq!(ro_dir.mode, 0o555);
        assert_eq!(ro_dir.nlink, 1);

        // Copy-up & write to 0444 file inside 0555 parent dir MUST succeed!
        let go_mod = vfs.lookup(ro_dir.ino, "go.mod").unwrap();
        assert_eq!(go_mod.mode, 0o444);
        vfs.write(go_mod.ino, 0, b"package patched\n").unwrap();
        assert_eq!(vfs.read(go_mod.ino, 0, 64).unwrap(), b"package patched\n");

        // Creating a new file inside logical 0555 parent dir also succeeds without host EACCES!
        let extra = vfs.create(ro_dir.ino, "extra.go", 0o644).unwrap();
        vfs.write(extra.ino, 0, b"ok").unwrap();
        assert_eq!(vfs.read(extra.ino, 0, 16).unwrap(), b"ok");
        // Logical mode on parent dir remains 0o555!
        assert_eq!(vfs.getattr(ro_dir.ino).unwrap().mode, 0o555);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_ms_checkpoint_rm_rf_and_rollback_recovery() {
        let dir = tmp_dir("epoch");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);

        let vfs = LineVfs::open(LineConfig::new(
            "epoch-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", main_root, 1_700_000_000)],
            1_700_000_000,
        ))
        .unwrap();

        // Make some edits before checkpoint
        let readme = vfs.lookup(ROOT_INO, "README.md").unwrap();
        vfs.write(readme.ino, 0, b"v1 edited readme").unwrap();
        let notes = vfs.create(ROOT_INO, "notes.txt", 0o644).unwrap();
        vfs.write(notes.ino, 0, b"important notes v1").unwrap();

        let t0 = Instant::now();
        let cp0 = vfs.checkpoint("before-disaster").unwrap();
        let cp_elapsed = t0.elapsed();
        assert!(
            cp_elapsed.as_millis() < 50,
            "checkpoint should be sub-ms (got {cp_elapsed:?})"
        );

        // Disaster: delete README.md, delete notes.txt, overwrite src/lib.rs, create junk!
        vfs.unlink(ROOT_INO, "README.md").unwrap();
        vfs.unlink(ROOT_INO, "notes.txt").unwrap();
        let src = vfs.lookup(ROOT_INO, "src").unwrap();
        let lib = vfs.lookup(src.ino, "lib.rs").unwrap();
        vfs.write(lib.ino, 0, b"CORRUPTED").unwrap();
        let junk = vfs.create(ROOT_INO, "junk.tmp", 0o644).unwrap();
        vfs.write(junk.ino, 0, b"garbage").unwrap();

        assert_eq!(vfs.lookup(ROOT_INO, "README.md"), Err(VfsError::NotFound));
        assert_eq!(vfs.lookup(ROOT_INO, "notes.txt"), Err(VfsError::NotFound));

        // Instant rollback to cp0!
        let t1 = Instant::now();
        vfs.rollback(cp0).unwrap();
        let rb_elapsed = t1.elapsed();
        assert!(
            rb_elapsed.as_millis() < 50,
            "rollback should be sub-ms (got {rb_elapsed:?})"
        );

        // Everything from cp0 is 100% restored, and post-checkpoint junk is gone!
        let readme_restored = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!(
            vfs.read(readme_restored.ino, 0, 128).unwrap(),
            b"v1 edited readmeical main\n"
        );
        let notes_restored = vfs.lookup(ROOT_INO, "notes.txt").unwrap();
        assert_eq!(
            vfs.read(notes_restored.ino, 0, 128).unwrap(),
            b"important notes v1"
        );
        let src_restored = vfs.lookup(ROOT_INO, "src").unwrap();
        let lib_restored = vfs.lookup(src_restored.ino, "lib.rs").unwrap();
        assert_eq!(
            vfs.read(lib_restored.ino, 0, 128).unwrap(),
            b"pub fn answer() -> i32 { 42 }\n"
        );
        assert_eq!(vfs.lookup(ROOT_INO, "junk.tmp"), Err(VfsError::NotFound));

        // Modify restored upper file in new epoch, then rollback to cp0 AGAIN -> CoW isolation!
        vfs.write(notes_restored.ino, 0, b"MUTATED AFTER ROLLBACK").unwrap();
        vfs.rollback(cp0).unwrap();
        let notes_again = vfs.lookup(ROOT_INO, "notes.txt").unwrap();
        assert_eq!(
            vfs.read(notes_again.ino, 0, 128).unwrap(),
            b"important notes v1"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn case_only_rename_and_parallel_reads_writes_drop_stale_read_fd() {
        let dir = tmp_dir("case-and-conc");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let foo_oid = pool.put_git_object(GitObjKind::Blob, b"initial Foo").unwrap();
        let root_oid = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry {
                    mode: 0o100644,
                    name: "Foo.txt".into(),
                    oid: foo_oid,
                }]),
            )
            .unwrap();

        let vfs = Arc::new(
            LineVfs::open(LineConfig::new(
                "case-line",
                dir.join("state"),
                pool,
                Arc::new(TreeCache::new()),
                vec![LayerSpec::git("main", root_oid, 1_700_000_000)],
                1_700_000_000,
            ))
            .unwrap(),
        );

        // Case-only rename `Foo.txt` -> `foo.txt` works cleanly even on case-insensitive macOS APFS!
        let foo = vfs.lookup(ROOT_INO, "Foo.txt").unwrap();
        assert_eq!(vfs.read(foo.ino, 0, 64).unwrap(), b"initial Foo");
        vfs.rename(ROOT_INO, "Foo.txt", ROOT_INO, "foo.txt").unwrap();
        assert_eq!(vfs.lookup(ROOT_INO, "Foo.txt"), Err(VfsError::NotFound));
        let lower_foo = vfs.lookup(ROOT_INO, "foo.txt").unwrap();
        assert_eq!(vfs.read(lower_foo.ino, 0, 64).unwrap(), b"initial Foo");

        // Write triggers copy-up + drops cached read FD; subsequent read sees NEW bytes immediately!
        vfs.write(lower_foo.ino, 0, b"updated foo!").unwrap();
        assert_eq!(vfs.read(lower_foo.ino, 0, 64).unwrap(), b"updated foo!");

        // Checkpoint + write triggers CoW epoch transition + drops cached read FD!
        let cp = vfs.checkpoint("pre-cow").unwrap();
        assert_eq!(vfs.read(lower_foo.ino, 0, 64).unwrap(), b"updated foo!");
        vfs.write(lower_foo.ino, 0, b"epoch-1 data").unwrap();
        assert_eq!(vfs.read(lower_foo.ino, 0, 64).unwrap(), b"epoch-1 data");

        // Rollback drops cached FDs and restores exact pre-CoW bytes!
        vfs.rollback(cp).unwrap();
        let after_rb = vfs.lookup(ROOT_INO, "foo.txt").unwrap();
        assert_eq!(vfs.read(after_rb.ino, 0, 64).unwrap(), b"updated foo!");

        // Multi-threaded parallel writes & reads across 8 threads with tight FD cache capacity
        let mut handles = Vec::new();
        for t in 0..8usize {
            let v = vfs.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..20usize {
                    let name = format!("t{t}_f{i}.dat");
                    let attr = v.create(ROOT_INO, &name, 0o644).unwrap();
                    let payload = format!("thread-{t}-file-{i}");
                    v.write(attr.ino, 0, payload.as_bytes()).unwrap();
                    let got = v.read(attr.ino, 0, 128).unwrap();
                    assert_eq!(got, payload.as_bytes());
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(vfs.fd_cache().stats().active_fds <= DEFAULT_FD_CACHE_CAPACITY);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_vfs_single_mount_overlap_radar_fsmonitor_fork_and_managed_links_replay() {
        let dir = tmp_dir("project-vfs");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);
        let tree_cache = Arc::new(TreeCache::new());
        let layers = vec![LayerSpec::git("main", main_root, 1_700_000_000)];

        let proj = ProjectVfs::new("attar", tree_cache.clone());

        let line_a = Arc::new(
            LineVfs::open(LineConfig::new(
                "a",
                dir.join("state-a"),
                pool.clone(),
                tree_cache.clone(),
                layers.clone(),
                1_700_000_000,
            ))
            .unwrap(),
        );
        let line_b = Arc::new(
            LineVfs::open(LineConfig::new(
                "b",
                dir.join("state-b"),
                pool.clone(),
                tree_cache.clone(),
                layers.clone(),
                1_700_000_000,
            ))
            .unwrap(),
        );
        let run_r1 = Arc::new(
            LineVfs::open(LineConfig::new(
                "r1",
                dir.join("state-r1"),
                pool.clone(),
                tree_cache.clone(),
                layers.clone(),
                1_700_000_000,
            ))
            .unwrap(),
        );

        proj.add_line("a", line_a.clone()).unwrap();
        proj.add_line("b", line_b.clone()).unwrap();
        proj.add_run("r1", run_r1.clone()).unwrap();

        // Install managed symlinks `.git` and `target` on line `a`
        line_a
            .set_managed_link(".git", "/native/cache/a/.git")
            .unwrap();
        line_a
            .set_managed_link("target", "/native/cache/a/target")
            .unwrap();

        // Traverse through the SINGLE ProjectVfs volume: `/` -> `lines` -> `a`, `b` and `runs` -> `r1`
        let root_page = proj.readdir(PROJECT_ROOT_INO, 0, 0, 32).unwrap();
        let root_names: Vec<String> = root_page.entries.iter().map(|e| e.name.clone()).collect();
        assert_eq!(root_names, vec!["lines", "runs"]);

        let lines_dir = proj.lookup(PROJECT_ROOT_INO, "lines").unwrap();
        let runs_dir = proj.lookup(PROJECT_ROOT_INO, "runs").unwrap();
        let a_root = proj.lookup(lines_dir.ino, "a").unwrap();
        let b_root = proj.lookup(lines_dir.ino, "b").unwrap();
        let r1_root = proj.lookup(runs_dir.ino, "r1").unwrap();

        // Verify managed links visible through ProjectVfs and do NOT pollute dirty_paths!
        let a_git = proj.lookup(a_root.ino, ".git").unwrap();
        assert_eq!(proj.readlink(a_git.ino).unwrap(), "/native/cache/a/.git");
        let a_target = proj.lookup(a_root.ino, "target").unwrap();
        assert_eq!(
            proj.readlink(a_target.ino).unwrap(),
            "/native/cache/a/target"
        );
        assert!(line_a.dirty_paths().is_empty());

        // Capture fsmonitor token before mutations on line `a`
        let (tok0, initial) = proj.fsmonitor_since("a", 0).unwrap();
        assert!(initial.is_empty());

        // Edit `src/lib.rs` in BOTH line `a` and line `b` through ProjectVfs!
        let a_src = proj.lookup(a_root.ino, "src").unwrap();
        let a_lib = proj.lookup(a_src.ino, "lib.rs").unwrap();
        proj.write(a_lib.ino, 0, b"// line a edit\n").unwrap();

        let b_src = proj.lookup(b_root.ino, "src").unwrap();
        let b_lib = proj.lookup(b_src.ino, "lib.rs").unwrap();
        proj.write(b_lib.ino, 0, b"// line b edit\n").unwrap();

        // Also edit an unrelated file in `b`
        let b_only = proj.create(b_root.ino, "only_b.txt", 0o644).unwrap();
        proj.write(b_only.ino, 0, b"b").unwrap();

        // Verify `r1` still sees unmodified main `src/lib.rs`!
        let r1_src = proj.lookup(r1_root.ino, "src").unwrap();
        let r1_lib = proj.lookup(r1_src.ino, "lib.rs").unwrap();
        assert_eq!(
            proj.read(r1_lib.ino, 0, 64).unwrap(),
            b"pub fn answer() -> i32 { 42 }\n"
        );

        // Cross-line rename must return CrossDevice (`EXDEV`)
        assert_eq!(
            proj.rename(a_root.ino, "README.md", b_root.ino, "README2.md"),
            Err(VfsError::CrossDevice)
        );

        // O(dirty) Overlap Radar detects exact overlap on `src/lib.rs`!
        assert_eq!(
            proj.overlaps_for("a"),
            vec![("b".to_string(), vec!["src/lib.rs".to_string()])]
        );
        assert_eq!(
            proj.overlaps_for("b"),
            vec![("a".to_string(), vec!["src/lib.rs".to_string()])]
        );

        // Built-in `git fsmonitor` v2 query returns exact dirty file since `tok0` in O(dirty)!
        let (tok1, changed) = proj.fsmonitor_since("a", tok0).unwrap();
        assert_eq!(changed, vec!["src/lib.rs"]);
        let (_tok2, changed_again) = proj.fsmonitor_since("a", tok1).unwrap();
        assert!(changed_again.is_empty());

        // `< 1 ms` CoW fork of live dirty line `a` -> `a-fork`
        let a_fork = proj
            .fork_line("a", "a-fork", dir.join("state-a-fork"))
            .unwrap();
        let af_src = a_fork.lookup(ROOT_INO, "src").unwrap();
        let af_lib = a_fork.lookup(af_src.ino, "lib.rs").unwrap();
        assert!(
            a_fork
                .read(af_lib.ino, 0, 64)
                .unwrap()
                .starts_with(b"// line a edit\n")
        );
        // Fork is independent: writing to `a-fork` doesn't mutate `a`!
        a_fork.write(af_lib.ino, 0, b"// fork only!\n").unwrap();
        assert!(
            proj.read(a_lib.ino, 0, 64)
                .unwrap()
                .starts_with(b"// line a edit\n")
        );

        // Test switch_base (reset_upper = true) + reopen + journal replay preserves `.git` & `target`!
        line_a
            .switch_base(layers.clone(), Some(1_700_000_100), true)
            .unwrap();
        assert!(line_a.dirty_paths().is_empty());
        let git_after_reset = line_a.lookup(ROOT_INO, ".git").unwrap();
        assert_eq!(
            line_a.readlink(git_after_reset.ino).unwrap(),
            "/native/cache/a/.git"
        );
        let target_after_reset = line_a.lookup(ROOT_INO, "target").unwrap();
        assert_eq!(
            line_a.readlink(target_after_reset.ino).unwrap(),
            "/native/cache/a/target"
        );

        // Close and reopen `state-a` from disk -> journal replay restores `.git` & `target`!
        proj.remove_line("a").unwrap();
        drop(line_a);

        let line_a_reopened = LineVfs::open(LineConfig::new(
            "a",
            dir.join("state-a"),
            pool,
            tree_cache,
            layers,
            1_700_000_100,
        ))
        .unwrap();
        let git_replayed = line_a_reopened.lookup(ROOT_INO, ".git").unwrap();
        assert_eq!(
            line_a_reopened.readlink(git_replayed.ino).unwrap(),
            "/native/cache/a/.git"
        );
        let target_replayed = line_a_reopened.lookup(ROOT_INO, "target").unwrap();
        assert_eq!(
            line_a_reopened.readlink(target_replayed.ino).unwrap(),
            "/native/cache/a/target"
        );

        proj.unmount_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transparent_read_through_and_directory_prefetch() {
        let dir = tmp_dir("prefetch");
        let remote_pool = ObjectPool::open(dir.join("remote")).unwrap();
        let main_root = build_sample_git_main(&remote_pool);

        struct PrefetchSpy {
            remote: ObjectPool,
            prefetched_git: Mutex<Vec<GitOid>>,
            fetched_git: AtomicUsize,
        }
        impl ReadThroughFetcher for PrefetchSpy {
            fn fetch_blob(&self, id: &ObjectId) -> anyhow::Result<Option<Vec<u8>>> {
                Ok(Some(self.remote.get_blob_raw_frame(id)?))
            }
            fn fetch_git(&self, oid: &GitOid) -> anyhow::Result<Option<Vec<u8>>> {
                self.fetched_git.fetch_add(1, Ordering::SeqCst);
                Ok(Some(self.remote.get_git_raw(oid)?))
            }
            fn prefetch_git(&self, oids: &[GitOid]) {
                self.prefetched_git.lock().unwrap().extend_from_slice(oids);
            }
        }

        let spy = Arc::new(PrefetchSpy {
            remote: remote_pool,
            prefetched_git: Mutex::new(Vec::new()),
            fetched_git: AtomicUsize::new(0),
        });
        let local_pool = ObjectPool::open(dir.join("local"))
            .unwrap()
            .with_fetcher(spy.clone());
        let tree_cache = Arc::new(TreeCache::new().with_prefetcher(spy.clone()));

        let vfs = LineVfs::open(LineConfig::new(
            "stream-line",
            dir.join("state"),
            local_pool,
            tree_cache,
            vec![LayerSpec::git("main", main_root, 1_700_000_000)],
            1_700_000_000,
        ))
        .unwrap();

        // Listing root triggers transparent tree fetch AND directory-level prefetch for missing blobs!
        let page = vfs.readdir(ROOT_INO, 0, 0, 32).unwrap();
        assert!(page.entries.len() >= 4);
        assert!(
            !spy.prefetched_git.lock().unwrap().is_empty(),
            "readdir should trigger directory-level prefetch for missing lower blobs"
        );
        assert!(spy.fetched_git.load(Ordering::SeqCst) > 0);

        let readme = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!(
            vfs.read(readme.ino, 0, 64).unwrap(),
            b"hello from canonical main\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunk_cache_hits_on_4mb_chunked_blob_and_evicts_under_256kb_budget() {
        let dir = tmp_dir("chunk-cache");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();

        // 4 MiB payload -> ObjectPool splits it into 4x 1 MiB content-addressed chunks + manifest.
        let mut payload = vec![0u8; 4 * 1024 * 1024];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i * 31) ^ (i >> 8)) as u8;
        }
        let big_id = pool.put_blob(&payload).unwrap();

        let mut entries = BTreeMap::new();
        entries.insert(
            "big.bin".into(),
            TreeEntry {
                name: "big.bin".into(),
                kind: EntryKind::File,
                mode: 0o644,
                size: payload.len() as u64,
                mtime: 1_700_000_000,
                git_oid: None,
                object_id: Some(big_id),
                symlink_target: None,
            },
        );
        let root_id = pool.put_blob(&Tree { entries }.encode().unwrap()).unwrap();

        // Default TreeCache includes a 64 MiB ChunkCache shared across all lines.
        let tree_cache = Arc::new(TreeCache::new());
        let vfs = LineVfs::open(LineConfig::new(
            "chunk-line",
            dir.join("state"),
            pool.clone(),
            tree_cache.clone(),
            vec![LayerSpec::layr("base", root_id)],
            1_700_000_000,
        ))
        .unwrap();

        let big = vfs.lookup(ROOT_INO, "big.bin").unwrap();
        assert_eq!(big.size, payload.len() as u64);

        // First read populates ChunkCache (misses == 1, hits == 0).
        let first = vfs.read(big.ino, 0, 64 * 1024).unwrap();
        assert_eq!(first, &payload[..64 * 1024]);
        let st1 = tree_cache.chunk_cache().stats();
        assert_eq!(st1.misses, 1);
        assert_eq!(st1.hits, 0);
        assert_eq!(st1.bytes_used, payload.len());

        // Repeated reads at different offsets MUST hit RAM directly without re-decoding!
        let second = vfs.read(big.ino, 2 * 1024 * 1024, 64 * 1024).unwrap();
        assert_eq!(second, &payload[2 * 1024 * 1024..2 * 1024 * 1024 + 64 * 1024]);
        let third = vfs.read(big.ino, 3 * 1024 * 1024, 64 * 1024).unwrap();
        assert_eq!(third, &payload[3 * 1024 * 1024..3 * 1024 * 1024 + 64 * 1024]);
        let st2 = tree_cache.chunk_cache().stats();
        assert_eq!(st2.misses, 1);
        assert!(st2.hits >= 2, "expected chunk cache hits >= 2, got {}", st2.hits);

        // Small 256 KiB budget evicts cleanly across multiple 96 KiB lower blobs.
        let mut small_entries = BTreeMap::new();
        for idx in 0u8..4 {
            let data = vec![idx.wrapping_add(1); 96 * 1024];
            let id = pool.put_blob(&data).unwrap();
            let name = format!("f{idx}.bin");
            small_entries.insert(
                name.clone(),
                TreeEntry {
                    name,
                    kind: EntryKind::File,
                    mode: 0o644,
                    size: data.len() as u64,
                    mtime: 1_700_000_000,
                    git_oid: None,
                    object_id: Some(id),
                    symlink_target: None,
                },
            );
        }
        let small_root = pool
            .put_blob(
                &Tree {
                    entries: small_entries,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
        let small_tc = Arc::new(TreeCache::new().with_chunk_cache_bytes(256 * 1024));
        let small_vfs = LineVfs::open(LineConfig::new(
            "small-cache",
            dir.join("state-small"),
            pool,
            small_tc.clone(),
            vec![LayerSpec::layr("base", small_root)],
            1_700_000_000,
        ))
        .unwrap();

        for idx in 0u8..4 {
            let f = small_vfs.lookup(ROOT_INO, &format!("f{idx}.bin")).unwrap();
            let got = small_vfs.read(f.ino, 0, 1024).unwrap();
            assert_eq!(got, vec![idx.wrapping_add(1); 1024]);
        }
        let small_stats = small_tc.chunk_cache().stats();
        assert!(small_stats.bytes_used <= 256 * 1024);
        assert!(
            small_stats.evictions >= 2,
            "expected >= 2 LRU evictions, got {}",
            small_stats.evictions
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_and_switch_base_return_invalidation_targets_and_bump_generations() {
        let dir = tmp_dir("inval");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_v1 = build_sample_git_main(&pool);
        let v2_readme = pool.put_git_object(GitObjKind::Blob, b"v2 readme\n").unwrap();
        let main_v2 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry {
                    mode: 0o100644,
                    name: "README.md".into(),
                    oid: v2_readme,
                }]),
            )
            .unwrap();

        let vfs = LineVfs::open(LineConfig::new(
            "inval-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", main_v1, 1_700_000_000)],
            1_700_000_000,
        ))
        .unwrap();

        let readme = vfs.lookup(ROOT_INO, "README.md").unwrap();
        let gen_before_rb = readme.generation;
        vfs.write(readme.ino, 0, b"checkpointed").unwrap();
        let cp0 = vfs.checkpoint("cp0").unwrap();

        // Overwrite + unlink README.md and create junk.tmp after checkpoint.
        vfs.write(readme.ino, 0, b"corrupted").unwrap();
        vfs.unlink(ROOT_INO, "README.md").unwrap();
        let junk = vfs.create(ROOT_INO, "junk.tmp", 0o644).unwrap();

        let rb_targets = vfs.rollback_with_invalidations(cp0).unwrap();
        assert!(
            rb_targets
                .iter()
                .any(|t| t.parent_ino == ROOT_INO && t.name == "README.md"),
            "rollback must include README.md in invalidation targets: {rb_targets:?}"
        );
        assert!(
            rb_targets
                .iter()
                .any(|t| t.parent_ino == ROOT_INO && t.name == "junk.tmp" && t.ino == Some(junk.ino)),
            "rollback must include created junk.tmp in invalidation targets: {rb_targets:?}"
        );

        let readme_after_rb = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert!(
            readme_after_rb.generation > gen_before_rb,
            "generation must be bumped on rollback ({} > {})",
            readme_after_rb.generation,
            gen_before_rb
        );

        // Now test switch_base_with_invalidations bumps generation and reports targets.
        let gen_before_sb = readme_after_rb.generation;
        let sb_targets = vfs
            .switch_base_with_invalidations(
                vec![LayerSpec::git("main", main_v2, 1_700_000_200)],
                Some(1_700_000_200),
                true,
            )
            .unwrap();
        assert!(
            sb_targets.iter().any(|t| {
                t.parent_ino == ROOT_INO
                    && t.name == "README.md"
                    && t.ino == Some(readme_after_rb.ino)
            }),
            "switch_base must include README.md in invalidation targets: {sb_targets:?}"
        );
        let readme_after_sb = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert!(
            readme_after_sb.generation > gen_before_sb,
            "generation must be bumped on switch_base ({} > {})",
            readme_after_sb.generation,
            gen_before_sb
        );
        assert_eq!(vfs.read(readme_after_sb.ino, 0, 64).unwrap(), b"v2 readme\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_policy_enforces_read_only_allow_deny_and_intermediate_mkdir() {
        // Direct unit checks on WritePolicy semantics + JSON roundtrip.
        let policy = WritePolicy {
            read_only: false,
            allow_write: vec!["crates/foo/**".into()],
            deny_write: vec!["crates/foo/secret.key".into(), "*.lock".into()],
        };
        let encoded = serde_json::to_string(&policy).unwrap();
        let decoded: WritePolicy = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, policy);

        assert!(policy.is_write_allowed("crates/foo/src/lib.rs"));
        assert!(!policy.is_write_allowed("crates/foo/secret.key"));
        assert!(!policy.is_write_allowed("crates/bar/src/lib.rs"));
        assert!(!policy.is_write_allowed("README.md"));
        assert!(policy.is_mkdir_allowed("crates"));
        assert!(policy.is_mkdir_allowed("crates/foo"));
        assert!(!policy.is_mkdir_allowed("other"));

        let ro_policy = WritePolicy {
            read_only: true,
            allow_write: vec!["**".into()],
            deny_write: Vec::new(),
        };
        assert!(!ro_policy.is_write_allowed("crates/foo/src/lib.rs"));
        assert!(!ro_policy.is_mkdir_allowed("crates"));

        // Enforce across all 8 mutating VFS operations on LineVfs!
        let dir = tmp_dir("write-policy");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);

        let vfs = LineVfs::open(
            LineConfig::new(
                "policy-line",
                dir.join("state"),
                pool,
                Arc::new(TreeCache::new()),
                vec![LayerSpec::git("main", main_root, 1_700_000_000)],
                1_700_000_000,
            )
            .with_write_policy(policy.clone()),
        )
        .unwrap();
        assert_eq!(vfs.write_policy(), policy);

        // Writes/creates/symlinks/unlinks/setattrs outside allow_write fail with EROFS.
        assert_eq!(vfs.create(ROOT_INO, "blocked.txt", 0o644), Err(VfsError::ReadOnly));
        assert_eq!(
            vfs.symlink(ROOT_INO, "bad_link", "README.md"),
            Err(VfsError::ReadOnly)
        );
        assert_eq!(vfs.unlink(ROOT_INO, "README.md"), Err(VfsError::ReadOnly));
        assert_eq!(vfs.mkdir(ROOT_INO, "other_dir", 0o755), Err(VfsError::ReadOnly));
        let readme = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!(vfs.write(readme.ino, 0, b"nope"), Err(VfsError::ReadOnly));
        assert_eq!(
            vfs.setattr(
                readme.ino,
                SetAttr {
                    mode: Some(0o600),
                    ..Default::default()
                }
            ),
            Err(VfsError::ReadOnly)
        );

        // Intermediate parent directories leading to `crates/foo/**` succeed on `mkdir`,
        // while creating files directly inside `crates/` is still blocked!
        let crates = vfs.mkdir(ROOT_INO, "crates", 0o755).unwrap();
        assert_eq!(vfs.create(crates.ino, "evil.rs", 0o644), Err(VfsError::ReadOnly));
        let foo = vfs.mkdir(crates.ino, "foo", 0o755).unwrap();

        // Inside `crates/foo/**`: create, write, setattr, symlink, rename, unlink, rmdir all work!
        let ok_file = vfs.create(foo.ino, "ok.rs", 0o644).unwrap();
        vfs.write(ok_file.ino, 0, b"fn ok() {}").unwrap();
        vfs.setattr(
            ok_file.ino,
            SetAttr {
                mode: Some(0o600),
                ..Default::default()
            },
        )
        .unwrap();
        let link = vfs.symlink(foo.ino, "ok_link", "ok.rs").unwrap();
        assert_eq!(vfs.readlink(link.ino).unwrap(), "ok.rs");
        vfs.unlink(foo.ino, "ok_link").unwrap();

        // `deny_write` overrides `allow_write` inside `crates/foo/**`.
        assert_eq!(
            vfs.create(foo.ino, "secret.key", 0o644),
            Err(VfsError::ReadOnly)
        );

        // `rename` checks BOTH source and destination!
        assert_eq!(
            vfs.rename(foo.ino, "ok.rs", ROOT_INO, "escaped.rs"),
            Err(VfsError::ReadOnly)
        );
        assert_eq!(
            vfs.rename(ROOT_INO, "README.md", foo.ino, "stolen.md"),
            Err(VfsError::ReadOnly)
        );
        vfs.rename(foo.ino, "ok.rs", foo.ino, "renamed.rs").unwrap();
        let sub = vfs.mkdir(foo.ino, "sub", 0o755).unwrap();
        assert_eq!(sub.kind, FileType::Directory);
        vfs.rmdir(foo.ino, "sub").unwrap();

        // `rmdir` on intermediate dir `crates` is blocked (not inside `crates/foo/**`).
        assert_eq!(vfs.rmdir(ROOT_INO, "crates"), Err(VfsError::ReadOnly));

        // Dynamic `set_write_policy` to read_only immediately blocks even `crates/foo/**`!
        vfs.set_write_policy(WritePolicy {
            read_only: true,
            ..Default::default()
        });
        let renamed = vfs.lookup(foo.ino, "renamed.rs").unwrap();
        assert_eq!(vfs.write(renamed.ino, 0, b"blocked"), Err(VfsError::ReadOnly));
        assert_eq!(vfs.unlink(foo.ino, "renamed.rs"), Err(VfsError::ReadOnly));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vfs_access_recording_captures_reads_enoent_and_readdir_with_overlapping_sessions() {
        use std::collections::BTreeSet;

        let dir = tmp_dir("access-log");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);
        let tree_cache = Arc::new(TreeCache::new());

        let vfs = Arc::new(
            LineVfs::open(LineConfig::new(
                "memo-line",
                dir.join("state"),
                pool,
                tree_cache.clone(),
                vec![LayerSpec::git("main", main_root, 1_700_000_000)],
                1_700_000_000,
            ))
            .unwrap(),
        );

        let proj = ProjectVfs::new("memo-proj", tree_cache);
        let line_root_ino = proj.add_line("memo-line", vfs.clone()).unwrap();

        // Recorder is inactive by default; unknown line returns None.
        assert!(!vfs.access_recorder().is_active());
        assert_eq!(proj.begin_line_access_recording("nonexistent"), None);
        assert_eq!(proj.end_line_access_recording("nonexistent", 1), None);

        // Operations while inactive are not recorded.
        let readme_pre = vfs.lookup(ROOT_INO, "README.md").unwrap();
        let _ = vfs.read(readme_pre.ino, 0, 64).unwrap();
        assert_eq!(vfs.lookup(ROOT_INO, "pre_missing.txt"), Err(VfsError::NotFound));
        assert!(!vfs.access_recorder().is_active());

        // Session 1 started directly on LineVfs.
        let s1 = vfs.begin_access_recording();
        assert!(vfs.access_recorder().is_active());

        // Read an existing lower file (`README.md`) and look up a missing root file.
        let readme = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!(
            vfs.read(readme.ino, 0, 64).unwrap(),
            b"hello from canonical main\n"
        );
        assert_eq!(
            vfs.lookup(ROOT_INO, "does_not_exist.rs"),
            Err(VfsError::NotFound)
        );

        // Start overlapping Session 2 via ProjectVfs line wrapper.
        let s2 = proj
            .begin_line_access_recording("memo-line")
            .expect("session 2 id");
        assert_ne!(s1, s2);
        assert!(vfs.access_recorder().is_active());

        // Shared activity routed through ProjectVfs: readdir root & `src`, read `src/lib.rs`, ENOENT in `src/`.
        let _ = proj.readdir(line_root_ino, 0, 0, 32).unwrap();
        let src = proj.lookup(line_root_ino, "src").unwrap();
        let _ = proj.readdir(src.ino, 0, 0, 32).unwrap();
        let lib = proj.lookup(src.ino, "lib.rs").unwrap();
        assert_eq!(
            proj.read(lib.ino, 0, 64).unwrap(),
            b"pub fn answer() -> i32 { 42 }\n"
        );
        assert_eq!(
            proj.lookup(src.ino, "missing_nested.rs"),
            Err(VfsError::NotFound)
        );

        // End Session 1: Session 2 remains active!
        let trace1 = vfs.end_access_recording(s1).expect("trace 1");
        assert!(vfs.access_recorder().is_active());

        // Activity exclusive to Session 2: upper file read + another ENOENT.
        let cfg = vfs.lookup(ROOT_INO, "config.toml").unwrap();
        vfs.write(cfg.ino, 0, b"edited config\n").unwrap();
        assert_eq!(vfs.read(cfg.ino, 0, 64).unwrap(), b"edited config\n");
        assert_eq!(
            vfs.lookup(ROOT_INO, "only_s2_missing.toml"),
            Err(VfsError::NotFound)
        );

        // End Session 2 via ProjectVfs: recorder becomes inactive!
        let trace2 = proj
            .end_line_access_recording("memo-line", s2)
            .expect("trace 2");
        assert!(!vfs.access_recorder().is_active());
        assert_eq!(vfs.end_access_recording(s2), None);

        // Verify Session 1 captured pre-overlap + overlap events, NOT post-s1 events.
        assert_eq!(
            trace1.read_files,
            BTreeSet::from(["README.md".to_string(), "src/lib.rs".to_string()])
        );
        assert_eq!(
            trace1.enoent_paths,
            BTreeSet::from([
                "does_not_exist.rs".to_string(),
                "src/missing_nested.rs".to_string(),
            ])
        );
        assert_eq!(
            trace1.read_dirs,
            BTreeSet::from([String::new(), "src".to_string()])
        );

        // Verify Session 2 captured overlap + post-s1 events, NOT pre-s2 events.
        assert_eq!(
            trace2.read_files,
            BTreeSet::from(["config.toml".to_string(), "src/lib.rs".to_string()])
        );
        assert_eq!(
            trace2.enoent_paths,
            BTreeSet::from([
                "only_s2_missing.toml".to_string(),
                "src/missing_nested.rs".to_string(),
            ])
        );
        assert_eq!(
            trace2.read_dirs,
            BTreeSet::from([String::new(), "src".to_string()])
        );

        proj.unmount_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn line_vfs_create_write_rename_unlink_trigger_dirty_callback_without_deadlock() {
        let dir = tmp_dir("dirty-callback");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);
        let tree_cache = Arc::new(TreeCache::new());
        let registry = Arc::new(OverlapRegistry::new());

        let vfs = LineVfs::open(
            LineConfig::new(
                "reactive-line",
                dir.join("state"),
                pool,
                tree_cache,
                vec![LayerSpec::git("main", main_root, 1_700_000_000)],
                1_700_000_000,
            )
            .with_overlap_registry(registry.clone()),
        )
        .unwrap();

        let seq_before = registry.dirty_seq();
        let events: Arc<Mutex<Vec<(String, String, u64, Vec<String>)>>> =
            Arc::new(Mutex::new(Vec::new()));

        let reg_cb = registry.clone();
        let ev_cb = events.clone();
        let cb: DirtyEventCallback = Arc::new(move |line, path, seq| {
            // Querying the registry inside the callback MUST NOT deadlock!
            let dirty = reg_cb.dirty_paths_for(line);
            let _ = reg_cb.overlaps_for(line);
            ev_cb
                .lock()
                .unwrap()
                .push((line.to_string(), path.to_string(), seq, dirty));
        });
        registry.set_dirty_listener(Some(cb));

        // 1. Create a new file
        let created = vfs.create(ROOT_INO, "draft.txt", 0o644).unwrap();
        // 2. Write to the newly created file (already dirty; must still emit event!)
        vfs.write(created.ino, 0, b"hello reactive stream").unwrap();
        // 3. Rename the file (`draft.txt` -> `final.txt`)
        vfs.rename(ROOT_INO, "draft.txt", ROOT_INO, "final.txt")
            .unwrap();
        // 4. Unlink the renamed file
        vfs.unlink(ROOT_INO, "final.txt").unwrap();

        let captured = events.lock().unwrap();
        let expected_paths = vec![
            "draft.txt",
            "draft.txt",
            "draft.txt",
            "final.txt",
            "final.txt",
        ];
        assert_eq!(captured.len(), expected_paths.len());

        let mut prev_seq = seq_before;
        for ((line, path, seq, dirty), expected_path) in
            captured.iter().zip(expected_paths.iter())
        {
            assert_eq!(line, "reactive-line");
            assert_eq!(path, expected_path);
            assert!(
                *seq > prev_seq,
                "dirty sequence numbers must be strictly increasing ({seq} <= {prev_seq})"
            );
            assert!(
                dirty.contains(&(*expected_path).to_string()),
                "registry.dirty_paths_for() inside callback must already contain {expected_path:?}"
            );
            prev_seq = *seq;
        }
        assert_eq!(registry.dirty_seq(), prev_seq);

        vfs.unmount();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
