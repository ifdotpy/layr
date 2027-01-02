//! `layr-vfs-core`: platform-independent LayrFS core shared by macOS FSKit,
//! Linux FUSE, and Windows ProjFS adapters (ADR-0005).

macro_rules! impl_debug_fields {
    ($ty:ty, |$self:ident| $($name:literal => $val:expr),+ $(,)?) => {
        impl std::fmt::Debug for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                let $self = self;
                f.debug_struct(stringify!($ty))$(.field($name, $val))+.finish()
            }
        }
    };
}
pub(crate) use impl_debug_fields;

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

pub use chunk_cache::{ChunkCache, ChunkCacheKey, ChunkCacheStats, DEFAULT_CHUNK_CACHE_BYTES, StampedLru};
pub use epoch::{EpochInfo, EpochManager, OverlaySnapshot};
pub use fd_cache::{DEFAULT_FD_CACHE_CAPACITY, FdCache, FdCacheStats, FdMode};
pub use inode::{DirState, Inode, InodeInit, InodeSlab, LowerDirBinding, LowerRef};
pub use journal::{JournalOp, MetadataJournal};
pub use mtime::{MtimePolicy, wall_clock_now};
pub use overlap::{DirtyEventCallback, FsMonitorLog, OverlapRegistry};
pub use project_vfs::{LINES_DIR_INO, PROJECT_ROOT_INO, ProjectVfs, RUNS_DIR_INO, decode_global_ino, encode_global_ino};
pub use readdir::{
    DEFAULT_READDIR_CACHE_CAPACITY, DirEntry, FIRST_ENTRY_COOKIE, MAX_VALID_COOKIE, READDIR_VERIFIER, ReaddirCache, ReaddirPage,
};
pub use tree_cache::{LowerTreeRef, TreeCache, TreeCacheStats, TreeKey};
pub use types::{
    FileAttr, FileType, InvalidationTarget, LayerSource, LayerSpec, ROOT_INO, SetAttr, StatFs, VfsError, VfsResult, WritePolicy,
    XattrPolicy,
};
pub use vfs::{LineConfig, LineVfs, XATTR_MAX_NAME_LEN, XATTR_MAX_PER_INODE, XATTR_MAX_VALUE_LEN};

#[cfg(test)]
mod tests {
    use super::*;
    use layr_objects::{
        EntryKind, GitObjKind, GitOid, GitTreeEntry, LayerKey, ObjectId, ObjectPool, ReadThroughFetcher, Tree, TreeEntry,
        encode_git_tree,
    };
    use std::{
        collections::{BTreeMap, BTreeSet, HashSet},
        path::PathBuf,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Instant,
    };

    struct TempDir(PathBuf);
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
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn gblob(pool: &ObjectPool, data: &[u8]) -> GitOid {
        pool.put_git_object(GitObjKind::Blob, data).unwrap()
    }
    fn open_vfs(
        name: &str,
        state: impl Into<PathBuf>,
        pool: ObjectPool,
        tc: Arc<TreeCache>,
        layers: Vec<LayerSpec>,
        base: i64,
    ) -> LineVfs {
        LineVfs::open(LineConfig::new(name, state.into(), pool, tc, layers, base)).unwrap()
    }

    /// Run `op` with the process file size limit `extra` bytes past the journal's length: data
    /// writes fit, and the next journal frame fails partway (`EFBIG`) and is cut off again.
    fn journal_limited<R>(journal: &std::path::Path, extra: u64, op: impl FnOnce() -> R) -> R {
        let len = std::fs::metadata(journal).unwrap().len();
        // SAFETY: plain libc calls; the limit is restored before the checks.
        let res = unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            let mut lim = std::mem::zeroed::<libc::rlimit>();
            assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut lim), 0);
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &libc::rlimit { rlim_cur: len + extra, ..lim }), 0);
            let res = op();
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &lim), 0);
            res
        };
        assert_eq!(std::fs::metadata(journal).unwrap().len(), len, "the torn frame is cut off");
        res
    }

    fn tmp_dir(tag: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!("layr-vfs-core-{}-{}-{}", tag, std::process::id(), rand::random::<u32>()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn build_sample_git_main(pool: &ObjectPool) -> GitOid {
        let readme_oid = gblob(pool, b"hello from canonical main\n");
        let lib_oid = pool.put_git_object(GitObjKind::Blob, b"pub fn answer() -> i32 { 42 }\n").unwrap();
        let shared_oid = gblob(pool, b"public config\n");
        let link_oid = gblob(pool, b"README.md");

        let src_tree_bytes = encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "lib.rs".into(), oid: lib_oid }]);
        let src_tree_oid = pool.put_git_object(GitObjKind::Tree, &src_tree_bytes).unwrap();

        let root_tree_bytes = encode_git_tree(&[
            GitTreeEntry { mode: 0o100644, name: "README.md".into(), oid: readme_oid },
            GitTreeEntry { mode: 0o100644, name: "config.toml".into(), oid: shared_oid },
            GitTreeEntry { mode: 0o120000, name: "readme_link".into(), oid: link_oid },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: src_tree_oid },
        ]);
        pool.put_git_object(GitObjKind::Tree, &root_tree_bytes).unwrap()
    }

    fn build_sample_private_layer(pool: &ObjectPool, key: &LayerKey) -> ObjectId {
        let secret_bytes = b"API_KEY=super-secret-value\n";
        let secret_id = pool.put_private_object(key, "private", "blob", secret_bytes).unwrap();

        let override_cfg = b"private override config\n";
        let override_cfg_id = pool.put_private_object(key, "private", "blob", override_cfg).unwrap();

        let extra_src = b"pub fn private_helper() {}\n";
        let extra_src_id = pool.put_private_object(key, "private", "blob", extra_src).unwrap();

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
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(extra_src_id),
                symlink_target: None,
            },
        );
        let priv_src_tree = Tree { entries: priv_src_entries };
        let priv_src_id = pool.put_private_object(key, "private", "tree", &priv_src_tree.encode().unwrap()).unwrap();

        let mut root_entries = BTreeMap::new();
        root_entries.insert(
            ".env.secret".into(),
            TreeEntry {
                name: ".env.secret".into(),
                kind: EntryKind::File,
                mode: 0o600,
                size: secret_bytes.len() as u64,
                mtime: 1_750_000_000,
                mtime_nsec: 0,
                epoch_mtime: false,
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
                mtime_nsec: 0,
                epoch_mtime: false,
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
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(priv_src_id),
                symlink_target: None,
            },
        );
        let priv_root = Tree { entries: root_entries };
        pool.put_private_object(key, "private", "tree", &priv_root.encode().unwrap()).unwrap()
    }

    #[test]
    fn stacked_main_git_and_encrypted_private_layer_resolution_and_shared_tree_cache() {
        let dir = tmp_dir("stacked");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);
        let priv_key = LayerKey::generate();
        let priv_root = build_sample_private_layer(&pool, &priv_key);

        let tree_cache = Arc::new(TreeCache::new());
        let layers =
            vec![LayerSpec::git("main", main_root, 1_700_000_000), LayerSpec::encrypted("private", priv_root, priv_key.clone())];

        let line1 = open_vfs("line-1", dir.join("line1"), pool.clone(), tree_cache.clone(), layers.clone(), 1_700_000_000);

        // Main file readable
        let readme = line1.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!(line1.read(readme.ino, 0, 1024).unwrap(), b"hello from canonical main\n");
        // Git symlink readable
        let sym = line1.lookup(ROOT_INO, "readme_link").unwrap();
        assert_eq!(sym.kind, FileType::Symlink);
        assert_eq!(line1.readlink(sym.ino).unwrap(), "README.md");

        // Private encrypted file transparently decrypted
        let secret = line1.lookup(ROOT_INO, ".env.secret").unwrap();
        assert_eq!(line1.read(secret.ino, 0, 1024).unwrap(), b"API_KEY=super-secret-value\n");

        // Private overrides main on colliding filename
        let cfg = line1.lookup(ROOT_INO, "config.toml").unwrap();
        assert_eq!(line1.read(cfg.ino, 0, 1024).unwrap(), b"private override config\n");

        // Merged directory `src/` contains BOTH `lib.rs` (main) and `secret.rs` (private),
        // AND reports st_nlink == 1 (fixing GNU/BSD `find` leaf optimization)!
        let src = line1.lookup(ROOT_INO, "src").unwrap();
        assert_eq!(src.kind, FileType::Directory);
        assert_eq!(src.nlink, 1);
        let page = line1.readdir(src.ino, 0, 64).unwrap();
        // Entries come in cookie (name-hash) order; compare the set.
        let names: BTreeSet<String> = page.entries.iter().map(|e| e.name.clone()).collect();
        assert_eq!(names, BTreeSet::from(["lib.rs".to_owned(), "secret.rs".to_owned()]));

        let misses_after_line1 = tree_cache.stats().tree_misses;

        // Second line shares the EXACT same Arc<TreeCache> -> ZERO extra tree decode misses!
        let line2 = open_vfs("line-2", dir.join("line2"), pool.clone(), tree_cache.clone(), layers, 1_700_000_000);
        let src2 = line2.lookup(ROOT_INO, "src").unwrap();
        let _ = line2.readdir(src2.ino, 0, 64).unwrap();
        assert_eq!(tree_cache.stats().tree_misses, misses_after_line1);
        assert!(tree_cache.stats().tree_hits > 0);

        // Wrong key must NEVER hit cached encrypted tree!
        let wrong_key = LayerKey::generate();
        let bad_line = open_vfs(
            "bad",
            dir.join("bad"),
            pool,
            tree_cache,
            vec![LayerSpec::encrypted("private", priv_root, wrong_key)],
            1_700_000_000,
        );
        assert!(bad_line.lookup(ROOT_INO, ".env.secret").is_err());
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

        let vfs = open_vfs(
            "mtime-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", main_root, 1_720_000_000), LayerSpec::encrypted("private", priv_root, priv_key)],
            baseline,
        );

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
    }

    #[test]
    fn concurrent_unlink_during_multipage_readdir_rm_rf_550_files_zero_skips() {
        let dir = tmp_dir("rmrf");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();

        // Create a lower Git tree with 550 files inside `bulk/`
        let blob_oid = gblob(&pool, b"x");
        let bulk_entries: Vec<GitTreeEntry> =
            (0..550).map(|i| GitTreeEntry { mode: 0o100644, name: format!("file_{i:04}.txt"), oid: blob_oid }).collect();
        let bulk_oid = pool.put_git_object(GitObjKind::Tree, &encode_git_tree(&bulk_entries)).unwrap();
        let root_oid = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o040000, name: "bulk".into(), oid: bulk_oid }]),
            )
            .unwrap();

        let vfs = open_vfs(
            "rmrf-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", root_oid, 1_700_000_000)],
            1_700_000_000,
        );

        // Also create 50 extra upper files inside `bulk/` -> 600 total files!
        let bulk = vfs.lookup(ROOT_INO, "bulk").unwrap();
        for i in 550..600 {
            vfs.create(bulk.ino, &format!("file_{i:04}.txt"), 0o644).unwrap();
        }

        // Simulate `rm -rf bulk/`: paginate readdir with small page size (17) and
        // unlink EVERY returned entry BEFORE requesting the next page!
        let mut deleted = HashSet::new();
        let mut cookie = 0u64;
        loop {
            let page = vfs.readdir(bulk.ino, cookie, 17).unwrap();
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
    }

    #[test]
    fn forget_with_nlookup_gt_1_preserves_open_unlinked_file_until_final_forget() {
        let dir = tmp_dir("forget");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let vfs = open_vfs("forget-line", dir.join("state"), pool, Arc::new(TreeCache::new()), Vec::new(), 1_700_000_000);

        // create -> nlookup = 1
        let f = vfs.create(ROOT_INO, "open_unlinked.bin", 0o644).unwrap();
        vfs.write(f.ino, 0, b"precious open data").unwrap();
        // second lookup -> nlookup = 2
        let f2 = vfs.lookup(ROOT_INO, "open_unlinked.bin").unwrap();
        assert_eq!(f.ino, f2.ino);

        let backing_path = vfs.upper_file_for_ino(f.ino).unwrap().0;
        assert!(backing_path.is_file());

        // Unlink while open (nlookup == 2): name vanishes, inode & backing upper file SURVIVE!
        vfs.unlink(ROOT_INO, "open_unlinked.bin").unwrap();
        assert_eq!(vfs.lookup(ROOT_INO, "open_unlinked.bin"), Err(VfsError::NotFound));
        assert!(!vfs.is_attached(f.ino));
        assert!(backing_path.is_file());
        assert_eq!(vfs.read(f.ino, 0, 64).unwrap(), b"precious open data");

        // Partial forget(1): nlookup drops 2 -> 1; file MUST STILL SURVIVE and be writable!
        vfs.forget(f.ino, 1);
        assert!(backing_path.is_file());
        vfs.write(f.ino, 18, b" + appended").unwrap();
        assert_eq!(vfs.read(f.ino, 0, 64).unwrap(), b"precious open data + appended");

        // Final forget(1): nlookup drops 1 -> 0 AND detached -> upper file deleted & inode freed!
        vfs.forget(f.ino, 1);
        assert!(!backing_path.exists(), "upper file must be freed on final forget");
        assert_eq!(vfs.getattr(f.ino), Err(VfsError::NotFound));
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
                mtime_nsec: 0,
                epoch_mtime: false,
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

        let fetcher = Arc::new(CountingFetcher { src: pool_src, big_id, big_fetches: AtomicUsize::new(0) });
        let pool_local = ObjectPool::open(dir.join("local-objects")).unwrap().with_fetcher(fetcher.clone());

        let vfs = open_vfs(
            "trunc-line",
            dir.join("state"),
            pool_local,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::layr("base", tree_id)],
            1_700_000_000,
        );

        let huge = vfs.lookup(ROOT_INO, "huge.bin").unwrap();
        assert_eq!(huge.size, 256 * 1024);

        // `truncate(0)` MUST NOT fetch or copy up `big_id`!
        let after = vfs.setattr(huge.ino, SetAttr { size: Some(0), ..Default::default() }).unwrap();
        assert_eq!(after.size, 0);
        assert_eq!(fetcher.big_fetches.load(Ordering::SeqCst), 0, "truncate(0) must NEVER copy-up/fetch the old lower blob!");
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
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(mod_file_id),
                symlink_target: None,
            },
        );
        let ro_tree_id = pool.put_blob(&Tree { entries: ro_entries }.encode().unwrap()).unwrap();

        let mut root_entries = BTreeMap::new();
        root_entries.insert(
            "ro_vendor".into(),
            TreeEntry {
                name: "ro_vendor".into(),
                kind: EntryKind::Dir,
                mode: 0o555, // read-only directory!
                size: 0,
                mtime: 1_700_000_000,
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(ro_tree_id),
                symlink_target: None,
            },
        );
        let root_id = pool.put_blob(&Tree { entries: root_entries }.encode().unwrap()).unwrap();

        let vfs = open_vfs(
            "ro-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::layr("base", root_id)],
            1_700_000_000,
        );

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
    }

    #[test]
    fn one_ms_checkpoint_rm_rf_and_rollback_recovery() {
        let dir = tmp_dir("epoch");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);

        let vfs = open_vfs(
            "epoch-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", main_root, 1_700_000_000)],
            1_700_000_000,
        );

        // Make some edits before checkpoint
        let readme = vfs.lookup(ROOT_INO, "README.md").unwrap();
        vfs.write(readme.ino, 0, b"v1 edited readme").unwrap();
        let notes = vfs.create(ROOT_INO, "notes.txt", 0o644).unwrap();
        vfs.write(notes.ino, 0, b"important notes v1").unwrap();

        let t0 = Instant::now();
        let cp0 = vfs.checkpoint("before-disaster").unwrap();
        let cp_elapsed = t0.elapsed();
        assert!(cp_elapsed.as_millis() < 50, "checkpoint should be sub-ms (got {cp_elapsed:?})");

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
        assert!(rb_elapsed.as_millis() < 50, "rollback should be sub-ms (got {rb_elapsed:?})");

        // Everything from cp0 is 100% restored, and post-checkpoint junk is gone!
        let readme_restored = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!(vfs.read(readme_restored.ino, 0, 128).unwrap(), b"v1 edited readmeical main\n");
        let notes_restored = vfs.lookup(ROOT_INO, "notes.txt").unwrap();
        assert_eq!(vfs.read(notes_restored.ino, 0, 128).unwrap(), b"important notes v1");
        let src_restored = vfs.lookup(ROOT_INO, "src").unwrap();
        let lib_restored = vfs.lookup(src_restored.ino, "lib.rs").unwrap();
        assert_eq!(vfs.read(lib_restored.ino, 0, 128).unwrap(), b"pub fn answer() -> i32 { 42 }\n");
        assert_eq!(vfs.lookup(ROOT_INO, "junk.tmp"), Err(VfsError::NotFound));

        // Modify restored upper file in new epoch, then rollback to cp0 AGAIN -> CoW isolation!
        vfs.write(notes_restored.ino, 0, b"MUTATED AFTER ROLLBACK").unwrap();
        vfs.rollback(cp0).unwrap();
        let notes_again = vfs.lookup(ROOT_INO, "notes.txt").unwrap();
        assert_eq!(vfs.read(notes_again.ino, 0, 128).unwrap(), b"important notes v1");
    }

    #[test]
    fn case_only_rename_and_parallel_reads_writes_drop_stale_read_fd() {
        let dir = tmp_dir("case-and-conc");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let foo_oid = gblob(&pool, b"initial Foo");
        let root_oid = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "Foo.txt".into(), oid: foo_oid }]),
            )
            .unwrap();

        let vfs = Arc::new(open_vfs(
            "case-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", root_oid, 1_700_000_000)],
            1_700_000_000,
        ));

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
    }

    #[test]
    fn project_vfs_single_mount_overlap_radar_fsmonitor_fork_and_managed_links_replay() {
        let dir = tmp_dir("project-vfs");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);
        let tree_cache = Arc::new(TreeCache::new());
        let layers = vec![LayerSpec::git("main", main_root, 1_700_000_000)];

        let proj = ProjectVfs::new("attar", tree_cache.clone());

        let line_a =
            Arc::new(open_vfs("a", dir.join("state-a"), pool.clone(), tree_cache.clone(), layers.clone(), 1_700_000_000));
        let line_b =
            Arc::new(open_vfs("b", dir.join("state-b"), pool.clone(), tree_cache.clone(), layers.clone(), 1_700_000_000));
        let run_r1 =
            Arc::new(open_vfs("r1", dir.join("state-r1"), pool.clone(), tree_cache.clone(), layers.clone(), 1_700_000_000));

        proj.add_line("a", line_a.clone()).unwrap();
        proj.add_line("b", line_b.clone()).unwrap();
        proj.add_run("r1", run_r1.clone()).unwrap();

        // Install managed symlinks `.git` and `target` on line `a`
        line_a.set_managed_link(".git", "/native/cache/a/.git").unwrap();
        line_a.set_managed_link("target", "/native/cache/a/target").unwrap();

        // Traverse through the SINGLE ProjectVfs volume: `/` -> `lines` -> `a`, `b` and `runs` -> `r1`
        let root_page = proj.readdir(PROJECT_ROOT_INO, 0, 32).unwrap();
        let root_names: BTreeSet<String> = root_page.entries.iter().map(|e| e.name.clone()).collect();
        assert_eq!(root_names, BTreeSet::from(["lines".to_owned(), "runs".to_owned()]));

        let lines_dir = proj.lookup(PROJECT_ROOT_INO, "lines").unwrap();
        let runs_dir = proj.lookup(PROJECT_ROOT_INO, "runs").unwrap();
        let a_root = proj.lookup(lines_dir.ino, "a").unwrap();
        let b_root = proj.lookup(lines_dir.ino, "b").unwrap();
        let r1_root = proj.lookup(runs_dir.ino, "r1").unwrap();

        // Verify managed links visible through ProjectVfs and do NOT pollute dirty_paths!
        let a_git = proj.lookup(a_root.ino, ".git").unwrap();
        assert_eq!(proj.readlink(a_git.ino).unwrap(), "/native/cache/a/.git");
        let a_target = proj.lookup(a_root.ino, "target").unwrap();
        assert_eq!(proj.readlink(a_target.ino).unwrap(), "/native/cache/a/target");
        assert!(line_a.dirty_paths().is_empty());

        // Capture fsmonitor token before mutations on line `a`
        let (tok0, initial) = proj.fsmonitor_since("a", 0).unwrap();
        assert!(initial.is_empty());

        let proj_read = |ino: u64| -> Vec<u8> {
            let mut buf = [std::mem::MaybeUninit::uninit(); 64];
            let (n, _) = proj.read_into(ino, 0, &mut buf).unwrap();
            buf[..n].iter().map(|b| unsafe { b.assume_init() }).collect()
        };

        // Edit `src/lib.rs` in BOTH line `a` and line `b` through ProjectVfs!
        let a_src = proj.lookup(a_root.ino, "src").unwrap();
        let a_lib = proj.lookup(a_src.ino, "lib.rs").unwrap();
        proj.write_with_attr(a_lib.ino, 0, b"// line a edit\n").unwrap();

        let b_src = proj.lookup(b_root.ino, "src").unwrap();
        let b_lib = proj.lookup(b_src.ino, "lib.rs").unwrap();
        proj.write_with_attr(b_lib.ino, 0, b"// line b edit\n").unwrap();

        // Also edit an unrelated file in `b`
        let (b_only, _) = proj.create_with_parent(b_root.ino, "only_b.txt", 0o644).unwrap();
        proj.write_with_attr(b_only.ino, 0, b"b").unwrap();

        // Verify `r1` still sees unmodified main `src/lib.rs`!
        let r1_src = proj.lookup(r1_root.ino, "src").unwrap();
        let r1_lib = proj.lookup(r1_src.ino, "lib.rs").unwrap();
        assert_eq!(proj_read(r1_lib.ino), b"pub fn answer() -> i32 { 42 }\n");

        // Cross-line rename must return CrossDevice (`EXDEV`)
        assert_eq!(proj.rename(a_root.ino, "README.md", b_root.ino, "README2.md"), Err(VfsError::CrossDevice));

        // The O(dirty) overlap radar detects the exact overlap on `src/lib.rs`!
        let lines = || proj.list_lines().into_iter().filter_map(|name| proj.line(&name).map(|vfs| (name, vfs)));
        assert_eq!(overlap::collect_line_who_else(lines(), "src/lib.rs").1, ["a", "b"]);
        assert_eq!(overlap::collect_line_who_else(lines(), "only_b.txt").1, ["b"]);
        let siblings = vec![("b".to_string(), line_b.clone())];
        assert_eq!(
            overlap::collect_line_overlaps(Some(&line_a), siblings),
            BTreeMap::from([("src/lib.rs".to_string(), vec!["b".to_string()])])
        );

        // Built-in `git fsmonitor` v2 query returns exact dirty file since `tok0` in O(dirty)!
        let (tok1, changed) = proj.fsmonitor_since("a", tok0).unwrap();
        assert_eq!(changed, vec!["src/lib.rs"]);
        let (_tok2, changed_again) = proj.fsmonitor_since("a", tok1).unwrap();
        assert!(changed_again.is_empty());

        // `< 1 ms` CoW fork of live dirty line `a` -> `a-fork`
        let a_fork = proj.fork_line("a", "a-fork", dir.join("state-a-fork")).unwrap();
        assert!(a_fork.managed_links().is_empty());
        assert!(a_fork.lookup(ROOT_INO, "target").is_err());
        assert!(line_a.lookup(ROOT_INO, "target").is_ok());
        let af_src = a_fork.lookup(ROOT_INO, "src").unwrap();
        let af_lib = a_fork.lookup(af_src.ino, "lib.rs").unwrap();
        assert!(a_fork.read(af_lib.ino, 0, 64).unwrap().starts_with(b"// line a edit\n"));
        // Fork is independent: writing to `a-fork` doesn't mutate `a`!
        a_fork.write(af_lib.ino, 0, b"// fork only!\n").unwrap();
        assert!(proj_read(a_lib.ino).starts_with(b"// line a edit\n"));

        // Test switch_base (reset_upper = true) + reopen + journal replay preserves `.git` & `target`!
        line_a.switch_base(layers.clone(), Some(1_700_000_100), true).unwrap();
        assert!(line_a.dirty_paths().is_empty());
        let git_after_reset = line_a.lookup(ROOT_INO, ".git").unwrap();
        assert_eq!(line_a.readlink(git_after_reset.ino).unwrap(), "/native/cache/a/.git");
        let target_after_reset = line_a.lookup(ROOT_INO, "target").unwrap();
        assert_eq!(line_a.readlink(target_after_reset.ino).unwrap(), "/native/cache/a/target");

        // Close and reopen `state-a` from disk -> journal replay restores `.git` & `target`!
        proj.remove_line("a").unwrap();
        drop(line_a);

        let line_a_reopened = open_vfs("a", dir.join("state-a"), pool, tree_cache, layers, 1_700_000_100);
        let git_replayed = line_a_reopened.lookup(ROOT_INO, ".git").unwrap();
        assert_eq!(line_a_reopened.readlink(git_replayed.ino).unwrap(), "/native/cache/a/.git");
        let target_replayed = line_a_reopened.lookup(ROOT_INO, "target").unwrap();
        assert_eq!(line_a_reopened.readlink(target_replayed.ino).unwrap(), "/native/cache/a/target");

        proj.unmount_all();
    }

    #[test]
    fn transparent_read_through() {
        let dir = tmp_dir("read-through");
        let remote_pool = ObjectPool::open(dir.join("remote")).unwrap();
        let main_root = build_sample_git_main(&remote_pool);

        struct FetchSpy {
            remote: ObjectPool,
            fetched_git: AtomicUsize,
        }
        impl ReadThroughFetcher for FetchSpy {
            fn fetch_blob(&self, id: &ObjectId) -> anyhow::Result<Option<Vec<u8>>> {
                Ok(Some(self.remote.get_blob_raw_frame(id)?))
            }
            fn fetch_git(&self, oid: &GitOid) -> anyhow::Result<Option<Vec<u8>>> {
                self.fetched_git.fetch_add(1, Ordering::SeqCst);
                Ok(Some(self.remote.get_git_raw(oid)?))
            }
        }

        let spy = Arc::new(FetchSpy { remote: remote_pool, fetched_git: AtomicUsize::new(0) });
        let local_pool = ObjectPool::open(dir.join("local")).unwrap().with_fetcher(spy.clone());
        let tree_cache = Arc::new(TreeCache::new());

        let vfs = open_vfs(
            "stream-line",
            dir.join("state"),
            local_pool,
            tree_cache,
            vec![LayerSpec::git("main", main_root, 1_700_000_000)],
            1_700_000_000,
        );

        // Listing root triggers a transparent tree fetch.
        let page = vfs.readdir(ROOT_INO, 0, 32).unwrap();
        assert!(page.entries.len() >= 4);
        assert!(spy.fetched_git.load(Ordering::SeqCst) > 0);

        let readme = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!(vfs.read(readme.ino, 0, 64).unwrap(), b"hello from canonical main\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn xattrs_are_metadata_not_content() {
        let dir = tmp_dir("xattrs");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let readme = gblob(&pool, b"base\n");
        let root = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "README.md".into(), oid: readme }]),
            )
            .unwrap();
        let vfs = open_vfs(
            "xattr-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", root, 1_700_000_000)],
            1_700_000_000,
        );
        let f = vfs.lookup(ROOT_INO, "README.md").unwrap();
        let before = vfs.getattr(f.ino).unwrap();

        assert_eq!(vfs.getxattr(f.ino, "com.apple.provenance"), Err(VfsError::NoXattr));
        vfs.setxattr(f.ino, "com.apple.provenance", Some(b"\x01\x02"), XattrPolicy::Set).unwrap();
        assert_eq!(vfs.getxattr(f.ino, "com.apple.provenance").unwrap(), b"\x01\x02");
        assert_eq!(vfs.listxattr(f.ino).unwrap(), vec!["com.apple.provenance".to_owned()]);
        assert_eq!(vfs.setxattr(f.ino, "com.apple.provenance", Some(b"x"), XattrPolicy::Create), Err(VfsError::AlreadyExists));
        assert_eq!(vfs.setxattr(f.ino, "user.missing", Some(b"x"), XattrPolicy::Replace), Err(VfsError::NoXattr));
        assert!(vfs.setxattr(f.ino, "user.big", Some(&vec![0u8; XATTR_MAX_VALUE_LEN + 1]), XattrPolicy::Set).is_err());

        // A lower file with an attribute is still its head entry: no copy-up, no dirty path, same times.
        assert!(vfs.dirty_paths().is_empty(), "{:?}", vfs.dirty_paths());
        assert_eq!(vfs.getattr(f.ino).unwrap(), before);
        assert_eq!(vfs.read(f.ino, 0, 64).unwrap(), b"base\n");

        vfs.setxattr(f.ino, "com.apple.provenance", None, XattrPolicy::Delete).unwrap();
        assert!(vfs.listxattr(f.ino).unwrap().is_empty());
        assert_eq!(vfs.setxattr(f.ino, "com.apple.provenance", None, XattrPolicy::Delete), Err(VfsError::NoXattr));

        // A removed file takes its attributes along.
        let n = vfs.create(ROOT_INO, "new.txt", 0o644).unwrap();
        vfs.setxattr(n.ino, "user.k", Some(b"v"), XattrPolicy::Set).unwrap();
        vfs.unlink(ROOT_INO, "new.txt").unwrap();
        let again = vfs.create(ROOT_INO, "new.txt", 0o644).unwrap();
        assert!(vfs.listxattr(again.ino).unwrap().is_empty());

        // Names are listed NUL-separated: a NUL inside one is refused.
        assert!(matches!(vfs.setxattr(f.ino, "user.a\0b", Some(b"v"), XattrPolicy::Set), Err(VfsError::InvalidInput(_))));
        // Attributes obey the line's write policy.
        vfs.set_write_policy(WritePolicy { read_only: true, ..Default::default() });
        assert_eq!(vfs.setxattr(f.ino, "user.k", Some(b"v"), XattrPolicy::Set), Err(VfsError::ReadOnly));
        vfs.set_write_policy(WritePolicy::default());
        // A rollback frees every inode and changes every generation: no attribute stays behind.
        let epoch = vfs.checkpoint("before").unwrap();
        vfs.setxattr(f.ino, "user.k", Some(b"v"), XattrPolicy::Set).unwrap();
        vfs.setxattr(ROOT_INO, "user.root", Some(b"v"), XattrPolicy::Set).unwrap();
        assert_eq!(vfs.xattr_items(), 3);
        vfs.rollback(epoch).unwrap();
        assert_eq!(vfs.xattr_items(), 0);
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
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(big_id),
                symlink_target: None,
            },
        );
        let root_id = pool.put_blob(&Tree { entries }.encode().unwrap()).unwrap();

        // Default TreeCache includes a 64 MiB ChunkCache shared across all lines.
        let tree_cache = Arc::new(TreeCache::new());
        let vfs = open_vfs(
            "chunk-line",
            dir.join("state"),
            pool.clone(),
            tree_cache.clone(),
            vec![LayerSpec::layr("base", root_id)],
            1_700_000_000,
        );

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
                    mtime_nsec: 0,
                    epoch_mtime: false,
                    git_oid: None,
                    object_id: Some(id),
                    symlink_target: None,
                },
            );
        }
        let small_root = pool.put_blob(&Tree { entries: small_entries }.encode().unwrap()).unwrap();
        let small_tc = Arc::new(TreeCache::new().with_chunk_cache_bytes(256 * 1024));
        let small_vfs = open_vfs(
            "small-cache",
            dir.join("state-small"),
            pool,
            small_tc.clone(),
            vec![LayerSpec::layr("base", small_root)],
            1_700_000_000,
        );

        for idx in 0u8..4 {
            let f = small_vfs.lookup(ROOT_INO, &format!("f{idx}.bin")).unwrap();
            let got = small_vfs.read(f.ino, 0, 1024).unwrap();
            assert_eq!(got, vec![idx.wrapping_add(1); 1024]);
        }
        let small_stats = small_tc.chunk_cache().stats();
        assert!(small_stats.bytes_used <= 256 * 1024);
        assert!(small_stats.evictions >= 2, "expected >= 2 LRU evictions, got {}", small_stats.evictions);
    }

    #[test]
    fn rollback_and_switch_base_return_invalidation_targets_and_bump_generations() {
        let dir = tmp_dir("inval");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_v1 = build_sample_git_main(&pool);
        let v2_readme = gblob(&pool, b"v2 readme\n");
        let main_v2 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "README.md".into(), oid: v2_readme }]),
            )
            .unwrap();

        let vfs = open_vfs(
            "inval-line",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", main_v1, 1_700_000_000)],
            1_700_000_000,
        );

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
            rb_targets.iter().any(|t| t.parent_ino == ROOT_INO && t.name == "README.md"),
            "rollback must include README.md in invalidation targets: {rb_targets:?}"
        );
        assert!(
            rb_targets.iter().any(|t| t.parent_ino == ROOT_INO && t.name == "junk.tmp" && t.ino == Some(junk.ino)),
            "rollback must include created junk.tmp in invalidation targets: {rb_targets:?}"
        );

        let readme_after_rb = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert!(
            readme_after_rb.generation > gen_before_rb,
            "generation must be bumped on rollback ({} > {})",
            readme_after_rb.generation,
            gen_before_rb
        );

        // Now test a resetting base switch bumps generation and reports targets.
        let gen_before_sb = readme_after_rb.generation;
        let sb_targets = vfs
            .switch_base_clearing_paths(vec![LayerSpec::git("main", main_v2, 1_700_000_200)], Some(1_700_000_200), true, &[])
            .unwrap();
        assert!(
            sb_targets
                .iter()
                .any(|t| { t.parent_ino == ROOT_INO && t.name == "README.md" && t.ino == Some(readme_after_rb.ino) }),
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

        let compiled = policy.compile();
        assert!(compiled.is_write_allowed("crates/foo/src/lib.rs"));
        assert!(!compiled.is_write_allowed("crates/foo/secret.key"));
        assert!(!compiled.is_write_allowed("crates/bar/src/lib.rs"));
        assert!(!compiled.is_write_allowed("README.md"));
        assert!(compiled.is_mkdir_allowed("crates"));
        assert!(compiled.is_mkdir_allowed("crates/foo"));
        assert!(!compiled.is_mkdir_allowed("other"));

        let ro_policy = WritePolicy { read_only: true, allow_write: vec!["**".into()], deny_write: Vec::new() };
        let ro_compiled = ro_policy.compile();
        assert!(!ro_compiled.is_write_allowed("crates/foo/src/lib.rs"));
        assert!(!ro_compiled.is_mkdir_allowed("crates"));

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
        assert_eq!(vfs.symlink(ROOT_INO, "bad_link", "README.md"), Err(VfsError::ReadOnly));
        assert_eq!(vfs.unlink(ROOT_INO, "README.md"), Err(VfsError::ReadOnly));
        assert_eq!(vfs.mkdir(ROOT_INO, "other_dir", 0o755), Err(VfsError::ReadOnly));
        let readme = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!(vfs.write(readme.ino, 0, b"nope"), Err(VfsError::ReadOnly));
        assert_eq!(vfs.setattr(readme.ino, SetAttr { mode: Some(0o600), ..Default::default() }), Err(VfsError::ReadOnly));

        // Intermediate parent directories leading to `crates/foo/**` succeed on `mkdir`,
        // while creating files directly inside `crates/` is still blocked!
        let crates = vfs.mkdir(ROOT_INO, "crates", 0o755).unwrap();
        assert_eq!(vfs.create(crates.ino, "evil.rs", 0o644), Err(VfsError::ReadOnly));
        let foo = vfs.mkdir(crates.ino, "foo", 0o755).unwrap();

        // Inside `crates/foo/**`: create, write, setattr, symlink, rename, unlink, rmdir all work!
        let ok_file = vfs.create(foo.ino, "ok.rs", 0o644).unwrap();
        vfs.write(ok_file.ino, 0, b"fn ok() {}").unwrap();
        vfs.setattr(ok_file.ino, SetAttr { mode: Some(0o600), ..Default::default() }).unwrap();
        let link = vfs.symlink(foo.ino, "ok_link", "ok.rs").unwrap();
        assert_eq!(vfs.readlink(link.ino).unwrap(), "ok.rs");
        vfs.unlink(foo.ino, "ok_link").unwrap();

        // `deny_write` overrides `allow_write` inside `crates/foo/**`.
        assert_eq!(vfs.create(foo.ino, "secret.key", 0o644), Err(VfsError::ReadOnly));

        // `rename` checks BOTH source and destination!
        assert_eq!(vfs.rename(foo.ino, "ok.rs", ROOT_INO, "escaped.rs"), Err(VfsError::ReadOnly));
        assert_eq!(vfs.rename(ROOT_INO, "README.md", foo.ino, "stolen.md"), Err(VfsError::ReadOnly));
        vfs.rename(foo.ino, "ok.rs", foo.ino, "renamed.rs").unwrap();
        let sub = vfs.mkdir(foo.ino, "sub", 0o755).unwrap();
        assert_eq!(sub.kind, FileType::Directory);
        vfs.rmdir(foo.ino, "sub").unwrap();

        // `rmdir` on intermediate dir `crates` is blocked (not inside `crates/foo/**`).
        assert_eq!(vfs.rmdir(ROOT_INO, "crates"), Err(VfsError::ReadOnly));

        // Dynamic `set_write_policy` to read_only immediately blocks even `crates/foo/**`!
        vfs.set_write_policy(WritePolicy { read_only: true, ..Default::default() });
        let renamed = vfs.lookup(foo.ino, "renamed.rs").unwrap();
        assert_eq!(vfs.write(renamed.ino, 0, b"blocked"), Err(VfsError::ReadOnly));
        assert_eq!(vfs.unlink(foo.ino, "renamed.rs"), Err(VfsError::ReadOnly));
    }

    #[test]
    fn line_vfs_create_write_rename_unlink_trigger_dirty_callback_without_deadlock() {
        let dir = tmp_dir("dirty-callback");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);
        let tree_cache = Arc::new(TreeCache::new());
        let registry = Arc::new(OverlapRegistry::new());

        let vfs = Arc::new(
            LineVfs::open(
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
            .unwrap(),
        );

        let seq_before = registry.dirty_seq();
        let events: Arc<Mutex<Vec<(String, String, u64, Vec<String>)>>> = Arc::new(Mutex::new(Vec::new()));

        let vfs_cb = Arc::downgrade(&vfs);
        let ev_cb = events.clone();
        let cb: DirtyEventCallback = Arc::new(move |line, path, seq| {
            // Querying the line inside the callback MUST NOT deadlock!
            let dirty = vfs_cb.upgrade().unwrap().dirty_paths();
            ev_cb.lock().unwrap().push((line.to_string(), path.to_string(), seq, dirty));
        });
        registry.set_dirty_listener(Some(cb));

        // 1. Create a new file
        let created = vfs.create(ROOT_INO, "draft.txt", 0o644).unwrap();
        // 2. Write to the newly created file (already dirty; must still emit event!)
        vfs.write(created.ino, 0, b"hello reactive stream").unwrap();
        // 3. Rename the file (`draft.txt` -> `final.txt`)
        vfs.rename(ROOT_INO, "draft.txt", ROOT_INO, "final.txt").unwrap();
        // 4. Unlink the renamed file
        vfs.unlink(ROOT_INO, "final.txt").unwrap();

        let captured = events.lock().unwrap();
        let expected_paths = ["draft.txt", "draft.txt", "draft.txt", "final.txt", "final.txt"];
        assert_eq!(captured.len(), expected_paths.len());

        let mut prev_seq = seq_before;
        for ((line, path, seq, dirty), expected_path) in captured.iter().zip(expected_paths.iter()) {
            assert_eq!(line, "reactive-line");
            assert_eq!(path, expected_path);
            assert!(*seq > prev_seq, "dirty sequence numbers must be strictly increasing ({seq} <= {prev_seq})");
            assert!(
                dirty.contains(&(*expected_path).to_string()),
                "dirty_paths() inside callback must already contain {expected_path:?}"
            );
            prev_seq = *seq;
        }
        assert_eq!(registry.dirty_seq(), prev_seq);

        vfs.unmount();
    }

    /// A base switch names every path it shows differently, so an older Git fsmonitor token
    /// stays answerable: Git keeps trusting the entries the switch did not touch.
    #[test]
    fn switch_base_reports_changed_paths_instead_of_voiding_tokens() {
        let dir = tmp_dir("switch-base-fsmonitor");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tree = |entries: &[(u32, &str, GitOid)]| {
            pool.put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(
                    &entries
                        .iter()
                        .map(|(mode, name, oid)| GitTreeEntry { mode: *mode, name: (*name).into(), oid: *oid })
                        .collect::<Vec<_>>(),
                ),
            )
            .unwrap()
        };
        let (x, y, z, z2, w, top) = (
            gblob(&pool, b"x\n"),
            gblob(&pool, b"y\n"),
            gblob(&pool, b"z\n"),
            gblob(&pool, b"z2\n"),
            gblob(&pool, b"w\n"),
            gblob(&pool, b"top\n"),
        );
        let x2 = gblob(&pool, b"x edited\n");
        let a_old = tree(&[(0o100644, "x", x), (0o100644, "y", y)]);
        let a_new = tree(&[(0o100644, "x", x2), (0o100644, "y", y)]);
        let (b_old, b_new, c) = (tree(&[(0o100644, "z", z)]), tree(&[(0o100644, "z", z2)]), tree(&[(0o100644, "w", w)]));
        let root_old = tree(&[(0o040000, "a", a_old), (0o040000, "b", b_old), (0o100644, "top", top)]);
        let root_new = tree(&[(0o040000, "a", a_new), (0o040000, "b", b_new), (0o040000, "c", c)]);
        let vfs = open_vfs(
            "fsmn",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", root_old, 1_700_000_000)],
            1_700_000_000,
        );
        let before = vfs.fsmonitor_query_v2("0").0;
        let a = vfs.lookup(ROOT_INO, "a").unwrap().ino;
        let xi = vfs.lookup(a, "x").unwrap().ino;
        vfs.write(xi, 0, b"x edited\n").unwrap();
        let edited = vfs.fsmonitor_query_v2("0").0;
        // A snap of `a/x` that also brings a sibling's changes to `b/z`, `c/w` and `top`.
        vfs.switch_base_clearing_paths(
            vec![LayerSpec::git("main", root_new, 1_700_000_100)],
            Some(1_700_000_100),
            false,
            &["a/x".into()],
        )
        .unwrap();
        let moved: BTreeSet<String> = ["a/x", "b/z", "c", "c/w", "top"].map(String::from).into();
        for (token, label) in [(&before, "before the edit"), (&edited, "after the edit")] {
            let paths: BTreeSet<String> = vfs.fsmonitor_query_v2(token).1.into_iter().collect();
            assert!(!paths.contains("/"), "a token from {label} lost its answer: {paths:?}");
            assert!(paths.is_superset(&moved), "a token from {label} missed a change: {paths:?}");
            assert!(!paths.contains("a/y"), "an untouched file was reported: {paths:?}");
        }
        vfs.unmount();
    }

    #[test]
    fn a_file_open_for_writing_is_in_every_change_answer() {
        let dir = tmp_dir("open-for-write");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let a = gblob(&pool, b"a\n");
        let root = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "a".into(), oid: a }]))
            .unwrap();
        let tc = Arc::new(TreeCache::new());
        let vfs = Arc::new(open_vfs(
            "w",
            dir.join("state"),
            pool,
            tc.clone(),
            vec![LayerSpec::git("main", root, 1_700_000_000)],
            1_700_000_000,
        ));
        let proj = ProjectVfs::new("p", tc);
        let line_root = proj.add_line("w", vfs.clone()).unwrap();
        let file = proj.lookup(line_root, "a").unwrap().ino;
        let (_, local) = decode_global_ino(file);
        let token = vfs.fsmonitor_query_v2("0").0;
        // A shared writable mapping writes pages the volume sees only when the kernel flushes them.
        proj.set_open_for_write(file, true).unwrap();
        assert_eq!(vfs.open_dirty_paths().unwrap(), vec!["a".to_string()]);
        // Git checks the file, saves the new token, and the process writes through the mapping
        // afterwards: every later answer still lists the file while it is open.
        let (after_open, paths) = vfs.fsmonitor_query_v2(&token);
        assert_eq!(paths, vec!["a".to_string()]);
        let (later, paths) = vfs.fsmonitor_query_v2(&after_open);
        assert_eq!(paths, vec!["a".to_string()], "an open file dropped out of the answer");
        // Opening again is no new writable open; one close ends it.
        proj.set_open_for_write(file, true).unwrap();
        assert_eq!(vfs.slab_inode_writable_opens(local), 1);
        proj.set_open_for_write(file, false).unwrap();
        assert_eq!(vfs.slab_inode_writable_opens(local), 0);
        // The close is a change too: a write just before it may reach the volume later.
        let (after_close, paths) = vfs.fsmonitor_query_v2(&later);
        assert_eq!(paths, vec!["a".to_string()]);
        assert!(vfs.fsmonitor_query_v2(&after_close).1.is_empty());
        proj.set_open_for_write(file, false).unwrap();
        assert_eq!(vfs.slab_inode_writable_opens(local), 0, "a second close released another open");
        assert_eq!(proj.set_open_for_write(LINES_DIR_INO, true), Err(VfsError::IsDir));
        assert_eq!(proj.set_open_for_write(999, true), Err(VfsError::NotFound));
        // Opening for writing obeys the write policy, as a write does.
        vfs.set_write_policy(WritePolicy { read_only: true, ..Default::default() });
        assert_eq!(proj.set_open_for_write(file, true), Err(VfsError::ReadOnly));
        assert_eq!(vfs.slab_inode_writable_opens(local), 0);
        vfs.unmount();
    }

    #[test]
    fn who_else_and_dirty_paths_include_writers_without_recorded_edits() {
        let dir = tmp_dir("writer-overlap");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let vfs = open_vfs("w", dir.join("state"), pool, Arc::new(TreeCache::new()), vec![], 42);
        let ino = vfs.create(ROOT_INO, "a", 0o644).unwrap().ino;
        vfs.set_open_for_write(ino, true).unwrap();
        vfs.clear_recorded_dirty_paths();
        assert!(vfs.who_else_snapshot("/a").unwrap().1);
        assert!(vfs.who_else_snapshot("a/child").unwrap().1);
        assert!(!vfs.who_else_snapshot("ab").unwrap().1);
        assert_eq!(vfs.dirty_paths(), ["a"]);
        vfs.unmount();
    }

    #[test]
    fn unreadable_open_writer_aborts_switch_before_baseline_moves() {
        let dir = tmp_dir("writer-preflight");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let a = gblob(&pool, b"a");
        let blob = pool.git_path(&a);
        let tree = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "a".into(), oid: a }]))
            .unwrap();
        let vfs = open_vfs("w", dir.join("state"), pool, Arc::new(TreeCache::new()), vec![LayerSpec::git("main", tree, 42)], 42);
        let ino = vfs.lookup(ROOT_INO, "a").unwrap().ino;
        vfs.set_open_for_write(ino, true).unwrap();
        vfs.clear_recorded_dirty_paths();
        std::fs::remove_file(blob).unwrap();
        assert!(vfs.switch_base(vec![], Some(43), false).is_err());
        assert_eq!(vfs.baseline_mtime(), 42);
        assert_eq!(vfs.lookup(ROOT_INO, "a").unwrap().ino, ino);
        vfs.unmount();
    }

    #[test]
    fn closing_writer_is_visible_before_and_after_the_close_event() {
        let dir = tmp_dir("writer-close");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let vfs = Arc::new(open_vfs("w", dir.join("state"), pool, Arc::new(TreeCache::new()), vec![], 42));
        let registry = Arc::new(OverlapRegistry::new());
        vfs.attach_overlap_registry(registry.clone());
        let ino = vfs.create(ROOT_INO, "a", 0o644).unwrap().ino;
        vfs.mark_ino_dirty_for_open(ino);
        let token = vfs.fsmonitor_query_v2("0").0;
        let clock = vfs.fsmonitor_since(0).0;
        // The registry notifies after the dirty set changes but before the close reaches the log.
        // Query on a separate thread at exactly that point, without sleeps or a nested epoch lock.
        let weak = Arc::downgrade(&vfs);
        let (tx, rx) = std::sync::mpsc::channel();
        registry.set_dirty_listener(Some(Arc::new(move |_, _, _| {
            let vfs = weak.upgrade().unwrap();
            let token = token.clone();
            let answers =
                std::thread::spawn(move || (vfs.fsmonitor_query_v2(&token), vfs.fsmonitor_since(clock))).join().unwrap();
            tx.send(answers).unwrap();
        })));
        vfs.release_writable_open(ino);
        registry.set_dirty_listener(None);
        let ((token, paths), (now, numeric)) = rx.try_recv().unwrap();
        assert_eq!(now, clock);
        assert_eq!(paths, ["a"]);
        assert_eq!(numeric, ["a"]);
        assert_eq!(vfs.fsmonitor_query_v2(&token).1, ["a"]);
        assert_eq!(vfs.fsmonitor_since(now).1, ["a"]);
        vfs.unmount();
    }

    #[test]
    fn repeated_writable_open_rechecks_policy_and_detach() {
        let dir = tmp_dir("reopen");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let vfs = open_vfs("w", dir.join("state"), pool, Arc::new(TreeCache::new()), vec![], 42);
        let ino = vfs.create(ROOT_INO, "a", 0o644).unwrap().ino;
        vfs.set_open_for_write(ino, true).unwrap();
        vfs.set_write_policy(WritePolicy { read_only: true, ..Default::default() });
        assert_eq!(vfs.set_open_for_write(ino, true), Err(VfsError::ReadOnly));
        vfs.set_write_policy(WritePolicy::default());
        let token = vfs.fsmonitor_query_v2("0").0;
        vfs.freeze_for_detach(Some(&token)).unwrap();
        assert_eq!(vfs.set_open_for_write(ino, true), Err(VfsError::ReadOnly));
        assert_eq!(vfs.slab_inode_writable_opens(ino), 1);
        vfs.set_open_for_write(ino, false).unwrap();
        assert_eq!(vfs.slab_inode_writable_opens(ino), 0);
        vfs.unfreeze_detach();
        vfs.unmount();
    }

    #[test]
    fn reset_does_not_transfer_a_writer_to_a_reused_inode() {
        let dir = tmp_dir("writer-reset");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let root = build_sample_git_main(&pool);
        let layers = vec![LayerSpec::git("main", root, 42)];
        let vfs = open_vfs("w", dir.join("state"), pool, Arc::new(TreeCache::new()), layers.clone(), 42);
        let ino = vfs.create(ROOT_INO, "a", 0o644).unwrap().ino;
        vfs.set_open_for_write(ino, true).unwrap();
        vfs.forget(ino, 1);
        vfs.switch_base(layers, None, true).unwrap();
        let reused = vfs.lookup(ROOT_INO, "README.md").unwrap().ino;
        assert_eq!(reused, ino);
        assert!(vfs.dirty_paths().is_empty());
        vfs.set_open_for_write(reused, true).unwrap();
        assert_eq!(vfs.slab_inode_writable_opens(reused), 1);
        vfs.unmount();
    }

    #[test]
    fn concurrent_opens_and_closes_keep_one_writable_open_per_item() {
        let dir = tmp_dir("open-for-write-race");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let a = gblob(&pool, b"a\n");
        let root = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "a".into(), oid: a }]))
            .unwrap();
        let vfs = Arc::new(open_vfs(
            "race",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", root, 1_700_000_000)],
            1_700_000_000,
        ));
        let ino = vfs.lookup(ROOT_INO, "a").unwrap().ino;
        std::thread::scope(|s| {
            for t in 0..8 {
                let vfs = &vfs;
                s.spawn(move || {
                    for i in 0..200 {
                        vfs.set_open_for_write(ino, (i + t) % 2 == 0).unwrap();
                    }
                });
            }
        });
        vfs.set_open_for_write(ino, true).unwrap();
        assert_eq!(vfs.slab_inode_writable_opens(ino), 1);
        vfs.set_open_for_write(ino, false).unwrap();
        assert_eq!(vfs.slab_inode_writable_opens(ino), 0);
        vfs.unmount();
    }

    #[test]
    fn a_file_open_for_writing_stays_dirty_when_its_directory_is_renamed_and_snapped() {
        let dir = tmp_dir("open-rename-snap");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let a = gblob(&pool, b"a\n");
        let sub = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "a".into(), oid: a }]))
            .unwrap();
        let tree = |name: &str| {
            pool.put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o040000, name: name.into(), oid: sub }]),
            )
            .unwrap()
        };
        let (old_root, new_root) = (tree("dir1"), tree("dir2"));
        let vfs = open_vfs(
            "open-rename",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", old_root, 1_700_000_000)],
            1_700_000_000,
        );
        let d1 = vfs.lookup(ROOT_INO, "dir1").unwrap().ino;
        let file = vfs.lookup(d1, "a").unwrap().ino;
        vfs.set_open_for_write(file, true).unwrap();
        vfs.rename(ROOT_INO, "dir1", ROOT_INO, "dir2").unwrap();
        // A snap commits `dir2/a` with the same bytes: the open file must stay attached and dirty.
        vfs.switch_base_clearing_paths(
            vec![LayerSpec::git("main", new_root, 1_700_000_100)],
            None,
            false,
            &["dir1/a".into(), "dir2/a".into(), "dir1".into(), "dir2".into()],
        )
        .unwrap();
        let d2 = vfs.lookup(ROOT_INO, "dir2").unwrap().ino;
        assert_eq!(vfs.lookup(d2, "a").unwrap().ino, file);
        assert!(vfs.dirty_paths_raw().contains("dir2/a"), "{:?}", vfs.dirty_paths_raw());
        vfs.unmount();
    }

    #[test]
    fn removing_a_managed_link_changes_the_directory_listing() {
        let dir = tmp_dir("managed-link-readdir");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let a = gblob(&pool, b"a\n");
        let root = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "a".into(), oid: a }]))
            .unwrap();
        let vfs = open_vfs(
            "links",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", root, 1_700_000_000)],
            1_700_000_000,
        );
        vfs.set_managed_link("lnk", "/tmp").unwrap();
        let first = vfs.readdir(ROOT_INO, 0, 0).unwrap();
        assert!(first.entries.iter().any(|e| e.name == "lnk"));
        vfs.remove_managed_link("lnk").unwrap();
        // Resuming from the start cookie of the old listing reads the current one.
        let again = vfs.readdir(ROOT_INO, FIRST_ENTRY_COOKIE, 0).unwrap();
        assert!(!again.entries.iter().any(|e| e.name == "lnk"), "a removed link is still listed");
        vfs.unmount();
    }

    #[test]
    fn switch_base_with_an_unreadable_tree_changes_nothing() {
        let dir = tmp_dir("switch-base-unreadable");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let top = gblob(&pool, b"top\n");
        let root_old = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "top".into(), oid: top }]))
            .unwrap();
        // The new base names a directory whose tree is not in the pool.
        let missing = GitOid::Sha1([7u8; 20]);
        let root_new = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o040000, name: "gone".into(), oid: missing },
                    GitTreeEntry { mode: 0o100644, name: "top".into(), oid: top },
                ]),
            )
            .unwrap();
        let vfs = open_vfs(
            "unreadable",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::git("main", root_old, 1_700_000_000)],
            1_700_000_000,
        );
        let token = vfs.fsmonitor_query_v2("0").0;
        let baseline = vfs.baseline_mtime();
        assert!(
            vfs.switch_base_clearing_paths(
                vec![LayerSpec::git("main", root_new, 1_700_000_100)],
                Some(1_700_000_100),
                false,
                &[]
            )
            .is_err()
        );
        assert_eq!(vfs.baseline_mtime(), baseline, "the baseline moved");
        assert_eq!(vfs.lookup(ROOT_INO, "gone"), Err(VfsError::NotFound), "the new base was applied");
        assert_eq!(vfs.fsmonitor_query_v2(&token), (token.clone(), Vec::new()), "the change log moved");
        vfs.unmount();
    }

    #[test]
    fn switch_base_clearing_paths_rebinds_nested_dir_to_new_lower_tree() {
        let dir = tmp_dir("switch-base-nested");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tree_cache = Arc::new(TreeCache::new());

        let old_blob = gblob(&pool, b"old\n");
        let keep_blob = gblob(&pool, b"keep-base\n");
        let src_old = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "file".into(), oid: old_blob },
                    GitTreeEntry { mode: 0o100644, name: "keep".into(), oid: keep_blob },
                ]),
            )
            .unwrap();
        let root_old = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o040000, name: "src".into(), oid: src_old }]),
            )
            .unwrap();

        let new_blob = gblob(&pool, b"new\n");
        let src_new = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "file".into(), oid: new_blob },
                    GitTreeEntry { mode: 0o100644, name: "keep".into(), oid: keep_blob },
                ]),
            )
            .unwrap();
        let root_new = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o040000, name: "src".into(), oid: src_new }]),
            )
            .unwrap();

        let vfs = open_vfs(
            "nested",
            dir.join("state"),
            pool,
            tree_cache,
            vec![LayerSpec::git("main", root_old, 1_700_000_000)],
            1_700_000_000,
        );

        // Dirty BOTH `src/file` and `src/keep`, then switch base clearing ONLY `src/file`.
        let src_dir = vfs.lookup(ROOT_INO, "src").unwrap();
        let f_ino = vfs.lookup(src_dir.ino, "file").unwrap().ino;
        vfs.write(f_ino, 0, b"new\n").unwrap();
        let k_ino = vfs.lookup(src_dir.ino, "keep").unwrap().ino;
        vfs.write(k_ino, 0, b"dirty-keep\n").unwrap();

        vfs.switch_base_clearing_paths(
            vec![LayerSpec::git("main", root_new, 1_700_000_100)],
            Some(1_700_000_100),
            false,
            &["src/file".to_string()],
        )
        .unwrap();

        let src_after = vfs.lookup(ROOT_INO, "src").unwrap();
        let file_after = vfs.lookup(src_after.ino, "file").unwrap();
        assert_eq!(vfs.read(file_after.ino, 0, 64).unwrap(), b"new\n");
        let keep_after = vfs.lookup(src_after.ino, "keep").unwrap();
        assert_eq!(vfs.read(keep_after.ino, 0, 64).unwrap(), b"dirty-keep\n");

        vfs.unmount();
    }

    #[test]
    fn switch_base_clearing_paths_preserves_chmod_renames_and_recreated_opaque_dir() {
        let dir = std::env::temp_dir().join(format!("layr-vfs-r3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tree_cache = Arc::new(TreeCache::new());

        let b_run = gblob(&pool, b"#!/bin/sh\necho hi\n");
        let b_a = gblob(&pool, b"a-old\n");
        let b_r = gblob(&pool, b"ren-file\n");
        let b_dc = gblob(&pool, b"dir-child\n");
        let b_old = gblob(&pool, b"old-in-d\n");
        let moved_t = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "child.txt".into(), oid: b_dc }]),
            )
            .unwrap();
        let d_old_t = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "old.txt".into(), oid: b_old }]),
            )
            .unwrap();
        let root_old = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a.txt".into(), oid: b_a },
                    GitTreeEntry { mode: 0o040000, name: "d".into(), oid: d_old_t },
                    GitTreeEntry { mode: 0o040000, name: "dir1".into(), oid: moved_t },
                    GitTreeEntry { mode: 0o100644, name: "ren.txt".into(), oid: b_r },
                    GitTreeEntry { mode: 0o100644, name: "run.sh".into(), oid: b_run },
                ]),
            )
            .unwrap();

        let b_a_new = gblob(&pool, b"a-new\n");
        let b_d_new = gblob(&pool, b"new-in-d\n");
        let d_new_t = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "new.txt".into(), oid: b_d_new }]),
            )
            .unwrap();
        let root_new = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a.txt".into(), oid: b_a_new },
                    GitTreeEntry { mode: 0o040000, name: "d".into(), oid: d_new_t },
                    GitTreeEntry { mode: 0o040000, name: "dir1".into(), oid: moved_t },
                    GitTreeEntry { mode: 0o100644, name: "ren.txt".into(), oid: b_r },
                    GitTreeEntry { mode: 0o100644, name: "run.sh".into(), oid: b_run },
                ]),
            )
            .unwrap();

        let vfs = open_vfs(
            "r3",
            dir.join("state"),
            pool,
            tree_cache,
            vec![LayerSpec::git("main", root_old, 1_700_000_000)],
            1_700_000_000,
        );

        // 1. chmod +x run.sh (LowerFileMeta), rename ren.txt -> ren2.txt, rename dir1 -> dir2
        let run_ino = vfs.lookup(ROOT_INO, "run.sh").unwrap().ino;
        vfs.setattr(run_ino, SetAttr { mode: Some(0o755), ..Default::default() }).unwrap();
        vfs.rename(ROOT_INO, "ren.txt", ROOT_INO, "ren2.txt").unwrap();
        vfs.rename(ROOT_INO, "dir1", ROOT_INO, "dir2").unwrap();
        // 2. Delete & recreate dir `d` (opaque) with `d/new.txt`, and edit `a.txt`
        let d_ino = vfs.lookup(ROOT_INO, "d").unwrap().ino;
        vfs.unlink(d_ino, "old.txt").unwrap();
        vfs.rmdir(ROOT_INO, "d").unwrap();
        let d_rec = vfs.mkdir(ROOT_INO, "d", 0o755).unwrap();
        let dn = vfs.create(d_rec.ino, "new.txt", 0o644).unwrap();
        vfs.write(dn.ino, 0, b"new-in-d\n").unwrap();
        let a_ino = vfs.lookup(ROOT_INO, "a.txt").unwrap().ino;
        vfs.write(a_ino, 0, b"a-new\n").unwrap();

        // Switch clearing ONLY a.txt + d/old.txt + d/new.txt (simulating partial snap of a.txt and d)
        vfs.switch_base_clearing_paths(
            vec![LayerSpec::git("main", root_new, 1_700_000_100)],
            Some(1_700_000_100),
            false,
            &["a.txt".into(), "d/old.txt".into(), "d/new.txt".into()],
        )
        .unwrap();

        // All unselected changes MUST survive AND newly committed d/new.txt MUST be visible!
        let run_after = vfs.lookup(ROOT_INO, "run.sh").unwrap();
        assert_eq!(run_after.mode & 0o777, 0o755, "unselected chmod +x must survive");
        let ren2 = vfs.lookup(ROOT_INO, "ren2.txt").unwrap();
        assert_eq!(vfs.read(ren2.ino, 0, 64).unwrap(), b"ren-file\n");
        let dir2 = vfs.lookup(ROOT_INO, "dir2").unwrap();
        let child = vfs.lookup(dir2.ino, "child.txt").unwrap();
        assert_eq!(vfs.read(child.ino, 0, 64).unwrap(), b"dir-child\n");
        let d_after = vfs.lookup(ROOT_INO, "d").unwrap();
        let dnew_after = vfs.lookup(d_after.ino, "new.txt").unwrap();
        assert_eq!(vfs.read(dnew_after.ino, 0, 64).unwrap(), b"new-in-d\n");

        vfs.unmount();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switch_base_round4_nested_opaque_concurrent_save_open_fd_renamed_dir_and_reclaim() {
        let dir = std::env::temp_dir().join(format!("layr-vfs-r4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());

        let mk_blob = |s: &[u8]| gblob(&pool, s);
        let mk_tree = |es: &[GitTreeEntry]| pool.put_git_object(GitObjKind::Tree, &encode_git_tree(es)).unwrap();

        let b_a = mk_blob(b"sub-a\n");
        let b_b = mk_blob(b"sub-b\n");
        let b_f = mk_blob(b"top-f\n");
        let b_lib = mk_blob(b"pub fn lib() {}\n");
        let b_rep = mk_blob(b"was-file\n");
        let b_conc = mk_blob(b"v0\n");
        let b_sym = mk_blob(b"target-orig");
        let sub_old = mk_tree(&[
            GitTreeEntry { mode: 0o100644, name: "a".into(), oid: b_a },
            GitTreeEntry { mode: 0o100644, name: "b".into(), oid: b_b },
        ]);
        let d_old = mk_tree(&[
            GitTreeEntry { mode: 0o100644, name: "f".into(), oid: b_f },
            GitTreeEntry { mode: 0o040000, name: "sub".into(), oid: sub_old },
        ]);
        let src_old = mk_tree(&[GitTreeEntry { mode: 0o100644, name: "lib.rs".into(), oid: b_lib }]);
        let root_old = mk_tree(&[
            GitTreeEntry { mode: 0o100644, name: "conc.txt".into(), oid: b_conc },
            GitTreeEntry { mode: 0o040000, name: "d".into(), oid: d_old },
            GitTreeEntry { mode: 0o100644, name: "f2d".into(), oid: b_rep },
            GitTreeEntry { mode: 0o120000, name: "link1".into(), oid: b_sym },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: src_old },
        ]);

        let b_new = mk_blob(b"new-in-sub\n");
        let b_added = mk_blob(b"added\n");
        let b_tr = mk_blob(b"tracked\n");
        let b_conc_v1 = mk_blob(b"v1\n");
        let sub_new = mk_tree(&[GitTreeEntry { mode: 0o100644, name: "new".into(), oid: b_new }]);
        let d_new = mk_tree(&[GitTreeEntry { mode: 0o040000, name: "sub".into(), oid: sub_new }]);
        let dest_new = mk_tree(&[GitTreeEntry { mode: 0o100644, name: "added".into(), oid: b_added }]);
        let f2d_new = mk_tree(&[GitTreeEntry { mode: 0o100644, name: "tracked".into(), oid: b_tr }]);
        let root_new = mk_tree(&[
            GitTreeEntry { mode: 0o100644, name: "conc.txt".into(), oid: b_conc_v1 },
            GitTreeEntry { mode: 0o040000, name: "d".into(), oid: d_new },
            GitTreeEntry { mode: 0o040000, name: "dest".into(), oid: dest_new },
            GitTreeEntry { mode: 0o040000, name: "f2d".into(), oid: f2d_new },
            GitTreeEntry { mode: 0o120000, name: "link1".into(), oid: b_sym },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: src_old },
        ]);

        let vfs = open_vfs(
            "r4",
            dir.join("state"),
            pool.clone(),
            tc.clone(),
            vec![LayerSpec::git("main", root_old, 1_700_000_000)],
            1_700_000_000,
        );

        // 1. Hold an open FD (nlookup = 1) on `conc.txt` (v0)
        let held_ino = vfs.lookup(ROOT_INO, "conc.txt").unwrap().ino;
        // 2. Concurrent save: write v2 on `conc.txt`, while new lower only committed v1!
        let conc_w = vfs.lookup(ROOT_INO, "conc.txt").unwrap().ino;
        vfs.write(conc_w, 0, b"v2\n").unwrap();
        // 3. Delete & recreate nested opaque dir `d/sub/new`
        let d_i = vfs.lookup(ROOT_INO, "d").unwrap().ino;
        let sub_i = vfs.lookup(d_i, "sub").unwrap().ino;
        vfs.unlink(sub_i, "a").unwrap();
        vfs.unlink(sub_i, "b").unwrap();
        vfs.rmdir(d_i, "sub").unwrap();
        vfs.unlink(d_i, "f").unwrap();
        vfs.rmdir(ROOT_INO, "d").unwrap();
        let d2 = vfs.mkdir(ROOT_INO, "d", 0o755).unwrap();
        let s2 = vfs.mkdir(d2.ino, "sub", 0o755).unwrap();
        let nf = vfs.create(s2.ino, "new", 0o644).unwrap();
        vfs.write(nf.ino, 0, b"new-in-sub\n").unwrap();
        // 4. File-to-dir replacement `f2d` with tracked + ignored child
        vfs.unlink(ROOT_INO, "f2d").unwrap();
        let f2d_d = vfs.mkdir(ROOT_INO, "f2d", 0o755).unwrap();
        let f2d_t = vfs.create(f2d_d.ino, "tracked", 0o644).unwrap();
        vfs.write(f2d_t.ino, 0, b"tracked\n").unwrap();
        let f2d_ig = vfs.create(f2d_d.ino, "ignored", 0o644).unwrap();
        vfs.write(f2d_ig.ino, 0, b"keep-ignored\n").unwrap();
        // 5. Rename `src` -> `dest`, add `dest/added`; rename lower symlink `link1` -> `link2`
        vfs.rename(ROOT_INO, "src", ROOT_INO, "dest").unwrap();
        let dest_i = vfs.lookup(ROOT_INO, "dest").unwrap().ino;
        let da = vfs.create(dest_i, "added", 0o644).unwrap();
        vfs.write(da.ino, 0, b"added\n").unwrap();
        vfs.rename(ROOT_INO, "link1", ROOT_INO, "link2").unwrap();

        vfs.switch_base_clearing_paths(
            vec![LayerSpec::git("main", root_new, 1_700_000_100)],
            Some(1_700_000_100),
            false,
            &[
                "conc.txt".into(),
                "d/f".into(),
                "d/sub/a".into(),
                "d/sub/b".into(),
                "d/sub/new".into(),
                "f2d".into(),
                "f2d/tracked".into(),
                "dest/added".into(),
            ],
        )
        .unwrap();

        // Verify ALL 6 invariants!
        assert_eq!(vfs.read(held_ino, 0, 16).unwrap(), b"v2\n", "held open FD must stay valid");
        let conc_after = vfs.lookup(ROOT_INO, "conc.txt").unwrap();
        assert_eq!(vfs.read(conc_after.ino, 0, 16).unwrap(), b"v2\n", "concurrent save v2 must not be reverted to v1");
        let d_after = vfs.lookup(ROOT_INO, "d").unwrap();
        let sub_after = vfs.lookup(d_after.ino, "sub").unwrap();
        let new_after = vfs.lookup(sub_after.ino, "new").unwrap();
        assert_eq!(vfs.read(new_after.ino, 0, 32).unwrap(), b"new-in-sub\n", "recreated nested d/sub/new must be visible");
        let f2d_after = vfs.lookup(ROOT_INO, "f2d").unwrap();
        let ig_after = vfs.lookup(f2d_after.ino, "ignored").unwrap();
        assert_eq!(vfs.read(ig_after.ino, 0, 32).unwrap(), b"keep-ignored\n", "file->dir ignored descendant must survive");
        let dest_after = vfs.lookup(ROOT_INO, "dest").unwrap();
        let lib_after = vfs.lookup(dest_after.ino, "lib.rs").unwrap();
        assert_eq!(vfs.read(lib_after.ino, 0, 32).unwrap(), b"pub fn lib() {}\n", "renamed dir sibling must survive");
        let added_after = vfs.lookup(dest_after.ino, "added").unwrap();
        assert_eq!(vfs.read(added_after.ino, 0, 32).unwrap(), b"added\n");
        let link2 = vfs.lookup(ROOT_INO, "link2").unwrap();
        assert_eq!(vfs.readlink(link2.ino).unwrap(), "target-orig", "renamed lower symlink must survive");
        vfs.unmount();

        // Remount from journal: renamed symlink AND renamed dir children MUST survive remount!
        let vfs2 =
            open_vfs("r4", dir.join("state"), pool, tc, vec![LayerSpec::git("main", root_new, 1_700_000_100)], 1_700_000_100);
        let link2_re = vfs2.lookup(ROOT_INO, "link2").unwrap();
        assert_eq!(vfs2.readlink(link2_re.ino).unwrap(), "target-orig");
        let dest_re = vfs2.lookup(ROOT_INO, "dest").unwrap();
        let lib_re = vfs2.lookup(dest_re.ino, "lib.rs").unwrap();
        assert_eq!(vfs2.read(lib_re.ino, 0, 32).unwrap(), b"pub fn lib() {}\n", "renamed dir child must survive remount");
        vfs2.unmount();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r5_inplace_switch_base_open_fd_write_ghost_free_rename_and_concurrent_unlink() {
        let dir = tmp_dir("r5-inplace");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let b_lib = pool.put_git_object(GitObjKind::Blob, b"pub fn lib() {}\n").unwrap();
        let b_util = pool.put_git_object(GitObjKind::Blob, b"pub fn util() {}\n").unwrap();
        let b_v1 = gblob(&pool, b"v1\n");
        let b_new = gblob(&pool, b"new\n");
        let t_src = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "lib.rs".into(), oid: b_lib },
                    GitTreeEntry { mode: 0o100644, name: "util.rs".into(), oid: b_util },
                ]),
            )
            .unwrap();
        let t_dest_only_lib = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "lib.rs".into(), oid: b_lib }]),
            )
            .unwrap();
        let root0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "open.txt".into(), oid: b_v1 },
                    GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src },
                ]),
            )
            .unwrap();
        let root1 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o040000, name: "dest".into(), oid: t_src },
                    GitTreeEntry { mode: 0o100644, name: "gone.txt".into(), oid: b_new },
                    GitTreeEntry { mode: 0o100644, name: "open.txt".into(), oid: b_v1 },
                ]),
            )
            .unwrap();
        let root2 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o040000, name: "dest".into(), oid: t_dest_only_lib },
                    GitTreeEntry { mode: 0o100644, name: "gone.txt".into(), oid: b_new },
                    GitTreeEntry { mode: 0o100644, name: "open.txt".into(), oid: b_v1 },
                ]),
            )
            .unwrap();

        let vfs = open_vfs(
            "r5",
            dir.join("state"),
            pool.clone(),
            tc.clone(),
            vec![LayerSpec::git("main", root0, 1_700_000_000)],
            1_700_000_000,
        );

        // 1. Open FD held across switch_base + write v2 through held FD -> must persist!
        let open_ino = vfs.lookup(ROOT_INO, "open.txt").unwrap().ino;
        vfs.write(open_ino, 0, b"v1\n").unwrap();
        // 2. Rename `src` -> `dest`
        vfs.rename(ROOT_INO, "src", ROOT_INO, "dest").unwrap();
        // 3. Create `gone.txt` then concurrently unlink it before switch_base completes!
        let g = vfs.create(ROOT_INO, "gone.txt", 0o644).unwrap();
        vfs.write(g.ino, 0, b"new\n").unwrap();
        vfs.unlink(ROOT_INO, "gone.txt").unwrap();

        vfs.switch_base_clearing_paths(
            vec![LayerSpec::git("main", root1, 1_700_000_010)],
            Some(1_700_000_010),
            false,
            &[
                "open.txt".into(),
                "src/lib.rs".into(),
                "src/util.rs".into(),
                "dest/lib.rs".into(),
                "dest/util.rs".into(),
                "gone.txt".into(),
            ],
        )
        .unwrap();

        // Write v2 through the SAME held inode after in-place demotion -> fresh lookup MUST read v2!
        vfs.write(open_ino, 0, b"v2-via-held-fd\n").unwrap();
        let open_re = vfs.lookup(ROOT_INO, "open.txt").unwrap();
        assert_eq!(vfs.read(open_re.ino, 0, 32).unwrap(), b"v2-via-held-fd\n");
        // Concurrent unlink of newly committed `gone.txt` MUST stay deleted!
        assert!(matches!(vfs.lookup(ROOT_INO, "gone.txt"), Err(VfsError::NotFound)));

        // Delete `dest/util.rs` and snap -> `dest/util.rs` MUST NOT resurrect!
        let dest_ino = vfs.lookup(ROOT_INO, "dest").unwrap().ino;
        vfs.unlink(dest_ino, "util.rs").unwrap();
        vfs.switch_base_clearing_paths(
            vec![LayerSpec::git("main", root2, 1_700_000_020)],
            Some(1_700_000_020),
            false,
            &["dest/util.rs".into()],
        )
        .unwrap();
        let dest_ino2 = vfs.lookup(ROOT_INO, "dest").unwrap().ino;
        assert!(matches!(vfs.lookup(dest_ino2, "util.rs"), Err(VfsError::NotFound)), "deleted renamed child must not resurrect");
        let lib_ino = vfs.lookup(dest_ino2, "lib.rs").unwrap().ino;
        assert_eq!(vfs.read(lib_ino, 0, 32).unwrap(), b"pub fn lib() {}\n");

        vfs.unmount();
    }

    #[test]
    fn r6_rename_edit_remount_generation_two_partial_snaps_submodule_and_flat_private() {
        let dir = tmp_dir("r6-vfs");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let b_orig = gblob(&pool, b"orig-lower\n");
        let b_a = gblob(&pool, b"a-v1\n");
        let b_b = gblob(&pool, b"b-v1\n");
        let b_a2 = gblob(&pool, b"a-v2\n");
        let b_b2 = gblob(&pool, b"b-v2\n");
        let sub_commit = pool
            .put_git_object(
                GitObjKind::Commit,
                &layr_objects::encode_git_commit(&layr_objects::GitCommitData {
                    tree: pool.put_git_object(GitObjKind::Tree, &[]).unwrap(),
                    parents: vec![],
                    author_name: "T".into(),
                    author_email: "t@e".into(),
                    timestamp: 1,
                    tz_offset: "+0000".into(),
                    message: "sub\n".into(),
                    change_id: None,
                }),
            )
            .unwrap();
        let t_vendor = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o160000, name: "submodule".into(), oid: sub_commit }]),
            )
            .unwrap();
        let t_d0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a".into(), oid: b_a },
                    GitTreeEntry { mode: 0o100644, name: "b".into(), oid: b_b },
                ]),
            )
            .unwrap();
        let t_d1 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a".into(), oid: b_a2 },
                    GitTreeEntry { mode: 0o100644, name: "b".into(), oid: b_b },
                ]),
            )
            .unwrap();
        let t_d2 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a".into(), oid: b_a2 },
                    GitTreeEntry { mode: 0o100644, name: "b".into(), oid: b_b2 },
                ]),
            )
            .unwrap();
        let root0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a.rs".into(), oid: b_orig },
                    GitTreeEntry { mode: 0o040000, name: "d".into(), oid: t_d0 },
                    GitTreeEntry { mode: 0o040000, name: "vendor".into(), oid: t_vendor },
                ]),
            )
            .unwrap();
        let root1 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a.rs".into(), oid: b_orig },
                    GitTreeEntry { mode: 0o040000, name: "d".into(), oid: t_d1 },
                    GitTreeEntry { mode: 0o040000, name: "vendor".into(), oid: t_vendor },
                ]),
            )
            .unwrap();
        let root2 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a.rs".into(), oid: b_orig },
                    GitTreeEntry { mode: 0o040000, name: "d".into(), oid: t_d2 },
                    GitTreeEntry { mode: 0o040000, name: "vendor".into(), oid: t_vendor },
                ]),
            )
            .unwrap();

        // Flat slash-key private tree `secrets/dev` (mode 0644)
        let sec_blob = pool.put_blob(b"top-secret\n").unwrap();
        let mut flat_entries = BTreeMap::new();
        flat_entries.insert(
            "secrets/dev".to_string(),
            TreeEntry {
                name: "secrets/dev".into(),
                kind: EntryKind::File,
                mode: 0o644,
                size: 11,
                mtime: 1_700_000_000,
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(sec_blob),
                symlink_target: None,
            },
        );
        let priv_tree = pool.put_blob(&Tree { entries: flat_entries }.encode().unwrap()).unwrap();

        let layers0 = vec![LayerSpec::git("main", root0, 1_700_000_000), LayerSpec::layr("private", priv_tree)];
        let layers1 = vec![LayerSpec::git("main", root1, 1_700_000_010), LayerSpec::layr("private", priv_tree)];
        let layers2 = vec![LayerSpec::git("main", root2, 1_700_000_020), LayerSpec::layr("private", priv_tree)];

        let vfs = open_vfs("r6", dir.join("state"), pool.clone(), tc.clone(), layers0.clone(), 1_700_000_000);

        // 1. Rename lower file + edit + remount BEFORE snap -> edit MUST survive!
        vfs.rename(ROOT_INO, "a.rs", ROOT_INO, "c.rs").unwrap();
        let c_ino = vfs.lookup(ROOT_INO, "c.rs").unwrap().ino;
        vfs.write(c_ino, 0, b"USER-EDIT!\n").unwrap();
        // 2. Rename dir containing Git submodule -> must succeed!
        vfs.rename(ROOT_INO, "vendor", ROOT_INO, "libs").unwrap();
        // 3. Flat private tree `secrets/dev` accessible on fresh LineVfs!
        let sec_dir = vfs.lookup(ROOT_INO, "secrets").unwrap();
        let sec_dev = vfs.lookup(sec_dir.ino, "dev").unwrap();
        assert_eq!(vfs.read(sec_dev.ino, 0, 32).unwrap(), b"top-secret\n");
        vfs.unmount();

        let vfs = open_vfs("r6", dir.join("state"), pool.clone(), tc.clone(), layers0, 1_700_000_000);
        let c_re = vfs.lookup(ROOT_INO, "c.rs").unwrap();
        assert_eq!(vfs.read(c_re.ino, 0, 32).unwrap(), b"USER-EDIT!\n", "renamed+edited file must survive remount");
        let gen_before = c_re.generation;

        // 4. Delete & recreate `d` with edited `d/a` & `d/b`, then TWO partial snaps (`d/a`, then `d/b`) + private chmod 0600!
        let d_i = vfs.lookup(ROOT_INO, "d").unwrap().ino;
        vfs.unlink(d_i, "a").unwrap();
        vfs.unlink(d_i, "b").unwrap();
        vfs.rmdir(ROOT_INO, "d").unwrap();
        let d_new = vfs.mkdir(ROOT_INO, "d", 0o755).unwrap();
        let fa = vfs.create(d_new.ino, "a", 0o644).unwrap();
        vfs.write(fa.ino, 0, b"a-v2\n").unwrap();
        let fb = vfs.create(d_new.ino, "b", 0o644).unwrap();
        vfs.write(fb.ino, 0, b"b-v2\n").unwrap();
        let sec_dir = vfs.lookup(ROOT_INO, "secrets").unwrap();
        let sec_dev = vfs.lookup(sec_dir.ino, "dev").unwrap();
        vfs.setattr(sec_dev.ino, SetAttr { mode: Some(0o600), ..Default::default() }).unwrap();

        vfs.switch_base_clearing_paths(layers1, Some(1_700_000_010), false, &["d/a".into(), "secrets/dev".into()]).unwrap();
        assert_eq!(
            vfs.getattr(c_re.ino).unwrap().generation,
            gen_before,
            "in-place switch_base must not bump live inode generation"
        );
        vfs.switch_base_clearing_paths(layers2.clone(), Some(1_700_000_020), false, &["d/b".into()]).unwrap();
        vfs.unmount();

        // Remount: BOTH `d/b` AND private mode `0600` MUST survive!
        let vfs_final = open_vfs("r6", dir.join("state"), pool, tc, layers2, 1_700_000_020);
        let d_fin = vfs_final.lookup(ROOT_INO, "d").unwrap();
        let b_fin = vfs_final.lookup(d_fin.ino, "b").unwrap();
        assert_eq!(vfs_final.read(b_fin.ino, 0, 16).unwrap(), b"b-v2\n", "d/b must survive two partial snaps and remount");
        let sec_fin = vfs_final.lookup(vfs_final.lookup(ROOT_INO, "secrets").unwrap().ino, "dev").unwrap();
        assert_eq!(sec_fin.mode & 0o777, 0o600, "private chmod 0600 must survive remount");
        vfs_final.unmount();
    }

    #[test]
    fn r7_reset_late_forget_renamed_loaded_child_onto_emptied_dir_and_symlink_checkpoint() {
        let dir = tmp_dir("r7-vfs");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let bx = gblob(&pool, b"x\n");
        let by = gblob(&pool, b"y\n");
        let bf = gblob(&pool, b"f\n");
        let bo = gblob(&pool, b"o1\n");
        let bo2 = gblob(&pool, b"o2\n");
        let bl = gblob(&pool, b"README.md");
        let t_v = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "x".into(), oid: bx },
                    GitTreeEntry { mode: 0o100644, name: "y".into(), oid: by },
                ]),
            )
            .unwrap();
        let t_a = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "f".into(), oid: bf }]))
            .unwrap();
        let t_b = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "old".into(), oid: bx }]))
            .unwrap();
        let root0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o040000, name: "a".into(), oid: t_a },
                    GitTreeEntry { mode: 0o040000, name: "b".into(), oid: t_b },
                    GitTreeEntry { mode: 0o100644, name: "other".into(), oid: bo },
                    GitTreeEntry { mode: 0o120000, name: "rlink".into(), oid: bl },
                    GitTreeEntry { mode: 0o040000, name: "vendor".into(), oid: t_v },
                ]),
            )
            .unwrap();
        let root1 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o040000, name: "a".into(), oid: t_a },
                    GitTreeEntry { mode: 0o040000, name: "b".into(), oid: t_b },
                    GitTreeEntry { mode: 0o100644, name: "other".into(), oid: bo2 },
                    GitTreeEntry { mode: 0o120000, name: "rlink".into(), oid: bl },
                    GitTreeEntry { mode: 0o040000, name: "vendor".into(), oid: t_v },
                ]),
            )
            .unwrap();
        let l0 = vec![LayerSpec::git("main", root0, 1_700_000_000)];
        let l1 = vec![LayerSpec::git("main", root1, 1_700_000_010)];

        let vfs = open_vfs("r7", dir.join("state"), pool.clone(), tc.clone(), l0.clone(), 1_700_000_000);

        // 1. Late `forget` of pre-reset inode MUST NOT unlink post-reset upper file!
        let n1 = vfs.create(ROOT_INO, "n1", 0o644).unwrap();
        vfs.write(n1.ino, 0, b"OLD").unwrap();
        vfs.switch_base_clearing_paths(l0.clone(), Some(1_700_000_001), true, &[]).unwrap();
        let n2 = vfs.create(ROOT_INO, "n2", 0o644).unwrap();
        vfs.write(n2.ino, 0, b"NEW-WORK").unwrap();
        vfs.forget(n1.ino, 1);
        vfs.unmount();
        let vfs = open_vfs("r7", dir.join("state"), pool.clone(), tc.clone(), l0.clone(), 1_700_000_001);
        let n2_re = vfs.lookup(ROOT_INO, "n2").unwrap();
        assert_eq!(vfs.read(n2_re.ino, 0, 16).unwrap(), b"NEW-WORK", "late forget must not delete post-reset file");

        // 2. Rename lower symlink + checkpoint + rollback preserves symlink!
        vfs.rename(ROOT_INO, "rlink", ROOT_INO, "my_link").unwrap();
        let cp = vfs.checkpoint("cp").unwrap();
        vfs.rollback(cp).unwrap();
        let ml = vfs.lookup(ROOT_INO, "my_link").unwrap();
        assert_eq!(vfs.readlink(ml.ino).unwrap(), "README.md");

        // 3. Rename dir + lookup child + partial snap of unrelated file preserves loaded child!
        // 4. Rename dir onto emptied lower dir + partial snap does NOT resurrect deleted entry!
        vfs.rename(ROOT_INO, "vendor", ROOT_INO, "libs").unwrap();
        let libs_i = vfs.lookup(ROOT_INO, "libs").unwrap().ino;
        let _x_loaded = vfs.lookup(libs_i, "x").unwrap();
        let b_i = vfs.lookup(ROOT_INO, "b").unwrap().ino;
        vfs.unlink(b_i, "old").unwrap();
        vfs.rename(ROOT_INO, "a", ROOT_INO, "b").unwrap();
        let other_i = vfs.lookup(ROOT_INO, "other").unwrap().ino;
        vfs.write(other_i, 0, b"o2\n").unwrap();
        vfs.switch_base_clearing_paths(l1.clone(), Some(1_700_000_010), false, &["other".into()]).unwrap();

        let libs_after = vfs.lookup(ROOT_INO, "libs").unwrap().ino;
        assert_eq!(
            vfs.read(vfs.lookup(libs_after, "x").unwrap().ino, 0, 8).unwrap(),
            b"x\n",
            "loaded child of renamed dir must survive partial snap"
        );
        assert_eq!(vfs.read(vfs.lookup(libs_after, "y").unwrap().ino, 0, 8).unwrap(), b"y\n");
        let b_after = vfs.lookup(ROOT_INO, "b").unwrap().ino;
        assert_eq!(vfs.read(vfs.lookup(b_after, "f").unwrap().ino, 0, 8).unwrap(), b"f\n");
        assert!(matches!(vfs.lookup(b_after, "old"), Err(VfsError::NotFound)), "emptied lower dir entry must not resurrect");

        vfs.unmount();
    }

    #[test]
    fn r8_neon_vfs_invariants_opaque_nested_replace_checkpoints_and_symlink_err() {
        let dir = tmp_dir("r8-vfs");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let b_same = gblob(&pool, b"same\n");
        let b_k = gblob(&pool, b"k\n");
        let b_old = gblob(&pool, b"old\n");
        let b_fresh = gblob(&pool, b"fresh\n");
        let b_ghost = gblob(&pool, b"ghost\n");
        let b_keep0 = gblob(&pool, b"keep0\n");
        let b_keep1 = gblob(&pool, b"keep1\n");
        let b_other0 = gblob(&pool, b"o0\n");
        let b_other1 = gblob(&pool, b"o1\n");
        let b_mv = gblob(&pool, b"moved-file\n");
        let b_badlink = pool.put_git_object(GitObjKind::Blob, &[0xff, 0xfe]).unwrap();
        let t_sub = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "k".into(), oid: b_k }]))
            .unwrap();
        let t_dst0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "old".into(), oid: b_old },
                    GitTreeEntry { mode: 0o100644, name: "same".into(), oid: b_same },
                    GitTreeEntry { mode: 0o040000, name: "sub".into(), oid: t_sub },
                ]),
            )
            .unwrap();
        let t_src0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "fresh".into(), oid: b_fresh },
                    GitTreeEntry { mode: 0o100644, name: "same".into(), oid: b_same },
                    GitTreeEntry { mode: 0o040000, name: "sub".into(), oid: t_sub },
                ]),
            )
            .unwrap();
        let t_dsub0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "ghost".into(), oid: b_ghost }]),
            )
            .unwrap();
        let t_d0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "keep".into(), oid: b_keep0 },
                    GitTreeEntry { mode: 0o040000, name: "sub".into(), oid: t_dsub0 },
                ]),
            )
            .unwrap();
        let t_d1 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "keep".into(), oid: b_keep1 },
                    GitTreeEntry { mode: 0o040000, name: "sub".into(), oid: t_dsub0 },
                ]),
            )
            .unwrap();
        let t_s2 = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "a".into(), oid: b_k }]))
            .unwrap();
        let root0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o120000, name: "badlink".into(), oid: b_badlink },
                    GitTreeEntry { mode: 0o040000, name: "d".into(), oid: t_d0 },
                    GitTreeEntry { mode: 0o040000, name: "dst".into(), oid: t_dst0 },
                    GitTreeEntry { mode: 0o100644, name: "mv_me".into(), oid: b_mv },
                    GitTreeEntry { mode: 0o100644, name: "other".into(), oid: b_other0 },
                    GitTreeEntry { mode: 0o040000, name: "s2".into(), oid: t_s2 },
                    GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src0 },
                ]),
            )
            .unwrap();
        let root1 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o120000, name: "badlink".into(), oid: b_badlink },
                    GitTreeEntry { mode: 0o040000, name: "d".into(), oid: t_d1 },
                    GitTreeEntry { mode: 0o040000, name: "dst".into(), oid: t_dst0 },
                    GitTreeEntry { mode: 0o100644, name: "mv_me".into(), oid: b_mv },
                    GitTreeEntry { mode: 0o100644, name: "other".into(), oid: b_other1 },
                    GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src0 },
                    GitTreeEntry { mode: 0o040000, name: "tmp".into(), oid: t_s2 },
                ]),
            )
            .unwrap();
        let l0 = vec![LayerSpec::git("main", root0, 1_700_000_000)];
        let l1 = vec![LayerSpec::git("main", root1, 1_700_000_010)];
        let vfs = open_vfs("r8", dir.join("state"), pool.clone(), tc.clone(), l0, 1_700_000_000);

        // 1. Non-UTF-8 symlink rename fails WITHOUT mutating live namespace!
        assert!(vfs.rename(ROOT_INO, "badlink", ROOT_INO, "badlink2").is_err());
        assert!(vfs.lookup(ROOT_INO, "badlink").is_ok());
        assert!(matches!(vfs.lookup(ROOT_INO, "badlink2"), Err(VfsError::NotFound)));

        // 2. Rename lower file + edit + checkpoint, then mutate further
        vfs.rename(ROOT_INO, "mv_me", ROOT_INO, "mv_dst").unwrap();
        let ed = vfs.create(ROOT_INO, "edit.txt", 0o644).unwrap();
        vfs.write(ed.ino, 0, b"v1\n").unwrap();
        let cp = vfs.checkpoint("cp1").unwrap();
        vfs.write(ed.ino, 0, b"v2\n").unwrap();

        // 3. Empty `dst` (with identical `same` & `sub/k`) and replace with `src`
        let dst_i = vfs.lookup(ROOT_INO, "dst").unwrap().ino;
        vfs.unlink(dst_i, "old").unwrap();
        vfs.unlink(dst_i, "same").unwrap();
        let dst_sub_i = vfs.lookup(dst_i, "sub").unwrap().ino;
        vfs.unlink(dst_sub_i, "k").unwrap();
        vfs.rmdir(dst_i, "sub").unwrap();
        vfs.rename(ROOT_INO, "src", ROOT_INO, "dst").unwrap();

        // 4. Nested `rm -rf d && mkdir -p d/sub` + edit `d/keep` & `d/sub/mine`
        let d_i = vfs.lookup(ROOT_INO, "d").unwrap().ino;
        vfs.unlink(d_i, "keep").unwrap();
        let dsub_i = vfs.lookup(d_i, "sub").unwrap().ino;
        vfs.unlink(dsub_i, "ghost").unwrap();
        vfs.rmdir(d_i, "sub").unwrap();
        vfs.rmdir(ROOT_INO, "d").unwrap();
        let d_new = vfs.mkdir(ROOT_INO, "d", 0o755).unwrap();
        let d_keep = vfs.create(d_new.ino, "keep", 0o644).unwrap();
        vfs.write(d_keep.ino, 0, b"keep1\n").unwrap();
        let d_sub_new = vfs.mkdir(d_new.ino, "sub", 0o755).unwrap();
        let d_mine = vfs.create(d_sub_new.ino, "mine", 0o644).unwrap();
        vfs.write(d_mine.ino, 0, b"mine\n").unwrap();

        // 5. Dirty-then-deleted `tmp/a`, then lazy `mv s2 tmp` (never looking up `tmp/a`), then snap `tmp/a`!
        let tmp_i = vfs.mkdir(ROOT_INO, "tmp", 0o755).unwrap();
        let _ta = vfs.create(tmp_i.ino, "a", 0o644).unwrap();
        vfs.unlink(tmp_i.ino, "a").unwrap();
        vfs.rmdir(ROOT_INO, "tmp").unwrap();
        vfs.rename(ROOT_INO, "s2", ROOT_INO, "tmp").unwrap();

        // Partial snap clearing `other`, `d/keep`, `tmp/a` (and `s2/a`)
        let o_i = vfs.lookup(ROOT_INO, "other").unwrap().ino;
        vfs.write(o_i, 0, b"o1\n").unwrap();
        vfs.switch_base_clearing_paths(
            l1.clone(),
            Some(1_700_000_010),
            false,
            &["other".into(), "d/keep".into(), "tmp/a".into(), "s2/a".into()],
        )
        .unwrap();
        vfs.unmount();

        // Remount and verify ALL invariants!
        let vfs = open_vfs("r8", dir.join("state"), pool, tc, l1, 1_700_000_010);
        let dst_r = vfs.lookup(ROOT_INO, "dst").unwrap().ino;
        assert_eq!(vfs.read(vfs.lookup(dst_r, "same").unwrap().ino, 0, 16).unwrap(), b"same\n");
        assert_eq!(vfs.read(vfs.lookup(dst_r, "fresh").unwrap().ino, 0, 16).unwrap(), b"fresh\n");
        assert!(matches!(vfs.lookup(dst_r, "old"), Err(VfsError::NotFound)));
        let dst_sub_r = vfs.lookup(dst_r, "sub").unwrap().ino;
        assert_eq!(vfs.read(vfs.lookup(dst_sub_r, "k").unwrap().ino, 0, 16).unwrap(), b"k\n");

        let d_r = vfs.lookup(ROOT_INO, "d").unwrap().ino;
        assert_eq!(vfs.read(vfs.lookup(d_r, "keep").unwrap().ino, 0, 16).unwrap(), b"keep1\n");
        let d_sub_r = vfs.lookup(d_r, "sub").unwrap().ino;
        assert_eq!(vfs.read(vfs.lookup(d_sub_r, "mine").unwrap().ino, 0, 16).unwrap(), b"mine\n");
        assert!(matches!(vfs.lookup(d_sub_r, "ghost"), Err(VfsError::NotFound)), "nested recreated dir must not resurrect ghost");

        let tmp_r = vfs.lookup(ROOT_INO, "tmp").unwrap().ino;
        assert_eq!(
            vfs.read(vfs.lookup(tmp_r, "a").unwrap().ino, 0, 16).unwrap(),
            b"k\n",
            "lazy renamed tmp/a must not be falsely whited out"
        );

        // Pre-snap live checkpoint expires on base switch while active overlay files (`edit.txt`, `mv_dst`) survive!
        assert!(vfs.rollback(cp).is_err(), "pre-snap live checkpoint must expire on base switch");
        assert_eq!(vfs.read(vfs.lookup(ROOT_INO, "mv_dst").unwrap().ino, 0, 16).unwrap(), b"moved-file\n");

        vfs.unmount();
    }

    #[test]
    fn r9_checkpoint_no_recopy_leak_renamed_child_in_renamed_dir_and_missing_blob_err() {
        let dir = tmp_dir("r9-vfs");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let mut crate_entries = Vec::new();
        for i in 0..20 {
            let b = pool.put_git_object(GitObjKind::Blob, format!("file-{i}\n").as_bytes()).unwrap();
            crate_entries.push(GitTreeEntry { mode: 0o100644, name: format!("f{i:02}.rs"), oid: b });
        }
        let b_a = gblob(&pool, b"hello-a\n");
        let b_o0 = gblob(&pool, b"o0\n");
        let b_o1 = gblob(&pool, b"o1\n");
        let b_o2 = gblob(&pool, b"o2\n");
        let b_o3 = gblob(&pool, b"o3\n");
        let b_new = gblob(&pool, b"new\n");
        let t_crates0 = pool.put_git_object(GitObjKind::Tree, &encode_git_tree(&crate_entries)).unwrap();
        let mut crate_entries1 = crate_entries.clone();
        crate_entries1.push(GitTreeEntry { mode: 0o100644, name: "znew.rs".into(), oid: b_new });
        let t_crates1 = pool.put_git_object(GitObjKind::Tree, &encode_git_tree(&crate_entries1)).unwrap();
        let t_src = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "a".into(), oid: b_a }]))
            .unwrap();
        let mk_root = |tc_oid, other_oid| {
            pool.put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o040000, name: "crates".into(), oid: tc_oid },
                    GitTreeEntry { mode: 0o100644, name: "other".into(), oid: other_oid },
                    GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src },
                ]),
            )
            .unwrap()
        };
        let r0 = mk_root(t_crates0, b_o0);
        let r1 = mk_root(t_crates1, b_o0);
        let r2 = mk_root(t_crates1, b_o1);
        let r3 = mk_root(t_crates1, b_o2);
        let r4 = mk_root(t_crates1, b_o3);
        let state = dir.join("state");
        let count_upper_files = |ep_root: &std::path::Path| -> usize {
            let mut n = 0;
            if let Ok(rd) = std::fs::read_dir(ep_root) {
                for e in rd.flatten() {
                    if let Ok(rd2) = std::fs::read_dir(e.path().join("files")) {
                        n += rd2.count();
                    }
                }
            }
            n
        };

        let vfs = open_vfs("r9", state.clone(), pool.clone(), tc.clone(), vec![LayerSpec::git("main", r0, 100)], 100);
        // 1. Edit 1 file in `crates/` + `mv src/a src/b && mv src dst`, then checkpoint!
        let crates_i = vfs.lookup(ROOT_INO, "crates").unwrap().ino;
        let zn = vfs.create(crates_i, "znew.rs", 0o644).unwrap();
        vfs.write(zn.ino, 0, b"new\n").unwrap();
        let src_i = vfs.lookup(ROOT_INO, "src").unwrap().ino;
        vfs.rename(src_i, "a", src_i, "b").unwrap();
        vfs.rename(ROOT_INO, "src", ROOT_INO, "dst").unwrap();
        let cp = vfs.checkpoint("cp").unwrap();

        // 2. Partial snap expires pre-snap rollback checkpoints without deleting active overlay
        //    files or copying untouched `crates/` files, and repeated snaps never allocate extra copies!
        vfs.switch_base_clearing_paths(vec![LayerSpec::git("main", r1, 101)], Some(101), false, &["crates/znew.rs".into()])
            .unwrap();
        assert!(vfs.rollback(cp).is_err(), "live checkpoints expire on base switch");
        let after_snap1 = count_upper_files(&state.join("epochs"));
        assert!(after_snap1 <= 4, "non-relocated crates/ must NOT be copied up (got {after_snap1} upper files)");
        let mut after_snap2 = 0usize;
        for (idx, (root_n, bytes)) in [(r2, b"o1\n"), (r3, b"o2\n"), (r4, b"o3\n")].into_iter().enumerate() {
            let oi = vfs.lookup(ROOT_INO, "other").unwrap().ino;
            vfs.write(oi, 0, bytes).unwrap();
            vfs.switch_base_clearing_paths(vec![LayerSpec::git("main", root_n, 102)], Some(102), false, &["other".into()])
                .unwrap();
            if idx == 0 {
                after_snap2 = count_upper_files(&state.join("epochs"));
            }
        }
        let after_snap4 = count_upper_files(&state.join("epochs"));
        assert_eq!(after_snap4, after_snap2, "repeated snaps must NOT allocate extra copies");

        // 3. Active overlay `dst/b` survives partial snaps and subsequent checkpoint/edit/remount/rollback!
        let dst_i = vfs.lookup(ROOT_INO, "dst").unwrap().ino;
        let b_i = vfs.lookup(dst_i, "b").unwrap().ino;
        assert_eq!(vfs.read(b_i, 0, 16).unwrap(), b"hello-a\n");
        vfs.unmount();

        // 3b. Regression test: checkpoint -> edit A & B -> snap B -> remount -> checkpoint -> edit/unlink A -> rollback!
        let st_remount = dir.join("state_remount");
        let vfs_rm = open_vfs("rm", st_remount.clone(), pool.clone(), tc.clone(), vec![LayerSpec::git("main", r0, 100)], 100);
        let cp_pre = vfs_rm.checkpoint("pre").unwrap();
        let src_rm = vfs_rm.lookup(ROOT_INO, "src").unwrap().ino;
        let a_rm = vfs_rm.lookup(src_rm, "a").unwrap().ino;
        vfs_rm.write(a_rm, 0, b"edited-a1\n").unwrap();
        let o_rm = vfs_rm.lookup(ROOT_INO, "other").unwrap().ino;
        vfs_rm.write(o_rm, 0, b"o1\n").unwrap();
        vfs_rm.switch_base_clearing_paths(vec![LayerSpec::git("main", r2, 101)], Some(101), false, &["other".into()]).unwrap();
        assert!(vfs_rm.rollback(cp_pre).is_err());
        vfs_rm.unmount();
        let vfs_rm2 = open_vfs("rm", st_remount, pool.clone(), tc.clone(), vec![LayerSpec::git("main", r2, 101)], 101);
        let cp_post = vfs_rm2.checkpoint("post-remount").unwrap();
        let src_rm2 = vfs_rm2.lookup(ROOT_INO, "src").unwrap().ino;
        let a_rm2 = vfs_rm2.lookup(src_rm2, "a").unwrap().ino;
        vfs_rm2.write(a_rm2, 0, b"edited-a2\n").unwrap();
        vfs_rm2.rollback(cp_post).unwrap();
        let src_rm3 = vfs_rm2.lookup(ROOT_INO, "src").unwrap().ino;
        let a_rm3 = vfs_rm2.lookup(src_rm3, "a").unwrap().ino;
        assert_eq!(vfs_rm2.read(a_rm3, 0, 16).unwrap(), b"edited-a1\n");
        assert_eq!(vfs_rm2.read(vfs_rm2.lookup(ROOT_INO, "other").unwrap().ino, 0, 16).unwrap(), b"o1\n");
        vfs_rm2.unlink(src_rm3, "a").unwrap();
        vfs_rm2.forget(a_rm3, 1);
        vfs_rm2.rollback(cp_post).unwrap();
        let src_rm4 = vfs_rm2.lookup(ROOT_INO, "src").unwrap().ino;
        assert_eq!(vfs_rm2.read(vfs_rm2.lookup(src_rm4, "a").unwrap().ino, 0, 16).unwrap(), b"edited-a1\n");
        vfs_rm2.unmount();

        // 4. Temporarily missing child blob in renamed dir MUST fail switch_base without hiding child!
        let missing_oid = layr_objects::GitOid::from_hex("1111111111111111111111111111111111111111").unwrap();
        let t_miss = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "miss".into(), oid: missing_oid }]),
            )
            .unwrap();
        let rm0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o040000, name: "m".into(), oid: t_miss },
                    GitTreeEntry { mode: 0o100644, name: "other".into(), oid: b_o0 },
                ]),
            )
            .unwrap();
        let rm1 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o040000, name: "m".into(), oid: t_miss },
                    GitTreeEntry { mode: 0o100644, name: "other".into(), oid: b_o1 },
                ]),
            )
            .unwrap();
        let vfs2 = open_vfs("r9m", dir.join("state2"), pool.clone(), tc.clone(), vec![LayerSpec::git("main", rm0, 100)], 100);
        vfs2.rename(ROOT_INO, "m", ROOT_INO, "m2").unwrap();
        let oi = vfs2.lookup(ROOT_INO, "other").unwrap().ino;
        vfs2.write(oi, 0, b"o1\n").unwrap();
        assert!(
            vfs2.switch_base_clearing_paths(vec![LayerSpec::git("main", rm1, 101)], Some(101), false, &["other".into()]).is_err()
        );
        // Failed partial snap MUST leave `other`'s upper edit and mount completely intact!
        assert_eq!(vfs2.read(vfs2.lookup(ROOT_INO, "other").unwrap().ino, 0, 8).unwrap(), b"o1\n");
        vfs2.unmount();

        // 5. Round 10: `mv dst parked; mv src/a src/b; mv src dst` (where `src/a == old dst/b`) + checkpoint + rollback preserves `dst/b`!
        let t_same_a = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "a".into(), oid: b_a }]))
            .unwrap();
        let t_same_b = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "b".into(), oid: b_a }]))
            .unwrap();
        let r10 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o040000, name: "dst".into(), oid: t_same_b },
                    GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_same_a },
                ]),
            )
            .unwrap();
        let vfs3 = open_vfs("r10", dir.join("state3"), pool, tc, vec![LayerSpec::git("main", r10, 100)], 100);
        vfs3.rename(ROOT_INO, "dst", ROOT_INO, "parked").unwrap();
        let s3 = vfs3.lookup(ROOT_INO, "src").unwrap().ino;
        vfs3.rename(s3, "a", s3, "b").unwrap();
        vfs3.rename(ROOT_INO, "src", ROOT_INO, "dst").unwrap();
        let cp3 = vfs3.checkpoint("cp3").unwrap();
        vfs3.rollback(cp3).unwrap();
        let d3 = vfs3.lookup(ROOT_INO, "dst").unwrap().ino;
        assert_eq!(vfs3.read(vfs3.lookup(d3, "b").unwrap().ino, 0, 16).unwrap(), b"hello-a\n");
        vfs3.unmount();
    }

    #[test]
    fn r11_checkpoint_moved_into_new_dir_chmod_and_missing_tree_preflight() {
        let dir = tmp_dir("r11-vfs");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let b_a = gblob(&pool, b"hello-a\n");
        let b_gone = gblob(&pool, b"gone\n");
        let b_a2 = gblob(&pool, b"hello-a2\n");
        let t_src = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "tool".into(), oid: b_a }]))
            .unwrap();
        let t_same = pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "x".into(), oid: b_a }]))
            .unwrap();
        let root0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a".into(), oid: b_a },
                    GitTreeEntry { mode: 0o040000, name: "e".into(), oid: t_same },
                    GitTreeEntry { mode: 0o040000, name: "g".into(), oid: t_same },
                    GitTreeEntry { mode: 0o100644, name: "gone".into(), oid: b_gone },
                    GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src },
                ]),
            )
            .unwrap();
        let vfs = open_vfs("r11", dir.join("st"), pool.clone(), tc.clone(), vec![LayerSpec::git("main", root0, 100)], 100);

        // 1. `mkdir tmp; mv a tmp/a; mv tmp out` + same-tree `mv g parked; mv e/x e/y; mv e g`
        //    + `chmod +x src/tool; mv src dst` -> checkpoint + rollback preserves ALL THREE!
        let tmp_i = vfs.mkdir(ROOT_INO, "tmp", 0o755).unwrap().ino;
        vfs.rename(ROOT_INO, "a", tmp_i, "a").unwrap();
        vfs.rename(ROOT_INO, "tmp", ROOT_INO, "out").unwrap();

        vfs.rename(ROOT_INO, "g", ROOT_INO, "parked").unwrap();
        let e_i = vfs.lookup(ROOT_INO, "e").unwrap().ino;
        vfs.rename(e_i, "x", e_i, "y").unwrap();
        vfs.rename(ROOT_INO, "e", ROOT_INO, "g").unwrap();

        let src_i = vfs.lookup(ROOT_INO, "src").unwrap().ino;
        let tool_i = vfs.lookup(src_i, "tool").unwrap().ino;
        vfs.setattr(tool_i, SetAttr { mode: Some(0o755), ..Default::default() }).unwrap();
        vfs.rename(ROOT_INO, "src", ROOT_INO, "dst").unwrap();

        let cp = vfs.checkpoint("cp").unwrap();
        vfs.rollback(cp).unwrap();

        let out_i = vfs.lookup(ROOT_INO, "out").unwrap().ino;
        assert_eq!(vfs.read(vfs.lookup(out_i, "a").unwrap().ino, 0, 16).unwrap(), b"hello-a\n");
        let g_i = vfs.lookup(ROOT_INO, "g").unwrap().ino;
        assert_eq!(vfs.read(vfs.lookup(g_i, "y").unwrap().ino, 0, 16).unwrap(), b"hello-a\n");
        let dst_i = vfs.lookup(ROOT_INO, "dst").unwrap().ino;
        let tool_attr = vfs.lookup(dst_i, "tool").unwrap();
        assert_eq!(tool_attr.mode & 0o777, 0o755, "chmod +x in renamed dir must survive checkpoint rollback");
        vfs.unmount();

        // 2. Missing incoming tree at renamed-dir destination `z` MUST fail partial snap BEFORE
        //    clearing `gone` or dropping `a`!
        let missing_tree = layr_objects::GitOid::from_hex("2222222222222222222222222222222222222222").unwrap();
        let root_miss_z = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a".into(), oid: b_a2 },
                    GitTreeEntry { mode: 0o100644, name: "gone".into(), oid: b_gone },
                    GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src },
                    GitTreeEntry { mode: 0o040000, name: "z".into(), oid: missing_tree },
                ]),
            )
            .unwrap();
        let vfs2 = open_vfs("r11b", dir.join("st2"), pool.clone(), tc.clone(), vec![LayerSpec::git("main", root0, 100)], 100);
        let a_i = vfs2.lookup(ROOT_INO, "a").unwrap().ino;
        vfs2.write(a_i, 0, b"hello-a2\n").unwrap();
        vfs2.unlink(ROOT_INO, "gone").unwrap();
        vfs2.rename(ROOT_INO, "src", ROOT_INO, "z").unwrap();
        assert!(
            vfs2.switch_base_clearing_paths(
                vec![LayerSpec::git("main", root_miss_z, 101)],
                Some(101),
                false,
                &["a".into(), "gone".into(), "z/tool".into()],
            )
            .is_err()
        );
        assert!(
            matches!(vfs2.lookup(ROOT_INO, "gone"), Err(VfsError::NotFound)),
            "failed partial snap must NOT resurrect deleted file"
        );
        assert_eq!(vfs2.read(vfs2.lookup(ROOT_INO, "a").unwrap().ino, 0, 16).unwrap(), b"hello-a2\n");
        vfs2.unmount();

        // 3. Round 12: nested identical-tree dir inside relocated parent (`a/sub` == `b/sub`,
        //    `mv b park; edit a/sub/edit; mv a b; checkpoint; mv b c; rollback`) preserves `b/sub/sibling`,
        //    AND `chmod 600` in renamed dir does NOT widen to `0644`, AND withheld incoming tree does NOT drop whiteout!
        let b_ed = gblob(&pool, b"edit0\n");
        let b_sib = gblob(&pool, b"sibling\n");
        let b_oa = gblob(&pool, b"only-a\n");
        let t_sub = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "edit".into(), oid: b_ed },
                    GitTreeEntry { mode: 0o100644, name: "sibling".into(), oid: b_sib },
                ]),
            )
            .unwrap();
        let t_a = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "only_a".into(), oid: b_oa },
                    GitTreeEntry { mode: 0o040000, name: "sub".into(), oid: t_sub },
                ]),
            )
            .unwrap();
        let t_b = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o040000, name: "sub".into(), oid: t_sub }]),
            )
            .unwrap();
        let r12_0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o040000, name: "a".into(), oid: t_a },
                    GitTreeEntry { mode: 0o040000, name: "b".into(), oid: t_b },
                    GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src },
                ]),
            )
            .unwrap();
        let tc4 = Arc::new(TreeCache::new());
        let vfs4 = open_vfs("r12", dir.join("st4"), pool.clone(), tc4, vec![LayerSpec::git("main", r12_0, 100)], 100);
        vfs4.rename(ROOT_INO, "b", ROOT_INO, "park").unwrap();
        let a_d = vfs4.lookup(ROOT_INO, "a").unwrap().ino;
        let asub = vfs4.lookup(a_d, "sub").unwrap().ino;
        let aed = vfs4.lookup(asub, "edit").unwrap().ino;
        vfs4.write(aed, 0, b"edit1\n").unwrap();
        vfs4.rename(ROOT_INO, "a", ROOT_INO, "b").unwrap();
        let src4 = vfs4.lookup(ROOT_INO, "src").unwrap().ino;
        let t4 = vfs4.lookup(src4, "tool").unwrap().ino;
        vfs4.setattr(t4, SetAttr { mode: Some(0o600), ..Default::default() }).unwrap();
        vfs4.rename(ROOT_INO, "src", ROOT_INO, "dst").unwrap();
        let cp4 = vfs4.checkpoint("cp4").unwrap();
        vfs4.rename(ROOT_INO, "b", ROOT_INO, "c").unwrap();
        vfs4.rollback(cp4).unwrap();
        let b4 = vfs4.lookup(ROOT_INO, "b").unwrap().ino;
        let bsub4 = vfs4.lookup(b4, "sub").unwrap().ino;
        assert_eq!(vfs4.read(vfs4.lookup(bsub4, "sibling").unwrap().ino, 0, 16).unwrap(), b"sibling\n");
        let dst4 = vfs4.lookup(ROOT_INO, "dst").unwrap().ino;
        assert_eq!(vfs4.lookup(dst4, "tool").unwrap().mode & 0o777, 0o600, "0600 mode must not widen on rollback");
        // Withheld incoming tree for whiteout path fails closed without dropping whiteout!
        vfs4.unlink(bsub4, "sibling").unwrap();
        let r12_miss = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o040000, name: "b".into(), oid: missing_tree }]),
            )
            .unwrap();
        assert!(
            vfs4.switch_base_clearing_paths(
                vec![LayerSpec::git("main", r12_miss, 102)],
                Some(102),
                false,
                &["b/sub/sibling".into()]
            )
            .is_err()
        );
        assert!(matches!(vfs4.lookup(bsub4, "sibling"), Err(VfsError::NotFound)), "whiteout must survive failed partial snap");
        vfs4.unmount();

        // 4. Round 13: `chmod 700 a/sub; mv a b; checkpoint; rollback` preserves 0700 on identical-tree dir!
        let r13_0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o040000, name: "a".into(), oid: t_b },
                    GitTreeEntry { mode: 0o040000, name: "b".into(), oid: t_b },
                    GitTreeEntry { mode: 0o100644, name: "tracked".into(), oid: b_a },
                ]),
            )
            .unwrap();
        let tc5 = Arc::new(TreeCache::new());
        let vfs5 = open_vfs("r13", dir.join("st5"), pool.clone(), tc5, vec![LayerSpec::git("main", r13_0, 100)], 100);
        vfs5.rename(ROOT_INO, "b", ROOT_INO, "park").unwrap();
        let a5 = vfs5.lookup(ROOT_INO, "a").unwrap().ino;
        let asub5 = vfs5.lookup(a5, "sub").unwrap().ino;
        vfs5.setattr(asub5, SetAttr { mode: Some(0o700), ..Default::default() }).unwrap();
        vfs5.rename(ROOT_INO, "a", ROOT_INO, "b").unwrap();
        let cp_dirmode = vfs5.checkpoint("dirmode").unwrap();
        vfs5.rollback(cp_dirmode).unwrap();
        let b5 = vfs5.lookup(ROOT_INO, "b").unwrap().ino;
        assert_eq!(
            vfs5.lookup(b5, "sub").unwrap().mode & 0o777,
            0o700,
            "renamed identical-tree dir mode 0700 must survive rollback"
        );
        vfs5.unmount();

        // 5. Round 15: `dirty_paths()` must be empty after full snap while fsmonitor token 0 stays non-empty!
        let b_da = gblob(&pool, b"alpha");
        let b_db = gblob(&pool, b"beta");
        let b_dc = gblob(&pool, b"gamma");
        let t_r15_d = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a".into(), oid: b_da },
                    GitTreeEntry { mode: 0o100644, name: "b".into(), oid: b_db },
                    GitTreeEntry { mode: 0o100644, name: "c".into(), oid: b_dc },
                ]),
            )
            .unwrap();
        let r15_0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o040000, name: "d".into(), oid: t_r15_d }]),
            )
            .unwrap();
        let r15_empty = pool.put_git_object(GitObjKind::Tree, &encode_git_tree(&[])).unwrap();
        let tc7 = Arc::new(TreeCache::new());
        let st7 = dir.join("st7");
        let vfs7 = open_vfs("r15", &st7, pool.clone(), tc7, vec![LayerSpec::git("main", r15_0, 100)], 100);
        let d7 = vfs7.lookup(ROOT_INO, "d").unwrap().ino;
        vfs7.unlink(d7, "a").unwrap();
        vfs7.unlink(d7, "b").unwrap();
        vfs7.unlink(d7, "c").unwrap();
        vfs7.rmdir(ROOT_INO, "d").unwrap();
        vfs7.switch_base_clearing_paths(
            vec![LayerSpec::git("main", r15_empty, 101)],
            Some(101),
            false,
            &["d/a".into(), "d/b".into(), "d/c".into()],
        )
        .unwrap();
        assert!(vfs7.dirty_paths().is_empty(), "dirty_paths must be empty after committing all changes");
        assert!(!vfs7.fsmonitor_query_v2("0").1.is_empty(), "fsmonitor token 0 stays non-empty while dirty_paths is empty");
        vfs7.unmount();

        // 6. Round 22 (Opus #2 P2-2): moving an unmodified lower file into a directory and then
        //    renaming that directory (`mv config.env src/util/.env && mv src lib`) MUST preserve
        //    `lib/util/.env` across a snap that commits `lib/util/{a,b}`!
        let b_env = gblob(&pool, b"SECRET=1\n");
        let t_util = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a".into(), oid: b_da },
                    GitTreeEntry { mode: 0o100644, name: "b".into(), oid: b_db },
                ]),
            )
            .unwrap();
        let t_src_u = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o040000, name: "util".into(), oid: t_util }]),
            )
            .unwrap();
        let r22_0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "config.env".into(), oid: b_env },
                    GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src_u },
                ]),
            )
            .unwrap();
        let r22_1 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o040000, name: "lib".into(), oid: t_src_u }]),
            )
            .unwrap();
        let vfs22 =
            open_vfs("r22", dir.join("st22"), pool, Arc::new(TreeCache::new()), vec![LayerSpec::git("main", r22_0, 100)], 100);
        let src22 = vfs22.lookup(ROOT_INO, "src").unwrap().ino;
        let util22 = vfs22.lookup(src22, "util").unwrap().ino;
        vfs22.rename(ROOT_INO, "config.env", util22, ".env").unwrap();
        vfs22.rename(ROOT_INO, "src", ROOT_INO, "lib").unwrap();
        vfs22
            .switch_base_clearing_paths(
                vec![LayerSpec::git("main", r22_1, 101)],
                Some(101),
                false,
                &["config.env".into(), "src/util/a".into(), "src/util/b".into(), "lib/util/a".into(), "lib/util/b".into()],
            )
            .unwrap();
        let lib22 = vfs22.lookup(ROOT_INO, "lib").unwrap().ino;
        let lutil22 = vfs22.lookup(lib22, "util").unwrap().ino;
        let env22 = vfs22.lookup(lutil22, ".env").unwrap().ino;
        assert_eq!(
            vfs22.read(env22, 0, 32).unwrap(),
            b"SECRET=1\n",
            "uncommitted moved lower file inside renamed dir must survive snap"
        );
        vfs22.unmount();
    }

    #[test]
    fn set_mtime_does_not_pollute_dirty_paths_or_send_dirty_events() {
        let dir = tmp_dir("mtime-overlap");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);
        let tc = Arc::new(TreeCache::new());
        let reg = Arc::new(OverlapRegistry::new());
        reg.set_dirty_listener(Some(Arc::new(|_, _, _| {})));
        let layers = vec![LayerSpec::git("main", main_root, 1_700_000_000)];

        let open = |name: &str, state: PathBuf| {
            let mut cfg = LineConfig::new(name, state, pool.clone(), tc.clone(), layers.clone(), 1_700_000_000);
            cfg.overlap_registry = Some(reg.clone());
            LineVfs::open(cfg).unwrap()
        };

        let a = open("line-a", dir.join("state-a"));
        let b = open("line-b", dir.join("state-b"));

        // Cache RestoreBatch clamping/bumping mtimes on untouched lower files must notify
        // fsmonitor without marking them dirty or triggering false overlap alerts.
        let tok_before = b.fsmonitor_query_v2("0").0;
        let b_readme = b.lookup(ROOT_INO, "README.md").unwrap();
        let updated =
            b.setattr(b_readme.ino, SetAttr { mtime: Some(1_699_999_900), mtime_nsec: Some(0), ..Default::default() }).unwrap();
        assert_eq!(updated.mtime, 1_699_999_900);
        assert!(b.dirty_paths().is_empty(), "SetMtime must not mark lower file dirty");
        assert_eq!(reg.dirty_seq(), 0, "SetMtime must not send a dirty event");
        assert_ne!(b.fsmonitor_query_v2(&tok_before).0, tok_before, "fsmonitor must still see stat update");

        // Line A makes a real edit to README.md: line B must NOT appear in overlaps.
        let a_readme = a.lookup(ROOT_INO, "README.md").unwrap();
        a.write(a_readme.ino, 0, b"real edit\n").unwrap();
        assert!(reg.dirty_seq() > 0);
        assert!(!b.who_else_snapshot("README.md").unwrap().1, "clean sibling with SetMtime must not overlap");

        // Replaying the journal on remount must keep line B clean while preserving explicit mtime.
        b.unmount();
        let b_reopened = open("line-b", dir.join("state-b"));
        let b_readme2 = b_reopened.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!(b_readme2.mtime, 1_699_999_900);
        assert!(b_reopened.dirty_paths().is_empty(), "replayed SetMtime must not mark file dirty");

        // Journal compaction via base switch + remount must NOT emit a spurious Chmod and
        // resurrect false overlaps for mtime-only lower entries, while still preserving explicit
        // special permission bits (e.g. setgid 0o2755) on lower directories.
        let src_dir = b_reopened.lookup(ROOT_INO, "src").unwrap();
        b_reopened.setattr(src_dir.ino, SetAttr { mode: Some(0o2755), ..Default::default() }).unwrap();
        b_reopened.switch_base_clearing_paths(layers.clone(), Some(1_700_000_000), false, &[]).unwrap();
        assert!(
            !b_reopened.dirty_paths().iter().any(|p| p == "README.md"),
            "base switch compaction must keep mtime-only file clean"
        );
        b_reopened.unmount();
        let b_compacted = open("line-b", dir.join("state-b"));
        let b_readme3 = b_compacted.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!(b_readme3.mtime, 1_699_999_900);
        assert!(
            !b_compacted.dirty_paths().iter().any(|p| p == "README.md"),
            "replayed compacted SetMtime must not mark file dirty"
        );
        assert!(!b_compacted.who_else_snapshot("README.md").unwrap().1);
        let src_after = b_compacted.lookup(ROOT_INO, "src").unwrap();
        assert_eq!(src_after.mode & 0o7777, 0o2755, "compaction must preserve special dir permission bits");

        // Real edit on line B still registers overlap immediately.
        b_compacted.write(b_readme3.ino, 0, b"other edit\n").unwrap();
        assert!(b_compacted.who_else_snapshot("README.md").unwrap().1);
        a.unmount();
        b_compacted.unmount();
    }

    /// A rollback and a compaction keep the exact time of the root and of a lower symlink.
    #[test]
    fn rollback_and_compaction_keep_exact_root_and_lower_symlink_times() {
        let dir = tmp_dir("exact-times");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let link = GitTreeEntry { mode: 0o120000, name: "l".into(), oid: gblob(&pool, b"target") };
        let tree = pool.put_git_object(GitObjKind::Tree, &encode_git_tree(&[link])).unwrap();
        let layers = vec![LayerSpec::git("main", tree, 1_700_000_000)];
        let vfs = open_vfs("x", dir.join("state"), pool.clone(), tc.clone(), layers.clone(), 1_700_000_000);
        let l = vfs.lookup(ROOT_INO, "l").unwrap().ino;
        let set = |vfs: &LineVfs, ino, (mtime, nsec)| {
            vfs.setattr(ino, SetAttr { mtime: Some(mtime), mtime_nsec: Some(nsec), ..Default::default() }).unwrap();
        };
        let times = |vfs: &LineVfs| {
            let (root, l) = (vfs.getattr(ROOT_INO).unwrap(), vfs.lookup(ROOT_INO, "l").unwrap());
            ((root.mtime, root.mtime_nsec), (l.kind, l.mtime, l.mtime_nsec, vfs.readlink(l.ino).unwrap()))
        };
        set(&vfs, ROOT_INO, (1_600_000_000, 123));
        set(&vfs, l, (1_500_000_000, 7));
        let expected = times(&vfs);
        assert_eq!(expected, ((1_600_000_000, 123), (FileType::Symlink, 1_500_000_000, 7, "target".into())));
        let cp = vfs.checkpoint("a").unwrap();
        set(&vfs, ROOT_INO, (1_600_000_001, 456));
        set(&vfs, vfs.lookup(ROOT_INO, "l").unwrap().ino, (1_500_000_001, 8));
        vfs.rollback(cp).unwrap();
        assert_eq!(times(&vfs), expected, "rollback");
        // An in-place base switch compacts the journal; replay then reads only the compacted ops.
        vfs.switch_base(layers.clone(), None, false).unwrap();
        vfs.unmount();
        drop(vfs);
        let vfs = open_vfs("x", dir.join("state"), pool, tc, layers, 1_700_000_000);
        assert_eq!(times(&vfs), expected, "compaction and replay");
        vfs.unmount();
    }

    /// Installing, retargeting and removing a managed link change its parent's entries, as do the
    /// directories it creates, so the parent's `mtime` moves, and a reopen replays these exact
    /// times (`rev5af1/managed.rs`). Installing the same link again, as each mount does, and replay
    /// change nothing.
    #[test]
    fn managed_links_move_and_replay_their_parent_times() {
        let dir = tmp_dir("managed-times");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let open = || open_vfs("x", dir.join("state"), pool.clone(), tc.clone(), vec![], 1_700_000_000);
        let mt = |vfs: &LineVfs, rel: &str| {
            let a = if rel.is_empty() { vfs.getattr(ROOT_INO) } else { vfs.lookup(ROOT_INO, rel) }.unwrap();
            (a.mtime, a.mtime_nsec)
        };
        let vfs = open();
        let mut last = mt(&vfs, "");
        let mut moves = |vfs: &LineVfs, what: &str, op: &dyn Fn(&LineVfs)| {
            op(vfs);
            let now = mt(vfs, "");
            assert!(now > last, "{what} must move the root mtime");
            last = now;
        };
        moves(&vfs, "install", &|v| {
            v.set_managed_link("out", "somewhere").unwrap();
        });
        moves(&vfs, "retarget", &|v| {
            v.set_managed_link("out", "somewhere-else").unwrap();
        });
        let same = mt(&vfs, "");
        vfs.set_managed_link("out", "somewhere-else").unwrap();
        assert_eq!(mt(&vfs, ""), same, "the same link again");
        moves(&vfs, "remove", &|v| v.remove_managed_link("out").unwrap());
        moves(&vfs, "install in a new directory", &|v| {
            v.set_managed_link("build/out", "somewhere").unwrap();
        });
        assert_eq!(mt(&vfs, "build"), mt(&vfs, ""), "the new directory and its parent share the change");
        vfs.set_managed_link("test", "somewhere").unwrap();
        moves(&vfs, "POSIX unlink", &|v| v.unlink(ROOT_INO, "test").unwrap());
        let expected = (mt(&vfs, ""), mt(&vfs, "build"));
        vfs.unmount();
        drop(vfs);
        let vfs = open();
        assert_eq!((mt(&vfs, ""), mt(&vfs, "build")), expected, "reopen replays the exact times");
        vfs.set_managed_link("build/out", "somewhere").unwrap();
        assert_eq!((mt(&vfs, ""), mt(&vfs, "build")), expected, "a mount installs the same link again");
        vfs.unmount();
    }

    /// A journal append that fails partway (`rev5af1/torn.rs`) must not leave a torn frame: replay
    /// stops at one, and every later acknowledged operation would be lost on reopen. A write whose
    /// record failed also gives back the bytes it added past the recorded size, so a later write
    /// past them reads zeros there, before and after a reopen.
    #[test]
    fn failed_journal_appends_keep_later_operations_and_the_recorded_size() {
        let dir = tmp_dir("torn");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let open = || open_vfs("x", dir.join("state"), pool.clone(), tc.clone(), vec![], 1_700_000_000);
        let journal = dir.join("state/journal.bin");
        let vfs = open();
        let f = vfs.create(ROOT_INO, "f", 0o644).unwrap().ino;
        vfs.write(f, 0, b"dddd").unwrap();
        let limited = |op: &dyn Fn() -> VfsResult<usize>| assert!(journal_limited(&journal, 3, op).is_err());
        limited(&|| vfs.write(f, 0, b"FFFF"));
        limited(&|| vfs.write(f, 4, b"XY"));
        assert_eq!(vfs.getattr(f).unwrap().size, 4);
        let later = vfs.create(ROOT_INO, "later", 0o644).unwrap().ino;
        assert_eq!(vfs.write(later, 0, b"abc").unwrap(), 3);
        vfs.unmount();
        drop(vfs);
        let vfs = open();
        let later = vfs.lookup(ROOT_INO, "later").unwrap();
        assert_eq!(vfs.read(later.ino, 0, 16).unwrap(), b"abc");
        let f = vfs.lookup(ROOT_INO, "f").unwrap().ino;
        assert_eq!(vfs.getattr(f).unwrap().size, 4);
        vfs.write(f, 8, b"z").unwrap();
        assert_eq!(&vfs.read(f, 4, 16).unwrap(), b"\0\0\0\0z");
        vfs.unmount();
    }

    /// A truncate whose record fails changes nothing (`rev5af3/retry.rs`): a shrink records before
    /// it cuts, so every byte stays, also after a reopen, and a growth gives back what it added.
    /// Bytes past the recorded size that no record covers (left when a failed write's rollback
    /// fails too, `rev5af3/repair.rs`) never show: a growing truncate and a write past them read
    /// zeros there.
    #[test]
    fn failed_truncates_keep_their_bytes_and_growth_never_shows_unrecorded_bytes() {
        use std::io::Write;
        let dir = tmp_dir("truncate-fail");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let open = || open_vfs("x", dir.join("state"), pool.clone(), tc.clone(), vec![], 1_700_000_000);
        let journal = dir.join("state/journal.bin");
        let size = |size| SetAttr { size: Some(size), ..Default::default() };
        let vfs = open();
        let f = vfs.create(ROOT_INO, "f", 0o644).unwrap().ino;
        vfs.write(f, 0, b"dddd").unwrap();
        let (backing, _) = vfs.upper_file_for_ino(f).unwrap();
        for failed in [1, 6] {
            assert!(journal_limited(&journal, 3, || vfs.setattr(f, size(failed))).is_err());
        }
        assert_eq!((vfs.getattr(f).unwrap().size, vfs.read(f, 0, 16).unwrap()), (4, b"dddd".to_vec()));
        assert_eq!(std::fs::read(&backing).unwrap(), b"dddd");
        vfs.unmount();
        drop(vfs);
        let vfs = open();
        let f = vfs.lookup(ROOT_INO, "f").unwrap().ino;
        assert_eq!((vfs.getattr(f).unwrap().size, vfs.read(f, 0, 16).unwrap()), (4, b"dddd".to_vec()));
        vfs.write(f, 1, b"x").unwrap();
        assert_eq!(vfs.read(f, 0, 16).unwrap(), b"dxdd");
        let (backing, _) = vfs.upper_file_for_ino(f).unwrap();
        let unrecorded = || std::fs::OpenOptions::new().append(true).open(&backing).unwrap().write_all(b"XY").unwrap();
        unrecorded();
        vfs.write(f, 0, b"A").unwrap();
        assert_eq!(vfs.read(f, 0, 16).unwrap(), b"Axdd");
        vfs.setattr(f, size(6)).unwrap();
        assert_eq!(vfs.read(f, 0, 16).unwrap(), b"Axdd\0\0");
        unrecorded();
        vfs.write(f, 8, b"z").unwrap();
        assert_eq!(vfs.read(f, 0, 16).unwrap(), b"Axdd\0\0\0\0z");
        vfs.unmount();
        drop(vfs);
        let vfs = open();
        let f = vfs.lookup(ROOT_INO, "f").unwrap().ino;
        assert_eq!(vfs.read(f, 0, 16).unwrap(), b"Axdd\0\0\0\0z");
        vfs.unmount();
    }

    /// A managed link change whose record fails leaves the namespace, the registry and the parent's
    /// time as they were, so a retry makes the same change and a reopen replays it exactly
    /// (`rev5af3/whiteout.rs`, `rev5af3/retry.rs`). A POSIX unlink of a link that shadows a lower
    /// file records its whiteout in the same frame.
    #[test]
    fn failed_managed_link_records_change_nothing_and_retries_replay_exactly() {
        let dir = tmp_dir("managed-fail");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let src = dir.join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("out"), "lower").unwrap();
        let layers = vec![LayerSpec::layr("main", pool.ingest_dir_as_cache_tree(&src).unwrap().0)];
        let open = || open_vfs("x", dir.join("state"), pool.clone(), tc.clone(), layers.clone(), 1_700_000_000);
        let journal = dir.join("state/journal.bin");
        let root_time = |vfs: &LineVfs| {
            let a = vfs.getattr(ROOT_INO).unwrap();
            (a.mtime, a.mtime_nsec)
        };
        let kind = |vfs: &LineVfs, name: &str| vfs.lookup(ROOT_INO, name).map(|a| a.kind);
        let vfs = open();
        assert!(journal_limited(&journal, 3, || vfs.set_managed_link("build/out", "cache")).is_err());
        assert!(matches!(kind(&vfs, "build"), Err(VfsError::NotFound)), "a failed install creates nothing");
        vfs.set_managed_link("out", "cache").unwrap();
        vfs.set_managed_link("gone", "cache").unwrap();
        // Each limit stops inside the one frame of each removal.
        let (dirty, (token, _)) = (vfs.dirty_paths(), vfs.fsmonitor_since(0));
        for extra in [0, 3, 20] {
            let before = root_time(&vfs);
            assert!(journal_limited(&journal, extra, || vfs.unlink(ROOT_INO, "out")).is_err());
            assert!(journal_limited(&journal, extra, || vfs.remove_managed_link("gone")).is_err());
            assert_eq!((kind(&vfs, "out").unwrap(), kind(&vfs, "gone").unwrap()), (FileType::Symlink, FileType::Symlink));
            assert_eq!((root_time(&vfs), vfs.managed_links().len()), (before, 2));
            assert_eq!((vfs.dirty_paths(), vfs.fsmonitor_since(token).1), (dirty.clone(), Vec::new()));
        }
        vfs.unlink(ROOT_INO, "out").unwrap();
        vfs.remove_managed_link("gone").unwrap();
        let removed = root_time(&vfs);
        assert!(vfs.managed_links().is_empty());
        vfs.unmount();
        drop(vfs);
        let vfs = open();
        assert!(matches!(kind(&vfs, "out"), Err(VfsError::NotFound)), "the whiteout replays");
        assert!(matches!(kind(&vfs, "gone"), Err(VfsError::NotFound)));
        assert_eq!(root_time(&vfs), removed, "the parent's time replays exactly");
        assert!(vfs.managed_links().is_empty());
        vfs.unmount();
    }

    /// A managed link removal and a POSIX unlink of the same link, started together in each of
    /// many directories (`rev5af4/race.rs`): whichever wins, the parent keeps the time that a
    /// reopen replays. A stale removal leaves anything else at the name alone: a file created
    /// after the link went records nothing (`rev5af4/replacement.rs`), and one renamed over a
    /// link that the registry still holds stays on replay.
    #[test]
    fn managed_link_removal_races_unlink_and_spares_what_replaced_it() {
        let dir = tmp_dir("managed-race");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let open = || open_vfs("x", dir.join("state"), pool.clone(), tc.clone(), vec![], 1_700_000_000);
        let time = |vfs: &LineVfs, ino| {
            let a = vfs.getattr(ino).unwrap();
            (a.mtime, a.mtime_nsec)
        };
        let vfs = open();
        let dirs: Vec<u64> = (0..1000)
            .map(|i| {
                vfs.set_managed_link(&format!("d{i}/l"), "cache").unwrap();
                vfs.lookup(ROOT_INO, &format!("d{i}")).unwrap().ino
            })
            .collect();
        for (i, &d) in dirs.iter().enumerate() {
            let (start, path) = (std::sync::Barrier::new(2), format!("d{i}/l"));
            std::thread::scope(|s| {
                s.spawn(|| {
                    start.wait();
                    let _ = vfs.remove_managed_link(&path);
                });
                s.spawn(|| {
                    start.wait();
                    let _ = vfs.unlink(d, "l");
                });
            });
        }
        let live: Vec<_> = dirs.iter().map(|&d| time(&vfs, d)).collect();
        assert!(vfs.managed_links().is_empty());

        let journal = dir.join("state/journal.bin");
        vfs.set_managed_link("f", "cache").unwrap();
        vfs.unlink(ROOT_INO, "f").unwrap();
        let f = vfs.create(ROOT_INO, "f", 0o644).unwrap().ino;
        vfs.write(f, 0, b"app").unwrap();
        let len = std::fs::metadata(&journal).unwrap().len();
        vfs.remove_managed_link("f").unwrap();
        assert_eq!(std::fs::metadata(&journal).unwrap().len(), len, "nothing to record");
        vfs.set_managed_link("g", "cache").unwrap();
        let h = vfs.create(ROOT_INO, "h", 0o644).unwrap().ino;
        vfs.write(h, 0, b"new").unwrap();
        vfs.rename(ROOT_INO, "h", ROOT_INO, "g").unwrap();
        vfs.remove_managed_link("g").unwrap();
        let root = time(&vfs, ROOT_INO);
        let check = |vfs: &LineVfs| {
            for (name, bytes) in [("f", b"app"), ("g", b"new")] {
                let a = vfs.lookup(ROOT_INO, name).unwrap();
                assert_eq!((a.kind, vfs.read(a.ino, 0, 8).unwrap()), (FileType::Regular, bytes.to_vec()), "{name}");
            }
            assert!(vfs.managed_links().is_empty());
            assert_eq!(time(vfs, ROOT_INO), root);
        };
        check(&vfs);
        vfs.unmount();
        drop(vfs);
        let vfs = open();
        check(&vfs);
        for (i, before) in live.iter().enumerate() {
            let d = vfs.lookup(ROOT_INO, &format!("d{i}")).unwrap().ino;
            assert!(matches!(vfs.lookup(d, "l"), Err(VfsError::NotFound)), "d{i}");
            assert_eq!(&time(&vfs, d), before, "d{i}: reopen replays the live time");
        }
        vfs.unmount();
    }

    /// A create of each kind and an unlink of a sibling, started together in each of many
    /// directories (`review-s3-r5-fix5-astra.md`: 916/3,000 parents differed): the parent keeps
    /// the time that a reopen replays. A create whose record fails adds nothing.
    #[test]
    fn create_races_unlink_and_a_failed_create_changes_nothing() {
        let dir = tmp_dir("create-race");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let open = || open_vfs("x", dir.join("state"), pool.clone(), tc.clone(), vec![], 1_700_000_000);
        let time = |vfs: &LineVfs, ino| {
            let a = vfs.getattr(ino).unwrap();
            (a.mtime, a.mtime_nsec)
        };
        let vfs = open();
        let dirs: Vec<u64> = (0..1000)
            .map(|i| {
                let d = vfs.mkdir(ROOT_INO, &format!("d{i}"), 0o755).unwrap().ino;
                vfs.create(d, "old", 0o644).unwrap();
                d
            })
            .collect();
        for (i, &d) in dirs.iter().enumerate() {
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                s.spawn(|| {
                    start.wait();
                    match i % 3 {
                        0 => vfs.create(d, "new", 0o644).map(drop),
                        1 => vfs.mkdir(d, "new", 0o755).map(drop),
                        _ => vfs.symlink(d, "new", "old").map(drop),
                    }
                    .unwrap();
                });
                s.spawn(|| {
                    start.wait();
                    vfs.unlink(d, "old").unwrap();
                });
            });
        }
        let live: Vec<_> = dirs.iter().map(|&d| time(&vfs, d)).collect();

        let journal = dir.join("state/journal.bin");
        let (dirty, (token, _)) = (vfs.dirty_paths(), vfs.fsmonitor_since(0));
        for extra in [0, 3, 20] {
            let before = time(&vfs, ROOT_INO);
            assert!(journal_limited(&journal, extra, || vfs.create(ROOT_INO, "f", 0o644)).is_err());
            assert!(journal_limited(&journal, extra, || vfs.mkdir(ROOT_INO, "g", 0o755)).is_err());
            assert!(journal_limited(&journal, extra, || vfs.symlink(ROOT_INO, "h", "f")).is_err());
            for name in ["f", "g", "h"] {
                assert!(matches!(vfs.lookup(ROOT_INO, name), Err(VfsError::NotFound)), "{name}");
            }
            assert_eq!(time(&vfs, ROOT_INO), before);
            // A failed record is no change: neither the dirty set nor the monitor sees one.
            assert_eq!((vfs.dirty_paths(), vfs.fsmonitor_since(token).1), (dirty.clone(), Vec::new()));
        }
        vfs.create(ROOT_INO, "f", 0o644).unwrap();
        let root = time(&vfs, ROOT_INO);
        vfs.unmount();
        drop(vfs);
        let vfs = open();
        assert_eq!(time(&vfs, ROOT_INO), root);
        for name in ["g", "h"] {
            assert!(matches!(vfs.lookup(ROOT_INO, name), Err(VfsError::NotFound)), "{name}");
        }
        let mismatched: Vec<_> = live
            .iter()
            .enumerate()
            .filter(|&(i, before)| {
                let d = vfs.lookup(ROOT_INO, &format!("d{i}")).unwrap().ino;
                assert!(vfs.lookup(d, "new").is_ok() && matches!(vfs.lookup(d, "old"), Err(VfsError::NotFound)), "d{i}");
                time(&vfs, d) != *before
            })
            .map(|(i, _)| i)
            .collect();
        assert!(mismatched.is_empty(), "reopen replays the live parent time: {} of 1000 differ", mismatched.len());
        vfs.unmount();
    }

    #[test]
    fn fork_after_rename_over_managed_link_keeps_replacement_and_clears_inherited_links() {
        let dir = tmp_dir("fork-rename-managed");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let shadow_oid = gblob(&pool, b"lower");
        let root_tree = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "shadow".into(), oid: shadow_oid }]),
            )
            .unwrap();
        let layers =
            vec![LayerSpec { name: "main".into(), source: LayerSource::GitTree { root_tree, default_mtime: 1_700_000_000 } }];
        let open = |name: &str, state: PathBuf| open_vfs(name, state, pool.clone(), tc.clone(), layers.clone(), 1_700_000_000);
        let time = |vfs: &LineVfs, ino| {
            let a = vfs.getattr(ino).unwrap();
            (a.mtime, a.mtime_nsec)
        };

        let parent_state = dir.join("parent");
        let child_state = dir.join("child");
        let parent = open("parent", parent_state.clone());
        parent.set_managed_link("out", "cache1").unwrap();
        parent.set_managed_link("keep", "cache2").unwrap();
        parent.set_managed_link("shadow", "cache3").unwrap();
        parent.set_managed_link("a/b/sub", "cache4").unwrap();
        parent.set_managed_link("moved", "cache5").unwrap();
        parent.set_managed_link("pkg/out", "cache6").unwrap();
        let h = parent.create(ROOT_INO, "h", 0o644).unwrap().ino;
        parent.write(h, 0, b"app").unwrap();
        parent.rename(ROOT_INO, "h", ROOT_INO, "out").unwrap();
        parent.rename(ROOT_INO, "moved", ROOT_INO, "saved").unwrap();
        parent.rename(ROOT_INO, "pkg", ROOT_INO, "other").unwrap();
        assert_eq!(parent.managed_links().get("saved").map(String::as_str), Some("cache5"));
        assert_eq!(parent.managed_links().get("other/out").map(String::as_str), Some("cache6"));
        assert!(!parent.managed_links().contains_key("out"));

        let child = parent.fork_state(child_state.clone(), "child").unwrap();
        let root_t = time(&child, ROOT_INO);
        let b_t = time(&child, child.lookup(child.lookup(ROOT_INO, "a").unwrap().ino, "b").unwrap().ino);
        let check_child = |vfs: &LineVfs| {
            let out = vfs.lookup(ROOT_INO, "out").unwrap();
            assert_eq!((out.kind, vfs.read(out.ino, 0, 8).unwrap()), (FileType::Regular, b"app".to_vec()));
            assert!(matches!(vfs.lookup(ROOT_INO, "keep"), Err(VfsError::NotFound)));
            assert!(matches!(vfs.lookup(ROOT_INO, "saved"), Err(VfsError::NotFound)));
            let other = vfs.lookup(ROOT_INO, "other").unwrap();
            assert!(matches!(vfs.lookup(other.ino, "out"), Err(VfsError::NotFound)));
            let shadow = vfs.lookup(ROOT_INO, "shadow").unwrap();
            assert_eq!((shadow.kind, vfs.read(shadow.ino, 0, 8).unwrap()), (FileType::Regular, b"lower".to_vec()));
            let a = vfs.lookup(ROOT_INO, "a").unwrap();
            let b = vfs.lookup(a.ino, "b").unwrap();
            assert_eq!(time(vfs, b.ino), b_t);
            assert!(matches!(vfs.lookup(b.ino, "sub"), Err(VfsError::NotFound)));
            assert!(vfs.managed_links().is_empty());
            assert_eq!(time(vfs, ROOT_INO), root_t);
        };
        check_child(&child);
        child.unmount();
        drop(child);
        let child_reopened = open("child", child_state);
        check_child(&child_reopened);
        child_reopened.unmount();

        let out = parent.lookup(ROOT_INO, "out").unwrap();
        assert_eq!((out.kind, parent.read(out.ino, 0, 8).unwrap()), (FileType::Regular, b"app".to_vec()));
        parent.unmount();
        drop(parent);
        let parent_reopened = open("parent", parent_state);
        let out = parent_reopened.lookup(ROOT_INO, "out").unwrap();
        assert_eq!((out.kind, parent_reopened.read(out.ino, 0, 8).unwrap()), (FileType::Regular, b"app".to_vec()));
        parent_reopened.unmount();
    }

    /// A link added after a checkpoint to the target of a link the checkpoint holds is another
    /// link: rollback keeps both, live and after reopen.
    #[test]
    fn rollback_keeps_a_later_alias_of_a_checkpointed_managed_link() {
        let dir = tmp_dir("rollback-alias");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let open = || open_vfs("x", dir.join("state"), pool.clone(), tc.clone(), vec![], 1_700_000_000);
        let vfs = open();
        vfs.set_managed_link("z", "cache").unwrap();
        let ep = vfs.checkpoint("z").unwrap();
        vfs.set_managed_link("a", "cache").unwrap();
        vfs.rollback(ep).unwrap();
        let check = |vfs: &LineVfs| {
            assert_eq!(
                vfs.managed_links().into_iter().collect::<Vec<_>>(),
                [("a".into(), "cache".into()), ("z".into(), "cache".into())]
            );
            for name in ["a", "z"] {
                assert_eq!(vfs.lookup(ROOT_INO, name).unwrap().kind, FileType::Symlink, "{name}");
            }
        };
        check(&vfs);
        vfs.unmount();
        drop(vfs);
        check(&open());
    }

    #[test]
    fn rollback_with_post_checkpoint_managed_links_preserves_checkpoint_files_live_and_reopened() {
        let dir = tmp_dir("rollback-post-managed");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let open = |name: &str, state: PathBuf| open_vfs(name, state, pool.clone(), tc.clone(), vec![], 1_700_000_000);

        // 1. Ancestor and leaf collisions: checkpointed regular files must not be displaced or cause NotDir.
        let s1 = dir.join("collide");
        let v1 = open("col", s1.clone());
        let src = v1.create(ROOT_INO, "source", 0o644).unwrap().ino;
        v1.write(src, 0, b"app").unwrap();
        let leaf = v1.create(ROOT_INO, "leaf", 0o644).unwrap().ino;
        v1.write(leaf, 0, b"keep").unwrap();
        v1.set_managed_link("out", "cache-orig").unwrap();
        let ep1 = v1.checkpoint("cp").unwrap();
        v1.unlink(ROOT_INO, "source").unwrap();
        v1.unlink(ROOT_INO, "leaf").unwrap();
        v1.unlink(ROOT_INO, "out").unwrap();
        v1.set_managed_link("source/sub", "cache-anc").unwrap();
        v1.set_managed_link("leaf", "cache-leaf").unwrap();
        v1.set_managed_link("out/new", "cache-nested").unwrap();
        let rec = v1.create(ROOT_INO, "recent", 0o644).unwrap().ino;
        v1.write(rec, 0, b"later").unwrap();
        v1.rollback(ep1).unwrap();
        let check1 = |v: &LineVfs| {
            let s = v.lookup(ROOT_INO, "source").unwrap();
            assert_eq!((s.kind, v.read(s.ino, 0, 8).unwrap()), (FileType::Regular, b"app".to_vec()));
            let l = v.lookup(ROOT_INO, "leaf").unwrap();
            assert_eq!((l.kind, v.read(l.ino, 0, 8).unwrap()), (FileType::Regular, b"keep".to_vec()));
            assert!(matches!(v.lookup(ROOT_INO, "recent"), Err(VfsError::NotFound)));
            let out = v.lookup(ROOT_INO, "out").unwrap();
            assert_eq!(out.kind, FileType::Directory);
            assert_eq!(v.lookup(out.ino, "new").unwrap().kind, FileType::Symlink);
            assert_eq!(v.managed_links().get("out/new").map(String::as_str), Some("cache-nested"));
            assert!(!v.managed_links().contains_key("source/sub"));
            assert!(!v.managed_links().contains_key("leaf"));
        };
        check1(&v1);
        v1.unmount();
        drop(v1);
        let v1r = open("col", s1);
        check1(&v1r);
        v1r.unmount();

        // 2. Nested conflict when checkpointed `out` is still registered alongside post-checkpoint `out/new`.
        let s2 = dir.join("nested");
        let v2 = open("nes", s2.clone());
        v2.set_managed_link("out", "cache-orig").unwrap();
        let ep2 = v2.checkpoint("cp").unwrap();
        v2.unlink(ROOT_INO, "out").unwrap();
        v2.set_managed_link("out/new", "cache-nested").unwrap();
        v2.rollback(ep2).unwrap();
        let check2 = |v: &LineVfs| {
            let out = v.lookup(ROOT_INO, "out").unwrap();
            assert_eq!(out.kind, FileType::Directory);
            assert_eq!(v.lookup(out.ino, "new").unwrap().kind, FileType::Symlink);
        };
        check2(&v2);
        v2.unmount();
        drop(v2);
        let v2r = open("nes", s2);
        check2(&v2r);
        v2r.unmount();
    }

    #[cfg(unix)]
    #[test]
    fn failed_rename_journal_append_keeps_namespace_and_fork_isolation_intact() {
        let dir = tmp_dir("failed-rename-fork");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let open = |name: &str, state: PathBuf| open_vfs(name, state, pool.clone(), tc.clone(), vec![], 1_700_000_000);
        let p_state = dir.join("parent");
        let p = open("parent", p_state.clone());
        let journal = p_state.join("journal.bin");
        p.set_managed_link("out", "parent-cache").unwrap();
        p.set_managed_link("pkg/out", "parent-pkg-cache").unwrap();
        let h = p.create(ROOT_INO, "h", 0o644).unwrap().ino;
        p.write(h, 0, b"app").unwrap();

        // A rename whose journal append fails rolls back cleanly, preserving managed links and live state.
        assert!(journal_limited(&journal, 3, || p.rename(ROOT_INO, "out", ROOT_INO, "source")).is_err());
        assert!(journal_limited(&journal, 3, || p.rename(ROOT_INO, "pkg", ROOT_INO, "other")).is_err());
        assert!(journal_limited(&journal, 3, || p.rename(ROOT_INO, "h", ROOT_INO, "out")).is_err());

        assert_eq!(p.managed_links().get("out").map(String::as_str), Some("parent-cache"));
        assert_eq!(p.managed_links().get("pkg/out").map(String::as_str), Some("parent-pkg-cache"));
        assert_eq!(p.lookup(ROOT_INO, "out").unwrap().kind, FileType::Symlink);
        assert!(matches!(p.lookup(ROOT_INO, "source"), Err(VfsError::NotFound)));
        assert!(matches!(p.lookup(ROOT_INO, "other"), Err(VfsError::NotFound)));
        let h_a = p.lookup(ROOT_INO, "h").unwrap();
        assert_eq!(p.read(h_a.ino, 0, 8).unwrap(), b"app");

        // Fork and reopen child: zero inherited parent links live or after reopen!
        let c_state = dir.join("child");
        let c = p.fork_state(c_state.clone(), "child").unwrap();
        let check_c = |v: &LineVfs| {
            assert!(v.managed_links().is_empty());
            assert!(matches!(v.lookup(ROOT_INO, "out"), Err(VfsError::NotFound)));
            assert!(matches!(v.lookup(ROOT_INO, "source"), Err(VfsError::NotFound)));
            let pkg = v.lookup(ROOT_INO, "pkg").unwrap();
            assert!(matches!(v.lookup(pkg.ino, "out"), Err(VfsError::NotFound)));
            let h = v.lookup(ROOT_INO, "h").unwrap();
            assert_eq!(v.read(h.ino, 0, 8).unwrap(), b"app");
        };
        check_c(&c);
        c.unmount();
        drop(c);
        let cr = open("child", c_state);
        check_c(&cr);
        cr.unmount();
        p.unmount();
    }

    #[test]
    fn legacy_journal_with_renamed_managed_links_replays_and_forks_cleanly() {
        let dir = tmp_dir("legacy-rename-managed");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let open = |name: &str, state: PathBuf| open_vfs(name, state, pool.clone(), tc.clone(), vec![], 1_700_000_000);
        let p_state = dir.join("parent");
        std::fs::create_dir_all(&p_state).unwrap();
        let (mut j, _) = MetadataJournal::open_and_replay(p_state.join("journal.bin")).unwrap();
        j.append(&JournalOp::ManagedLink {
            path: "out".into(),
            target: "parent-cache".into(),
            mtime_ns: 1_700_000_001_000_000_000,
        })
        .unwrap();
        j.append(&JournalOp::ManagedLink {
            path: "pkg/target".into(),
            target: "parent-pkg".into(),
            mtime_ns: 1_700_000_002_000_000_000,
        })
        .unwrap();
        j.append(&JournalOp::Rename { from: "out".into(), to: "saved".into(), mtime_ns: 1_700_000_003_000_000_000 }).unwrap();
        j.append(&JournalOp::Rename { from: "pkg".into(), to: "renamed".into(), mtime_ns: 1_700_000_004_000_000_000 }).unwrap();
        drop(j);

        let p = open("parent", p_state);
        assert_eq!(p.managed_links().get("saved").map(String::as_str), Some("parent-cache"));
        assert_eq!(p.managed_links().get("renamed/target").map(String::as_str), Some("parent-pkg"));
        assert!(!p.managed_links().contains_key("out"));
        assert!(!p.managed_links().contains_key("pkg/target"));

        let c_state = dir.join("child");
        let c = p.fork_state(c_state.clone(), "child").unwrap();
        let check_c = |v: &LineVfs| {
            assert!(v.managed_links().is_empty());
            assert!(matches!(v.lookup(ROOT_INO, "saved"), Err(VfsError::NotFound)));
            let ren = v.lookup(ROOT_INO, "renamed").unwrap();
            assert!(matches!(v.lookup(ren.ino, "target"), Err(VfsError::NotFound)));
        };
        check_c(&c);
        c.unmount();
        drop(c);
        let cr = open("child", c_state);
        check_c(&cr);
        cr.unmount();
        p.unmount();

        // Also check legacy journal where a moved managed link was rolled back before a regular file reused the name.
        let h_state = dir.join("hist-parent");
        std::fs::create_dir_all(&h_state).unwrap();
        let (mut j, _) = MetadataJournal::open_and_replay(h_state.join("journal.bin")).unwrap();
        j.append(&JournalOp::ManagedLink { path: "out".into(), target: "cache".into(), mtime_ns: 1_700_000_001_000_000_000 })
            .unwrap();
        j.append(&JournalOp::EpochPush { epoch_id: 0, label: "orig".into(), timestamp: 1_700_000_002 }).unwrap();
        j.append(&JournalOp::Rename { from: "out".into(), to: "saved".into(), mtime_ns: 1_700_000_003_000_000_000 }).unwrap();
        j.append(&JournalOp::EpochRollback { target_epoch: 0, new_active_epoch: 2 }).unwrap();
        drop(j);
        let hp = open("hist", h_state.clone());
        assert_eq!(hp.managed_links().get("out").map(String::as_str), Some("cache"));
        assert!(!hp.managed_links().contains_key("saved"));
        let f = hp.create(ROOT_INO, "saved", 0o644).unwrap().ino;
        hp.write(f, 0, b"app").unwrap();
        let cp = hp.checkpoint("keep").unwrap();
        hp.rollback(cp).unwrap();
        let check_hp = |v: &LineVfs| {
            assert_eq!(v.managed_links().get("out").map(String::as_str), Some("cache"));
            assert!(!v.managed_links().contains_key("saved"));
            let s = v.lookup(ROOT_INO, "saved").unwrap();
            assert_eq!((s.kind, v.read(s.ino, 0, 8).unwrap()), (FileType::Regular, b"app".to_vec()));
        };
        check_hp(&hp);
        hp.unmount();
        drop(hp);
        let hpr = open("hist", h_state);
        check_hp(&hpr);
        hpr.unmount();
    }

    /// Only `(0, 0)` is a missing time: a lower file and directory at 1970 + 5 ns keep it, as pool
    /// checkout does (`rev5af1/lower.rs`), instead of taking the layer default.
    #[test]
    fn lower_entries_at_epoch_plus_nanoseconds_keep_their_time() {
        let dir = tmp_dir("epoch-ns");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("d")).unwrap();
        std::fs::write(src.join("f"), b"aaaa").unwrap();
        let epoch_ns = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(5);
        for p in ["f", "d"] {
            std::fs::File::open(src.join(p)).unwrap().set_modified(epoch_ns).unwrap();
        }
        let (tree, _) = pool.ingest_dir_as_cache_tree(&src).unwrap();
        let vfs = open_vfs(
            "x",
            dir.join("state"),
            pool,
            Arc::new(TreeCache::new()),
            vec![LayerSpec::layr("main", tree)],
            1_800_000_000,
        );
        for name in ["f", "d"] {
            let a = vfs.lookup(ROOT_INO, name).unwrap();
            assert_eq!((a.mtime, a.mtime_nsec), (0, 5), "{name}");
        }
        vfs.unmount();
    }

    /// R5: every change advances a wall-clock `ctime` that a supplied `mtime` never sets, so an
    /// unchanged `(ino, size, mtime, ctime)` stands for unchanged bytes on LayrFS.
    #[test]
    fn real_ctime_advances_on_every_change_and_never_follows_a_supplied_mtime() {
        let dir = tmp_dir("real-ctime");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let base = 1_700_000_000;
        let main_of = |readme: &[u8]| {
            let readme = gblob(&pool, readme);
            let tree = encode_git_tree(&[
                GitTreeEntry { mode: 0o100644, name: "README.md".into(), oid: readme },
                GitTreeEntry {
                    mode: 0o040000,
                    name: "src".into(),
                    oid: pool.put_git_object(GitObjKind::Tree, &encode_git_tree(&[])).unwrap(),
                },
            ]);
            vec![LayerSpec::git("main", pool.put_git_object(GitObjKind::Tree, &tree).unwrap(), base)]
        };
        let (layers_a, layers_b) = (main_of(b"AAAAAA"), main_of(b"BBBBBB"));
        let vfs = open_vfs("line", dir.join("state"), pool.clone(), tc.clone(), layers_a.clone(), base);
        let key = |a: &FileAttr| (a.ino, a.size, a.mtime, a.mtime_nsec, a.ctime, a.ctime_nsec);
        let ct = |vfs: &LineVfs, ino: u64| {
            let a = vfs.getattr(ino).unwrap();
            (a.ctime, a.ctime_nsec)
        };
        let mt = |vfs: &LineVfs, ino: u64| {
            let a = vfs.getattr(ino).unwrap();
            (a.mtime, a.mtime_nsec)
        };
        // Runs `op` and checks that it moved the `ctime` of every inode in `inos` forward, and the
        // `mtime` of every directory in `dirs`, whose entries it changed.
        let advances = |vfs: &LineVfs, inos: &[u64], dirs: &[u64], what: &str, op: &dyn Fn()| {
            let before: Vec<_> = inos.iter().map(|&i| ct(vfs, i)).collect();
            let dirs_before: Vec<_> = dirs.iter().map(|&i| mt(vfs, i)).collect();
            std::thread::sleep(std::time::Duration::from_millis(2));
            op();
            for (&i, b) in inos.iter().zip(before) {
                assert!(ct(vfs, i) > b, "{what} must advance ctime of inode {i}");
            }
            for (&i, b) in dirs.iter().zip(dirs_before) {
                assert!(mt(vfs, i) > b, "{what} must advance mtime of directory {i}");
            }
        };

        let readme = vfs.lookup(ROOT_INO, "README.md").unwrap().ino;
        let src = vfs.lookup(ROOT_INO, "src").unwrap().ino;
        advances(&vfs, &[readme], &[], "write", &|| {
            vfs.write(readme, 0, b"CCCCCC").unwrap();
        });
        advances(&vfs, &[readme], &[], "truncate", &|| {
            vfs.setattr(readme, SetAttr { size: Some(3), ..Default::default() }).unwrap();
        });
        advances(&vfs, &[readme], &[], "chmod", &|| {
            vfs.setattr(readme, SetAttr { mode: Some(0o600), ..Default::default() }).unwrap();
        });
        let old = vfs.getattr(readme).unwrap();
        advances(&vfs, &[readme], &[], "a backdated mtime", &|| {
            vfs.setattr(readme, SetAttr { mtime: Some(base - 50), mtime_nsec: Some(7), ..Default::default() }).unwrap();
        });
        let set = vfs.getattr(readme).unwrap();
        assert_eq!((set.mtime, set.mtime_nsec), (base - 50, 7));
        assert!(
            (set.ctime, set.ctime_nsec) > (old.ctime, old.ctime_nsec) && set.ctime > base,
            "ctime follows the clock, not the mtime"
        );

        let made = std::cell::Cell::new(0);
        advances(&vfs, &[src], &[src], "create", &|| made.set(vfs.create(src, "f", 0o644).unwrap().ino));
        let f = made.get();
        advances(&vfs, &[src], &[src], "mkdir", &|| made.set(vfs.mkdir(src, "d", 0o755).unwrap().ino));
        let d = made.get();
        advances(&vfs, &[src], &[src], "symlink", &|| {
            vfs.symlink(src, "l", "f").unwrap();
        });
        advances(&vfs, &[f, src, ROOT_INO], &[src, ROOT_INO], "rename", &|| vfs.rename(src, "f", ROOT_INO, "g").unwrap());
        let (victim, mover) = (vfs.create(src, "victim", 0o644).unwrap().ino, vfs.create(src, "mover", 0o644).unwrap().ino);
        advances(&vfs, &[victim, mover, src], &[src], "rename over a victim", &|| {
            vfs.rename(src, "mover", src, "victim").unwrap()
        });
        advances(&vfs, &[d, src], &[src], "rmdir", &|| vfs.rmdir(src, "d").unwrap());
        advances(&vfs, &[f, ROOT_INO], &[ROOT_INO], "unlink of an open file", &|| vfs.unlink(ROOT_INO, "g").unwrap());

        // A rollback and a base switch to same-size bytes under the same mtime change the key.
        let readme_key = key(&vfs.getattr(readme).unwrap());
        let epoch = vfs.checkpoint("cp").unwrap();
        vfs.write(readme, 0, b"DDDDDD").unwrap();
        vfs.rollback(epoch).unwrap();
        let rolled = key(&vfs.lookup(ROOT_INO, "README.md").unwrap());
        assert_eq!((rolled.1, rolled.2, rolled.3), (readme_key.1, readme_key.2, readme_key.3));
        assert!((rolled.4, rolled.5) > (readme_key.4, readme_key.5), "rollback must give a newer ctime");
        vfs.switch_base(layers_a.clone(), Some(base), true).unwrap();
        let at_a = key(&vfs.lookup(ROOT_INO, "README.md").unwrap());
        std::thread::sleep(std::time::Duration::from_millis(2));
        for reset_upper in [true, false] {
            let next = if reset_upper { &layers_b } else { &layers_a };
            vfs.switch_base(next.clone(), Some(base), reset_upper).unwrap();
            let after = key(&vfs.lookup(ROOT_INO, "README.md").unwrap());
            assert_eq!((after.1, after.2, after.3), (at_a.1, at_a.2, at_a.3), "same size and mtime");
            assert!((after.4, after.5) > (at_a.4, at_a.5), "switch_base (reset_upper={reset_upper}) must give a newer ctime");
        }

        // Replay keeps exact mtime nanoseconds, of files and of directories whose entries changed,
        // and stamps ctime at replay time.
        let readme = vfs.lookup(ROOT_INO, "README.md").unwrap().ino;
        vfs.write(readme, 0, b"EE").unwrap();
        let written = vfs.getattr(readme).unwrap();
        let src = vfs.lookup(ROOT_INO, "src").unwrap().ino;
        vfs.create(src, "late", 0o644).unwrap();
        vfs.unlink(src, "late").unwrap();
        vfs.create(ROOT_INO, "top", 0o644).unwrap();
        let dir_times = (mt(&vfs, src), mt(&vfs, ROOT_INO));
        vfs.unmount();
        drop(vfs);
        let reopened_at = wall_clock_now();
        let vfs = open_vfs("line", dir.join("state"), pool.clone(), tc.clone(), layers_a.clone(), base);
        let replayed = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!((replayed.mtime, replayed.mtime_nsec, replayed.size), (written.mtime, written.mtime_nsec, written.size));
        assert!((replayed.ctime, replayed.ctime_nsec) >= reopened_at, "replay stamps ctime at replay time");
        let src = vfs.lookup(ROOT_INO, "src").unwrap().ino;
        assert_eq!((mt(&vfs, src), mt(&vfs, ROOT_INO)), dir_times, "replay keeps directory times");
        vfs.unmount();

        // A path first looked up after an in-place base switch never shows a ctime from before it.
        let vfs = open_vfs("fresh", dir.join("state-fresh"), pool.clone(), tc.clone(), layers_a, base);
        std::thread::sleep(std::time::Duration::from_millis(2));
        let marker = wall_clock_now();
        vfs.switch_base(layers_b, Some(base), false).unwrap();
        let switched = vfs.lookup(ROOT_INO, "README.md").unwrap();
        assert_eq!(vfs.read(switched.ino, 0, 16).unwrap(), b"BBBBBB");
        assert!((switched.ctime, switched.ctime_nsec) > marker, "an unlooked-up path gets a ctime after the switch");
        assert!(ct(&vfs, ROOT_INO) > marker, "the root's bindings changed");
        vfs.unmount();
    }

    #[test]
    fn managed_link_retry_after_journal_error_and_shadowed_unlink_survive_reopen() {
        let dir = tmp_dir("managed-retry-shadow");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let base = 1_700_000_000i64;
        let src = dir.join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("out"), "lower").unwrap();
        let (tree_id, _) = pool.ingest_dir_as_cache_tree(&src).unwrap();
        let layers = vec![LayerSpec::layr("main", tree_id)];

        // 1. Unlinking a managed link that shadowed a lower entry must persist the whiteout across reopen.
        let vfs = open_vfs("shadow", dir.join("state-shadow"), pool.clone(), tc.clone(), layers.clone(), base);
        assert_eq!(vfs.lookup(ROOT_INO, "out").unwrap().kind, FileType::Regular);
        vfs.set_managed_link("out", "cache").unwrap();
        assert_eq!(vfs.lookup(ROOT_INO, "out").unwrap().kind, FileType::Symlink);
        vfs.unlink(ROOT_INO, "out").unwrap();
        assert!(matches!(vfs.lookup(ROOT_INO, "out"), Err(VfsError::NotFound)));
        vfs.unmount();
        drop(vfs);
        let vfs = open_vfs("shadow", dir.join("state-shadow"), pool.clone(), tc.clone(), layers, base);
        assert!(
            matches!(vfs.lookup(ROOT_INO, "out"), Err(VfsError::NotFound)),
            "whiteout after unlinking a managed link shadowing lower must survive reopen"
        );
        vfs.unmount();

        // 2. Retrying set_managed_link after a transient journal EFBIG must persist across reopen.
        #[cfg(unix)]
        {
            let vfs = open_vfs("retry", dir.join("state-retry"), pool.clone(), tc.clone(), vec![], base);
            let jpath = dir.join("state-retry/journal.bin");
            let jlen = jpath.metadata().unwrap().len();
            unsafe {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            }
            let mut old_lim: libc::rlimit = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &mut old_lim) }, 0);
            let tight = libc::rlimit { rlim_cur: jlen + 3, ..old_lim };
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &tight) }, 0);
            let first = vfs.set_managed_link("build/out", "link");
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &old_lim) }, 0);
            assert!(first.is_err(), "expected journal EFBIG on first attempt");
            vfs.set_managed_link("build/out", "link").unwrap();
            vfs.unmount();
            drop(vfs);
            let vfs = open_vfs("retry", dir.join("state-retry"), pool, tc, vec![], base);
            assert_eq!(
                vfs.managed_links().get("build/out").map(String::as_str),
                Some("link"),
                "retried set_managed_link must be journaled and survive reopen"
            );
            let b = vfs.lookup(ROOT_INO, "build").unwrap();
            assert_eq!(vfs.lookup(b.ino, "out").unwrap().kind, FileType::Symlink);
            vfs.unmount();
        }
    }

    #[test]
    fn failed_setattr_and_checkpoint_and_retargeted_managed_link_stay_consistent() {
        let dir = tmp_dir("consistency-fixes");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let base = 1_700_000_000i64;
        let state = dir.join("state");

        // 1. Retargeting a managed link `a -> Y` and adding an unrelated alias `b -> X` must
        //    keep both links across rollback (never conflate `b` with a legacy rename of `a`).
        let vfs = open_vfs("retarget", state.clone(), pool.clone(), tc.clone(), vec![], base);
        vfs.set_managed_link("a", "/tmp/X").unwrap();
        let cp = vfs.checkpoint("cp1").unwrap();
        vfs.set_managed_link("a", "/tmp/Y").unwrap();
        vfs.set_managed_link("b", "/tmp/X").unwrap();
        vfs.rollback(cp).unwrap();
        let links = vfs.managed_links();
        assert_eq!(links.get("a").map(String::as_str), Some("/tmp/Y"));
        assert_eq!(links.get("b").map(String::as_str), Some("/tmp/X"));

        // 2. Failed setattr and failed checkpoint journal append must leave live state unchanged
        //    and keep subsequent rollback + reopen clean.
        #[cfg(unix)]
        {
            let f = vfs.create(ROOT_INO, "f.txt", 0o644).unwrap();
            vfs.write(f.ino, 0, b"hello").unwrap();
            let before = vfs.getattr(f.ino).unwrap();
            let epochs_before = vfs.epochs().len();
            let jlen = state.join("journal.bin").metadata().unwrap().len();
            unsafe {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            }
            let mut old_lim: libc::rlimit = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &mut old_lim) }, 0);
            let tight = libc::rlimit { rlim_cur: jlen + 3, ..old_lim };
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &tight) }, 0);
            let bad_attr = vfs.setattr(f.ino, SetAttr { mode: Some(0o755), mtime: Some(1_700_000_999), ..Default::default() });
            let bad_cp = vfs.checkpoint("should-fail");
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &old_lim) }, 0);
            assert!(bad_attr.is_err());
            assert!(bad_cp.is_err());
            let after = vfs.getattr(f.ino).unwrap();
            assert_eq!(after.mode, before.mode);
            assert_eq!(after.mtime, before.mtime);
            assert_eq!(vfs.epochs().len(), epochs_before, "failed checkpoint must not register an unlogged epoch");
        }
        vfs.unmount();
        drop(vfs);
        let reopened = open_vfs("retarget", state, pool, tc, vec![], base);
        assert_eq!(reopened.managed_links().get("a").map(String::as_str), Some("/tmp/Y"));
        assert_eq!(reopened.managed_links().get("b").map(String::as_str), Some("/tmp/X"));
        reopened.unmount();

        // 3. Replacing a lower regular file `d` with a directory + nested managed link `d/cache`,
        //    then compacting via `switch_base`, must reopen cleanly without NotDir.
        let src = dir.join("lower-src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("d"), "lower-file").unwrap();
        let (tid, _) = ObjectPool::open(dir.join("objects")).unwrap().ingest_dir_as_cache_tree(&src).unwrap();
        let layers = vec![LayerSpec::layr("main", tid)];
        let st2 = dir.join("state-compact-managed");
        let pool2 = ObjectPool::open(dir.join("objects")).unwrap();
        let tc2 = Arc::new(TreeCache::new());
        let vfs2 = open_vfs("compact-ml", st2.clone(), pool2.clone(), tc2.clone(), layers.clone(), base);
        vfs2.unlink(ROOT_INO, "d").unwrap();
        vfs2.mkdir(ROOT_INO, "d", 0o755).unwrap();
        vfs2.set_managed_link("d/cache", "/tmp/cache").unwrap();
        vfs2.switch_base(layers.clone(), Some(base), false).unwrap();
        vfs2.unmount();
        drop(vfs2);
        let reopened2 = open_vfs("compact-ml", st2, pool2.clone(), tc2.clone(), layers, base);
        let d_attr = reopened2.lookup(ROOT_INO, "d").unwrap();
        assert_eq!(d_attr.kind, FileType::Directory);
        assert_eq!(reopened2.lookup(d_attr.ino, "cache").unwrap().kind, FileType::Symlink);
        reopened2.unmount();

        // 4. Chained legacy renames (`b->a`, `c->b`) followed by reusing `c->Z`: rolling back
        //    propagates `staying` backward so all three links (`a->X`, `b->Y`, `c->Z`) survive.
        let st3 = dir.join("state-chain-ml");
        std::fs::create_dir_all(&st3).unwrap();
        {
            let mut j = crate::journal::MetadataJournal::open_and_replay(st3.join("journal.bin")).unwrap().0;
            for op in [
                crate::journal::JournalOp::ManagedLink { path: "b".into(), target: "/tmp/X".into(), mtime_ns: 0 },
                crate::journal::JournalOp::ManagedLink { path: "c".into(), target: "/tmp/Y".into(), mtime_ns: 0 },
                crate::journal::JournalOp::EpochPush { epoch_id: 0, label: "cp0".into(), timestamp: base },
                crate::journal::JournalOp::Rename { from: "b".into(), to: "a".into(), mtime_ns: 0 },
                crate::journal::JournalOp::Rename { from: "c".into(), to: "b".into(), mtime_ns: 0 },
                crate::journal::JournalOp::ManagedLink { path: "c".into(), target: "/tmp/Z".into(), mtime_ns: 0 },
            ] {
                j.append(&op).unwrap();
            }
            j.sync().unwrap();
        }
        let vfs3 = open_vfs("chain-ml", st3.clone(), pool2.clone(), tc2.clone(), vec![], base);
        vfs3.rollback(0).unwrap();
        let ml = vfs3.managed_links();
        assert_eq!(ml.get("a").map(String::as_str), Some("/tmp/X"));
        assert_eq!(ml.get("b").map(String::as_str), Some("/tmp/Y"));
        assert_eq!(ml.get("c").map(String::as_str), Some("/tmp/Z"));
        vfs3.unmount();
        drop(vfs3);
        let reopened3 = open_vfs("chain-ml", st3, pool2.clone(), tc2.clone(), vec![], base);
        let ml2 = reopened3.managed_links();
        assert_eq!(ml2.get("a").map(String::as_str), Some("/tmp/X"));
        assert_eq!(ml2.get("b").map(String::as_str), Some("/tmp/Y"));
        assert_eq!(ml2.get("c").map(String::as_str), Some("/tmp/Z"));
        reopened3.unmount();

        // 5. All four per-install identity rollback cases (live + reopened):
        //    (a) cp(z->X), rename z->m, set a->X -> a->X, z->X
        //    (b) cp(z->X), remove z, set a->X -> a->X
        //    (c) cp(a->X, b->Y), set a->Y, set b->X -> a->Y, b->X
        //    (d) cp(z->X), rename z->m, fork, set a->X in child, rollback child -> a->X
        let check_ml = |name: &str, setup: &dyn Fn(&LineVfs), want: &[(&str, &str)]| {
            let st = dir.join(format!("state-id-{name}"));
            let vfs = open_vfs(name, st.clone(), pool2.clone(), tc2.clone(), vec![], base);
            setup(&vfs);
            vfs.rollback(0).unwrap();
            let expected: BTreeMap<String, String> = want.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
            assert_eq!(vfs.managed_links(), expected, "{name} live");
            vfs.unmount();
            drop(vfs);
            let re = open_vfs(name, st, pool2.clone(), tc2.clone(), vec![], base);
            assert_eq!(re.managed_links(), expected, "{name} reopened");
            re.unmount();
        };
        check_ml(
            "row1",
            &|v| {
                v.set_managed_link("z", "/tmp/X").unwrap();
                v.checkpoint("cp").unwrap();
                v.rename(ROOT_INO, "z", ROOT_INO, "m").unwrap();
                v.set_managed_link("a", "/tmp/X").unwrap();
            },
            &[("a", "/tmp/X"), ("z", "/tmp/X")],
        );
        check_ml(
            "row2",
            &|v| {
                v.set_managed_link("z", "/tmp/X").unwrap();
                v.checkpoint("cp").unwrap();
                v.remove_managed_link("z").unwrap();
                v.set_managed_link("a", "/tmp/X").unwrap();
            },
            &[("a", "/tmp/X")],
        );
        check_ml(
            "row3",
            &|v| {
                v.set_managed_link("a", "/tmp/X").unwrap();
                v.set_managed_link("b", "/tmp/Y").unwrap();
                v.checkpoint("cp").unwrap();
                v.set_managed_link("a", "/tmp/Y").unwrap();
                v.set_managed_link("b", "/tmp/X").unwrap();
            },
            &[("a", "/tmp/Y"), ("b", "/tmp/X")],
        );
        {
            let st_p = dir.join("state-id-row4-p");
            let st_c = dir.join("state-id-row4-c");
            let vp = open_vfs("row4-p", st_p, pool2.clone(), tc2.clone(), vec![], base);
            vp.set_managed_link("z", "/tmp/X").unwrap();
            vp.checkpoint("cp").unwrap();
            vp.rename(ROOT_INO, "z", ROOT_INO, "m").unwrap();
            let vc = vp.fork_state(&st_c, "row4-c").unwrap();
            vc.set_managed_link("a", "/tmp/X").unwrap();
            vc.rollback(0).unwrap();
            let expected: BTreeMap<String, String> = [("a".into(), "/tmp/X".into())].into();
            assert_eq!(vc.managed_links(), expected, "row4 live");
            vc.unmount();
            vp.unmount();
            drop((vc, vp));
            let re = open_vfs("row4-c", st_c, pool2.clone(), tc2.clone(), vec![], base);
            assert_eq!(re.managed_links(), expected, "row4 reopened");
            re.unmount();
        }

        // 6. Replacing a moved managed-link directory (`a/x -> X`, rename a->b, set b -> Y)
        //    retires `b/x` so compaction + reopen succeeds cleanly; sibling `b2/x` survives.
        let st_rep = dir.join("state-replace-moved-dir");
        let v_rep = open_vfs("rep-dir", st_rep.clone(), pool2.clone(), tc2.clone(), vec![], base);
        v_rep.set_managed_link("a/x", "/tmp/X").unwrap();
        v_rep.set_managed_link("b2/x", "/tmp/S").unwrap();
        v_rep.rename(ROOT_INO, "a", ROOT_INO, "b").unwrap();
        v_rep.set_managed_link("b", "/tmp/Y").unwrap();
        v_rep.switch_base(vec![], Some(base), false).unwrap();
        v_rep.unmount();
        drop(v_rep);
        let re_rep = open_vfs("rep-dir", st_rep, pool2.clone(), tc2.clone(), vec![], base);
        assert_eq!(re_rep.managed_links(), BTreeMap::from([("b".into(), "/tmp/Y".into()), ("b2/x".into(), "/tmp/S".into())]));
        re_rep.unmount();

        // 7. Synthetic managed-link parent (`pkg/out -> X`) stays clean across compaction,
        //    switch_base with lower file/symlink at `pkg`, removal, and fork; `open_dirty_paths`
        //    returns None while freezing.
        let st_syn = dir.join("state-syn-parent");
        let v_syn = open_vfs("syn-parent", st_syn.clone(), pool2.clone(), tc2.clone(), vec![], base);
        v_syn.set_managed_link("pkg/out", "/tmp/X").unwrap();
        assert!(v_syn.dirty_paths().is_empty());
        // New base has a regular file at `pkg`: upper clean dir shadows it and survives reopen.
        let file_tree = {
            let b = gblob(&pool2, b"lower-file");
            pool2
                .put_git_object(
                    GitObjKind::Tree,
                    &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "pkg".into(), oid: b }]),
                )
                .unwrap()
        };
        let file_layers =
            vec![LayerSpec { name: "main".into(), source: LayerSource::GitTree { root_tree: file_tree, default_mtime: base } }];
        v_syn.switch_base(file_layers.clone(), Some(base), false).unwrap();
        v_syn.unmount();
        drop(v_syn);
        let re_syn = open_vfs("syn-parent", st_syn.clone(), pool2.clone(), tc2.clone(), file_layers, base);
        assert!(re_syn.lookup(ROOT_INO, "pkg").is_ok());
        assert!(
            re_syn.dirty_paths().is_empty(),
            "synthetic parent shadowing lower file must stay clean: {:?}",
            re_syn.dirty_paths()
        );
        assert_eq!(re_syn.open_dirty_paths(), Some(vec![]));
        re_syn.freeze_for_detach(None).unwrap();
        assert_eq!(re_syn.open_dirty_paths(), None, "freezing line must not report overlaps");
        re_syn.unfreeze_detach();
        // Also verify shadowing a lower symlink at `pkg` survives switch_base + reopen cleanly.
        let sym_tree = {
            let b = gblob(&pool2, b"/elsewhere");
            pool2
                .put_git_object(
                    GitObjKind::Tree,
                    &encode_git_tree(&[GitTreeEntry { mode: 0o120000, name: "pkg".into(), oid: b }]),
                )
                .unwrap()
        };
        let sym_layers =
            vec![LayerSpec { name: "main".into(), source: LayerSource::GitTree { root_tree: sym_tree, default_mtime: base } }];
        re_syn.switch_base(sym_layers.clone(), Some(base), false).unwrap();
        re_syn.unmount();
        drop(re_syn);
        let re_sym = open_vfs("syn-parent", st_syn.clone(), pool2.clone(), tc2.clone(), sym_layers, base);
        assert!(
            re_sym.dirty_paths().is_empty(),
            "synthetic parent shadowing lower symlink must stay clean: {:?}",
            re_sym.dirty_paths()
        );
        // Removing managed link + in-place compaction + reopen keeps `pkg` clean (and with user edit, only `pkg/user` dirty).
        let pkg_ino = re_sym.lookup(ROOT_INO, "pkg").unwrap().ino;
        let u = re_sym.create(pkg_ino, "user", 0o644).unwrap();
        re_sym.write(u.ino, 0, b"hi").unwrap();
        re_sym.remove_managed_link("pkg/out").unwrap();
        re_sym.switch_base(vec![], Some(base), false).unwrap();
        re_sym.unmount();
        drop(re_sym);
        let re_after_rm = open_vfs("syn-parent", st_syn, pool2.clone(), tc2.clone(), vec![], base);
        assert_eq!(re_after_rm.dirty_paths(), vec!["pkg/user".to_string()]);
        re_after_rm.unmount();

        // 8b. Child whiteout under a clean synthetic parent keeps parent clean across remove/fork + reopen.
        let lower_pkg_tree = {
            let b = gblob(&pool2, b"x");
            let sub = pool2
                .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "x".into(), oid: b }]))
                .unwrap();
            pool2
                .put_git_object(
                    GitObjKind::Tree,
                    &encode_git_tree(&[GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: sub }]),
                )
                .unwrap()
        };
        let lower_pkg = vec![LayerSpec {
            name: "main".into(),
            source: LayerSource::GitTree { root_tree: lower_pkg_tree, default_mtime: base },
        }];
        let st_wo = dir.join("state-syn-whiteout");
        let st_wo_fork = dir.join("state-syn-whiteout-fork");
        let v_wo = open_vfs("syn-wo", st_wo.clone(), pool2.clone(), tc2.clone(), vec![], base);
        v_wo.set_managed_link("pkg/out", "/tmp/X").unwrap();
        v_wo.switch_base(lower_pkg.clone(), Some(base), false).unwrap();
        let pkg_i = v_wo.lookup(ROOT_INO, "pkg").unwrap().ino;
        v_wo.unlink(pkg_i, "x").unwrap();
        let v_wo_fork = v_wo.fork_state(&st_wo_fork, "syn-wo-fork").unwrap();
        v_wo_fork.switch_base(lower_pkg.clone(), Some(base), false).unwrap();
        v_wo_fork.unmount();
        drop(v_wo_fork);
        v_wo.remove_managed_link("pkg/out").unwrap();
        v_wo.switch_base(lower_pkg.clone(), Some(base), false).unwrap();
        v_wo.unmount();
        drop(v_wo);
        for (lbl, st_dir) in [("remove", st_wo), ("fork", st_wo_fork)] {
            let re = open_vfs(lbl, st_dir, pool2.clone(), tc2.clone(), lower_pkg.clone(), base);
            assert_eq!(re.dirty_paths(), vec!["pkg/x".to_string()], "whiteout parent must stay clean ({lbl})");
            assert_eq!(re.who_else_snapshot("pkg/other").map(|(_, d)| d), Some(false), "no false sibling overlap ({lbl})");
            re.unmount();
        }

        // 8. Bounded inode slab capacity across repeated switch_base(reset) and copy-up + rollback.
        let lower_tree = {
            let b = gblob(&pool2, b"seed");
            pool2
                .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "f".into(), oid: b }]))
                .unwrap()
        };
        let lower_layers =
            vec![LayerSpec { name: "main".into(), source: LayerSource::GitTree { root_tree: lower_tree, default_mtime: base } }];
        let st_cap = dir.join("state-cap");
        let v_cap = open_vfs("cap", st_cap, pool2, tc2, lower_layers.clone(), base);
        v_cap.set_managed_link("out", "/tmp/X").unwrap();
        let mut max_ino = 0u64;
        for _ in 0..32 {
            let a = v_cap.lookup(ROOT_INO, "out").unwrap();
            max_ino = max_ino.max(a.ino);
            v_cap.forget(a.ino, 1);
            v_cap.switch_base(lower_layers.clone(), Some(base), true).unwrap();
        }
        assert!(max_ino <= 4, "reset+reinstall cycle must reuse inode slots (max_ino={max_ino})");
        v_cap.remove_managed_link("out").unwrap();
        let cp_id = v_cap.checkpoint("cp0").unwrap();
        let mut max_rb_ino = 0u64;
        for _ in 0..32 {
            let a = v_cap.lookup(ROOT_INO, "f").unwrap();
            max_rb_ino = max_rb_ino.max(a.ino);
            v_cap.write(a.ino, 0, b"X").unwrap();
            v_cap.forget(a.ino, 1);
            v_cap.rollback(cp_id).unwrap();
        }
        assert!(max_rb_ino <= 4, "copy-up+rollback cycle must reuse inode slots (max_rb_ino={max_rb_ino})");

        // 9. Rollback must preserve epoch backing files still referenced by a detached open inode.
        let f_attr = v_cap.lookup(ROOT_INO, "f").unwrap();
        v_cap.write(f_attr.ino, 0, b"post-cp-open-data").unwrap();
        v_cap.rollback(cp_id).unwrap();
        assert_eq!(v_cap.read(f_attr.ino, 0, 64).unwrap(), b"post-cp-open-data");
        v_cap.forget(f_attr.ino, 1);
        v_cap.unmount();
    }

    #[test]
    fn switch_base_none_baseline_preserves_untouched_ctime_and_snapped_mtime() {
        let dir = TempDir(std::env::temp_dir().join(format!("layr-vfs-snapwarm-{}", rand::random::<u64>())));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let b_a0 = gblob(&pool, b"a0\n");
        let b_a1 = gblob(&pool, b"a1\n");
        let b_b = gblob(&pool, b"b0\n");
        let b_c = gblob(&pool, b"c0\n");
        let b_n1 = gblob(&pool, b"n1\n");
        let b_n2 = gblob(&pool, b"n2\n");
        let t0 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a.txt".into(), oid: b_a0 },
                    GitTreeEntry { mode: 0o100644, name: "b.txt".into(), oid: b_b },
                    GitTreeEntry { mode: 0o100644, name: "c.txt".into(), oid: b_c },
                ]),
            )
            .unwrap();
        let sub1 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "new.txt".into(), oid: b_n1 }]),
            )
            .unwrap();
        let t1 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a.txt".into(), oid: b_a1 },
                    GitTreeEntry { mode: 0o100644, name: "b.txt".into(), oid: b_b },
                    GitTreeEntry { mode: 0o100644, name: "c.txt".into(), oid: b_c },
                    GitTreeEntry { mode: 0o040000, name: "sub".into(), oid: sub1 },
                ]),
            )
            .unwrap();
        let sub2 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "new.txt".into(), oid: b_n1 },
                    GitTreeEntry { mode: 0o100644, name: "other.txt".into(), oid: b_n2 },
                ]),
            )
            .unwrap();
        let t2 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[
                    GitTreeEntry { mode: 0o100644, name: "a.txt".into(), oid: b_a1 },
                    GitTreeEntry { mode: 0o100644, name: "b.txt".into(), oid: b_b },
                    GitTreeEntry { mode: 0o100644, name: "c.txt".into(), oid: b_c },
                    GitTreeEntry { mode: 0o040000, name: "sub".into(), oid: sub2 },
                ]),
            )
            .unwrap();

        let state = dir.join("state");
        let base = 1_700_000_100i64;
        let vfs = open_vfs("snap-warm", state.clone(), pool.clone(), tc.clone(), vec![LayerSpec::git("main", t0, base)], base);

        let b_before = vfs.lookup(ROOT_INO, "b.txt").unwrap();
        let a_ino = vfs.lookup(ROOT_INO, "a.txt").unwrap().ino;
        vfs.write(a_ino, 0, b"a1\n").unwrap();
        let a_edited = vfs.getattr(a_ino).unwrap();
        let sub_ino = vfs.mkdir(ROOT_INO, "sub", 0o755).unwrap().ino;
        let new_ino = vfs.create(sub_ino, "new.txt", 0o644).unwrap().ino;
        vfs.write(new_ino, 0, b"n1\n").unwrap();
        let new_edited = vfs.getattr(new_ino).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));

        // 1. Snap (`baseline_mtime = None`, `reset_upper = false`) must preserve untouched file
        //    ctime/mtime, keep snapped files' pre-snap mtime, and leave `dirty_paths` empty.
        vfs.switch_base_clearing_paths(
            vec![LayerSpec::git("main", t1, base)],
            None,
            false,
            &["a.txt".into(), "sub/new.txt".into()],
        )
        .unwrap();
        assert!(vfs.dirty_paths().is_empty(), "dirty_paths must be empty after snap: {:?}", vfs.dirty_paths());
        let b_after = vfs.getattr(b_before.ino).unwrap();
        assert_eq!((b_after.mtime, b_after.ctime, b_after.ctime_nsec), (b_before.mtime, b_before.ctime, b_before.ctime_nsec));
        let c_after = vfs.lookup(ROOT_INO, "c.txt").unwrap();
        assert_eq!(c_after.mtime, base, "unlooked-up file must keep original baseline_mtime");
        assert_eq!((c_after.ctime, c_after.ctime_nsec), (b_before.ctime, b_before.ctime_nsec), "snap must not restart ctime");
        let a_after = vfs.getattr(a_ino).unwrap();
        assert_eq!((a_after.mtime, a_after.mtime_nsec), (a_edited.mtime, a_edited.mtime_nsec));
        let new_after = vfs.getattr(new_ino).unwrap();
        assert_eq!((new_after.mtime, new_after.mtime_nsec), (new_edited.mtime, new_edited.mtime_nsec));

        // 2. Second snap in `sub/` must still demote `sub/` cleanly despite `sub/new.txt` keeping snapped mtime,
        //    and dropping an already-effective whiteout during snap must NOT advance parent dir ctime.
        let other_ino = vfs.create(sub_ino, "other.txt", 0o644).unwrap().ino;
        vfs.write(other_ino, 0, b"n2\n").unwrap();
        vfs.switch_base_clearing_paths(vec![LayerSpec::git("main", t2, base)], None, false, &["sub/other.txt".into()]).unwrap();
        assert!(vfs.dirty_paths().is_empty(), "second snap in sub/ must leave dirty_paths empty: {:?}", vfs.dirty_paths());

        vfs.unlink(sub_ino, "other.txt").unwrap();
        let sub_before_wo_snap = vfs.getattr(sub_ino).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        vfs.switch_base_clearing_paths(vec![LayerSpec::git("main", t1, base)], None, false, &["sub/other.txt".into()]).unwrap();
        let sub_after_wo_snap = vfs.getattr(sub_ino).unwrap();
        assert_eq!(
            (sub_after_wo_snap.ctime, sub_after_wo_snap.ctime_nsec),
            (sub_before_wo_snap.ctime, sub_before_wo_snap.ctime_nsec),
            "dropping effective whiteout during snap must not advance parent dir ctime"
        );
        assert!(vfs.dirty_paths().is_empty());

        // 2b. Renaming/backdating (`mv` or `edit + touch -r`) then snapping must store max(mtime, ctime)
        //     so post-snap builds never see a stale pre-rename mtime, and must survive reopen.
        let alt_ino = vfs.create(ROOT_INO, "alt.txt", 0o644).unwrap().ino;
        vfs.write(alt_ino, 0, b"a1\n").unwrap();
        vfs.setattr(alt_ino, SetAttr { mtime: Some(base - 500), mtime_nsec: Some(0), ..Default::default() }).unwrap();
        vfs.rename(ROOT_INO, "alt.txt", ROOT_INO, "a.txt").unwrap();
        let a_renamed = vfs.lookup(ROOT_INO, "a.txt").unwrap();
        assert_eq!(a_renamed.mtime, base - 500);
        assert!(a_renamed.ctime > base, "rename must advance ctime");
        vfs.switch_base_clearing_paths(vec![LayerSpec::git("main", t1, base)], None, false, &["a.txt".into()]).unwrap();
        let a_after_rename_snap = vfs.lookup(ROOT_INO, "a.txt").unwrap();
        assert!(
            (a_after_rename_snap.mtime, a_after_rename_snap.mtime_nsec) >= (a_renamed.ctime, a_renamed.ctime_nsec),
            "snapped rename/backdated file must carry max(mtime, ctime)"
        );

        // 3. Reopen after compacted journal preserves snapped pre-snap mtime on `a.txt` and `sub/new.txt`.
        vfs.unmount();
        drop(vfs);
        let re = open_vfs("snap-warm", state, pool, tc, vec![LayerSpec::git("main", t1, base)], base);
        let a_re = re.lookup(ROOT_INO, "a.txt").unwrap();
        assert_eq!((a_re.mtime, a_re.mtime_nsec), (a_after_rename_snap.mtime, a_after_rename_snap.mtime_nsec));
        let sub_re = re.lookup(ROOT_INO, "sub").unwrap();
        let new_re = re.lookup(sub_re.ino, "new.txt").unwrap();
        assert_eq!((new_re.mtime, new_re.mtime_nsec), (new_edited.mtime, new_edited.mtime_nsec));
        assert!(re.dirty_paths().is_empty());

        // 3b. Switching lower content on a snapped file WITHOUT listing it in `clear_paths` must NEVER
        //     resurrect old content into upper or leave `dirty_paths` non-empty.
        re.switch_base_clearing_paths(vec![LayerSpec::git("main", t0, base)], None, false, &[]).unwrap();
        assert!(re.dirty_paths().is_empty(), "lower change on snapped file must not resurrect upper: {:?}", re.dirty_paths());
        let a_switched = re.lookup(ROOT_INO, "a.txt").unwrap();
        assert_eq!(re.read(a_switched.ino, 0, 16).unwrap(), b"a0\n", "must expose new lower blob");
        assert_eq!(a_switched.mtime, base, "lower identity change must clear snapped mtime");

        // 4. Undo-style base switch (`Some(new_baseline)`) DOES advance baseline_mtime, restart ctime,
        //    and leave `dirty_paths` empty even with `clear_paths = []`.
        let new_base = base + 500;
        let b_re_before = re.lookup(ROOT_INO, "b.txt").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        re.switch_base_clearing_paths(vec![LayerSpec::git("main", t1, new_base)], Some(new_base), false, &[]).unwrap();
        assert!(re.dirty_paths().is_empty(), "Some(new_base) switch must leave dirty_paths empty");
        assert_eq!(re.baseline_mtime(), new_base);
        let c_re_after = re.lookup(ROOT_INO, "c.txt").unwrap();
        assert_eq!(c_re_after.mtime, new_base);
        assert!(
            (c_re_after.ctime, c_re_after.ctime_nsec) > (b_re_before.ctime, b_re_before.ctime_nsec),
            "Some(new_base) switch must restart ctime for newly looked-up inodes"
        );
        re.unmount();
    }

    #[test]
    fn switch_base_snap_propagates_dir_replacement_and_retargeted_symlink_mtimes() {
        let dir = tmp_dir("snap-dir-sym");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let tc = Arc::new(TreeCache::new());
        let base = 1_700_000_000i64;
        let put_tree = |entries: &mut [GitTreeEntry]| -> GitOid {
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            pool.put_git_object(GitObjKind::Tree, &encode_git_tree(entries)).unwrap()
        };

        // 1. Directory replacement (`mv src parked; mv alt src`): unloaded `alt/main.rs` moving
        //    into `src/main.rs` must inherit the directory rename timestamp (live and after reopen),
        //    while untouched `keep.txt` retains `base`.
        let blob_a = gblob(&pool, b"A\n");
        let blob_b = gblob(&pool, b"B\n");
        let blob_k = gblob(&pool, b"keep\n");
        let t_src_a = put_tree(&mut [GitTreeEntry { mode: 0o100644, name: "main.rs".into(), oid: blob_a }]);
        let t_src_b = put_tree(&mut [GitTreeEntry { mode: 0o100644, name: "main.rs".into(), oid: blob_b }]);
        let t_dir0 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "alt".into(), oid: t_src_b },
            GitTreeEntry { mode: 0o100644, name: "keep.txt".into(), oid: blob_k },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src_a },
        ]);
        let t_dir1 = put_tree(&mut [
            GitTreeEntry { mode: 0o100644, name: "keep.txt".into(), oid: blob_k },
            GitTreeEntry { mode: 0o040000, name: "parked".into(), oid: t_src_a },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src_b },
        ]);
        let state1 = dir.join("state-dir");
        let vfs = open_vfs("dir-swap", &state1, pool.clone(), tc.clone(), vec![LayerSpec::git("main", t_dir0, base)], base);
        let src0 = vfs.lookup(ROOT_INO, "src").unwrap();
        let main0 = vfs.lookup(src0.ino, "main.rs").unwrap();
        assert_eq!(main0.mtime, base);
        // Do NOT look up `alt/main.rs` before moving `alt` into `src`.
        vfs.rename(ROOT_INO, "src", ROOT_INO, "parked").unwrap();
        vfs.rename(ROOT_INO, "alt", ROOT_INO, "src").unwrap();
        let src_moved = vfs.lookup(ROOT_INO, "src").unwrap();
        assert!(src_moved.ctime > base);
        vfs.switch_base_clearing_paths(
            vec![LayerSpec::git("main", t_dir1, base)],
            None,
            false,
            &["alt/main.rs".into(), "parked/main.rs".into(), "src/main.rs".into()],
        )
        .unwrap();
        assert_eq!(vfs.baseline_mtime(), base, "dir swap keeps warm baseline for untouched files");
        let main_live = vfs.lookup(src_moved.ino, "main.rs").unwrap();
        assert!(
            (main_live.mtime, main_live.mtime_nsec) >= (src_moved.ctime, src_moved.ctime_nsec),
            "replaced dir descendant must advance mtime live: {main_live:?} vs {src_moved:?}"
        );
        assert!(
            (main_live.ctime, main_live.ctime_nsec) >= (main_live.mtime, main_live.mtime_nsec),
            "snapped lower descendant must keep ctime >= mtime"
        );
        assert_eq!(vfs.lookup(ROOT_INO, "keep.txt").unwrap().mtime, base);
        vfs.unmount();
        drop(vfs);
        let re = open_vfs("dir-swap", &state1, pool.clone(), tc.clone(), vec![LayerSpec::git("main", t_dir1, base)], base);
        let src_re = re.lookup(ROOT_INO, "src").unwrap();
        let main_re = re.lookup(src_re.ino, "main.rs").unwrap();
        assert_eq!((main_re.mtime, main_re.mtime_nsec), (main_live.mtime, main_live.mtime_nsec));
        assert_eq!(re.read(main_re.ino, 0, 16).unwrap(), b"B\n");
        re.unmount();

        // Also verify `was_upper` edited file inside a relocated directory keeps `ctime >= mtime`.
        let state_up = dir.join("state-dir-upper");
        let vup = open_vfs("dir-swap-up", &state_up, pool.clone(), tc.clone(), vec![LayerSpec::git("main", t_dir0, base)], base);
        let alt_d = vup.lookup(ROOT_INO, "alt").unwrap().ino;
        let alt_m = vup.lookup(alt_d, "main.rs").unwrap().ino;
        vup.write(alt_m, 0, b"B2\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        vup.rename(ROOT_INO, "src", ROOT_INO, "parked").unwrap();
        vup.rename(ROOT_INO, "alt", ROOT_INO, "src").unwrap();
        let blob_b2 = gblob(&pool, b"B2\n");
        let t_src_b2 = put_tree(&mut [GitTreeEntry { mode: 0o100644, name: "main.rs".into(), oid: blob_b2 }]);
        let t_dir1_up = put_tree(&mut [
            GitTreeEntry { mode: 0o100644, name: "keep.txt".into(), oid: blob_k },
            GitTreeEntry { mode: 0o040000, name: "parked".into(), oid: t_src_a },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src_b2 },
        ]);
        vup.switch_base_clearing_paths(
            vec![LayerSpec::git("main", t_dir1_up, base)],
            None,
            false,
            &["alt/main.rs".into(), "parked/main.rs".into(), "src/main.rs".into()],
        )
        .unwrap();
        let src_up = vup.lookup(ROOT_INO, "src").unwrap();
        let m_up = vup.lookup(src_up.ino, "main.rs").unwrap();
        assert!(
            (m_up.ctime, m_up.ctime_nsec) >= (m_up.mtime, m_up.mtime_nsec),
            "edited upper in dir swap must keep ctime >= mtime"
        );
        vup.unmount();

        // 2. Retargeted symlink (`ln -sfn ../pkg/alt src/main.rs`), loaded unchanged subdir with
        //    unloaded target, tracked generated file `gen.src`/`gen.txt`, explicit mtime (`touch`),
        //    unchanged-content upper file, private `LayrTree` targets, 12-hop chain, 70-file dir
        //    symlink, and cycle termination — ALL without moving `baseline_mtime` or unrelated files!
        let sym_pkg_a = gblob(&pool, b"../pkg/a");
        let sym_pkg_alt = gblob(&pool, b"../pkg/alt");
        let blob_e0 = gblob(&pool, b"e0\n");
        let blob_e1 = gblob(&pool, b"e1\n");
        let t_pkg = put_tree(&mut [
            GitTreeEntry { mode: 0o100644, name: "a".into(), oid: blob_a },
            GitTreeEntry { mode: 0o100644, name: "alt".into(), oid: blob_b },
            GitTreeEntry { mode: 0o100644, name: "keep".into(), oid: blob_k },
            GitTreeEntry { mode: 0o100644, name: "touched".into(), oid: blob_a },
            GitTreeEntry { mode: 0o100644, name: "rewritten".into(), oid: blob_b },
        ]);
        let sym_touch = gblob(&pool, b"../pkg/touched");
        let sym_rewr = gblob(&pool, b"../pkg/rewritten");
        let sym_priv_a = gblob(&pool, b"../priv/pa");
        let sym_priv_b = gblob(&pool, b"../priv/pb");
        // 12-hop symlink chain (>8 hops) + cycle.
        let mut chain_entries = vec![GitTreeEntry { mode: 0o100644, name: "leaf".into(), oid: blob_a }];
        for i in 0..12 {
            let tgt = if i == 11 { "leaf".to_string() } else { format!("h{}", i + 1) };
            chain_entries.push(GitTreeEntry { mode: 0o120000, name: format!("h{i}"), oid: gblob(&pool, tgt.as_bytes()) });
        }
        chain_entries.push(GitTreeEntry { mode: 0o120000, name: "c1".into(), oid: gblob(&pool, b"c2") });
        chain_entries.push(GitTreeEntry { mode: 0o120000, name: "c2".into(), oid: gblob(&pool, b"c1") });
        let t_chain = put_tree(&mut chain_entries);
        // 70-file directory (>64 cap) for directory symlink retarget.
        let mut many_a = vec![];
        let mut many_b = vec![];
        for i in 0..70 {
            many_a.push(GitTreeEntry { mode: 0o100644, name: format!("f{i:02}"), oid: blob_a });
            many_b.push(GitTreeEntry { mode: 0o100644, name: format!("f{i:02}"), oid: blob_b });
        }
        let t_many_a = put_tree(&mut many_a);
        let t_many_b = put_tree(&mut many_b);
        let t_slink0 = put_tree(&mut [
            GitTreeEntry { mode: 0o120000, name: "main.rs".into(), oid: sym_pkg_a },
            GitTreeEntry { mode: 0o120000, name: "tlink".into(), oid: sym_touch },
            GitTreeEntry { mode: 0o120000, name: "plink".into(), oid: sym_priv_a },
            GitTreeEntry { mode: 0o120000, name: "clink".into(), oid: gblob(&pool, b"../chain/c1") },
            GitTreeEntry { mode: 0o120000, name: "dlink".into(), oid: gblob(&pool, b"../many_a") },
        ]);
        let t_slink1 = put_tree(&mut [
            GitTreeEntry { mode: 0o120000, name: "main.rs".into(), oid: sym_pkg_alt },
            GitTreeEntry { mode: 0o120000, name: "tlink".into(), oid: sym_rewr },
            GitTreeEntry { mode: 0o120000, name: "plink".into(), oid: sym_priv_b },
            GitTreeEntry { mode: 0o120000, name: "clink".into(), oid: gblob(&pool, b"../chain/h0") },
            GitTreeEntry { mode: 0o120000, name: "dlink".into(), oid: gblob(&pool, b"../many_b") },
        ]);
        let t_sym0 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "chain".into(), oid: t_chain },
            GitTreeEntry { mode: 0o100644, name: "gen.src".into(), oid: blob_e0 },
            GitTreeEntry { mode: 0o100644, name: "gen.txt".into(), oid: blob_k },
            GitTreeEntry { mode: 0o040000, name: "many_a".into(), oid: t_many_a },
            GitTreeEntry { mode: 0o040000, name: "many_b".into(), oid: t_many_b },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_slink0 },
        ]);
        let t_sym1 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "chain".into(), oid: t_chain },
            GitTreeEntry { mode: 0o100644, name: "gen.src".into(), oid: blob_e1 },
            GitTreeEntry { mode: 0o100644, name: "gen.txt".into(), oid: blob_k },
            GitTreeEntry { mode: 0o040000, name: "many_a".into(), oid: t_many_a },
            GitTreeEntry { mode: 0o040000, name: "many_b".into(), oid: t_many_b },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_slink1 },
        ]);
        // Private LayrTree with older nonzero TreeEntry mtime (`base - 500`).
        let priv_src = dir.join("priv-src");
        std::fs::create_dir_all(priv_src.join("priv")).unwrap();
        let old_ts = std::time::UNIX_EPOCH + std::time::Duration::from_secs((base - 500) as u64);
        for (n, b) in [("pa", b"PA\n"), ("pb", b"PB\n")] {
            let p = priv_src.join("priv").join(n);
            std::fs::write(&p, b).unwrap();
            std::fs::File::open(&p).unwrap().set_modified(old_ts).unwrap();
        }
        let (priv_tree, _) = pool.ingest_dir_as_cache_tree(&priv_src).unwrap();
        let layers0 = vec![LayerSpec::git("main", t_sym0, base), LayerSpec::layr("priv", priv_tree)];
        let layers1 = vec![LayerSpec::git("main", t_sym1, base), LayerSpec::layr("priv", priv_tree)];
        let state2 = dir.join("state-sym");
        let svfs = open_vfs("sym-retarget", &state2, pool.clone(), tc.clone(), layers0, base);
        // Load `pkg/` and `pkg/a`, deliberately leaving `pkg/alt` UNLOADED before snap!
        let pkg0 = svfs.lookup(ROOT_INO, "pkg").unwrap();
        let a0 = svfs.lookup(pkg0.ino, "a").unwrap();
        assert_eq!(a0.mtime, base);
        // Explicit mtime (`touch`) on `pkg/touched`, and unchanged-bytes rewrite on `pkg/rewritten`.
        let touched_ino = svfs.lookup(pkg0.ino, "touched").unwrap().ino;
        svfs.setattr(touched_ino, SetAttr { mtime: Some(base - 10), mtime_nsec: Some(0), ..Default::default() }).unwrap();
        let rewr_ino = svfs.lookup(pkg0.ino, "rewritten").unwrap().ino;
        svfs.write(rewr_ino, 0, b"B\n").unwrap();
        // Edit `gen.src` (tracked source for `gen.txt`) within the same second.
        let gen_src_ino = svfs.lookup(ROOT_INO, "gen.src").unwrap().ino;
        svfs.write(gen_src_ino, 0, b"e1\n").unwrap();
        let pre_snap = svfs.getattr(gen_src_ino).unwrap();
        let gen_txt_ino = svfs.lookup(ROOT_INO, "gen.txt").unwrap().ino;
        assert_eq!(svfs.getattr(gen_txt_ino).unwrap().mtime, base);
        let inval = svfs
            .switch_base_clearing_paths(
                layers1.clone(),
                None,
                false,
                &[
                    "gen.src".into(),
                    "src/main.rs".into(),
                    "src/tlink".into(),
                    "src/plink".into(),
                    "src/clink".into(),
                    "src/dlink".into(),
                ],
            )
            .unwrap();
        assert_eq!(svfs.baseline_mtime(), base, "symlink snap must NOT advance global baseline_mtime");
        // Tracked generated output `gen.txt` and unrelated `pkg/keep` stay untouched!
        let gen_src_live = svfs.getattr(gen_src_ino).unwrap();
        let gen_txt_live = svfs.getattr(gen_txt_ino).unwrap();
        assert_eq!(gen_txt_live.mtime, base, "unchanged tracked output gen.txt must not advance");
        assert!(
            (gen_src_live.mtime, gen_src_live.mtime_nsec) > (gen_txt_live.mtime, gen_txt_live.mtime_nsec),
            "edited gen.src must stay strictly newer than gen.txt"
        );
        assert_eq!(svfs.lookup(pkg0.ino, "keep").unwrap().mtime, base, "unrelated file must not advance");
        // Both old (`pkg/a`) and previously-unloaded new (`pkg/alt`) targets advance + invalidate!
        assert!(inval.iter().any(|t| t.name == "a") && inval.iter().any(|t| t.name == "alt"));
        let a_live = svfs.getattr(a0.ino).unwrap();
        let alt_live = svfs.lookup(pkg0.ino, "alt").unwrap();
        let touched_live = svfs.getattr(touched_ino).unwrap();
        let rewr_live = svfs.getattr(rewr_ino).unwrap();
        let priv_d = svfs.lookup(ROOT_INO, "priv").unwrap().ino;
        let pa_live = svfs.lookup(priv_d, "pa").unwrap();
        let pb_live = svfs.lookup(priv_d, "pb").unwrap();
        let chain_d = svfs.lookup(ROOT_INO, "chain").unwrap().ino;
        let leaf_live = svfs.lookup(chain_d, "leaf").unwrap();
        let many_b_d = svfs.lookup(ROOT_INO, "many_b").unwrap().ino;
        let f69_live = svfs.lookup(many_b_d, "f69").unwrap();
        for (lbl, attr) in [
            ("pkg/a", &a_live),
            ("pkg/alt", &alt_live),
            ("pkg/touched", &touched_live),
            ("pkg/rewritten", &rewr_live),
            ("priv/pa", &pa_live),
            ("priv/pb", &pb_live),
            ("chain/leaf", &leaf_live),
            ("many_b/f69", &f69_live),
        ] {
            assert!(
                (attr.mtime, attr.mtime_nsec) > (pre_snap.mtime, pre_snap.mtime_nsec),
                "{lbl} must advance strictly past pre-snap time: {attr:?} vs {pre_snap:?}"
            );
            assert!((attr.ctime, attr.ctime_nsec) >= (attr.mtime, attr.mtime_nsec), "{lbl}: ctime >= mtime");
        }
        svfs.unmount();
        drop(svfs);
        // Reopen: all stamped targets (including private LayrTree, explicit mtime, upper rewrite,
        // unloaded pkg/alt, 12-hop chain, 70-file dir) retain their advanced mtimes; unrelated files stay at `base`.
        let sre = open_vfs("sym-retarget", &state2, pool.clone(), tc.clone(), layers1, base);
        let pkg_re = sre.lookup(ROOT_INO, "pkg").unwrap().ino;
        let priv_re = sre.lookup(ROOT_INO, "priv").unwrap().ino;
        assert_eq!(sre.lookup(ROOT_INO, "gen.txt").unwrap().mtime, base);
        assert_eq!(sre.lookup(pkg_re, "keep").unwrap().mtime, base);
        assert_eq!(
            (sre.lookup(pkg_re, "a").unwrap().mtime, sre.lookup(pkg_re, "a").unwrap().mtime_nsec),
            (a_live.mtime, a_live.mtime_nsec)
        );
        assert_eq!(
            (sre.lookup(pkg_re, "alt").unwrap().mtime, sre.lookup(pkg_re, "alt").unwrap().mtime_nsec),
            (alt_live.mtime, alt_live.mtime_nsec)
        );
        assert_eq!(
            (sre.lookup(pkg_re, "touched").unwrap().mtime, sre.lookup(pkg_re, "touched").unwrap().mtime_nsec),
            (touched_live.mtime, touched_live.mtime_nsec)
        );
        assert_eq!(
            (sre.lookup(pkg_re, "rewritten").unwrap().mtime, sre.lookup(pkg_re, "rewritten").unwrap().mtime_nsec),
            (rewr_live.mtime, rewr_live.mtime_nsec)
        );
        assert_eq!(
            (sre.lookup(priv_re, "pa").unwrap().mtime, sre.lookup(priv_re, "pa").unwrap().mtime_nsec),
            (pa_live.mtime, pa_live.mtime_nsec)
        );
        assert_eq!(
            (sre.lookup(priv_re, "pb").unwrap().mtime, sre.lookup(priv_re, "pb").unwrap().mtime_nsec),
            (pb_live.mtime, pb_live.mtime_nsec)
        );
        sre.unmount();

        // 3. Isolated regression checks (each case verified independently with zero cross-masking):
        //    (a) live upper override `mid -> a` + snap only `main.rs -> alt`,
        //    (b) multi-step `c -> a -> alt` between snaps + live `fork_state` preserving `retired_symlinks`,
        //    (c) absolute in-line symlink via `with_mount_path`,
        //    (d) unchanged `trav.rs -> ../selected/../main.rs` across atomic `one/lib -> two/lib -> three/lib` + reopen,
        //    (e) order-preserving tracked `ord/in > ord/out` across same-snap, prior-snap (`snapped_mtime`), and explicit-mtime inputs
        //        with untouched ignored `ord/out.o`,
        //    (f) brand-new unrelated symlink `brand_new -> pkg/keep` stamps nothing (0 rebuilds on dirty/snapped files),
        //    (g) delete tracked link -> snap -> unrelated snap -> reopen -> re-add to new target -> snap stamps both targets,
        //    (h) explicit `Some(new_base)` updates untouched loaded `pkg/keep` (`base -> nb`) to match cold/reopened with invalidation,
        //    (i) broken self-loop & mutual-loop retargets terminate immediately within bounded memory,
        //    (j) symlink replaced by real dir (and dir holding new link) stamps resolved targets while ignored/brand-new traversing links do not.
        let (bc, b_one, b_two, b_three, b_in, b_out, b_empty, b_snapped) = (
            gblob(&pool, b"C\n"),
            gblob(&pool, b"ONE\n"),
            gblob(&pool, b"TWO\n"),
            gblob(&pool, b"THREE\n"),
            gblob(&pool, b"in\n"),
            gblob(&pool, b"out\n"),
            gblob(&pool, b""),
            gblob(&pool, b"snapped-v1\n"),
        );
        let t_empty = put_tree(&mut [GitTreeEntry { mode: 0o100644, name: "k".into(), oid: blob_k }]);
        let mk_pkg = |b_main: GitOid| {
            put_tree(&mut [
                GitTreeEntry { mode: 0o100644, name: "main.rs".into(), oid: b_main },
                GitTreeEntry { mode: 0o040000, name: "lib".into(), oid: t_empty },
            ])
        };
        let (t_one, t_two, t_three) = (mk_pkg(b_one), mk_pkg(b_two), mk_pkg(b_three));
        let t_pkg_i = put_tree(&mut [
            GitTreeEntry { mode: 0o100644, name: "a".into(), oid: blob_a },
            GitTreeEntry { mode: 0o100644, name: "alt".into(), oid: blob_b },
            GitTreeEntry { mode: 0o100644, name: "c".into(), oid: bc },
            GitTreeEntry { mode: 0o100644, name: "keep".into(), oid: blob_k },
        ]);
        let (sl_c, sl_b, sl_mid, sl_sel1, sl_sel3, sl_trav, sl_cur_in, sl_cur_out, sl_keep) = (
            gblob(&pool, b"../pkg/c"),
            gblob(&pool, b"../pkg/alt"),
            gblob(&pool, b"mid"),
            gblob(&pool, b"one/lib"),
            gblob(&pool, b"three/lib"),
            gblob(&pool, b"../selected/../main.rs"),
            gblob(&pool, b"ord/in"),
            gblob(&pool, b"ord/out"),
            gblob(&pool, b"pkg/keep"),
        );

        // (a) Live upper override `mid -> a` + snap only `main.rs -> alt` stamps `pkg/a`, `pkg/c`, `pkg/alt` while `pkg/keep` stays `base`.
        let t_src_a0 = put_tree(&mut [
            GitTreeEntry { mode: 0o120000, name: "mid".into(), oid: sl_c },
            GitTreeEntry { mode: 0o120000, name: "main.rs".into(), oid: sl_mid },
            GitTreeEntry { mode: 0o120000, name: "empty".into(), oid: b_empty },
        ]);
        let t_src_a1 = put_tree(&mut [
            GitTreeEntry { mode: 0o120000, name: "mid".into(), oid: sl_c },
            GitTreeEntry { mode: 0o120000, name: "main.rs".into(), oid: sl_b },
            GitTreeEntry { mode: 0o120000, name: "empty".into(), oid: b_empty },
        ]);
        let t_a0 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src_a0 },
        ]);
        let t_a1 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src_a1 },
        ]);
        let va = open_vfs("r5-a", dir.join("state-a"), pool.clone(), tc.clone(), vec![LayerSpec::git("main", t_a0, base)], base);
        let sa = va.lookup(ROOT_INO, "src").unwrap().ino;
        va.unlink(sa, "mid").unwrap();
        va.symlink(sa, "mid", "../pkg/a").unwrap();
        va.unlink(sa, "main.rs").unwrap();
        va.symlink(sa, "main.rs", "../pkg/alt").unwrap();
        va.switch_base_clearing_paths(vec![LayerSpec::git("main", t_a1, base)], None, false, &["src/main.rs".into()]).unwrap();
        let pk_a = va.lookup(ROOT_INO, "pkg").unwrap().ino;
        assert!(va.lookup(pk_a, "a").unwrap().mtime > base, "live upper mid->a must stamp pkg/a");
        assert!(va.lookup(pk_a, "c").unwrap().mtime > base, "old base mid->c must stamp pkg/c");
        assert!(va.lookup(pk_a, "alt").unwrap().mtime > base, "new target must stamp pkg/alt");
        assert_eq!(va.lookup(pk_a, "keep").unwrap().mtime, base, "unrelated pkg/keep must stay base");
        va.unmount();

        // (b) Multi-step `c -> a -> alt` between snaps + live `fork_state` preserves `retired_symlinks` so fork stamps `pkg/a` too.
        let t_b0 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry {
                mode: 0o040000,
                name: "src".into(),
                oid: put_tree(&mut [GitTreeEntry { mode: 0o120000, name: "step.rs".into(), oid: sl_c }]),
            },
        ]);
        let t_b1 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry {
                mode: 0o040000,
                name: "src".into(),
                oid: put_tree(&mut [GitTreeEntry { mode: 0o120000, name: "step.rs".into(), oid: sl_b }]),
            },
        ]);
        let vb = open_vfs("r5-b", dir.join("state-b"), pool.clone(), tc.clone(), vec![LayerSpec::git("main", t_b0, base)], base);
        let sb = vb.lookup(ROOT_INO, "src").unwrap().ino;
        vb.unlink(sb, "step.rs").unwrap();
        vb.symlink(sb, "step.rs", "../pkg/a").unwrap();
        vb.unlink(sb, "step.rs").unwrap();
        vb.symlink(sb, "step.rs", "../pkg/alt").unwrap();
        let vbf = vb.fork_state(dir.join("state-bf"), "r5-bf").unwrap();
        vbf.switch_base_clearing_paths(vec![LayerSpec::git("main", t_b1, base)], None, false, &["src/step.rs".into()]).unwrap();
        let pk_bf = vbf.lookup(ROOT_INO, "pkg").unwrap().ino;
        assert!(vbf.lookup(pk_bf, "a").unwrap().mtime > base, "live fork must inherit retired intermediate pkg/a");
        assert!(vbf.lookup(pk_bf, "c").unwrap().mtime > base);
        assert!(vbf.lookup(pk_bf, "alt").unwrap().mtime > base);
        assert_eq!(vbf.lookup(pk_bf, "keep").unwrap().mtime, base);
        vbf.unmount();
        vb.unmount();

        // (c) Absolute in-line symlink via `with_mount_path` stamps old & new targets while leaving `pkg/keep` untouched.
        let mnt = dir.join("mnt-r5");
        let abs_a = gblob(&pool, format!("{}/pkg/a", mnt.display()).as_bytes());
        let abs_b = gblob(&pool, format!("{}/pkg/alt", mnt.display()).as_bytes());
        let t_c0 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o120000, name: "abs.rs".into(), oid: abs_a },
        ]);
        let t_c1 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o120000, name: "abs.rs".into(), oid: abs_b },
        ]);
        let vc = LineVfs::open(
            LineConfig::new(
                "r5-c",
                dir.join("state-c"),
                pool.clone(),
                tc.clone(),
                vec![LayerSpec::git("main", t_c0, base)],
                base,
            )
            .with_mount_path(&mnt),
        )
        .unwrap();
        vc.unlink(ROOT_INO, "abs.rs").unwrap();
        vc.symlink(ROOT_INO, "abs.rs", &format!("{}/pkg/alt", mnt.display())).unwrap();
        vc.switch_base_clearing_paths(vec![LayerSpec::git("main", t_c1, base)], None, false, &["abs.rs".into()]).unwrap();
        let pk_c = vc.lookup(ROOT_INO, "pkg").unwrap().ino;
        assert!(vc.lookup(pk_c, "a").unwrap().mtime > base, "absolute old target must stamp");
        assert!(vc.lookup(pk_c, "alt").unwrap().mtime > base, "absolute new target must stamp");
        assert_eq!(vc.lookup(pk_c, "keep").unwrap().mtime, base);
        vc.unmount();

        // (d) Unchanged `src/trav.rs -> ../selected/../main.rs` across atomic rename `one/lib -> two/lib -> three/lib` + reopen before snap.
        let t_src_d = put_tree(&mut [GitTreeEntry { mode: 0o120000, name: "trav.rs".into(), oid: sl_trav }]);
        let t_d0 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "one".into(), oid: t_one },
            GitTreeEntry { mode: 0o040000, name: "two".into(), oid: t_two },
            GitTreeEntry { mode: 0o040000, name: "three".into(), oid: t_three },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src_d },
            GitTreeEntry { mode: 0o120000, name: "selected".into(), oid: sl_sel1 },
        ]);
        let t_d1 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "one".into(), oid: t_one },
            GitTreeEntry { mode: 0o040000, name: "two".into(), oid: t_two },
            GitTreeEntry { mode: 0o040000, name: "three".into(), oid: t_three },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src_d },
            GitTreeEntry { mode: 0o120000, name: "selected".into(), oid: sl_sel3 },
        ]);
        let state_d = dir.join("state-d");
        let vd = open_vfs("r5-d", &state_d, pool.clone(), tc.clone(), vec![LayerSpec::git("main", t_d0, base)], base);
        vd.symlink(ROOT_INO, "tmp1", "two/lib").unwrap();
        vd.rename(ROOT_INO, "tmp1", ROOT_INO, "selected").unwrap();
        vd.symlink(ROOT_INO, "tmp2", "three/lib").unwrap();
        vd.rename(ROOT_INO, "tmp2", ROOT_INO, "selected").unwrap();
        vd.unmount();
        drop(vd);
        let vd2 = open_vfs("r5-d", &state_d, pool.clone(), tc.clone(), vec![LayerSpec::git("main", t_d0, base)], base);
        vd2.switch_base_clearing_paths(vec![LayerSpec::git("main", t_d1, base)], None, false, &["selected".into()]).unwrap();
        for dname in ["one", "two", "three"] {
            let di = vd2.lookup(ROOT_INO, dname).unwrap().ino;
            assert!(vd2.lookup(di, "main.rs").unwrap().mtime > base, "{dname}/main.rs must stamp after atomic rename + reopen");
        }
        let pk_d = vd2.lookup(ROOT_INO, "pkg").unwrap().ino;
        assert_eq!(vd2.lookup(pk_d, "keep").unwrap().mtime, base);
        vd2.unmount();

        // (e)-(h) Order-preserving tracked `ord/in > ord/out` + untouched ignored `ord/out.o` + direct tracked output `cur -> ord/out`
        //         preserving order across dirty, same-snap, prior-snap, and explicit-mtime inputs; brand-new symlink stamps nothing;
        //         delete -> snap -> unrelated snap -> reopen -> re-add -> snap stamps both; and `Some(new_base)` updates untouched loaded `pkg/keep`.
        let t_ord = put_tree(&mut [
            GitTreeEntry { mode: 0o100644, name: "in".into(), oid: b_in },
            GitTreeEntry { mode: 0o100644, name: "out".into(), oid: b_out },
        ]);
        let t_e0 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "ord".into(), oid: t_ord },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o100644, name: "snapped.rs".into(), oid: blob_a },
            GitTreeEntry { mode: 0o120000, name: "cur".into(), oid: sl_cur_in },
        ]);
        let t_e1 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "ord".into(), oid: t_ord },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o100644, name: "snapped.rs".into(), oid: b_snapped },
            GitTreeEntry { mode: 0o120000, name: "cur".into(), oid: sl_cur_in },
        ]);
        let t_e2 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "ord".into(), oid: t_ord },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o100644, name: "snapped.rs".into(), oid: b_snapped },
            GitTreeEntry { mode: 0o120000, name: "cur".into(), oid: sl_cur_out },
        ]);
        let t_e3 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "ord".into(), oid: t_ord },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o100644, name: "snapped.rs".into(), oid: b_snapped },
            GitTreeEntry { mode: 0o120000, name: "cur".into(), oid: sl_cur_out },
            GitTreeEntry { mode: 0o120000, name: "brand_new".into(), oid: sl_keep },
        ]);
        let t_e4 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "ord".into(), oid: t_ord },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o100644, name: "snapped.rs".into(), oid: b_snapped },
            GitTreeEntry { mode: 0o120000, name: "brand_new".into(), oid: sl_keep },
        ]);
        let t_e5 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "ord".into(), oid: t_ord },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o100644, name: "snapped.rs".into(), oid: blob_b },
            GitTreeEntry { mode: 0o120000, name: "brand_new".into(), oid: sl_keep },
        ]);
        let sl_c_root = gblob(&pool, b"pkg/c");
        let t_e6 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "ord".into(), oid: t_ord },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o100644, name: "snapped.rs".into(), oid: blob_b },
            GitTreeEntry { mode: 0o120000, name: "brand_new".into(), oid: sl_keep },
            GitTreeEntry { mode: 0o120000, name: "cur".into(), oid: sl_c_root },
        ]);
        let state_e = dir.join("state-e");
        let ve = open_vfs("r5-e", &state_e, pool.clone(), tc.clone(), vec![LayerSpec::git("main", t_e0, base)], base);
        // First snap `snapped.rs` so it is an already-built committed file (`snapped_mtime = true`).
        let sn_ino = ve.lookup(ROOT_INO, "snapped.rs").unwrap().ino;
        ve.write(sn_ino, 0, b"snapped-v1\n").unwrap();
        ve.switch_base_clearing_paths(vec![LayerSpec::git("main", t_e1, base)], None, false, &["snapped.rs".into()]).unwrap();
        let sn_ts = ve.getattr(sn_ino).unwrap();
        // (e) Create ignored `ord/out.o`, edit tracked `ord/in`, retarget `cur -> ord/out`, snap ONLY `cur`.
        let ord_e = ve.lookup(ROOT_INO, "ord").unwrap().ino;
        let out_o = ve.create(ord_e, "out.o", 0o100644).unwrap().ino;
        ve.write(out_o, 0, b"obj\n").unwrap();
        let out_o_ts = ve.getattr(out_o).unwrap();
        let ord_in = ve.lookup(ord_e, "in").unwrap().ino;
        std::thread::sleep(std::time::Duration::from_millis(2));
        ve.write(ord_in, 0, b"in-dirty\n").unwrap();
        ve.unlink(ROOT_INO, "cur").unwrap();
        ve.symlink(ROOT_INO, "cur", "ord/out").unwrap();
        ve.switch_base_clearing_paths(vec![LayerSpec::git("main", t_e2, base)], None, false, &["cur".into()]).unwrap();
        let out_o_post = ve.getattr(out_o).unwrap();
        assert_eq!((out_o_post.mtime, out_o_post.mtime_nsec), (out_o_ts.mtime, out_o_ts.mtime_nsec), "ignored out.o untouched");
        let ord_in_post = ve.getattr(ord_in).unwrap();
        let ord_out_post = ve.lookup(ord_e, "out").unwrap();
        assert!(
            (ord_in_post.mtime, ord_in_post.mtime_nsec) > (ord_out_post.mtime, ord_out_post.mtime_nsec),
            "m-1: dirty ord/in > stamped ord/out"
        );
        assert!((ord_in_post.mtime, ord_in_post.mtime_nsec) > (out_o_post.mtime, out_o_post.mtime_nsec));
        // Prior-snapped input (`snapped.rs`) and explicitly touched input also preserve ordering > stamped `ord/out`!
        let sn_post = ve.getattr(sn_ino).unwrap();
        assert!(
            (sn_post.mtime, sn_post.mtime_nsec) > (ord_out_post.mtime, ord_out_post.mtime_nsec),
            "prior-snapped input must stay newer than newly stamped tracked output"
        );
        assert!(
            (sn_post.mtime, sn_post.mtime_nsec) > (sn_ts.mtime, sn_ts.mtime_nsec),
            "pull-in must lift prior-snapped input past stamped target"
        );
        // Same-snap input edit + link retarget (`cur: pkg/a -> ord/out`, so `ord/in` is NOT an old link target!) preserves ord/in > ord/out.
        let sl_a_root = gblob(&pool, b"pkg/a");
        let t_e0_pkg = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "ord".into(), oid: t_ord },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o100644, name: "snapped.rs".into(), oid: b_snapped },
            GitTreeEntry { mode: 0o120000, name: "cur".into(), oid: sl_a_root },
        ]);
        let t_e2_same = put_tree(&mut [
            GitTreeEntry {
                mode: 0o040000,
                name: "ord".into(),
                oid: put_tree(&mut [
                    GitTreeEntry { mode: 0o100644, name: "in".into(), oid: blob_b },
                    GitTreeEntry { mode: 0o100644, name: "out".into(), oid: b_out },
                ]),
            },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o100644, name: "snapped.rs".into(), oid: b_snapped },
            GitTreeEntry { mode: 0o120000, name: "cur".into(), oid: sl_cur_out },
        ]);
        let ve_same = open_vfs(
            "r5-same",
            dir.join("state-same"),
            pool.clone(),
            tc.clone(),
            vec![LayerSpec::git("main", t_e0_pkg, base)],
            base,
        );
        let ord_s = ve_same.lookup(ROOT_INO, "ord").unwrap().ino;
        let in_s = ve_same.lookup(ord_s, "in").unwrap().ino;
        ve_same.setattr(in_s, SetAttr { size: Some(0), ..Default::default() }).unwrap();
        ve_same.write(in_s, 0, b"B\n").unwrap();
        ve_same.unlink(ROOT_INO, "cur").unwrap();
        ve_same.symlink(ROOT_INO, "cur", "ord/out").unwrap();
        ve_same
            .switch_base_clearing_paths(
                vec![LayerSpec::git("main", t_e2_same, base)],
                None,
                false,
                &["ord/in".into(), "cur".into()],
            )
            .unwrap();
        assert!(ve_same.dirty_paths().is_empty(), "ord/in must demote cleanly to lower snapped: {:?}", ve_same.dirty_paths());
        let (in_sm, out_sm) = (ve_same.getattr(in_s).unwrap(), ve_same.lookup(ord_s, "out").unwrap());
        assert!((in_sm.mtime, in_sm.mtime_nsec) > (out_sm.mtime, out_sm.mtime_nsec), "same-snap ord/in > ord/out");
        ve_same.unmount();
        // Explicit `touch` (`explicit_mtime`) on `ord/in` + retarget `cur: pkg/a -> ord/out` also preserves ord/in > ord/out!
        let ve_tch = open_vfs(
            "r5-tch",
            dir.join("state-tch"),
            pool.clone(),
            tc.clone(),
            vec![LayerSpec::git("main", t_e0_pkg, base)],
            base,
        );
        let ord_t = ve_tch.lookup(ROOT_INO, "ord").unwrap().ino;
        let in_t = ve_tch.lookup(ord_t, "in").unwrap().ino;
        ve_tch.setattr(in_t, SetAttr { mtime: Some(base + 10), mtime_nsec: Some(500), ..Default::default() }).unwrap();
        ve_tch.unlink(ROOT_INO, "cur").unwrap();
        ve_tch.symlink(ROOT_INO, "cur", "ord/out").unwrap();
        ve_tch.switch_base_clearing_paths(vec![LayerSpec::git("main", t_e2, base)], None, false, &["cur".into()]).unwrap();
        let (in_tm, out_tm) = (ve_tch.getattr(in_t).unwrap(), ve_tch.lookup(ord_t, "out").unwrap());
        assert!((in_tm.mtime, in_tm.mtime_nsec) > (out_tm.mtime, out_tm.mtime_nsec), "explicit-mtime ord/in > ord/out");
        ve_tch.unmount();
        // (f) Brand-new symlink `brand_new -> pkg/keep` stamps NOTHING (neither pkg/keep nor dirty ord/in nor snapped.rs!).
        let pk_e = ve.lookup(ROOT_INO, "pkg").unwrap().ino;
        let keep_ino = ve.lookup(pk_e, "keep").unwrap().ino;
        assert_eq!(ve.getattr(keep_ino).unwrap().mtime, base);
        ve.symlink(ROOT_INO, "brand_new", "pkg/keep").unwrap();
        ve.switch_base_clearing_paths(vec![LayerSpec::git("main", t_e3, base)], None, false, &["brand_new".into()]).unwrap();
        assert_eq!(ve.getattr(keep_ino).unwrap().mtime, base, "brand-new symlink must not stamp pkg/keep");
        assert_eq!(
            (ve.getattr(ord_in).unwrap().mtime, ve.getattr(ord_in).unwrap().mtime_nsec),
            (ord_in_post.mtime, ord_in_post.mtime_nsec),
            "brand-new symlink must not restamp dirty ord/in"
        );
        assert_eq!(
            (ve.getattr(sn_ino).unwrap().mtime, ve.getattr(sn_ino).unwrap().mtime_nsec),
            (sn_post.mtime, sn_post.mtime_nsec),
            "brand-new symlink must not restamp already-snapped snapped.rs"
        );
        // (g) Delete `cur`, snap, snap unrelated `snapped.rs`, reopen (restart), re-add `cur -> pkg/c`, snap -> stamps `pkg/c`!
        ve.unlink(ROOT_INO, "cur").unwrap();
        ve.switch_base_clearing_paths(vec![LayerSpec::git("main", t_e4, base)], None, false, &["cur".into()]).unwrap();
        ve.write(sn_ino, 0, b"B\n").unwrap();
        ve.switch_base_clearing_paths(vec![LayerSpec::git("main", t_e5, base)], None, false, &["snapped.rs".into()]).unwrap();
        ve.unmount();
        drop(ve);
        let ve2 = open_vfs("r5-e", &state_e, pool.clone(), tc.clone(), vec![LayerSpec::git("main", t_e5, base)], base);
        let pk_e2 = ve2.lookup(ROOT_INO, "pkg").unwrap().ino;
        assert_eq!(ve2.lookup(pk_e2, "c").unwrap().mtime, base);
        ve2.symlink(ROOT_INO, "cur", "pkg/c").unwrap();
        ve2.switch_base_clearing_paths(vec![LayerSpec::git("main", t_e6, base)], None, false, &["cur".into()]).unwrap();
        assert!(ve2.lookup(pk_e2, "c").unwrap().mtime > base, "re-added link after delete+restart must stamp new target pkg/c");
        // (h) Explicit `Some(new_base)` updates UNTOUCHED loaded `pkg/keep` (`base -> nb`) with invalidation, matching cold & reopened.
        let loaded_keep = ve2.lookup(pk_e2, "keep").unwrap();
        assert_eq!(loaded_keep.mtime, base, "pkg/keep must be untouched at base before Some(nb)");
        let nb = base + 300;
        let inv_nb = ve2.switch_base_clearing_paths(vec![LayerSpec::git("main", t_e6, nb)], Some(nb), false, &[]).unwrap();
        assert!(inv_nb.iter().any(|t| t.name == "keep" && t.ino == Some(loaded_keep.ino)));
        assert_eq!(ve2.getattr(loaded_keep.ino).unwrap().mtime, nb);
        ve2.unmount();
        drop(ve2);
        let ve3 = open_vfs("r5-e", &state_e, pool.clone(), tc.clone(), vec![LayerSpec::git("main", t_e6, nb)], nb);
        let pk_e3 = ve3.lookup(ROOT_INO, "pkg").unwrap().ino;
        assert_eq!(ve3.lookup(pk_e3, "keep").unwrap().mtime, nb);
        ve3.unmount();

        // (i) Broken self-loop (`loop -> loop/x` -> `loop -> loop/y`) and mutual loop (`la -> lb/x`, `lb -> la/y`) terminate cleanly.
        let (sl_lx, sl_ly, sl_ax, sl_by, sl_ay, sl_bx) = (
            gblob(&pool, b"loop/x"),
            gblob(&pool, b"loop/y"),
            gblob(&pool, b"lb/x"),
            gblob(&pool, b"la/y"),
            gblob(&pool, b"lb/y"),
            gblob(&pool, b"la/x"),
        );
        let t_loop0 = put_tree(&mut [
            GitTreeEntry { mode: 0o120000, name: "loop".into(), oid: sl_lx },
            GitTreeEntry { mode: 0o120000, name: "la".into(), oid: sl_ax },
            GitTreeEntry { mode: 0o120000, name: "lb".into(), oid: sl_by },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
        ]);
        let t_loop1 = put_tree(&mut [
            GitTreeEntry { mode: 0o120000, name: "loop".into(), oid: sl_ly },
            GitTreeEntry { mode: 0o120000, name: "la".into(), oid: sl_ay },
            GitTreeEntry { mode: 0o120000, name: "lb".into(), oid: sl_bx },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
        ]);
        let vl = open_vfs(
            "r6-loop",
            dir.join("state-loop"),
            pool.clone(),
            tc.clone(),
            vec![LayerSpec::git("main", t_loop0, base)],
            base,
        );
        vl.unlink(ROOT_INO, "loop").unwrap();
        vl.symlink(ROOT_INO, "loop", "loop/y").unwrap();
        vl.unlink(ROOT_INO, "la").unwrap();
        vl.symlink(ROOT_INO, "la", "lb/y").unwrap();
        vl.unlink(ROOT_INO, "lb").unwrap();
        vl.symlink(ROOT_INO, "lb", "la/x").unwrap();
        vl.switch_base_clearing_paths(
            vec![LayerSpec::git("main", t_loop1, base)],
            None,
            false,
            &["loop".into(), "la".into(), "lb".into()],
        )
        .unwrap();
        assert_eq!(vl.lookup(vl.lookup(ROOT_INO, "pkg").unwrap().ino, "keep").unwrap().mtime, base);
        vl.unmount();

        // (j) Replacing symlink `selected -> one/lib` with a real directory `selected/` containing a new link `selected/x.h -> ../pkg/c`
        //     stamps both root `main.rs` (reached by `src/trav.rs -> ../selected/../main.rs`) and `pkg/c`, while an ignored/brand-new
        //     traversing link to `../selected/../pkg/keep` does NOT stamp `pkg/keep`!
        let sl_new_trav = gblob(&pool, b"../selected/../pkg/keep");
        let t_sel_dir = put_tree(&mut [GitTreeEntry { mode: 0o120000, name: "x.h".into(), oid: sl_c }]);
        let t_j0 = put_tree(&mut [
            GitTreeEntry { mode: 0o100644, name: "main.rs".into(), oid: blob_b },
            GitTreeEntry { mode: 0o040000, name: "one".into(), oid: t_one },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o040000, name: "src".into(), oid: t_src_d },
            GitTreeEntry { mode: 0o120000, name: "selected".into(), oid: sl_sel1 },
        ]);
        let t_j1 = put_tree(&mut [
            GitTreeEntry { mode: 0o100644, name: "main.rs".into(), oid: blob_b },
            GitTreeEntry { mode: 0o040000, name: "one".into(), oid: t_one },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry {
                mode: 0o040000,
                name: "src".into(),
                oid: put_tree(&mut [
                    GitTreeEntry { mode: 0o120000, name: "trav.rs".into(), oid: sl_trav },
                    GitTreeEntry { mode: 0o120000, name: "brand_new_trav".into(), oid: sl_new_trav },
                ]),
            },
            GitTreeEntry { mode: 0o040000, name: "selected".into(), oid: t_sel_dir },
        ]);
        let vj =
            open_vfs("r6-dir", dir.join("state-dir"), pool.clone(), tc.clone(), vec![LayerSpec::git("main", t_j0, base)], base);
        let sj = vj.lookup(ROOT_INO, "src").unwrap().ino;
        vj.symlink(sj, "ign_trav", "../selected/../pkg/keep").unwrap();
        vj.symlink(sj, "brand_new_trav", "../selected/../pkg/keep").unwrap();
        vj.unlink(ROOT_INO, "selected").unwrap();
        let sel_d = vj.mkdir(ROOT_INO, "selected", 0o755).unwrap().ino;
        vj.symlink(sel_d, "x.h", "../pkg/c").unwrap();
        vj.switch_base_clearing_paths(
            vec![LayerSpec::git("main", t_j1, base)],
            None,
            false,
            &["selected".into(), "selected/x.h".into(), "src/brand_new_trav".into()],
        )
        .unwrap();
        assert!(vj.lookup(ROOT_INO, "main.rs").unwrap().mtime > base, "dir replacing symlink must stamp traversed main.rs");
        let pk_j = vj.lookup(ROOT_INO, "pkg").unwrap().ino;
        assert!(vj.lookup(pk_j, "c").unwrap().mtime > base, "new link inside dir replacing symlink must stamp pkg/c");
        assert_eq!(vj.lookup(pk_j, "keep").unwrap().mtime, base, "ignored/brand-new traversing links must not stamp pkg/keep");
        vj.unmount();

        // (k) Retargeting a directory link to a directory of 600 sibling symlinks must stamp ALL 600 targets (no 512-cap drop!).
        let mut target_entries = vec![];
        let mut link_entries = vec![];
        for i in 0..600 {
            let fname = format!("f{i:03}");
            let lname = format!("l{i:03}");
            let tgt = gblob(&pool, format!("../targets/{fname}").as_bytes());
            target_entries.push(GitTreeEntry { mode: 0o100644, name: fname, oid: blob_a });
            link_entries.push(GitTreeEntry { mode: 0o120000, name: lname, oid: tgt });
        }
        let t_targets = put_tree(&mut target_entries);
        let t_links600 = put_tree(&mut link_entries);
        let sl_v1 = gblob(&pool, b"pkg");
        let sl_v2 = gblob(&pool, b"links600");
        let t_k0 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "links600".into(), oid: t_links600 },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o040000, name: "targets".into(), oid: t_targets },
            GitTreeEntry { mode: 0o120000, name: "cur".into(), oid: sl_v1 },
        ]);
        let t_k1 = put_tree(&mut [
            GitTreeEntry { mode: 0o040000, name: "links600".into(), oid: t_links600 },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o040000, name: "targets".into(), oid: t_targets },
            GitTreeEntry { mode: 0o120000, name: "cur".into(), oid: sl_v2 },
        ]);
        let vk =
            open_vfs("r8-600", dir.join("state-600"), pool.clone(), tc.clone(), vec![LayerSpec::git("main", t_k0, base)], base);
        vk.unlink(ROOT_INO, "cur").unwrap();
        vk.symlink(ROOT_INO, "cur", "links600").unwrap();
        vk.switch_base_clearing_paths(vec![LayerSpec::git("main", t_k1, base)], None, false, &["cur".into()]).unwrap();
        let td = vk.lookup(ROOT_INO, "targets").unwrap().ino;
        assert!(vk.lookup(td, "f000").unwrap().mtime > base, "first sibling target must stamp");
        assert!(vk.lookup(td, "f599").unwrap().mtime > base, "600th sibling target must stamp (no 512 budget drop)");
        vk.unmount();

        // (l) 10-link nested branching chain (`s{i}: s{i+1}/x/.. -> s{i+1}/y/..`, `s9: d_base/x/.. -> d_base/y/..`)
        //     where pending tails retain all 2^10 = 1,024 distinct `{x, y}^10` suffixes before reaching `d_base` (which only
        //     holds `y/k`, so `old_root` never reaches `pkg/*`):
        //     - `entry -> s0/../pkg/alt` fails under a shared 512-state cap and passes with isolated deterministic hops.
        //     - `conv -> c0/../pkg/a` (`c0: c2 -> c1`, `c1 -> c2`, `c2 -> s0/../box`) speculatively queues `c2` before
        //       deterministic `c0 -> c1 -> c2` converges on the exact same key, catching removal of `(key, spec)` distinction.
        let t_yk = put_tree(&mut [GitTreeEntry { mode: 0o100644, name: "k".into(), oid: b_out }]);
        let t_dbase = put_tree(&mut [GitTreeEntry { mode: 0o040000, name: "y".into(), oid: t_yk }]);
        let t_box = put_tree(&mut [GitTreeEntry { mode: 0o100644, name: "stub".into(), oid: b_in }]);
        let sl_entry = gblob(&pool, b"s0/../pkg/alt");
        let sl_conv = gblob(&pool, b"c0/../pkg/a");
        let sl_c2 = gblob(&pool, b"s0/../box");
        let (sl_c1, sl_to_c2) = (gblob(&pool, b"c1"), gblob(&pool, b"c2"));
        let mut ch0 = vec![
            GitTreeEntry { mode: 0o040000, name: "box".into(), oid: t_box },
            GitTreeEntry { mode: 0o040000, name: "d_base".into(), oid: t_dbase },
            GitTreeEntry { mode: 0o040000, name: "pkg".into(), oid: t_pkg_i },
            GitTreeEntry { mode: 0o120000, name: "entry".into(), oid: sl_entry },
            GitTreeEntry { mode: 0o120000, name: "conv".into(), oid: sl_conv },
            GitTreeEntry { mode: 0o120000, name: "c0".into(), oid: sl_to_c2 },
            GitTreeEntry { mode: 0o120000, name: "c1".into(), oid: sl_to_c2 },
            GitTreeEntry { mode: 0o120000, name: "c2".into(), oid: sl_c2 },
        ];
        let mut ch1 = ch0.clone();
        ch1[5] = GitTreeEntry { mode: 0o120000, name: "c0".into(), oid: sl_c1 };
        let new_s = |i: usize| if i == 9 { "d_base/y/..".to_string() } else { format!("s{}/y/..", i + 1) };
        for i in 0..10 {
            let old_t = if i == 9 { "d_base/x/..".to_string() } else { format!("s{}/x/..", i + 1) };
            ch0.push(GitTreeEntry { mode: 0o120000, name: format!("s{i}"), oid: gblob(&pool, old_t.as_bytes()) });
            ch1.push(GitTreeEntry { mode: 0o120000, name: format!("s{i}"), oid: gblob(&pool, new_s(i).as_bytes()) });
        }
        let (t_ch0, t_ch1) = (put_tree(&mut ch0), put_tree(&mut ch1));
        let vch = open_vfs("r8-ch10", dir.join("state-ch10"), pool, tc, vec![LayerSpec::git("main", t_ch0, base)], base);
        vch.unlink(ROOT_INO, "c0").unwrap();
        vch.symlink(ROOT_INO, "c0", "c1").unwrap();
        let mut ch_clear = vec!["c0".to_string()];
        for i in 0..10 {
            let name = format!("s{i}");
            vch.unlink(ROOT_INO, &name).unwrap();
            vch.symlink(ROOT_INO, &name, &new_s(i)).unwrap();
            ch_clear.push(name);
        }
        vch.switch_base_clearing_paths(vec![LayerSpec::git("main", t_ch1, base)], None, false, &ch_clear).unwrap();
        let pk_ch = vch.lookup(ROOT_INO, "pkg").unwrap().ino;
        assert!(vch.lookup(pk_ch, "alt").unwrap().mtime > base, "unchanged 10-link traversal pkg/alt must stamp");
        assert!(vch.lookup(pk_ch, "a").unwrap().mtime > base, "converging 10-link chain pkg/a must stamp");
        assert_eq!(vch.lookup(pk_ch, "keep").unwrap().mtime, base, "unrelated pkg/keep must stay base");
        vch.unmount();
    }
}
