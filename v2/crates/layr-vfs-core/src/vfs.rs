//! `LineVfs`: platform-independent single-line overlay VFS core (ADR-0005).
//!
//! Combines:
//! - Process-wide `Arc`-shared `TreeCache` (stacked canonical Git + plain + encrypted layers)
//! - Generational `InodeSlab` with true per-inode `nlookup` refcounting & full ancestor-walk `is_attached`
//! - 1-ms stacked upper-layer `EpochManager` (`checkpoint` / `rollback` / CoW `fork_state`)
//! - `O(1)` append-only CRC32-framed `MetadataJournal` (preserving `ManagedLink`s across replay/reset)
//! - Stable immutable `ReaddirCache` cursors (immune to concurrent `unlink` / `rm -rf`)
//! - Bounded LRU `FdCache` with guaranteed `close` and `drop_read_fd` on copy-up/mutation
//! - Deterministic `MtimePolicy` (`lower <= baseline`, `dirty upper > baseline`)
//! - `O(dirty)` `OverlapRegistry` + built-in `git fsmonitor` v2 (`FsMonitorLog`)

use crate::access_log::{VfsAccessRecorder, VfsAccessTrace};
use crate::epoch::{
    ensure_owner_dir, ensure_owner_rw_file, EpochInfo, EpochManager, OverlaySnapshot,
    SnapshotEntry, SnapshotEntryKind,
};
use crate::fd_cache::{
    pread_exact_or_eof, pwrite_all, FdCache, DEFAULT_FD_CACHE_CAPACITY,
};
use crate::inode::{DirState, Inode, InodeInit, InodeSlab, LowerDirBinding, LowerRef};
use crate::journal::{JournalOp, MetadataJournal};
use crate::mtime::{wall_clock_now, MtimePolicy};
use crate::overlap::{FsMonitorLog, OverlapRegistry};
use crate::readdir::{DirEntry, ReaddirCache, ReaddirPage, DEFAULT_READDIR_CACHE_CAPACITY};
use crate::tree_cache::{LowerTreeRef, TreeCache};
use crate::types::{
    current_uid_gid, CompiledWritePolicy, FileAttr, FileType, InvalidationTarget, LayerSource,
    LayerSpec, SetAttr, StatFs, VfsError, VfsResult, WritePolicy, ROOT_INO,
};
use layr_objects::{EntryKind, ObjectPool, TreeEntry};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};

const LIFECYCLE_OPEN: u8 = 0;
const LIFECYCLE_FREEZING: u8 = 1;
const LIFECYCLE_CLOSED: u8 = 2;

/// Configuration for opening or creating a [`LineVfs`].
#[derive(Clone)]
pub struct LineConfig {
    pub line_name: String,
    pub state_dir: PathBuf,
    pub pool: ObjectPool,
    pub tree_cache: Arc<TreeCache>,
    /// Stacked lower read-only layers ordered lowest-to-highest priority
    /// (e.g. `[main (GitTree), private (EncryptedTree)]`).
    pub layers: Vec<LayerSpec>,
    /// Deterministic warm-cache baseline `mtime` (Unix seconds).
    pub baseline_mtime: i64,
    pub fd_cache_capacity: usize,
    pub readdir_cache_capacity: usize,
    pub overlap_registry: Option<Arc<OverlapRegistry>>,
    pub write_policy: WritePolicy,
}

impl LineConfig {
    pub fn new(
        line_name: impl Into<String>,
        state_dir: impl AsRef<Path>,
        pool: ObjectPool,
        tree_cache: Arc<TreeCache>,
        layers: Vec<LayerSpec>,
        baseline_mtime: i64,
    ) -> Self {
        Self {
            line_name: line_name.into(),
            state_dir: state_dir.as_ref().to_path_buf(),
            pool,
            tree_cache,
            layers,
            baseline_mtime,
            fd_cache_capacity: DEFAULT_FD_CACHE_CAPACITY,
            readdir_cache_capacity: DEFAULT_READDIR_CACHE_CAPACITY,
            overlap_registry: None,
            write_policy: WritePolicy::default(),
        }
    }

    pub fn with_overlap_registry(mut self, registry: Arc<OverlapRegistry>) -> Self {
        self.overlap_registry = Some(registry);
        self
    }

    pub fn with_write_policy(mut self, policy: WritePolicy) -> Self {
        self.write_policy = policy;
        self
    }
}

/// Platform-independent single-line VFS core.
pub struct LineVfs {
    line_name: RwLock<String>,
    state_dir: PathBuf,
    pool: ObjectPool,
    tree_cache: Arc<TreeCache>,
    layers: RwLock<Vec<LayerSpec>>,
    mtime_policy: MtimePolicy,
    uid: u32,
    gid: u32,
    /// Shared `read()` for all normal VFS operations (full cross-file parallelism);
    /// exclusive `write()` ONLY for sub-ms structural ops (`checkpoint`, `rollback`,
    /// `fork_state`, `switch_base`).
    epoch_lock: RwLock<()>,
    epochs: RwLock<EpochManager>,
    slab: InodeSlab,
    fd_cache: FdCache,
    readdir_cache: ReaddirCache,
    journal: Mutex<MetadataJournal>,
    dirty_paths: RwLock<HashSet<String>>,
    managed_links: RwLock<BTreeMap<String, String>>,
    overlap_registry: RwLock<Option<Arc<OverlapRegistry>>>,
    fsmonitor: FsMonitorLog,
    has_write_policy: AtomicBool,
    write_policy: RwLock<CompiledWritePolicy>,
    lifecycle: AtomicU8,
    access_recorder: Arc<VfsAccessRecorder>,
}

impl std::fmt::Debug for LineVfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LineVfs")
            .field("line_name", &self.line_name())
            .field("state_dir", &self.state_dir)
            .field("live_inodes", &self.slab.live_count())
            .finish()
    }
}

impl LineVfs {
    /// Open (or initialize) a `LineVfs` at `cfg.state_dir`, replaying any existing
    /// metadata journal cleanly.
    pub fn open(cfg: LineConfig) -> VfsResult<Self> {
        ensure_owner_dir(&cfg.state_dir)?;
        let (uid, gid) = current_uid_gid();
        let epochs = EpochManager::open(&cfg.state_dir)?;
        let journal_path = cfg.state_dir.join("journal.bin");
        let (journal, replayed_ops) = MetadataJournal::open_and_replay(&journal_path)?;

        let root_lower_dirs = layers_to_root_bindings(&cfg.layers);
        let mtime_policy = MtimePolicy::new(cfg.baseline_mtime);
        let slab = InodeSlab::new_with_root(root_lower_dirs, cfg.baseline_mtime);
        let has_write_policy = !cfg.write_policy.is_unrestricted();
        let compiled_policy = cfg.write_policy.compile();

        let vfs = Self {
            line_name: RwLock::new(cfg.line_name),
            state_dir: cfg.state_dir,
            pool: cfg.pool,
            tree_cache: cfg.tree_cache,
            layers: RwLock::new(cfg.layers),
            mtime_policy,
            uid,
            gid,
            epoch_lock: RwLock::new(()),
            epochs: RwLock::new(epochs),
            slab,
            fd_cache: FdCache::new(cfg.fd_cache_capacity),
            readdir_cache: ReaddirCache::new(cfg.readdir_cache_capacity),
            journal: Mutex::new(journal),
            dirty_paths: RwLock::new(HashSet::new()),
            managed_links: RwLock::new(BTreeMap::new()),
            overlap_registry: RwLock::new(cfg.overlap_registry),
            fsmonitor: FsMonitorLog::new(),
            has_write_policy: AtomicBool::new(has_write_policy),
            write_policy: RwLock::new(compiled_policy),
            lifecycle: AtomicU8::new(LIFECYCLE_OPEN),
            access_recorder: Arc::new(VfsAccessRecorder::new()),
        };

        if !replayed_ops.is_empty() {
            vfs.replay_ops(&replayed_ops)?;
        }
        vfs.sync_overlap_registry();
        Ok(vfs)
    }

    pub fn line_name(&self) -> String {
        self.line_name.read().unwrap().clone()
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn tree_cache(&self) -> &Arc<TreeCache> {
        &self.tree_cache
    }

    pub fn pool(&self) -> &ObjectPool {
        &self.pool
    }

    pub fn fd_cache(&self) -> &FdCache {
        &self.fd_cache
    }

    pub fn access_recorder(&self) -> &Arc<VfsAccessRecorder> {
        &self.access_recorder
    }

    /// Start a VFS-native access recording session on this line and return its session ID.
    pub fn begin_access_recording(&self) -> u64 {
        self.access_recorder.begin_session()
    }

    /// End a VFS-native access recording session on this line and return its captured trace.
    pub fn end_access_recording(&self, session_id: u64) -> Option<VfsAccessTrace> {
        self.access_recorder.end_session(session_id)
    }

    pub fn live_inode_count(&self) -> usize {
        self.slab.live_count()
    }

    pub fn baseline_mtime(&self) -> i64 {
        self.mtime_policy.baseline_mtime()
    }

    pub fn set_baseline_mtime(&self, baseline: i64) {
        self.mtime_policy.set_baseline_mtime(baseline);
    }

    /// Return the active VFS-level [`WritePolicy`] for this line.
    pub fn write_policy(&self) -> WritePolicy {
        self.write_policy.read().unwrap().policy().clone()
    }

    #[inline]
    fn ensure_open(&self) -> VfsResult<()> {
        if self.lifecycle.load(Ordering::Acquire) == LIFECYCLE_CLOSED { Err(VfsError::Stale) } else { Ok(()) }
    }

    #[inline]
    fn ensure_writable(&self) -> VfsResult<()> {
        match self.lifecycle.load(Ordering::Acquire) {
            LIFECYCLE_OPEN => Ok(()),
            LIFECYCLE_FREEZING => Err(VfsError::ReadOnly),
            _ => Err(VfsError::Stale),
        }
    }

    /// Acquire the `epoch_lock` barrier, verify `expected_token`, and atomically freeze new writes.
    /// Taking the write lock first ensures a rejected token never causes concurrent writes to see `EROFS`.
    pub fn freeze_for_detach(&self, expected_token: Option<&str>) -> VfsResult<()> {
        let _eg = self.epoch_lock.write().unwrap();
        if self.lifecycle.load(Ordering::Acquire) != LIFECYCLE_OPEN {
            return Err(VfsError::Stale);
        }
        if let Some(tok) = expected_token && self.fsmonitor_query_v2(tok).0 != tok {
            return Err(VfsError::Stale);
        }
        self.lifecycle.store(LIFECYCLE_FREEZING, Ordering::Release);
        Ok(())
    }

    /// Roll back [`Self::freeze_for_detach`] when an OS detach fails.
    pub fn unfreeze_detach(&self) {
        let _ = self.lifecycle.compare_exchange(LIFECYCLE_FREEZING, LIFECYCLE_OPEN, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Permanently close this VFS after confirmed OS detach, draining readers and syncing the journal.
    pub fn mark_closed_and_unmount(&self) {
        let _eg = self.epoch_lock.write().unwrap();
        self.lifecycle.store(LIFECYCLE_CLOSED, Ordering::Release);
        self.unmount();
    }

    /// Dynamically update the VFS-level [`WritePolicy`] for this line.
    pub fn set_write_policy(&self, policy: WritePolicy) {
        let active = !policy.is_unrestricted();
        let compiled = policy.compile();
        *self.write_policy.write().unwrap() = compiled;
        self.has_write_policy.store(active, Ordering::Release);
    }

    /// Attach or swap the shared [`OverlapRegistry`] (used by [`ProjectVfs`]).
    pub fn attach_overlap_registry(&self, registry: Arc<OverlapRegistry>) {
        // Serialize with in-flight writers so no concurrent dirty mutation is missed between
        // installing the registry and snapshotting `dirty_paths`.
        let _ep = self.epoch_lock.write().unwrap();
        *self.overlap_registry.write().unwrap() = Some(registry);
        self.sync_overlap_registry();
    }

    pub(crate) fn set_line_name(&self, new_name: String) {
        let old_name = {
            let mut g = self.line_name.write().unwrap();
            std::mem::replace(&mut *g, new_name)
        };
        if let Some(reg) = self.overlap_registry.read().unwrap().as_ref() {
            reg.remove_line(&old_name);
        }
        self.sync_overlap_registry();
    }

    /// Return the host path of the active upper file backing `ino`, if any (useful for diagnostics/tests).
    pub fn upper_file_path_for_ino(&self, ino: u64) -> Option<PathBuf> {
        self.ensure_open().ok()?;
        let node = self.slab.get(ino)?;
        let rel = node.state.lock().unwrap().upper_rel_path.clone()?;
        Some(self.epochs.read().unwrap().resolve_upper_path(&rel))
    }

    /// Check whether `ino` is attached all the way to root (full ancestor walk).
    pub fn is_attached(&self, ino: u64) -> bool {
        self.slab.is_attached(ino)
    }

    /// Return the canonical relative path of `ino`, or `None` if detached/orphaned.
    pub fn path_of(&self, ino: u64) -> Option<String> {
        self.slab.path_of(ino)
    }

    // -------------------------------------------------------------------------
    // Core 15 VFS Operations
    // -------------------------------------------------------------------------

    /// 1. `lookup`: resolve `name` inside directory `parent` and increment child `nlookup`.
    pub fn lookup(&self, parent: u64, name: &str) -> VfsResult<FileAttr> {
        validate_name(name)?;
        let _eg = self.epoch_lock.read().unwrap();
        self.ensure_open()?;
        match self.resolve_child(parent, name, true) {
            Ok(child) => Ok(child.attr(self.uid, self.gid, &self.mtime_policy)),
            Err(VfsError::NotFound) => {
                if self.access_recorder.is_active() {
                    if let Some(parent_path) = self.slab.path_of(parent) {
                        let rel = if parent_path.is_empty() {
                            name.to_string()
                        } else {
                            format!("{parent_path}/{name}")
                        };
                        self.access_recorder.record_enoent(&rel);
                    }
                }
                Err(VfsError::NotFound)
            }
            Err(e) => Err(e),
        }
    }

    /// 2. `getattr`: return attributes of `ino` using lock-free per-inode atomics.
    pub fn getattr(&self, ino: u64) -> VfsResult<FileAttr> {
        let _eg = self.epoch_lock.read().unwrap();
        self.ensure_open()?;
        let node = self.slab.get(ino).ok_or(VfsError::NotFound)?;
        Ok(node.attr(self.uid, self.gid, &self.mtime_policy))
    }

    /// 3. `setattr`: update mode, size (`truncate`), and/or `mtime`.
    ///
    /// - `truncate(0)` creates an empty upper file directly WITHOUT copying up the lower blob!
    /// - `chmod` updates logical virtual mode WITHOUT calling host `fchmod` on read-only lower
    ///   objects or host upper files (avoiding both lower corruption and `0444`/`0555` `EACCES`).
    pub fn setattr(&self, ino: u64, attr: SetAttr) -> VfsResult<FileAttr> {
        let _eg = self.epoch_lock.read().unwrap();
        let node = self.slab.get(ino).ok_or(VfsError::NotFound)?;
        let path_opt = self.slab.path_of(ino);
        self.check_inode_write_allowed(path_opt.as_deref())?;

        // Mode change (logical only — never mutates host lower/upper file permissions!)
        if let Some(new_mode) = attr.mode {
            let perm = new_mode & 0o7777;
            node.mode.store(perm, Ordering::Release);
            if let Some(ref p) = path_opt {
                if !node.state.lock().unwrap().is_managed_link {
                    self.mark_dirty_path(p);
                }
                self.append_journal(&JournalOp::Chmod {
                    path: p.clone(),
                    mode: perm,
                })?;
            }
        }

        // Size change / truncate
        if let Some(new_size) = attr.size {
            if node.kind != FileType::Regular {
                return Err(if node.kind == FileType::Directory {
                    VfsError::IsDir
                } else {
                    VfsError::InvalidInput("cannot truncate non-regular file".into())
                });
            }
            let (upper_rel, upper_epoch) = self.truncate_file(&node, new_size)?;
            let (mtime_s, mtime_ns) = self.mtime_policy.upper_mtime();
            node.size.store(new_size, Ordering::Release);
            node.mtime.store(mtime_s, Ordering::Release);
            node.mtime_nsec.store(mtime_ns, Ordering::Release);
            if let Some(ref p) = path_opt {
                self.mark_dirty_path(p);
                self.append_journal(&JournalOp::Truncate {
                    path: p.clone(),
                    upper_file: upper_rel,
                    epoch: upper_epoch,
                    size: new_size,
                    mtime: mtime_s,
                })?;
            }
        }

        // Explicit mtime change
        if let Some(new_mtime) = attr.mtime {
            let nsec = attr.mtime_nsec.unwrap_or(0);
            node.mtime.store(new_mtime, Ordering::Release);
            node.mtime_nsec.store(nsec, Ordering::Release);
            node.has_explicit_mtime.store(true, Ordering::Release);
            if let Some(ref p) = path_opt {
                if !node.state.lock().unwrap().is_managed_link {
                    self.mark_dirty_path(p);
                }
                self.append_journal(&JournalOp::SetMtime {
                    path: p.clone(),
                    mtime: new_mtime,
                    mtime_nsec: nsec,
                })?;
            }
        }

        Ok(node.attr(self.uid, self.gid, &self.mtime_policy))
    }

    /// 4. `readdir`: enumerate directory entries with stable immutable `(dir_ino, verifier)` cursors.
    ///
    /// Concurrent `unlink` / `rm -rf` never shifts or skips entries on multi-page enumerations.
    pub fn readdir(
        &self,
        dir_ino: u64,
        cookie: u64,
        verifier: u64,
        max_entries: usize,
    ) -> VfsResult<ReaddirPage> {
        let _eg = self.epoch_lock.read().unwrap();
        self.ensure_open()?;
        if cookie > 0 {
            let page = self
                .readdir_cache
                .continue_read(dir_ino, cookie, verifier, max_entries)?;
            if self.access_recorder.is_active() {
                if let Some(rel_path) = self.slab.path_of(dir_ino) {
                    self.access_recorder.record_readdir(&rel_path);
                }
            }
            return Ok(page);
        }

        let dir_node = self.slab.get(dir_ino).ok_or(VfsError::NotFound)?;
        if dir_node.kind != FileType::Directory {
            return Err(VfsError::NotDir);
        }

        if self.access_recorder.is_active() {
            if let Some(rel_path) = self.slab.path_of(dir_ino) {
                self.access_recorder.record_readdir(&rel_path);
            }
        }

        // Gather lower bindings and whiteouts without holding dir mutex across disk/network I/O.
        let (lower_dirs, opaque, whiteouts, existing_names): (
            Vec<LowerDirBinding>,
            bool,
            HashSet<String>,
            HashSet<String>,
        ) = {
            let st = dir_node.state.lock().unwrap();
            let dir = st.dir.as_ref().ok_or(VfsError::NotDir)?;
            let bindings = match &st.lower_ref {
                Some(LowerRef::Dirs(v)) => v.clone(),
                _ => Vec::new(),
            };
            (
                bindings,
                dir.opaque,
                dir.whiteouts.clone(),
                dir.children.keys().cloned().collect(),
            )
        };

        // Load lower trees OUTSIDE directory mutex and trigger directory-level prefetch!
        if !opaque && !lower_dirs.is_empty() {
            let mut missing_names: HashSet<String> = HashSet::new();
            for binding in &lower_dirs {
                let tree = self.tree_cache.get_tree(&self.pool, &binding.tree_ref)?;
                self.tree_cache.prefetch_directory(&self.pool, &tree);
                for name in tree.entries.keys() {
                    if !whiteouts.contains(name) && !existing_names.contains(name) {
                        missing_names.insert(name.clone());
                    }
                }
            }

            // Lazily materialize missing lower entries for this directory only (nlookup = 0).
            for name in missing_names {
                match self.resolve_child(dir_ino, &name, false) {
                    Ok(_) | Err(VfsError::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
        }

        // Build deterministic sorted snapshot from live children.
        let child_pairs: Vec<(String, u64)> = {
            let st = dir_node.state.lock().unwrap();
            let dir = st.dir.as_ref().ok_or(VfsError::NotDir)?;
            dir.children.iter().map(|(k, &v)| (k.clone(), v)).collect()
        };

        let mut entries = Vec::with_capacity(child_pairs.len());
        for (name, cino) in child_pairs {
            if let Some(child) = self.slab.get(cino) {
                entries.push(DirEntry {
                    ino: child.ino,
                    kind: child.kind,
                    name,
                    cookie: 0,
                });
            }
        }

        self.readdir_cache.start(dir_ino, entries, max_entries)
    }

    /// 5. `read`: read up to `size` bytes at `offset` from regular file `ino`.
    ///
    /// Executes zero-lock on `InodeSlab` and never holds per-inode mutex across disk I/O.
    pub fn read(&self, ino: u64, offset: u64, size: u32) -> VfsResult<Vec<u8>> {
        let _eg = self.epoch_lock.read().unwrap();
        self.ensure_open()?;
        let node = self.slab.get(ino).ok_or(VfsError::NotFound)?;
        if node.kind != FileType::Regular {
            return Err(if node.kind == FileType::Directory {
                VfsError::IsDir
            } else {
                VfsError::InvalidInput("cannot read non-regular file".into())
            });
        }
        if self.access_recorder.is_active() {
            if let Some(rel_path) = self.slab.path_of(ino) {
                self.access_recorder.record_read(&rel_path);
            }
        }
        if size == 0 {
            return Ok(Vec::new());
        }

        // Fast path: upper file served via bounded LRU FdCache (pread outside locks).
        if node.in_upper.load(Ordering::Acquire) {
            let upper_abs = {
                let st = node.state.lock().unwrap();
                let rel = st
                    .upper_rel_path
                    .as_deref()
                    .ok_or_else(|| VfsError::Io("upper inode missing backing path".into()))?;
                self.epochs.read().unwrap().resolve_upper_path(rel)
            };
            let file = self.fd_cache.get_or_open_read(ino, &upper_abs)?;
            return pread_exact_or_eof(&file, offset, size as usize);
        }

        // Lower read-only blob path (hits process-wide LRU ChunkCache on repeated reads).
        let lower_ref = node.state.lock().unwrap().lower_ref.clone();
        let bytes = self.read_lower_blob(lower_ref.as_ref())?;
        let start = match usize::try_from(offset) {
            Ok(s) if s < bytes.len() => s,
            _ => return Ok(Vec::new()),
        };
        let end = start.saturating_add(size as usize).min(bytes.len());
        Ok(bytes[start..end].to_vec())
    }

    /// 6. `write`: copy-up on demand (or CoW-clone from frozen epoch) and `pwrite` at `offset`.
    ///
    /// Executes per-inode locking only (parallel writes to different files never contend!).
    pub fn write(&self, ino: u64, offset: u64, data: &[u8]) -> VfsResult<usize> {
        let _eg = self.epoch_lock.read().unwrap();
        let node = self.slab.get(ino).ok_or(VfsError::NotFound)?;
        if node.kind != FileType::Regular {
            return Err(if node.kind == FileType::Directory {
                VfsError::IsDir
            } else {
                VfsError::InvalidInput("cannot write to non-regular file".into())
            });
        }
        let rel_path_opt = self.slab.path_of(ino);
        self.check_inode_write_allowed(rel_path_opt.as_deref())?;

        let (upper_rel, upper_epoch, upper_abs) = self.ensure_writable_upper(&node)?;
        let file = self.fd_cache.get_or_open_write(ino, &upper_abs)?;
        let written = pwrite_all(&file, offset, data)?;

        let end_pos = offset.saturating_add(written as u64);
        let new_size = node
            .size
            .fetch_max(end_pos, Ordering::AcqRel)
            .max(end_pos);
        let (mtime_s, mtime_ns) = self.mtime_policy.upper_mtime();
        node.mtime.store(mtime_s, Ordering::Release);
        node.mtime_nsec.store(mtime_ns, Ordering::Release);
        let mode = node.mode.load(Ordering::Acquire);

        if let Some(rel_path) = self.slab.path_of(ino) {
            self.mark_dirty_path(&rel_path);
            self.append_journal(&JournalOp::Write {
                path: rel_path,
                upper_file: upper_rel,
                epoch: upper_epoch,
                size: new_size,
                mtime: mtime_s,
                mode,
            })?;
        }
        Ok(written)
    }

    /// 7. `create`: create a new regular file in `parent` (`nlookup = 1`).
    pub fn create(&self, parent: u64, name: &str, mode: u32) -> VfsResult<FileAttr> {
        validate_name(name)?;
        let _eg = self.epoch_lock.read().unwrap();
        let parent_node = self.slab.get(parent).ok_or(VfsError::NotFound)?;
        if parent_node.kind != FileType::Directory {
            return Err(VfsError::NotDir);
        }
        self.check_child_write_allowed(parent, name, false)?;

        // Ensure no existing live entry with this name (upper or lower).
        if self.entry_exists_in_dir(parent, name)? {
            return Err(VfsError::AlreadyExists);
        }

        let (epoch, upper_rel, upper_abs) = self.epochs.read().unwrap().alloc_upper_rel_path()?;
        File::create(&upper_abs)?;
        ensure_owner_rw_file(&upper_abs)?;

        let (mtime_s, mtime_ns) = self.mtime_policy.upper_mtime();
        let perm = if mode & 0o7777 != 0 {
            mode & 0o7777
        } else {
            0o644
        };

        let child = self.slab.alloc(InodeInit {
            mtime_nsec: mtime_ns, in_upper: true, initial_nlookup: 1,
            upper_rel_path: Some(upper_rel.clone()), upper_epoch: Some(epoch),
            ..InodeInit::new(FileType::Regular, parent, name.to_string(), perm, mtime_s)
        });

        {
            let mut pst = parent_node.state.lock().unwrap();
            let dir = pst.dir.as_mut().ok_or(VfsError::NotDir)?;
            if dir.children.contains_key(name) {
                drop(pst);
                let _ = fs::remove_file(&upper_abs);
                self.slab.free(child.ino);
                return Err(VfsError::AlreadyExists);
            }
            dir.whiteouts.remove(name);
            dir.children.insert(name.to_string(), child.ino);
            dir.version = dir.version.saturating_add(1);
        }

        if let Some(rel_path) = self.slab.path_of(child.ino) {
            self.mark_dirty_path(&rel_path);
            self.append_journal(&JournalOp::Create {
                path: rel_path,
                upper_file: upper_rel,
                epoch,
                mode: perm,
                mtime: mtime_s,
            })?;
        }

        Ok(child.attr(self.uid, self.gid, &self.mtime_policy))
    }

    /// 8. `mkdir`: create a new directory in `parent` (`nlookup = 1`).
    ///
    /// If `name` previously shadowed a deleted lower directory (whiteout), the newly
    /// created directory is marked `opaque = true` so deleted lower children never resurface.
    pub fn mkdir(&self, parent: u64, name: &str, mode: u32) -> VfsResult<FileAttr> {
        validate_name(name)?;
        let _eg = self.epoch_lock.read().unwrap();
        let parent_node = self.slab.get(parent).ok_or(VfsError::NotFound)?;
        if parent_node.kind != FileType::Directory {
            return Err(VfsError::NotDir);
        }
        self.check_child_write_allowed(parent, name, true)?;

        if self.entry_exists_in_dir(parent, name)? {
            return Err(VfsError::AlreadyExists);
        }

        let (mtime_s, mtime_ns) = self.mtime_policy.upper_mtime();
        let perm = if mode & 0o7777 != 0 {
            mode & 0o7777
        } else {
            0o755
        };

        // Invariant A: `mkdir` always creates an empty, opaque upper directory so it never
        // implicitly merges with lower entries that existed or appear later at this path.
        let child = self.slab.alloc(InodeInit {
            mtime_nsec: mtime_ns, in_upper: true, initial_nlookup: 1, opaque: true,
            ..InodeInit::new(FileType::Directory, parent, name.to_string(), perm, mtime_s)
        });

        {
            let mut pst = parent_node.state.lock().unwrap();
            let dir = pst.dir.as_mut().ok_or(VfsError::NotDir)?;
            if dir.children.contains_key(name) {
                drop(pst);
                self.slab.free(child.ino);
                return Err(VfsError::AlreadyExists);
            }
            dir.whiteouts.remove(name);
            dir.children.insert(name.to_string(), child.ino);
            dir.version = dir.version.saturating_add(1);
        }

        if let Some(rel_path) = self.slab.path_of(child.ino) {
            self.mark_dirty_path(&rel_path);
            self.append_journal(&JournalOp::Mkdir {
                path: rel_path,
                mode: perm,
                mtime: mtime_s,
                opaque: true,
            })?;
        }

        Ok(child.attr(self.uid, self.gid, &self.mtime_policy))
    }

    /// 9. `unlink`: detach a non-directory entry from `parent`.
    ///
    /// - NEVER deletes the backing upper file while `nlookup > 0` (open-unlinked files
    ///   survive until final `forget`).
    /// - NEVER invalidates active `readdir` snapshots (`rm -rf` deletes 100% of files cleanly).
    pub fn unlink(&self, parent: u64, name: &str) -> VfsResult<()> {
        validate_name(name)?;
        let _eg = self.epoch_lock.read().unwrap();
        let parent_node = self.slab.get(parent).ok_or(VfsError::NotFound)?;
        if parent_node.kind != FileType::Directory {
            return Err(VfsError::NotDir);
        }
        self.check_child_write_allowed(parent, name, false)?;

        // Materialize if lower-only so we verify kind (IsDir check) and capture path cleanly.
        let child = self.resolve_child(parent, name, false)?;
        if child.kind == FileType::Directory {
            return Err(VfsError::IsDir);
        }

        let rel_path = self.slab.path_of(child.ino);
        let is_managed = child.state.lock().unwrap().is_managed_link;
        let shadows_lower = self.has_lower_entry(&parent_node, name)?;

        {
            let mut pst = parent_node.state.lock().unwrap();
            let dir = pst.dir.as_mut().ok_or(VfsError::NotDir)?;
            if dir.children.get(name).copied() != Some(child.ino) {
                return Err(VfsError::NotFound);
            }
            dir.children.remove(name);
            if shadows_lower {
                dir.whiteouts.insert(name.to_string());
            }
            dir.version = dir.version.saturating_add(1);
        }

        // Detach child inode; reclaim ONLY if nlookup == 0!
        {
            let mut cst = child.state.lock().unwrap();
            cst.attached = false;
            cst.detached_parent_ino = parent;
        }
        child.parent_ino.store(0, Ordering::Release);
        child.nlink.store(0, Ordering::Release);

        if child.lookup_count() == 0 {
            self.reclaim_inode(&child);
        }

        if let Some(p) = rel_path {
            if is_managed {
                self.managed_links.write().unwrap().remove(&p);
                self.fsmonitor.bump_clock();
                self.append_journal(&JournalOp::RemoveManagedLink { path: p })?;
            } else {
                self.mark_dirty_path(&p);
                self.append_journal(&JournalOp::Unlink { path: p })?;
            }
        }
        Ok(())
    }

    /// 10. `rmdir`: remove an empty directory (checking BOTH upper children and unmasked lower entries).
    pub fn rmdir(&self, parent: u64, name: &str) -> VfsResult<()> {
        validate_name(name)?;
        let _eg = self.epoch_lock.read().unwrap();
        let parent_node = self.slab.get(parent).ok_or(VfsError::NotFound)?;
        if parent_node.kind != FileType::Directory {
            return Err(VfsError::NotDir);
        }
        self.check_child_write_allowed(parent, name, false)?;

        let child = self.resolve_child(parent, name, false)?;
        if child.kind != FileType::Directory {
            return Err(VfsError::NotDir);
        }

        if !self.is_dir_empty(&child)? {
            return Err(VfsError::NotEmpty);
        }

        let rel_path = self.slab.path_of(child.ino);
        let shadows_lower = self.has_lower_entry(&parent_node, name)?;

        {
            let mut pst = parent_node.state.lock().unwrap();
            let dir = pst.dir.as_mut().ok_or(VfsError::NotDir)?;
            if dir.children.get(name).copied() != Some(child.ino) {
                return Err(VfsError::NotFound);
            }
            dir.children.remove(name);
            if shadows_lower {
                dir.whiteouts.insert(name.to_string());
            }
            dir.version = dir.version.saturating_add(1);
        }

        {
            let mut cst = child.state.lock().unwrap();
            cst.attached = false;
            cst.detached_parent_ino = parent;
        }
        child.parent_ino.store(0, Ordering::Release);

        if child.lookup_count() == 0 {
            self.reclaim_inode(&child);
        }

        if let Some(p) = rel_path {
            self.mark_dirty_path(&p);
            self.append_journal(&JournalOp::Rmdir { path: p })?;
        }
        Ok(())
    }

    /// 11. `rename`: move/replace an entry atomically (supporting case-only renames even on macOS APFS!).
    pub fn rename(
        &self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
    ) -> VfsResult<()> {
        validate_name(old_name)?;
        validate_name(new_name)?;

        let _eg = self.epoch_lock.read().unwrap();
        let old_pnode = self.slab.get(old_parent).ok_or(VfsError::NotFound)?;
        let new_pnode = self.slab.get(new_parent).ok_or(VfsError::NotFound)?;
        if old_pnode.kind != FileType::Directory || new_pnode.kind != FileType::Directory {
            return Err(VfsError::NotDir);
        }
        self.check_child_write_allowed(old_parent, old_name, false)?;
        self.check_child_write_allowed(new_parent, new_name, false)?;

        if old_parent == new_parent && old_name == new_name {
            return Ok(());
        }

        let src = self.resolve_child(old_parent, old_name, false)?;
        if src.kind == FileType::Directory && self.slab.is_ancestor(src.ino, new_parent) {
            return Err(VfsError::InvalidInput(
                "cannot rename directory into its own descendant".into(),
            ));
        }
        let dst_opt = match self.resolve_child(new_parent, new_name, false) {
            Ok(d) => Some(d),
            Err(VfsError::NotFound) => None,
            Err(e) => return Err(e),
        };

        if let Some(ref dst) = dst_opt {
            if dst.ino == src.ino {
                return Ok(());
            }
            match (src.kind, dst.kind) {
                (FileType::Directory, FileType::Directory) if !self.is_dir_empty(dst)? => {
                    return Err(VfsError::NotEmpty);
                }
                (FileType::Directory, k) if k != FileType::Directory => return Err(VfsError::NotDir),
                (k, FileType::Directory) if k != FileType::Directory => return Err(VfsError::IsDir),
                _ => {}
            }
        }
        let old_path = self.slab.path_of(src.ino);
        let new_parent_path = self.slab.path_of(new_parent);
        let new_path = new_parent_path.map(|pp| {
            if pp.is_empty() {
                new_name.to_string()
            } else {
                format!("{pp}/{new_name}")
            }
        });

        let src_shadows_lower = self.has_lower_entry(&old_pnode, old_name)?;
        let dst_had_lower = self.has_lower_entry(&new_pnode, new_name)?;
        let promoted_link = if src.kind == FileType::Symlink && !src.in_upper.load(Ordering::Acquire) {
            Some(self.readlink_node(&src)?)
        } else {
            None
        };

        // Lock parents in canonical inode order to prevent deadlocks.
        let move_in_dirs = |old_dir: &mut DirState, new_dir: Option<&mut DirState>| -> VfsResult<()> {
            if old_dir.children.get(old_name).copied() != Some(src.ino) {
                return Err(VfsError::NotFound);
            }
            old_dir.children.remove(old_name);
            if src_shadows_lower { old_dir.whiteouts.insert(old_name.to_string()); }
            old_dir.version = old_dir.version.saturating_add(1);
            let dst_dir = match new_dir {
                Some(d) => { d.version = d.version.saturating_add(1); d }
                None => old_dir,
            };
            dst_dir.whiteouts.remove(new_name);
            dst_dir.children.insert(new_name.to_string(), src.ino);
            Ok(())
        };
        if old_parent == new_parent {
            let mut pst = old_pnode.state.lock().unwrap();
            move_in_dirs(pst.dir.as_mut().ok_or(VfsError::NotDir)?, None)?;
        } else {
            let (mut old_st, mut new_st) = if old_parent < new_parent {
                (old_pnode.state.lock().unwrap(), new_pnode.state.lock().unwrap())
            } else {
                let n = new_pnode.state.lock().unwrap();
                (old_pnode.state.lock().unwrap(), n)
            };
            move_in_dirs(old_st.dir.as_mut().ok_or(VfsError::NotDir)?, Some(new_st.dir.as_mut().ok_or(VfsError::NotDir)?))?;
        }

        // Update moved inode's parent & name. Promote renamed lower symlinks in-memory (0 disk I/O)
        // so checkpoints/rollbacks and compaction preserve them; mark upper-only dirs opaque over lower dirs.
        if let Some(target) = promoted_link {
            src.state.lock().unwrap().symlink_target.get_or_insert(target);
            src.in_upper.store(true, Ordering::Release);
        }
        {
            let mut sst = src.state.lock().unwrap();
            sst.name = new_name.to_string();
            if src.kind == FileType::Directory && dst_had_lower && sst.lower_ref.is_none()
                && let Some(d) = sst.dir.as_mut()
            {
                d.opaque = true;
            }
        }
        src.parent_ino.store(new_parent, Ordering::Release);

        // Detach overwritten destination (respecting nlookup and dropping stale read FD!).
        if let Some(dst) = dst_opt {
            self.fd_cache.drop_read_fd(dst.ino);
            {
                let mut dst_st = dst.state.lock().unwrap();
                dst_st.attached = false;
                dst_st.detached_parent_ino = new_parent;
            }
            dst.parent_ino.store(0, Ordering::Release);
            if dst.kind != FileType::Directory {
                dst.nlink.store(0, Ordering::Release);
            }
            if dst.lookup_count() == 0 {
                self.reclaim_inode(&dst);
            }
        }

        if let (Some(from), Some(to)) = (old_path, new_path) {
            self.mark_dirty_path(&from);
            self.mark_dirty_path(&to);
            self.append_journal(&JournalOp::Rename { from, to })?;
        }
        Ok(())
    }

    /// 12. `symlink`: create a user symlink in `parent` (`nlookup = 1`).
    pub fn symlink(&self, parent: u64, name: &str, target: &str) -> VfsResult<FileAttr> {
        validate_name(name)?;
        let _eg = self.epoch_lock.read().unwrap();
        let parent_node = self.slab.get(parent).ok_or(VfsError::NotFound)?;
        if parent_node.kind != FileType::Directory {
            return Err(VfsError::NotDir);
        }
        self.check_child_write_allowed(parent, name, false)?;

        if self.entry_exists_in_dir(parent, name)? {
            return Err(VfsError::AlreadyExists);
        }

        let (mtime_s, mtime_ns) = self.mtime_policy.upper_mtime();
        let child = self.slab.alloc(InodeInit {
            size: target.len() as u64, mtime_nsec: mtime_ns, in_upper: true,
            initial_nlookup: 1, symlink_target: Some(target.to_string()),
            ..InodeInit::new(FileType::Symlink, parent, name.to_string(), 0o777, mtime_s)
        });

        {
            let mut pst = parent_node.state.lock().unwrap();
            let dir = pst.dir.as_mut().ok_or(VfsError::NotDir)?;
            if dir.children.contains_key(name) {
                drop(pst);
                self.slab.free(child.ino);
                return Err(VfsError::AlreadyExists);
            }
            dir.whiteouts.remove(name);
            dir.children.insert(name.to_string(), child.ino);
            dir.version = dir.version.saturating_add(1);
        }

        if let Some(rel_path) = self.slab.path_of(child.ino) {
            self.mark_dirty_path(&rel_path);
            self.append_journal(&JournalOp::Symlink {
                path: rel_path,
                target: target.to_string(),
                mtime: mtime_s,
            })?;
        }

        Ok(child.attr(self.uid, self.gid, &self.mtime_policy))
    }

    /// 13. `readlink`: read the target of symlink `ino`.
    pub fn readlink(&self, ino: u64) -> VfsResult<String> {
        let _eg = self.epoch_lock.read().unwrap();
        self.ensure_open()?;
        let node = self.slab.get(ino).ok_or(VfsError::NotFound)?;
        self.readlink_node(&node)
    }

    fn readlink_node(&self, node: &Arc<Inode>) -> VfsResult<String> {
        if node.kind != FileType::Symlink {
            return Err(VfsError::InvalidInput("not a symlink".into()));
        }
        let (target_opt, lower_ref) = {
            let st = node.state.lock().unwrap();
            (st.symlink_target.clone(), st.lower_ref.clone())
        };
        if let Some(target) = target_opt { return Ok(target); }
        match lower_ref {
            Some(LowerRef::SymlinkInline(s)) => Ok(s),
            Some(LowerRef::SymlinkGit(oid)) => String::from_utf8(self.tree_cache.read_git_blob(&self.pool, &oid)?)
                .map_err(|e| VfsError::Io(format!("non-utf8 git symlink target: {e}"))),
            _ => Err(VfsError::Io("symlink missing target".into())),
        }
    }

    /// 14. `forget`: decrement kernel `nlookup` count on `ino`.
    ///
    /// Reclaims the inode and frees its backing upper file ONLY when `nlookup == 0`
    /// AND `!is_attached(ino)` (and the file's epoch is not frozen by a checkpoint).
    pub fn forget(&self, ino: u64, nlookup: u64) {
        let _eg = self.epoch_lock.read().unwrap();
        if self.ensure_open().is_err() || ino == ROOT_INO || ino == 0 || nlookup == 0 {
            return;
        }
        let Some(node) = self.slab.get(ino) else {
            return;
        };
        let remaining = node.dec_lookup(nlookup);
        if remaining == 0 && !self.slab.is_attached(ino) {
            self.reclaim_inode(&node);
        }
    }

    /// 15. `statfs`: return filesystem capacity stats with zero unsigned underflow traps.
    pub fn statfs(&self) -> VfsResult<StatFs> {
        self.ensure_open()?;
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            if let Ok(cpath) = CString::new(self.state_dir.as_os_str().as_bytes()) {
                let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
                // SAFETY: valid null-terminated path and initialized output struct.
                let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
                if rc == 0 {
                    return Ok(StatFs {
                        blocks: st.f_blocks as u64,
                        bfree: st.f_bfree as u64,
                        bavail: st.f_bavail as u64,
                        files: st.f_files as u64,
                        ffree: st.f_ffree as u64,
                        bsize: (st.f_bsize as u64).min(u32::MAX as u64) as u32,
                        namelen: (st.f_namemax as u64).min(u32::MAX as u64).max(255) as u32,
                        frsize: (st.f_frsize as u64).min(u32::MAX as u64).max(4096) as u32,
                    });
                }
            }
        }
        Ok(StatFs::default())
    }

    // -------------------------------------------------------------------------
    // Layr-Specific Lifecycle, Epochs, Managed Links, Overlap & FsMonitor APIs
    // -------------------------------------------------------------------------

    /// Install or update a managed infrastructure symlink (e.g. `.git`, `target/`, `out/`).
    ///
    /// Persisted in `JournalOp::ManagedLink` so it survives `save`, `goto`, `reset`,
    /// `switch_base`, `rollback`, compaction, and daemon restarts. Does NOT pollute
    /// `dirty_paths()` or `OverlapRegistry`.
    pub fn set_managed_link(&self, rel_path: &str, target: &str) -> VfsResult<FileAttr> {
        let rel_path = normalize_rel_path(rel_path)?;
        let _eg = self.epoch_lock.read().unwrap();
        self.ensure_writable()?;
        let attr = self.materialize_managed_link(&rel_path, target)?;
        self.managed_links
            .write()
            .unwrap()
            .insert(rel_path.clone(), target.to_string());
        self.fsmonitor.bump_clock();
        self.append_journal(&JournalOp::ManagedLink {
            path: rel_path,
            target: target.to_string(),
        })?;
        Ok(attr)
    }

    pub fn remove_managed_link(&self, rel_path: &str) -> VfsResult<()> {
        let rel_path = normalize_rel_path(rel_path)?;
        let _eg = self.epoch_lock.read().unwrap();
        self.ensure_writable()?;
        self.managed_links.write().unwrap().remove(&rel_path);
        if let Ok((parent_ino, base)) = self.resolve_parent_dir(&rel_path, false) {
            let _ = self.detach_child_by_name(parent_ino, &base);
        }
        self.fsmonitor.bump_clock();
        self.append_journal(&JournalOp::RemoveManagedLink { path: rel_path })?;
        Ok(())
    }

    pub fn managed_links(&self) -> BTreeMap<String, String> {
        self.managed_links.read().unwrap().clone()
    }

    /// Return the exact sorted list of dirty relative paths in `O(dirty)`.
    pub fn dirty_paths(&self) -> Vec<String> {
        let mut out: Vec<String> = self.dirty_paths.read().unwrap().iter().cloned().collect();
        out.sort();
        out
    }

    /// Native `git fsmonitor` query in `O(dirty)`.
    pub fn fsmonitor_since(&self, token: u64) -> (u64, Vec<String>) {
        self.fsmonitor.fsmonitor_since(token)
    }

    /// Native `git fsmonitor` v2 string-token query (`"layr:<gen>:<clock>"`) in `O(dirty)`.
    pub fn fsmonitor_query_v2(&self, token: &str) -> (String, Vec<String>) {
        self.fsmonitor.fsmonitor_query_v2(token)
    }

    /// 1-ms checkpoint: freezes the active upper epoch read-only and opens a fresh empty
    /// writable epoch on top with zero file copies.
    pub fn checkpoint(&self, label: &str) -> VfsResult<u64> {
        let _eg = self.epoch_lock.write().unwrap();
        self.ensure_writable()?;
        let (ts, _) = wall_clock_now();
        let snapshot = self.capture_overlay_snapshot(label, ts);
        let frozen_epoch = self.epochs.write().unwrap().push_checkpoint(snapshot)?;
        self.append_journal(&JournalOp::EpochPush {
            epoch_id: frozen_epoch,
            label: label.to_string(),
            timestamp: ts,
        })?;
        Ok(frozen_epoch)
    }

    /// 1-ms rollback: restores the exact line state captured at `epoch` (recovering even
    /// after `rm -rf` of lower or upper files!).
    pub fn rollback(&self, epoch: u64) -> VfsResult<()> {
        let _ = self.rollback_with_invalidations(epoch)?;
        Ok(())
    }

    /// 1-ms rollback returning all affected `(parent_ino, name, ino)` targets and bumping
    /// inode generations so kernel VFS adapters (e.g. Linux FUSE `Notifier`) can immediately
    /// purge cached dentries and pagecache.
    pub fn rollback_with_invalidations(&self, epoch: u64) -> VfsResult<Vec<InvalidationTarget>> {
        let _eg = self.epoch_lock.write().unwrap();
        self.ensure_writable()?;
        let (snap, new_active) = self.epochs.write().unwrap().rollback(epoch)?;

        let mut extra_paths: HashSet<String> = self.dirty_paths.read().unwrap().clone();
        extra_paths.extend(snap.dirty_paths.iter().cloned());
        extra_paths.extend(snap.root_whiteouts.iter().cloned());
        for entry in &snap.entries {
            extra_paths.insert(entry.rel_path.clone());
        }
        let targets = self.collect_invalidation_targets(&extra_paths);

        self.restore_overlay_snapshot(&snap)?;
        self.append_journal(&JournalOp::EpochRollback {
            target_epoch: epoch,
            new_active_epoch: new_active,
        })?;
        Ok(targets)
    }

    pub fn epochs(&self) -> Vec<EpochInfo> {
        self.epochs.read().unwrap().list_epochs()
    }

    /// `< 1 ms` CoW fork of this live dirty line into `dst_state_dir` sharing the exact
    /// same process-wide `Arc<TreeCache>` and `ObjectPool`.
    pub fn fork_state(
        &self,
        dst_state_dir: impl AsRef<Path>,
        new_line_name: impl Into<String>,
    ) -> VfsResult<LineVfs> {
        let _eg = self.epoch_lock.write().unwrap();
        self.ensure_open()?;
        let dst_state_dir = dst_state_dir.as_ref().to_path_buf();
        ensure_owner_dir(&dst_state_dir)?;

        // Flush our journal so the fork's journal is completely up-to-date.
        self.journal.lock().unwrap().sync()?;

        // Clone epoch files CoW (`clonefile` / `FICLONE`) + snapshot metadata.
        let forked_epochs = self.epochs.read().unwrap().clone_for_fork(&dst_state_dir)?;

        // Copy/reflink the journal file into dst_state_dir.
        let src_journal = self.state_dir.join("journal.bin");
        let dst_journal = dst_state_dir.join("journal.bin");
        if src_journal.is_file() {
            layr_objects::reflink_file(&src_journal, &dst_journal)?;
        }

        let (ts, _) = wall_clock_now();
        let snap = self.capture_overlay_snapshot("fork", ts);
        let managed = self.managed_links.read().unwrap().clone();
        let layers = self.layers.read().unwrap().clone();
        let baseline = self.mtime_policy.baseline_mtime();
        let root_lower_dirs = layers_to_root_bindings(&layers);
        let (journal, _) = MetadataJournal::open_and_replay(&dst_journal)?;
        let write_policy = self.write_policy.read().unwrap().clone();
        let has_write_policy = self.has_write_policy.load(Ordering::Acquire);

        let forked = LineVfs {
            line_name: RwLock::new(new_line_name.into()),
            state_dir: dst_state_dir,
            pool: self.pool.clone(),
            tree_cache: self.tree_cache.clone(),
            layers: RwLock::new(layers),
            mtime_policy: MtimePolicy::new(baseline),
            uid: self.uid,
            gid: self.gid,
            epoch_lock: RwLock::new(()),
            epochs: RwLock::new(forked_epochs),
            slab: InodeSlab::new_with_root(root_lower_dirs, baseline),
            fd_cache: FdCache::new(DEFAULT_FD_CACHE_CAPACITY),
            readdir_cache: ReaddirCache::new(DEFAULT_READDIR_CACHE_CAPACITY),
            journal: Mutex::new(journal),
            dirty_paths: RwLock::new(HashSet::new()),
            managed_links: RwLock::new(managed),
            overlap_registry: RwLock::new(None),
            fsmonitor: FsMonitorLog::new(),
            has_write_policy: AtomicBool::new(has_write_policy),
            write_policy: RwLock::new(write_policy),
            lifecycle: AtomicU8::new(LIFECYCLE_OPEN),
            access_recorder: Arc::new(VfsAccessRecorder::new()),
        };

        forked.restore_overlay_snapshot(&snap)?;
        // Managed targets belong to the parent. Record their removal for journal
        // replay too. The mount owner installs the child's own targets before use.
        for path in forked.managed_links().keys() { forked.remove_managed_link(path)?; }
        Ok(forked)
    }

    /// Switch the underlying read-only lower `LayerSpec` stack (used by `save`, `goto`,
    /// `rebase`, `reset`). Always preserves all registered `ManagedLink`s (`.git`, `target/`).
    pub fn switch_base(
        &self,
        new_layers: Vec<LayerSpec>,
        new_baseline_mtime: Option<i64>,
        reset_upper: bool,
    ) -> VfsResult<()> {
        let _ =
            self.switch_base_with_invalidations(new_layers, new_baseline_mtime, reset_upper)?;
        Ok(())
    }

    /// Switch the underlying lower `LayerSpec` stack, bumping inode generations and
    /// returning all affected `(parent_ino, name, ino)` targets for kernel cache invalidation.
    pub fn switch_base_with_invalidations(
        &self,
        new_layers: Vec<LayerSpec>,
        new_baseline_mtime: Option<i64>,
        reset_upper: bool,
    ) -> VfsResult<Vec<InvalidationTarget>> {
        self.switch_base_clearing_paths(new_layers, new_baseline_mtime, reset_upper, &[])
    }

    /// Switch the lower `LayerSpec` stack, optionally preserving uncommitted upper overlay entries
    /// while clearing only `clear_paths` (used by path-scoped & full `snap` on FUSE/FSKit lines).
    pub fn switch_base_clearing_paths(
        &self,
        new_layers: Vec<LayerSpec>,
        new_baseline_mtime: Option<i64>,
        reset_upper: bool,
        clear_paths: &[String],
    ) -> VfsResult<Vec<InvalidationTarget>> {
        let _eg = self.epoch_lock.write().unwrap();
        self.ensure_writable()?;
        let old_dirty: HashSet<String> = self.dirty_paths.read().unwrap().clone();
        let old_root_bindings = layers_to_root_bindings(&self.layers.read().unwrap());

        if let Some(bm) = new_baseline_mtime { self.mtime_policy.set_baseline_mtime(bm); }
        let root_bindings = layers_to_root_bindings(&new_layers);

        if reset_upper {
            let targets = self.collect_invalidation_targets(&old_dirty);
            *self.layers.write().unwrap() = new_layers;
            self.detach_all_non_root_inodes(true);
            {
                let root = self.slab.root();
                let mut rst = root.state.lock().unwrap();
                rst.lower_ref = Some(LowerRef::Dirs(root_bindings));
                rst.dir = Some(DirState::default());
            }
            self.epochs.write().unwrap().reset_all()?;
            self.dirty_paths.write().unwrap().clear();
            self.reapply_managed_links()?;
            self.sync_overlap_registry();
            self.fsmonitor.record_reset(old_dirty);
            self.compact_journal_locked()?;
            return Ok(targets);
        }

        // In-place base switch: keeps live/dirty/open inodes attached and demotes matched upper
        // entries in place without bumping generations so open FUSE descriptors keep working.
        let clear_set: HashSet<&str> = clear_paths.iter().map(String::as_str).collect();
        let absent_before: HashSet<&str> = clear_paths
            .iter().map(String::as_str)
            .filter(|rel| !self.path_exists_in_overlay(rel))
            .collect();

        // Read-only pre-flight: verify every detached lower subtree and incoming destination tree
        // is readable BEFORE mutating any whiteout, upper file, or `self.layers`.
        self.preflight_detached_dirs(ROOT_INO, "", false, &old_root_bindings, &root_bindings, clear_paths)?;

        let mut dirty = self.dirty_paths.write().unwrap();
        let mut targets = Vec::new();
        let mut deferred_upper = Vec::new();
        {
            let mut ctx = RefreshCtx {
                old_root: &old_root_bindings, new_root: &root_bindings,
                clear_paths, clear_set: &clear_set, dirty: &mut dirty, targets: &mut targets,
                deferred_upper: &mut deferred_upper,
            };
            self.refresh_dir_in_place(ROOT_INO, "", false, &mut ctx)?;
        }
        for (urel, uep) in deferred_upper {
            self.maybe_remove_upper_file(&urel, uep);
        }
        *self.layers.write().unwrap() = new_layers;
        self.readdir_cache.clear();
        self.slab.root().state.lock().unwrap().lower_ref = Some(LowerRef::Dirs(root_bindings.clone()));
        // Protect concurrent unlinks (absent in pre-switch overlay, present in new base, dirty
        // before switch) and clear dirty markers for committed deletions (absent in both).
        for &rel in &absent_before {
            if !matches!(self.resolve_lower_path(&root_bindings, rel), Ok(Some(_))) {
                dirty.remove(rel);
                continue;
            }
            let (mut cur_ino, mut prefix) = (ROOT_INO, String::new());
            for seg in rel.split('/').filter(|s| !s.is_empty()) {
                let seg_rel = if prefix.is_empty() { seg.to_string() } else { format!("{prefix}/{seg}") };
                let Some(pnode) = self.slab.get(cur_ino) else { break; };
                let mut pst = pnode.state.lock().unwrap();
                let Some(d) = pst.dir.as_mut() else { break; };
                if let Some(&next) = d.children.get(seg) { cur_ino = next; prefix = seg_rel; continue; }
                if !d.opaque && !d.whiteouts.contains(seg) && old_dirty.contains(&seg_rel)
                    && (seg_rel == rel || !matches!(self.resolve_lower_path(&old_root_bindings, &seg_rel), Ok(Some(_))))
                {
                    d.whiteouts.insert(seg.to_string());
                    d.version = d.version.saturating_add(1);
                    dirty.insert(seg_rel);
                }
                break;
            }
        }
        let affected: HashSet<String> = old_dirty.union(&dirty).cloned().collect();
        drop(dirty);
        self.sync_overlap_registry();
        self.fsmonitor.record_reset(affected);
        // Live VFS checkpoints are scoped to the current lower base; expire rollback snapshots
        // without deleting epoch files that active overlay inodes or open descriptors still use.
        self.epochs.write().unwrap().expire_checkpoints();
        self.compact_journal_locked()?;
        Ok(targets)
    }

    /// Compact the metadata journal atomically via temp+rename (always retaining `ManagedLink`s!).
    pub fn compact_journal(&self) -> VfsResult<()> {
        let _eg = self.epoch_lock.write().unwrap();
        self.ensure_writable()?;
        self.compact_journal_locked()
    }

    /// Explicitly close all cached FDs, clear cursors, and unregister from `OverlapRegistry`
    /// (idempotent: takes the registry reference so a late `Drop` never unregisters a replacement line).
    pub fn unmount(&self) {
        self.fd_cache.clear();
        self.readdir_cache.clear();
        let _ = self.journal.lock().unwrap().sync();
        if let Some(reg) = self.overlap_registry.write().unwrap().take() {
            reg.remove_line(&self.line_name());
        }
    }

    // -------------------------------------------------------------------------
    // Internal Helpers
    // -------------------------------------------------------------------------

    fn append_snapshot_ops(snap: &OverlaySnapshot, ops: &mut Vec<JournalOp>) {
        for wo in &snap.root_whiteouts {
            ops.push(JournalOp::Unlink { path: wo.clone() });
        }
        for entry in &snap.entries {
            match &entry.kind {
                SnapshotEntryKind::UpperFile { upper_rel_path, upper_epoch, size, mode, mtime, .. } => {
                    ops.push(JournalOp::Write {
                        path: entry.rel_path.clone(), upper_file: upper_rel_path.clone(),
                        epoch: *upper_epoch, size: *size, mtime: *mtime, mode: *mode,
                    });
                }
                SnapshotEntryKind::LowerFileMeta { mode, mtime, mtime_nsec, has_explicit_mtime, .. } => {
                    ops.push(JournalOp::Chmod { path: entry.rel_path.clone(), mode: *mode });
                    if *has_explicit_mtime {
                        ops.push(JournalOp::SetMtime { path: entry.rel_path.clone(), mtime: *mtime, mtime_nsec: *mtime_nsec });
                    }
                }
                SnapshotEntryKind::Dir { mode, mtime, mtime_nsec, in_upper, has_explicit_mtime, opaque, whiteouts, .. } => {
                    if *in_upper || *opaque {
                        ops.push(JournalOp::Mkdir { path: entry.rel_path.clone(), mode: *mode, mtime: *mtime, opaque: *opaque });
                    } else {
                        ops.push(JournalOp::Chmod { path: entry.rel_path.clone(), mode: *mode });
                    }
                    if *has_explicit_mtime {
                        ops.push(JournalOp::SetMtime { path: entry.rel_path.clone(), mtime: *mtime, mtime_nsec: *mtime_nsec });
                    }
                    ops.extend(whiteouts.iter().map(|wo| JournalOp::Unlink { path: format!("{}/{wo}", entry.rel_path) }));
                }
                SnapshotEntryKind::Symlink { target, mtime, is_managed_link, .. } if !is_managed_link => {
                    ops.push(JournalOp::Symlink { path: entry.rel_path.clone(), target: target.clone(), mtime: *mtime });
                }
                SnapshotEntryKind::Symlink { .. } => {}
            }
        }
    }

    fn materialize_relocated_bindings(
        &self,
        dir_rel: &str,
        bindings: &[LowerDirBinding],
        whiteouts: &HashSet<String>,
        existing: &HashSet<String>,
        epoch: u64,
        out: &mut Vec<SnapshotEntry>,
    ) -> VfsResult<()> {
        let mut names = std::collections::BTreeSet::new();
        for b in bindings {
            let tree = self.tree_cache.get_tree(&self.pool, &b.tree_ref)?;
            names.extend(tree.entries.keys().cloned());
        }
        for name in names {
            if whiteouts.contains(&name) { continue; }
            let rel = if dir_rel.is_empty() { name.clone() } else { format!("{dir_rel}/{name}") };
            if existing.contains(&rel) { continue; }
            match self.resolve_from_lower_layers(bindings, &name)? {
                Some(ResolvedLower::Dir { entry, default_mtime, sub_bindings }) => {
                    let mode = if entry.mode & 0o7777 != 0 { entry.mode & 0o7777 } else { 0o755 };
                    let mtime = if entry.mtime > 0 { entry.mtime } else { default_mtime };
                    out.push(SnapshotEntry {
                        rel_path: rel.clone(),
                        kind: SnapshotEntryKind::Dir {
                            mode, mtime, mtime_nsec: 0, in_upper: true, has_explicit_mtime: false,
                            opaque: true, whiteouts: HashSet::new(), lower_ref: None,
                        },
                    });
                    self.materialize_relocated_bindings(&rel, &sub_bindings, &HashSet::new(), existing, epoch, out)?;
                }
                Some(ResolvedLower::NonDir { entry, binding }) => {
                    let mtime = if entry.mtime > 0 { entry.mtime } else { binding.default_mtime };
                    if entry.kind == EntryKind::Symlink {
                        let target = if let Some(t) = entry.symlink_target { t }
                            else if let Some(oid) = entry.git_oid {
                                String::from_utf8(self.tree_cache.read_git_blob(&self.pool, &oid)?)
                                    .map_err(|_| VfsError::Io("non-UTF8 symlink target".into()))?
                            } else { String::new() };
                        out.push(SnapshotEntry {
                            rel_path: rel,
                            kind: SnapshotEntryKind::Symlink { target, mode: 0o777, mtime, mtime_nsec: 0, in_upper: true, is_managed_link: false },
                        });
                    } else if let Some(lref) = Self::lower_leaf_from_entry(&entry, &binding.tree_ref) {
                        let bytes = self.read_lower_blob(Some(&lref))?;
                        let (_, urel, uabs) = self.epochs.read().unwrap().alloc_upper_in_epoch(epoch)?;
                        fs::write(&uabs, &*bytes)?;
                        ensure_owner_rw_file(&uabs)?;
                        let def_mode = if entry.kind == EntryKind::Executable { 0o755 } else { 0o644 };
                        let mode = if entry.mode & 0o7777 != 0 { entry.mode & 0o7777 } else { def_mode };
                        out.push(SnapshotEntry {
                            rel_path: rel,
                            kind: SnapshotEntryKind::UpperFile { upper_rel_path: urel, upper_epoch: epoch, size: bytes.len() as u64, mode, mtime, mtime_nsec: 0 },
                        });
                    }
                }
                None => {}
            }
        }
        Ok(())
    }

    fn materialize_relocated_snapshot(&self, snap: &mut OverlaySnapshot, epoch: u64, cur_root: &[LowerDirBinding]) -> VfsResult<()> {
        let existing: HashSet<String> = snap.entries.iter().map(|e| e.rel_path.clone()).collect();
        let mut opaque_prefixes: Vec<String> = Vec::new();
        let mut out = Vec::with_capacity(snap.entries.len());
        for entry in std::mem::take(&mut snap.entries) {
            let under_opaque = opaque_prefixes.iter().any(|p| entry.rel_path.starts_with(p));
            match entry.kind {
                SnapshotEntryKind::LowerFileMeta { lower_ref, size, mode, mtime, mtime_nsec, has_explicit_mtime } => {
                    let matches_cur = !under_opaque && matches!(
                        self.resolve_lower_path(cur_root, &entry.rel_path)?,
                        Some(ResolvedLower::NonDir { entry: ref e, ref binding })
                            if Self::lower_leaf_from_entry(e, &binding.tree_ref).is_some_and(|r| lower_ref_same(&lower_ref, &r))
                    );
                    if matches_cur {
                        out.push(SnapshotEntry { rel_path: entry.rel_path, kind: SnapshotEntryKind::LowerFileMeta { lower_ref, size, mode, mtime, mtime_nsec, has_explicit_mtime } });
                    } else {
                        let bytes = self.read_lower_blob(Some(&lower_ref))?;
                        let (_, urel, uabs) = self.epochs.read().unwrap().alloc_upper_in_epoch(epoch)?;
                        fs::write(&uabs, &*bytes)?;
                        ensure_owner_rw_file(&uabs)?;
                        out.push(SnapshotEntry { rel_path: entry.rel_path, kind: SnapshotEntryKind::UpperFile { upper_rel_path: urel, upper_epoch: epoch, size: bytes.len() as u64, mode, mtime, mtime_nsec } });
                    }
                }
                SnapshotEntryKind::Dir { mode, mtime, mtime_nsec, in_upper, has_explicit_mtime, opaque, whiteouts, lower_ref } => {
                    let relocated = !opaque && match &lower_ref {
                        Some(LowerRef::Dirs(b)) if !b.is_empty() => under_opaque || !matches!(
                            self.resolve_lower_path(cur_root, &entry.rel_path)?,
                            Some(ResolvedLower::Dir { sub_bindings, .. }) if lower_dirs_same(b, &sub_bindings)
                        ),
                        _ => false,
                    };
                    if relocated {
                        opaque_prefixes.push(format!("{}/", entry.rel_path));
                        out.push(SnapshotEntry {
                            rel_path: entry.rel_path.clone(),
                            kind: SnapshotEntryKind::Dir { mode, mtime, mtime_nsec, in_upper: true, has_explicit_mtime, opaque: true, whiteouts: HashSet::new(), lower_ref: None },
                        });
                        if let Some(LowerRef::Dirs(b)) = lower_ref {
                            self.materialize_relocated_bindings(&entry.rel_path, &b, &whiteouts, &existing, epoch, &mut out)?;
                        }
                    } else {
                        if opaque { opaque_prefixes.push(format!("{}/", entry.rel_path)); }
                        out.push(SnapshotEntry { rel_path: entry.rel_path, kind: SnapshotEntryKind::Dir { mode, mtime, mtime_nsec, in_upper, has_explicit_mtime, opaque, whiteouts, lower_ref } });
                    }
                }
                other => out.push(SnapshotEntry { rel_path: entry.rel_path, kind: other }),
            }
        }
        snap.entries = out;
        Ok(())
    }

    fn compact_journal_locked(&self) -> VfsResult<()> {
        let (ts, _) = wall_clock_now();
        let cur_root = layers_to_root_bindings(&self.layers.read().unwrap());
        let mut snap = self.capture_overlay_snapshot("compact", ts);
        let active_epoch = self.epochs.read().unwrap().active_epoch();
        self.materialize_relocated_snapshot(&mut snap, active_epoch, &cur_root)?;
        let mut frozen = self.epochs.read().unwrap().frozen_snapshots();
        let mut ops = Vec::new();

        // Always emit all managed links first so `.git` and `target/` are preserved across restarts!
        for (path, target) in self.managed_links.read().unwrap().iter() {
            ops.push(JournalOp::ManagedLink { path: path.clone(), target: target.clone() });
        }
        // Preserve frozen checkpoints across compaction so `rollback_epoch` survives restarts,
        // persisting any one-time relocation copy-up back into `EpochManager` so later snaps
        // never re-copy the same frozen subtree.
        for (idx, (epoch_id, fsnap)) in frozen.iter_mut().enumerate() {
            self.materialize_relocated_snapshot(fsnap, *epoch_id, &cur_root)?;
            self.epochs.write().unwrap().replace_frozen_snapshot(*epoch_id, fsnap.clone());
            if idx > 0 { ops.push(JournalOp::Demote { path: String::new() }); }
            Self::append_snapshot_ops(fsnap, &mut ops);
            ops.push(JournalOp::EpochPush { epoch_id: *epoch_id, label: fsnap.label.clone(), timestamp: fsnap.created_at });
        }
        if !frozen.is_empty() {
            ops.push(JournalOp::Demote { path: String::new() });
        }
        Self::append_snapshot_ops(&snap, &mut ops);
        self.journal.lock().unwrap().compact(&ops)
    }

    fn append_journal(&self, op: &JournalOp) -> VfsResult<()> {
        self.journal.lock().unwrap().append(op)?;
        Ok(())
    }

    fn mark_dirty_path(&self, rel_path: &str) {
        if rel_path.is_empty() {
            return;
        }
        {
            let mut g = self.dirty_paths.write().unwrap();
            if !g.contains(rel_path) {
                g.insert(rel_path.to_string());
            }
        }
        let reg = self.overlap_registry.read().unwrap().clone();
        if let Some(reg) = reg {
            let line_name = self.line_name();
            reg.mark_dirty(&line_name, rel_path);
        }
        self.fsmonitor.record_change(rel_path);
    }

    fn sync_overlap_registry(&self) {
        let reg = self.overlap_registry.read().unwrap().clone();
        if let Some(reg) = reg {
            let paths: Vec<String> = self.dirty_paths.read().unwrap().iter().cloned().collect();
            let line_name = self.line_name();
            reg.replace_line_dirty(&line_name, paths);
        }
    }

    fn resolve_child(&self, parent: u64, name: &str, inc_lookup: bool) -> VfsResult<Arc<Inode>> {
        let parent_node = self.slab.get(parent).ok_or(VfsError::NotFound)?;
        if parent_node.kind != FileType::Directory {
            return Err(VfsError::NotDir);
        }

        // Fast path: check already-materialized child under brief per-dir mutex.
        let lower_bindings: Vec<LowerDirBinding> = {
            let pst = parent_node.state.lock().unwrap();
            let dir = pst.dir.as_ref().ok_or(VfsError::NotDir)?;
            if let Some(&child_ino) = dir.children.get(name) {
                if let Some(child) = self.slab.get(child_ino) {
                    if inc_lookup {
                        child.inc_lookup(1);
                    }
                    return Ok(child);
                }
            }
            if dir.opaque || dir.whiteouts.contains(name) {
                return Err(VfsError::NotFound);
            }
            match &pst.lower_ref {
                Some(LowerRef::Dirs(v)) => v.clone(),
                _ => return Err(VfsError::NotFound),
            }
        };

        if lower_bindings.is_empty() {
            return Err(VfsError::NotFound);
        }

        // Resolve across stacked lower layers OUTSIDE parent directory mutex!
        let resolved = self
            .resolve_from_lower_layers(&lower_bindings, name)?
            .ok_or(VfsError::NotFound)?;

        let init = self.build_lower_inode_init(parent, name, resolved)?;
        let candidate = self.slab.alloc(InodeInit {
            initial_nlookup: u64::from(inc_lookup),
            ..init
        });

        // Insert into parent directory (handle concurrent lookup race cleanly).
        let mut pst = parent_node.state.lock().unwrap();
        let dir = pst.dir.as_mut().ok_or(VfsError::NotDir)?;
        if dir.opaque || dir.whiteouts.contains(name) {
            drop(pst);
            self.slab.free(candidate.ino);
            return Err(VfsError::NotFound);
        }
        if let Some(&existing_ino) = dir.children.get(name) {
            if let Some(existing) = self.slab.get(existing_ino) {
                if inc_lookup {
                    existing.inc_lookup(1);
                }
                drop(pst);
                self.slab.free(candidate.ino);
                return Ok(existing);
            }
        }
        dir.children.insert(name.to_string(), candidate.ino);
        Ok(candidate)
    }

    fn resolve_from_lower_layers(
        &self,
        bindings: &[LowerDirBinding],
        name: &str,
    ) -> VfsResult<Option<ResolvedLower>> {
        let mut merged_dirs: Vec<LowerDirBinding> = Vec::new();
        let mut top_dir_entry: Option<(TreeEntry, i64)> = None;

        // Walk highest priority -> lowest priority.
        for binding in bindings.iter().rev() {
            let tree = self.tree_cache.get_tree(&self.pool, &binding.tree_ref)?;
            let Some(entry) = tree.entries.get(name) else {
                continue;
            };

            if entry.kind == EntryKind::Dir {
                if top_dir_entry.is_none() {
                    top_dir_entry = Some((entry.clone(), binding.default_mtime));
                }
                let sub_ref = match (&binding.tree_ref, entry.git_oid, entry.object_id) {
                    (LowerTreeRef::Git(_), Some(oid), _) => LowerTreeRef::Git(oid),
                    (LowerTreeRef::Plain(_), _, Some(id)) => LowerTreeRef::Plain(id),
                    (
                        LowerTreeRef::Encrypted {
                            layer_name, key, ..
                        },
                        _,
                        Some(id),
                    ) => LowerTreeRef::Encrypted {
                        id,
                        layer_name: layer_name.clone(),
                        key: key.clone(),
                    },
                    _ => continue,
                };
                merged_dirs.push(LowerDirBinding {
                    layer_name: binding.layer_name.clone(),
                    tree_ref: sub_ref,
                    default_mtime: binding.default_mtime,
                });
            } else if top_dir_entry.is_some() {
                // Higher layer replaced this lower file with a directory; stop merging lower layers.
                break;
            } else {
                return Ok(Some(ResolvedLower::NonDir {
                    entry: entry.clone(),
                    binding: binding.clone(),
                }));
            }
        }

        if let Some((entry, default_mtime)) = top_dir_entry {
            // Restore lowest -> highest priority order.
            merged_dirs.reverse();
            return Ok(Some(ResolvedLower::Dir {
                entry,
                default_mtime,
                sub_bindings: merged_dirs,
            }));
        }

        Ok(None)
    }

    fn build_lower_inode_init(
        &self,
        parent: u64,
        name: &str,
        resolved: ResolvedLower,
    ) -> VfsResult<InodeInit> {
        match resolved {
            ResolvedLower::Dir {
                entry,
                default_mtime,
                sub_bindings,
            } => {
                let mode = if entry.mode & 0o7777 != 0 {
                    entry.mode & 0o7777
                } else {
                    0o755
                };
                let raw_mtime = if entry.mtime > 0 {
                    entry.mtime
                } else {
                    default_mtime
                };
                Ok(InodeInit {
                    lower_ref: Some(LowerRef::Dirs(sub_bindings)),
                    ..InodeInit::new(FileType::Directory, parent, name.to_string(), mode, raw_mtime)
                })
            }
            ResolvedLower::NonDir { entry, binding } => {
                let raw_mtime = if entry.mtime > 0 {
                    entry.mtime
                } else {
                    binding.default_mtime
                };
                match entry.kind {
                    EntryKind::Symlink => {
                        let (lower_ref, size) = if let Some(target) = entry.symlink_target {
                            let sz = target.len() as u64;
                            (LowerRef::SymlinkInline(target), sz)
                        } else if let Some(oid) = entry.git_oid {
                            let sz = self.tree_cache.git_blob_size(&self.pool, &oid)?;
                            (LowerRef::SymlinkGit(oid), sz)
                        } else {
                            (LowerRef::SymlinkInline(String::new()), 0)
                        };
                        Ok(InodeInit {
                            size, lower_ref: Some(lower_ref),
                            ..InodeInit::new(FileType::Symlink, parent, name.to_string(), 0o777, raw_mtime)
                        })
                    }
                    _ => {
                        let default_mode = if entry.kind == EntryKind::Executable {
                            0o755
                        } else {
                            0o644
                        };
                        let mode = if entry.mode & 0o7777 != 0 {
                            entry.mode & 0o7777
                        } else {
                            default_mode
                        };
                        let (lower_ref, size) = match &binding.tree_ref {
                            LowerTreeRef::Git(_) => {
                                let oid = entry.git_oid.ok_or_else(|| {
                                    VfsError::Io(format!("git entry '{name}' missing git_oid"))
                                })?;
                                let sz = if entry.size > 0 {
                                    entry.size
                                } else {
                                    self.tree_cache.git_blob_size(&self.pool, &oid)?
                                };
                                (LowerRef::GitBlob(oid), sz)
                            }
                            LowerTreeRef::Plain(_) => {
                                let id = entry.object_id.ok_or_else(|| {
                                    VfsError::Io(format!("layr entry '{name}' missing object_id"))
                                })?;
                                (LowerRef::PlainBlob(id), entry.size)
                            }
                            LowerTreeRef::Encrypted {
                                layer_name, key, ..
                            } => {
                                let id = entry.object_id.ok_or_else(|| {
                                    VfsError::Io(format!(
                                        "encrypted entry '{name}' missing object_id"
                                    ))
                                })?;
                                (
                                    LowerRef::EncryptedBlob {
                                        id,
                                        layer_name: layer_name.clone(),
                                        key: key.clone(),
                                    },
                                    entry.size,
                                )
                            }
                        };
                        Ok(InodeInit {
                            size, lower_ref: Some(lower_ref),
                            ..InodeInit::new(FileType::Regular, parent, name.to_string(), mode, raw_mtime)
                        })
                    }
                }
            }
        }
    }

    fn entry_exists_in_dir(&self, parent: u64, name: &str) -> VfsResult<bool> {
        match self.resolve_child(parent, name, false) {
            Ok(_) => Ok(true),
            Err(VfsError::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn has_lower_entry(&self, parent_node: &Arc<Inode>, name: &str) -> VfsResult<bool> {
        let bindings = {
            let st = parent_node.state.lock().unwrap();
            if st.dir.as_ref().map(|d| d.opaque).unwrap_or(false) {
                return Ok(false);
            }
            match &st.lower_ref {
                Some(LowerRef::Dirs(v)) => v.clone(),
                _ => return Ok(false),
            }
        };
        for b in &bindings {
            let tree = self.tree_cache.get_tree(&self.pool, &b.tree_ref)?;
            if tree.entries.contains_key(name) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn is_dir_empty(&self, dir_node: &Arc<Inode>) -> VfsResult<bool> {
        let (has_children, opaque, whiteouts, bindings) = {
            let st = dir_node.state.lock().unwrap();
            let dir = st.dir.as_ref().ok_or(VfsError::NotDir)?;
            let bindings = match &st.lower_ref {
                Some(LowerRef::Dirs(v)) => v.clone(),
                _ => Vec::new(),
            };
            (
                !dir.children.is_empty(),
                dir.opaque,
                dir.whiteouts.clone(),
                bindings,
            )
        };
        if has_children {
            return Ok(false);
        }
        if opaque {
            return Ok(true);
        }
        for b in &bindings {
            let tree = self.tree_cache.get_tree(&self.pool, &b.tree_ref)?;
            for name in tree.entries.keys() {
                if !whiteouts.contains(name) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn read_lower_blob(&self, lower_ref: Option<&LowerRef>) -> VfsResult<Arc<Vec<u8>>> {
        match lower_ref {
            Some(LowerRef::GitBlob(oid)) => self.tree_cache.read_git_blob_cached(&self.pool, oid),
            Some(LowerRef::PlainBlob(id)) => self.tree_cache.read_plain_blob_cached(&self.pool, id),
            Some(LowerRef::EncryptedBlob {
                id,
                layer_name,
                key,
            }) => self
                .tree_cache
                .read_private_blob_cached(&self.pool, key, layer_name, id),
            None => Ok(Arc::new(Vec::new())),
            _ => Err(VfsError::Io("invalid lower ref for regular file".into())),
        }
    }

    fn check_inode_write_allowed(&self, rel_path: Option<&str>) -> VfsResult<()> {
        self.ensure_writable()?;
        if !self.has_write_policy.load(Ordering::Acquire) {
            return Ok(());
        }
        let policy = self.write_policy.read().unwrap();
        if policy.is_read_only() {
            return Err(VfsError::ReadOnly);
        }
        if let Some(rel) = rel_path {
            if !policy.is_write_allowed(rel) {
                return Err(VfsError::ReadOnly);
            }
        }
        Ok(())
    }

    fn check_child_write_allowed(&self, parent: u64, name: &str, is_mkdir: bool) -> VfsResult<()> {
        self.ensure_writable()?;
        if !self.has_write_policy.load(Ordering::Acquire) {
            return Ok(());
        }
        let policy = self.write_policy.read().unwrap();
        if policy.is_read_only() {
            return Err(VfsError::ReadOnly);
        }
        let Some(parent_rel) = self.slab.path_of(parent) else {
            return Err(VfsError::ReadOnly);
        };
        let child_rel = if parent_rel.is_empty() {
            name.to_string()
        } else {
            format!("{parent_rel}/{name}")
        };
        let allowed = if is_mkdir {
            policy.is_mkdir_allowed(&child_rel)
        } else {
            policy.is_write_allowed(&child_rel)
        };
        if allowed {
            Ok(())
        } else {
            Err(VfsError::ReadOnly)
        }
    }

    /// Collect all affected `(parent_ino, name, ino)` targets BEFORE tearing down the slab
    /// during `rollback_with_invalidations` or `switch_base_with_invalidations`.
    fn collect_invalidation_targets(
        &self,
        extra_paths: &HashSet<String>,
    ) -> Vec<InvalidationTarget> {
        let mut by_key: HashMap<(u64, String), (Option<u64>, bool)> = HashMap::new();

        let mut record = |parent_ino: u64, name: String, ino: Option<u64>, attached: bool| {
            if parent_ino == 0 || name.is_empty() { return; }
            by_key
                .entry((parent_ino, name))
                .and_modify(|(ex_ino, ex_att)| {
                    if (attached && !*ex_att) || (ex_ino.is_none() && ino.is_some()) {
                        *ex_ino = ino;
                        *ex_att = attached;
                    }
                })
                .or_insert((ino, attached));
        };

        {
            let root = self.slab.root();
            if let Some(ref dir) = root.state.lock().unwrap().dir {
                for wo in &dir.whiteouts { record(ROOT_INO, wo.clone(), None, false); }
            }
        }

        for node in self.slab.all_non_root_inodes() {
            let cur_parent = node.parent_ino.load(Ordering::Acquire);
            let (attached, detached_parent, name, whiteouts) = {
                let st = node.state.lock().unwrap();
                let wos = st.dir.as_ref().map(|d| d.whiteouts.iter().cloned().collect::<Vec<_>>()).unwrap_or_default();
                (st.attached, st.detached_parent_ino, st.name.clone(), wos)
            };
            let parent_ino = if attached && cur_parent != 0 { cur_parent } else { detached_parent };
            if parent_ino != 0 && !name.is_empty() { record(parent_ino, name, Some(node.ino), attached); }
            if attached {
                for wo in whiteouts { record(node.ino, wo, None, false); }
            }
        }

        for rel_path in extra_paths {
            let parts: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
            if parts.is_empty() { continue; }
            let mut cur = ROOT_INO;
            for (idx, &comp) in parts.iter().enumerate() {
                let child_opt = self.slab.get(cur)
                    .and_then(|p| p.state.lock().unwrap().dir.as_ref().and_then(|d| d.children.get(comp).copied()));
                record(cur, comp.to_string(), child_opt, child_opt.is_some());
                if idx + 1 < parts.len() {
                    if let Some(next_ino) = child_opt { cur = next_ino; } else { break; }
                }
            }
        }

        let mut out: Vec<InvalidationTarget> = by_key
            .into_iter()
            .map(|((parent_ino, name), (ino, _))| InvalidationTarget { parent_ino, name, ino })
            .collect();
        out.sort_by(|a, b| {
            b.parent_ino
                .cmp(&a.parent_ino)
                .then_with(|| a.name.cmp(&b.name))
        });
        out
    }

    /// Ensure `node` has a writable upper file inside `active_epoch`.
    /// Drops any stale read FDs on copy-up or CoW epoch transition!
    fn ensure_writable_upper(&self, node: &Arc<Inode>) -> VfsResult<(String, u64, PathBuf)> {
        let active_epoch = self.epochs.read().unwrap().active_epoch();

        // Fast path: already in active upper epoch!
        if node.in_upper.load(Ordering::Acquire) {
            let st = node.state.lock().unwrap();
            if st.upper_epoch == Some(active_epoch) {
                if let Some(ref rel) = st.upper_rel_path {
                    let abs = self.epochs.read().unwrap().resolve_upper_path(rel);
                    return Ok((rel.clone(), active_epoch, abs));
                }
            }
        }

        // Slow path: either lower -> upper copy-up OR frozen epoch -> active epoch CoW.
        let (is_upper, old_rel, lower_ref) = {
            let st = node.state.lock().unwrap();
            (
                node.in_upper.load(Ordering::Acquire),
                st.upper_rel_path.clone(),
                st.lower_ref.clone(),
            )
        };

        let (new_epoch, new_rel, new_abs) = if is_upper {
            let old = old_rel
                .as_deref()
                .ok_or_else(|| VfsError::Io("upper file missing path".into()))?;
            self.epochs.read().unwrap().cow_clone_to_active(old)?
        } else {
            // Read lower blob OUTSIDE per-inode lock!
            let bytes = self.read_lower_blob(lower_ref.as_ref())?;
            let (ep, rel, abs) = self.epochs.read().unwrap().alloc_upper_rel_path()?;
            {
                let mut f = File::create(&abs)?;
                ensure_owner_rw_file(&abs)?;
                f.write_all(&bytes)?;
            }
            (ep, rel, abs)
        };

        // Commit under per-inode lock, handling concurrent copy-up race cleanly.
        let mut st = node.state.lock().unwrap();
        if node.in_upper.load(Ordering::Acquire) && st.upper_epoch == Some(active_epoch) {
            if let Some(ref winner_rel) = st.upper_rel_path {
                let _ = fs::remove_file(&new_abs);
                let winner_abs = self.epochs.read().unwrap().resolve_upper_path(winner_rel);
                return Ok((winner_rel.clone(), active_epoch, winner_abs));
            }
        }

        // CRITICAL: drop any stale cached read/write FDs before exposing new upper file!
        self.fd_cache.drop_all_for_ino(node.ino);
        st.upper_rel_path = Some(new_rel.clone());
        st.upper_epoch = Some(new_epoch);
        node.in_upper.store(true, Ordering::Release);
        Ok((new_rel, new_epoch, new_abs))
    }

    /// Truncate regular file `node` to `new_size`.
    ///
    /// Optimization (Review Linux bug #2): `truncate(0)` creates an empty upper file directly
    /// WITHOUT reading or copying up the lower blob (and without CoW-cloning a frozen epoch)!
    fn truncate_file(&self, node: &Arc<Inode>, new_size: u64) -> VfsResult<(String, u64)> {
        let active_epoch = self.epochs.read().unwrap().active_epoch();

        if new_size == 0 {
            let mut st = node.state.lock().unwrap();
            if node.in_upper.load(Ordering::Acquire) && st.upper_epoch == Some(active_epoch) {
                if let Some(ref rel) = st.upper_rel_path {
                    let abs = self.epochs.read().unwrap().resolve_upper_path(rel);
                    self.fd_cache.drop_all_for_ino(node.ino);
                    let f = OpenOptions::new().write(true).open(&abs)?;
                    f.set_len(0)?;
                    return Ok((rel.clone(), active_epoch));
                }
            }
            // Lower file OR frozen epoch file -> directly create empty 0-byte upper file!
            let (ep, rel, abs) = self.epochs.read().unwrap().alloc_upper_rel_path()?;
            File::create(&abs)?;
            ensure_owner_rw_file(&abs)?;
            self.fd_cache.drop_all_for_ino(node.ino);
            st.upper_rel_path = Some(rel.clone());
            st.upper_epoch = Some(ep);
            node.in_upper.store(true, Ordering::Release);
            return Ok((rel, ep));
        }

        // Non-zero truncate: ensure writable upper then set_len(new_size).
        let (rel, ep, abs) = self.ensure_writable_upper(node)?;
        let f = self.fd_cache.get_or_open_write(node.ino, &abs)?;
        f.set_len(new_size)?;
        Ok((rel, ep))
    }

    fn maybe_remove_upper_file(&self, rel: &str, ep: u64) {
        let epochs = self.epochs.read().unwrap();
        if !epochs.is_epoch_frozen(ep) {
            let _ = fs::remove_file(epochs.resolve_upper_path(rel));
        }
    }

    fn reclaim_inode(&self, node: &Arc<Inode>) {
        if node.ino == ROOT_INO || node.lookup_count() > 0 || self.slab.is_attached(node.ino) {
            return;
        }
        self.fd_cache.drop_all_for_ino(node.ino);
        let upper = {
            let st = node.state.lock().unwrap();
            st.upper_rel_path.clone().zip(st.upper_epoch)
        };
        if let Some((rel, ep)) = upper {
            self.maybe_remove_upper_file(&rel, ep);
        }
        self.slab.free(node.ino);
    }

    // -------------------------------------------------------------------------
    // Managed Links & Path Navigation Helpers
    // -------------------------------------------------------------------------

    fn resolve_parent_dir(&self, rel_path: &str, create_missing: bool) -> VfsResult<(u64, String)> {
        let parts: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            return Err(VfsError::InvalidInput("empty path".into()));
        }
        let mut cur = ROOT_INO;
        for &dir_name in &parts[..parts.len() - 1] {
            match self.resolve_child(cur, dir_name, false) {
                Ok(child) => {
                    if child.kind != FileType::Directory {
                        return Err(VfsError::NotDir);
                    }
                    cur = child.ino;
                }
                Err(VfsError::NotFound) if create_missing => {
                    let parent_node = self.slab.get(cur).ok_or(VfsError::NotFound)?;
                    let (mtime_s, mtime_ns) = self.mtime_policy.upper_mtime();
                    let new_dir = self.slab.alloc(InodeInit {
                        mtime_nsec: mtime_ns, in_upper: true,
                        ..InodeInit::new(FileType::Directory, cur, dir_name.to_string(), 0o755, mtime_s)
                    });
                    let mut pst = parent_node.state.lock().unwrap();
                    let dir = pst.dir.as_mut().ok_or(VfsError::NotDir)?;
                    dir.whiteouts.remove(dir_name);
                    dir.children.insert(dir_name.to_string(), new_dir.ino);
                    dir.version = dir.version.saturating_add(1);
                    cur = new_dir.ino;
                }
                Err(e) => return Err(e),
            }
        }
        Ok((cur, parts[parts.len() - 1].to_string()))
    }

    fn detach_child_by_name(&self, parent_ino: u64, name: &str) -> VfsResult<()> {
        let parent_node = self.slab.get(parent_ino).ok_or(VfsError::NotFound)?;
        let old_ino = {
            let mut pst = parent_node.state.lock().unwrap();
            let dir = pst.dir.as_mut().ok_or(VfsError::NotDir)?;
            dir.children.remove(name)
        };
        if let Some(cino) = old_ino {
            for detached in self.slab.detach_subtree(cino) {
                if detached.lookup_count() == 0 {
                    self.reclaim_inode(&detached);
                }
            }
        }
        Ok(())
    }

    fn materialize_managed_link(&self, rel_path: &str, target: &str) -> VfsResult<FileAttr> {
        let (parent_ino, base) = self.resolve_parent_dir(rel_path, true)?;
        self.detach_child_by_name(parent_ino, &base)?;

        let parent_node = self.slab.get(parent_ino).ok_or(VfsError::NotFound)?;
        let (mtime_s, mtime_ns) = self.mtime_policy.upper_mtime();
        let link = self.slab.alloc(InodeInit {
            size: target.len() as u64, mtime_nsec: mtime_ns, in_upper: true,
            symlink_target: Some(target.to_string()), is_managed_link: true,
            ..InodeInit::new(FileType::Symlink, parent_ino, base.clone(), 0o777, mtime_s)
        });

        {
            let mut pst = parent_node.state.lock().unwrap();
            let dir = pst.dir.as_mut().ok_or(VfsError::NotDir)?;
            dir.whiteouts.remove(&base);
            dir.children.insert(base, link.ino);
            dir.version = dir.version.saturating_add(1);
        }

        Ok(link.attr(self.uid, self.gid, &self.mtime_policy))
    }

    fn reapply_managed_links(&self) -> VfsResult<()> {
        let links: Vec<(String, String)> = self
            .managed_links
            .read()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (path, target) in links {
            self.materialize_managed_link(&path, &target)?;
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // O(dirty) Overlay Snapshot Capture & Restore (for Epochs & Fork)
    // -------------------------------------------------------------------------

    fn capture_overlay_snapshot(&self, label: &str, created_at: i64) -> OverlaySnapshot {
        let root = self.slab.root();
        let (root_opaque, root_whiteouts, root_children) = {
            let rst = root.state.lock().unwrap();
            let dir = rst.dir.as_ref().expect("root is directory");
            (
                dir.opaque,
                dir.whiteouts.clone(),
                dir.children
                    .iter()
                    .map(|(k, &v)| (k.clone(), v))
                    .collect::<Vec<_>>(),
            )
        };

        let cur_root = layers_to_root_bindings(&self.layers.read().unwrap());
        let mut entries = Vec::new();
        self.collect_snapshot_children("", &root_children, &cur_root, if root_opaque { &[] } else { &cur_root }, root_opaque, &mut entries);

        OverlaySnapshot {
            epoch_id: self.epochs.read().unwrap().active_epoch(),
            label: label.to_string(),
            created_at,
            root_opaque,
            root_whiteouts,
            root_mode: root.mode.load(Ordering::Acquire),
            root_mtime: root.mtime.load(Ordering::Acquire),
            entries,
            dirty_paths: self.dirty_paths.read().unwrap().clone(),
        }
    }

    fn collect_snapshot_children(
        &self,
        prefix: &str,
        children: &[(String, u64)],
        cur_root: &[LowerDirBinding],
        parent_bindings: &[LowerDirBinding],
        parent_relocated: bool,
        out: &mut Vec<SnapshotEntry>,
    ) {
        for (name, cino) in children {
            let Some(node) = self.slab.get(*cino) else {
                continue;
            };
            let rel_path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };

            let in_upper = node.in_upper.load(Ordering::Acquire);
            let explicit_mtime = node.has_explicit_mtime.load(Ordering::Acquire);
            let mode = node.mode.load(Ordering::Acquire);
            let size = node.size.load(Ordering::Acquire);
            let mtime = node.mtime.load(Ordering::Acquire);
            let mtime_nsec = node.mtime_nsec.load(Ordering::Acquire);

            match node.kind {
                FileType::Regular => {
                    if in_upper {
                        let st = node.state.lock().unwrap();
                        if let (Some(rel), Some(ep)) = (&st.upper_rel_path, st.upper_epoch) {
                            out.push(SnapshotEntry {
                                rel_path,
                                kind: SnapshotEntryKind::UpperFile { upper_rel_path: rel.clone(), upper_epoch: ep, size, mode, mtime, mtime_nsec },
                            });
                        }
                    } else {
                        let lref_opt = node.state.lock().unwrap().lower_ref.clone();
                        let differs_from_parent = match self.resolve_from_lower_layers(parent_bindings, name) {
                            Ok(Some(ResolvedLower::NonDir { ref entry, ref binding })) if entry.kind != EntryKind::Symlink => {
                                let exp = Self::lower_leaf_from_entry(entry, &binding.tree_ref);
                                let mode_ok = (mode & 0o777) == (entry.mode & 0o777);
                                !(mode_ok && lref_opt.as_ref().zip(exp.as_ref()).is_some_and(|(a, b)| lower_ref_same(a, b)))
                            }
                            _ => true,
                        };
                        if let Some(lref) = lref_opt
                            && (explicit_mtime || differs_from_parent || self.dirty_paths.read().unwrap().contains(&rel_path))
                        {
                            out.push(SnapshotEntry {
                                rel_path,
                                kind: SnapshotEntryKind::LowerFileMeta { lower_ref: lref, size, mode, mtime, mtime_nsec, has_explicit_mtime: explicit_mtime },
                            });
                        }
                    }
                }
                FileType::Symlink => {
                    let st = node.state.lock().unwrap();
                    if in_upper && !st.is_managed_link && let Some(ref target) = st.symlink_target {
                        out.push(SnapshotEntry {
                            rel_path,
                            kind: SnapshotEntryKind::Symlink { target: target.clone(), mode, mtime, mtime_nsec, in_upper, is_managed_link: false },
                        });
                    }
                }
                FileType::Directory => {
                    let (opaque, whiteouts, sub_children, lower_ref) = {
                        let st = node.state.lock().unwrap();
                        let dir = st.dir.as_ref().expect("dir node has dir state");
                        (dir.opaque, dir.whiteouts.clone(), dir.children.iter().map(|(k, &v)| (k.clone(), v)).collect::<Vec<_>>(), st.lower_ref.clone())
                    };
                    let is_relocated = match &lower_ref {
                        Some(LowerRef::Dirs(b)) if !opaque && !b.is_empty() => parent_relocated || !matches!(
                            self.resolve_lower_path(cur_root, &rel_path),
                            Ok(Some(ResolvedLower::Dir { sub_bindings, .. })) if lower_dirs_same(b, &sub_bindings)
                        ),
                        _ => false,
                    };
                    let own_bindings: &[LowerDirBinding] = match &lower_ref {
                        Some(LowerRef::Dirs(b)) if !opaque => b.as_slice(),
                        _ => &[],
                    };
                    let mut sub_entries = Vec::new();
                    self.collect_snapshot_children(&rel_path, &sub_children, cur_root, own_bindings, parent_relocated || opaque || is_relocated, &mut sub_entries);
                    let dir_mode_changed = match self.resolve_from_lower_layers(parent_bindings, name) {
                        Ok(Some(ResolvedLower::Dir { entry, .. })) => (mode & 0o777) != (entry.mode & 0o777),
                        _ => (mode & 0o777) != 0o755,
                    };
                    let relocated_lref = is_relocated.then_some(lower_ref).flatten();
                    if in_upper || opaque || !whiteouts.is_empty() || explicit_mtime || dir_mode_changed || !sub_entries.is_empty()
                        || relocated_lref.is_some() || self.dirty_paths.read().unwrap().contains(&rel_path)
                    {
                        out.push(SnapshotEntry {
                            rel_path,
                            kind: SnapshotEntryKind::Dir { mode, mtime, mtime_nsec, in_upper, has_explicit_mtime: explicit_mtime, opaque, whiteouts, lower_ref: relocated_lref },
                        });
                        out.extend(sub_entries);
                    }
                }
            }
        }
    }

    fn resolve_lower_path(&self, root_bindings: &[LowerDirBinding], rel_path: &str) -> VfsResult<Option<ResolvedLower>> {
        let parts: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
        let Some((&last, parents)) = parts.split_last() else { return Ok(None); };
        let mut cur = root_bindings.to_vec();
        for seg in parents {
            match self.resolve_from_lower_layers(&cur, seg)? {
                Some(ResolvedLower::Dir { sub_bindings, .. }) => cur = sub_bindings,
                _ => return Ok(None),
            }
        }
        self.resolve_from_lower_layers(&cur, last)
    }

    fn materialize_leaf_to_upper(&self, node: &Arc<Inode>) -> VfsResult<()> {
        match node.kind {
            FileType::Regular if !node.in_upper.load(Ordering::Acquire) => {
                let _ = self.ensure_writable_upper(node)?;
            }
            FileType::Symlink if !node.in_upper.load(Ordering::Acquire) => {
                let target = self.readlink_node(node)?;
                node.state.lock().unwrap().symlink_target.get_or_insert(target);
                node.in_upper.store(true, Ordering::Release);
            }
            _ => {}
        }
        Ok(())
    }

    fn path_exists_in_overlay(&self, rel: &str) -> bool {
        let mut cur_ino = ROOT_INO;
        let mut lower_only: Option<Vec<LowerDirBinding>> = None;
        for seg in rel.split('/').filter(|s| !s.is_empty()) {
            let bindings = if let Some(b) = lower_only.take() {
                b
            } else {
                let Some(node) = self.slab.get(cur_ino) else { return false; };
                let st = node.state.lock().unwrap();
                let Some(d) = st.dir.as_ref() else { return false; };
                if let Some(&cino) = d.children.get(seg) { cur_ino = cino; continue; }
                if d.opaque || d.whiteouts.contains(seg) { return false; }
                match &st.lower_ref { Some(LowerRef::Dirs(v)) if !v.is_empty() => v.clone(), _ => return false }
            };
            match self.resolve_from_lower_layers(&bindings, seg) {
                Ok(Some(ResolvedLower::Dir { sub_bindings, .. })) => lower_only = Some(sub_bindings),
                Ok(Some(ResolvedLower::NonDir { .. })) => lower_only = Some(Vec::new()),
                _ => return false,
            }
        }
        true
    }

    fn lower_leaf_from_entry(entry: &TreeEntry, tree_ref: &LowerTreeRef) -> Option<LowerRef> {
        if entry.kind == EntryKind::Symlink {
            entry.symlink_target.clone().map(LowerRef::SymlinkInline).or_else(|| entry.git_oid.map(LowerRef::SymlinkGit))
        } else {
            match (tree_ref, entry.git_oid, entry.object_id) {
                (LowerTreeRef::Git(_), Some(oid), _) => Some(LowerRef::GitBlob(oid)),
                (LowerTreeRef::Plain(_), _, Some(id)) => Some(LowerRef::PlainBlob(id)),
                (LowerTreeRef::Encrypted { layer_name, key, .. }, _, Some(id)) => {
                    Some(LowerRef::EncryptedBlob { id, layer_name: layer_name.clone(), key: key.clone() })
                }
                _ => None,
            }
        }
    }

    fn resolve_lower_leaf_ref(
        &self,
        node: &Arc<Inode>,
        new_root: &[LowerDirBinding],
        rel_path: &str,
    ) -> Option<(LowerRef, bool)> {
        let Ok(Some(ResolvedLower::NonDir { entry, binding })) = self.resolve_lower_path(new_root, rel_path) else { return None; };
        match node.kind {
            FileType::Regular if entry.kind != EntryKind::Symlink => {
                let cur_mode = node.mode.load(Ordering::Acquire);
                let lower_exec = entry.kind == EntryKind::Executable || (entry.mode & 0o111) != 0;
                let mode_ok = match binding.tree_ref {
                    LowerTreeRef::Git(_) => ((cur_mode & 0o111) != 0) == lower_exec,
                    _ => (cur_mode & 0o777) == (entry.mode & 0o777),
                };
                Some((Self::lower_leaf_from_entry(&entry, &binding.tree_ref)?, mode_ok))
            }
            FileType::Symlink if entry.kind == EntryKind::Symlink && !node.state.lock().unwrap().is_managed_link => {
                Some((Self::lower_leaf_from_entry(&entry, &binding.tree_ref)?, true))
            }
            _ => None,
        }
    }

    fn lower_blob_matches_new(&self, node: &Arc<Inode>, new_root: &[LowerDirBinding], rel_path: &str) -> Option<bool> {
        let (new_lref, mode_ok) = self.resolve_lower_leaf_ref(node, new_root, rel_path)?;
        let old_lref = node.state.lock().unwrap().lower_ref.clone()?;
        lower_ref_same(&old_lref, &new_lref).then_some(mode_ok)
    }

    fn preflight_lower_entry(&self, bindings: &[LowerDirBinding], name: &str) -> VfsResult<()> {
        match self.resolve_from_lower_layers(bindings, name)? {
            Some(ResolvedLower::Dir { sub_bindings, .. }) => {
                let mut names = std::collections::BTreeSet::new();
                for b in &sub_bindings { names.extend(self.tree_cache.get_tree(&self.pool, &b.tree_ref)?.entries.keys().cloned()); }
                for n in names { self.preflight_lower_entry(&sub_bindings, &n)?; }
            }
            Some(ResolvedLower::NonDir { entry, binding }) => {
                if let Some(lref) = Self::lower_leaf_from_entry(&entry, &binding.tree_ref) {
                    match &lref {
                        LowerRef::SymlinkGit(oid) => {
                            String::from_utf8(self.tree_cache.read_git_blob(&self.pool, oid)?)
                                .map_err(|_| VfsError::Io("non-UTF8 symlink target".into()))?;
                        }
                        LowerRef::SymlinkInline(_) => {}
                        _ => { let _ = self.read_lower_blob(Some(&lref))?; }
                    }
                }
            }
            None => {}
        }
        Ok(())
    }

    fn preflight_detached_dirs(
        &self,
        dir_ino: u64,
        dir_rel: &str,
        parent_opaque: bool,
        old_root: &[LowerDirBinding],
        new_root: &[LowerDirBinding],
        clear_paths: &[String],
    ) -> VfsResult<()> {
        let Some(dir_node) = self.slab.get(dir_ino) else { return Ok(()); };
        let is_anc = |rel: &str| clear_paths.iter().any(|c| c.len() > rel.len() && c.starts_with(rel) && c.as_bytes()[rel.len()] == b'/');
        let join = |p: &str, name: &str| if p.is_empty() { name.to_string() } else { format!("{p}/{name}") };
        let (is_opaque, cur_bindings, whiteouts, child_pairs): (bool, Vec<LowerDirBinding>, HashSet<String>, Vec<(String, u64)>) = {
            let st = dir_node.state.lock().unwrap();
            let d = st.dir.as_ref().ok_or(VfsError::NotDir)?;
            let b = match &st.lower_ref { Some(LowerRef::Dirs(v)) => v.clone(), _ => Vec::new() };
            (d.opaque, b, d.whiteouts.clone(), d.children.iter().map(|(k, &v)| (k.clone(), v)).collect())
        };
        let (mut dir_stays_opaque, mut dir_was_detached) = (false, false);
        if dir_ino != ROOT_INO {
            let new_bindings = match self.resolve_lower_path(new_root, dir_rel)? {
                Some(ResolvedLower::Dir { sub_bindings, .. }) => Some(sub_bindings),
                _ => None,
            };
            let same_as_new = !parent_opaque && !is_opaque && !cur_bindings.is_empty()
                && new_bindings.as_deref().is_some_and(|nb| lower_dirs_same(&cur_bindings, nb));
            if !same_as_new {
                dir_was_detached = parent_opaque || is_opaque || (!cur_bindings.is_empty()
                    && !matches!(self.resolve_lower_path(old_root, dir_rel)?,
                        Some(ResolvedLower::Dir { sub_bindings, .. }) if lower_dirs_same(&cur_bindings, &sub_bindings)));
                if dir_was_detached {
                    dir_stays_opaque = parent_opaque || new_bindings.is_none() || !is_anc(dir_rel);
                    if !dir_stays_opaque && let Some(ref nb) = new_bindings {
                        for b in nb { let _ = self.tree_cache.get_tree(&self.pool, &b.tree_ref)?; }
                    }
                    if !is_opaque && !cur_bindings.is_empty() {
                        let child_names: HashSet<&str> = child_pairs.iter().map(|(k, _)| k.as_str()).collect();
                        let mut names = std::collections::BTreeSet::new();
                        for b in &cur_bindings { names.extend(self.tree_cache.get_tree(&self.pool, &b.tree_ref)?.entries.keys().cloned()); }
                        for name in names {
                            if !whiteouts.contains(&name) && !child_names.contains(name.as_str()) {
                                self.preflight_lower_entry(&cur_bindings, &name)?;
                            }
                        }
                    }
                }
            }
        }
        if !dir_was_detached {
            for w in &whiteouts {
                let full = join(dir_rel, w);
                if clear_paths.iter().any(|c| c == &full) || is_anc(&full) {
                    let _ = self.resolve_lower_path(new_root, &full)?;
                }
            }
        }
        for (cname, cino) in child_pairs {
            let Some(child) = self.slab.get(cino) else { continue; };
            let crel = join(dir_rel, &cname);
            if child.kind == FileType::Directory {
                self.preflight_detached_dirs(cino, &crel, dir_stays_opaque, old_root, new_root, clear_paths)?;
            } else if !child.in_upper.load(Ordering::Acquire)
                && (dir_stays_opaque
                    || (self.lower_blob_matches_new(&child, new_root, &crel).is_none()
                        && (dir_was_detached || clear_paths.iter().any(|c| c == &crel)
                            || self.dirty_paths.read().unwrap().contains(&crel)
                            || child.has_explicit_mtime.load(Ordering::Acquire))))
            {
                if child.kind == FileType::Regular { let _ = self.read_lower_blob(child.state.lock().unwrap().lower_ref.as_ref())?; }
                else if child.kind == FileType::Symlink { let _ = self.readlink_node(&child)?; }
            }
        }
        Ok(())
    }

    fn refresh_dir_in_place(
        &self,
        dir_ino: u64,
        dir_rel: &str,
        parent_opaque: bool,
        ctx: &mut RefreshCtx<'_>,
    ) -> VfsResult<()> {
        let Some(dir_node) = self.slab.get(dir_ino) else { return Ok(()); };
        let is_anc = |rel: &str| ctx.clear_paths.iter().any(|c| c.len() > rel.len() && c.starts_with(rel) && c.as_bytes()[rel.len()] == b'/');
        let join = |p: &str, name: &str| if p.is_empty() { name.to_string() } else { format!("{p}/{name}") };

        let (mut dir_stays_opaque, mut dir_was_detached) = (false, false);
        let mut new_dir_mode: Option<u32> = None;

        if dir_ino != ROOT_INO {
            let (is_opaque, cur_bindings, whiteouts, child_names) = {
                let st = dir_node.state.lock().unwrap();
                let d = st.dir.as_ref().ok_or(VfsError::NotDir)?;
                let b = match &st.lower_ref { Some(LowerRef::Dirs(v)) => v.clone(), _ => Vec::new() };
                (d.opaque, b, d.whiteouts.clone(), d.children.keys().cloned().collect::<HashSet<_>>())
            };
            let new_bindings = match self.resolve_lower_path(ctx.new_root, dir_rel)? {
                Some(ResolvedLower::Dir { entry, sub_bindings, .. }) => {
                    new_dir_mode = Some(if entry.mode & 0o7777 != 0 { entry.mode & 0o7777 } else { 0o755 });
                    Some(sub_bindings)
                }
                _ => None,
            };

            let same_as_new = !parent_opaque && !is_opaque && !cur_bindings.is_empty()
                && new_bindings.as_deref().is_some_and(|nb| lower_dirs_same(&cur_bindings, nb));

            if !same_as_new {
                let is_detached = parent_opaque
                    || is_opaque
                    || (!cur_bindings.is_empty()
                        && !matches!(
                            self.resolve_lower_path(ctx.old_root, dir_rel)?,
                            Some(ResolvedLower::Dir { sub_bindings, .. })
                                if lower_dirs_same(&cur_bindings, &sub_bindings)
                        ));
                if !is_detached {
                    if new_bindings.is_none() {
                        dir_node.in_upper.store(true, Ordering::Release);
                    }
                    dir_node.state.lock().unwrap().lower_ref = new_bindings.map(LowerRef::Dirs);
                } else {
                    dir_was_detached = true;
                    // Step A: complete `D.children` from `cur_bindings` unconditionally (never skipping clear_set).
                    if !is_opaque && !cur_bindings.is_empty() {
                        let mut missing = Vec::new();
                        for b in &cur_bindings {
                            for name in self.tree_cache.get_tree(&self.pool, &b.tree_ref)?.entries.keys() {
                                if !whiteouts.contains(name) && !child_names.contains(name) {
                                    missing.push(name.clone());
                                }
                            }
                        }
                        missing.sort();
                        missing.dedup();
                        for name in missing {
                            self.resolve_child(dir_ino, &name, false)?;
                        }
                    }
                    // Step B: stay opaque OR bind to `new_bindings` with exact complement whiteouts.
                    if parent_opaque || new_bindings.is_none() || !is_anc(dir_rel) {
                        let mut st = dir_node.state.lock().unwrap();
                        if let Some(d) = st.dir.as_mut() { d.opaque = true; d.whiteouts.clear(); }
                        st.lower_ref = None;
                        dir_node.in_upper.store(true, Ordering::Release);
                        dir_stays_opaque = true;
                    } else {
                        let nb = new_bindings.as_ref().unwrap();
                        let cur_children: HashSet<String> = dir_node.state.lock().unwrap().dir
                            .as_ref().map(|d| d.children.keys().cloned().collect()).unwrap_or_default();
                        let mut comp_wos = HashSet::new();
                        for b in nb {
                            for name in self.tree_cache.get_tree(&self.pool, &b.tree_ref)?.entries.keys() {
                                if !cur_children.contains(name) { comp_wos.insert(name.clone()); }
                            }
                        }
                        let mut st = dir_node.state.lock().unwrap();
                        if let Some(d) = st.dir.as_mut() { d.opaque = false; d.whiteouts = comp_wos; }
                        st.lower_ref = new_bindings.map(LowerRef::Dirs);
                    }
                }
            }
        }

        // Phase 2: retain whiteouts (for non-detached dirs) and snapshot children.
        let child_pairs: Vec<(String, u64)> = {
            let mut st = dir_node.state.lock().unwrap();
            let d = st.dir.as_mut().ok_or(VfsError::NotDir)?;
            if !dir_was_detached {
                d.whiteouts.retain(|w| {
                    let full = join(dir_rel, w);
                    let drop_wo = (ctx.clear_set.contains(full.as_str()) || is_anc(&full))
                        && matches!(self.resolve_lower_path(ctx.new_root, &full), Ok(None));
                    if drop_wo {
                        ctx.dirty.remove(&full);
                        ctx.targets.push(InvalidationTarget { parent_ino: dir_ino, name: w.clone(), ino: None });
                    }
                    !drop_wo
                });
            }
            d.version = d.version.saturating_add(1);
            d.children.iter().map(|(k, &v)| (k.clone(), v)).collect()
        };

        // Phase 3: reconcile children.
        for (cname, cino) in child_pairs {
            let crel = join(dir_rel, &cname);
            let Some(child) = self.slab.get(cino) else { continue; };
            if child.kind == FileType::Directory {
                self.refresh_dir_in_place(cino, &crel, dir_stays_opaque, ctx)?;
                continue;
            }
            if ctx.clear_set.contains(crel.as_str()) && !dir_stays_opaque {
                if let Some((new_lref, new_size)) = self.inode_matches_new_lower(&child, ctx.new_root, &crel, true) {
                    self.fd_cache.drop_all_for_ino(cino);
                    let old_upper = {
                        let mut cst = child.state.lock().unwrap();
                        cst.lower_ref = Some(new_lref);
                        cst.symlink_target = None;
                        child.in_upper.store(false, Ordering::Release);
                        child.has_explicit_mtime.store(false, Ordering::Release);
                        child.size.store(new_size, Ordering::Release);
                        cst.upper_rel_path.take().zip(cst.upper_epoch.take())
                    };
                    if let Some(d) = dir_node.state.lock().unwrap().dir.as_mut() { d.whiteouts.remove(&cname); }
                    if let Some(u) = old_upper { ctx.deferred_upper.push(u); }
                    ctx.dirty.remove(&crel);
                    ctx.targets.push(InvalidationTarget { parent_ino: dir_ino, name: cname, ino: Some(cino) });
                } else if !child.in_upper.load(Ordering::Acquire) {
                    if self.lower_blob_matches_new(&child, ctx.new_root, &crel).is_none() {
                        self.materialize_leaf_to_upper(&child)?;
                    }
                    ctx.dirty.insert(crel);
                }
            } else if !child.in_upper.load(Ordering::Acquire) {
                if dir_stays_opaque {
                    self.materialize_leaf_to_upper(&child)?;
                    ctx.dirty.insert(crel);
                } else if let Some(mode_ok) = self.lower_blob_matches_new(&child, ctx.new_root, &crel) {
                    if dir_was_detached && !mode_ok { ctx.dirty.insert(crel); }
                } else if dir_was_detached
                    || ctx.dirty.contains(&crel)
                    || child.has_explicit_mtime.load(Ordering::Acquire)
                    || self.lower_blob_matches_new(&child, ctx.old_root, &crel).is_none()
                {
                    self.materialize_leaf_to_upper(&child)?;
                    ctx.dirty.insert(crel);
                } else {
                    if let Some(d) = dir_node.state.lock().unwrap().dir.as_mut() { d.children.remove(&cname); }
                    {
                        let mut cst = child.state.lock().unwrap();
                        cst.attached = false;
                        cst.detached_parent_ino = dir_ino;
                    }
                    child.parent_ino.store(0, Ordering::Release);
                    self.reclaim_inode(&child);
                    ctx.targets.push(InvalidationTarget { parent_ino: dir_ino, name: cname, ino: Some(cino) });
                }
            }
        }

        // Phase 4: demote directory `in_upper` without wiping explicit dir chmod/mtime.
        if dir_ino != ROOT_INO && !dir_stays_opaque && let Some(lower_mode) = new_dir_mode
            && (ctx.clear_set.contains(dir_rel) || is_anc(dir_rel))
        {
            let dir_clean = dir_node.state.lock().unwrap().dir.as_ref().is_some_and(|d| {
                !d.opaque && d.whiteouts.is_empty() && d.children.values().all(|&ino| {
                    self.slab.get(ino).is_none_or(|n| !n.in_upper.load(Ordering::Acquire) && !n.has_explicit_mtime.load(Ordering::Acquire))
                })
            });
            if dir_clean {
                dir_node.in_upper.store(false, Ordering::Release);
                let mode_matches = (dir_node.mode.load(Ordering::Acquire) & 0o777) == (lower_mode & 0o777);
                let explicit_mtime = dir_node.has_explicit_mtime.load(Ordering::Acquire);
                if ctx.clear_set.contains(dir_rel) || (mode_matches && !explicit_mtime) {
                    dir_node.has_explicit_mtime.store(false, Ordering::Release);
                    ctx.dirty.remove(dir_rel);
                }
            }
        }
        Ok(())
    }

    fn inode_matches_new_lower(
        &self,
        node: &Arc<Inode>,
        new_root_bindings: &[LowerDirBinding],
        rel_path: &str,
        allow_byte_read: bool,
    ) -> Option<(LowerRef, u64)> {
        let (new_lref, mode_ok) = self.resolve_lower_leaf_ref(node, new_root_bindings, rel_path)?;
        if !mode_ok { return None; }
        match node.kind {
            FileType::Regular => {
                if !node.in_upper.load(Ordering::Acquire) {
                    let old_lref = node.state.lock().unwrap().lower_ref.clone()?;
                    if lower_ref_same(&old_lref, &new_lref) {
                        return Some((new_lref, node.size.load(Ordering::Acquire)));
                    }
                    if !allow_byte_read { return None; }
                    let new_bytes = self.read_lower_blob(Some(&new_lref)).ok()?;
                    let old_bytes = self.read_lower_blob(Some(&old_lref)).ok()?;
                    return (*old_bytes == *new_bytes).then_some((new_lref, new_bytes.len() as u64));
                }
                if !allow_byte_read { return None; }
                let cur_sz = node.size.load(Ordering::Acquire);
                if let Ok(Some(ResolvedLower::NonDir { entry, .. })) = self.resolve_lower_path(new_root_bindings, rel_path)
                    && entry.size > 0 && cur_sz != entry.size
                {
                    return None;
                }
                let urel = node.state.lock().unwrap().upper_rel_path.clone()?;
                let cur_bytes = fs::read(self.epochs.read().unwrap().resolve_upper_path(&urel)).ok()?;
                if let LowerRef::GitBlob(oid) = &new_lref {
                    return (layr_objects::git_hash(layr_objects::GitObjKind::Blob, &cur_bytes) == *oid)
                        .then_some((new_lref, cur_bytes.len() as u64));
                }
                let new_bytes = self.read_lower_blob(Some(&new_lref)).ok()?;
                (cur_bytes == *new_bytes).then_some((new_lref, new_bytes.len() as u64))
            }
            FileType::Symlink => {
                if !node.in_upper.load(Ordering::Acquire) {
                    if let Some(old_lref) = node.state.lock().unwrap().lower_ref.as_ref()
                        && lower_ref_same(old_lref, &new_lref)
                    {
                        return Some((new_lref, node.size.load(Ordering::Acquire)));
                    }
                    if !allow_byte_read { return None; }
                }
                let cur_target = self.readlink_node(node).ok()?;
                let new_target = match &new_lref {
                    LowerRef::SymlinkInline(t) => t.clone(),
                    LowerRef::SymlinkGit(oid) => String::from_utf8(self.tree_cache.read_git_blob(&self.pool, oid).ok()?).ok()?,
                    _ => return None,
                };
                (cur_target == new_target).then_some((new_lref, new_target.len() as u64))
            }
            _ => None,
        }
    }

    fn detach_all_non_root_inodes(&self, clear_upper: bool) {
        self.fd_cache.clear();
        self.readdir_cache.clear();
        for node in self.slab.all_non_root_inodes() {
            let prev_parent = node.parent_ino.load(Ordering::Acquire);
            {
                let mut st = node.state.lock().unwrap();
                st.attached = false;
                if prev_parent != 0 { st.detached_parent_ino = prev_parent; }
                if clear_upper {
                    st.upper_rel_path = None;
                    st.upper_epoch = None;
                    node.in_upper.store(false, Ordering::Release);
                }
            }
            node.parent_ino.store(0, Ordering::Release);
            if node.lookup_count() == 0 { self.slab.free(node.ino); }
        }
        self.slab.bump_all_generations();
    }

    fn restore_overlay_snapshot(&self, snap: &OverlaySnapshot) -> VfsResult<()> {
        let old_dirty: HashSet<String> = self.dirty_paths.read().unwrap().clone();
        self.detach_all_non_root_inodes(false);

        // Restore root directory state.
        let root_bindings = layers_to_root_bindings(&self.layers.read().unwrap());
        {
            let root = self.slab.root();
            root.mode.store(snap.root_mode, Ordering::Release);
            root.mtime.store(snap.root_mtime, Ordering::Release);
            let mut rst = root.state.lock().unwrap();
            rst.lower_ref = Some(LowerRef::Dirs(root_bindings.clone()));
            rst.dir = Some(DirState {
                children: BTreeMap::new(),
                whiteouts: snap.root_whiteouts.clone(),
                opaque: snap.root_opaque,
                version: 1,
            });
        }

        // Restore snapshot entries (already ordered parent-before-child by pre-order DFS).
        for entry in &snap.entries {
            // The current mount owns managed targets. A checkpoint may belong to a parent line.
            if matches!(entry.kind, SnapshotEntryKind::Symlink { is_managed_link: true, .. }) { continue; }
            let (parent_ino, base) = self.resolve_parent_dir(&entry.rel_path, true)?;
            let parent_node = self.slab.get(parent_ino).ok_or(VfsError::NotFound)?;
            let mut whiteouts_opt = None;
            let init = match &entry.kind {
                SnapshotEntryKind::UpperFile { upper_rel_path, upper_epoch, size, mode, mtime, mtime_nsec } => InodeInit {
                    size: *size, mtime_nsec: *mtime_nsec, in_upper: true,
                    upper_rel_path: Some(upper_rel_path.clone()), upper_epoch: Some(*upper_epoch),
                    ..InodeInit::new(FileType::Regular, parent_ino, base.clone(), *mode, *mtime)
                },
                SnapshotEntryKind::LowerFileMeta { lower_ref, size, mode, mtime, mtime_nsec, has_explicit_mtime } => InodeInit {
                    size: *size, mtime_nsec: *mtime_nsec, has_explicit_mtime: *has_explicit_mtime,
                    lower_ref: Some(lower_ref.clone()),
                    ..InodeInit::new(FileType::Regular, parent_ino, base.clone(), *mode, *mtime)
                },
                SnapshotEntryKind::Dir { mode, mtime, mtime_nsec, in_upper, has_explicit_mtime, opaque, whiteouts, lower_ref } => {
                    whiteouts_opt = Some(whiteouts.clone());
                    let resolved_lref = if lower_ref.is_some() || *opaque {
                        lower_ref.clone()
                    } else if let Ok(Some(ResolvedLower::Dir { sub_bindings, .. })) = self.resolve_lower_path(&root_bindings, &entry.rel_path) {
                        Some(LowerRef::Dirs(sub_bindings))
                    } else {
                        None
                    };
                    InodeInit {
                        mtime_nsec: *mtime_nsec, has_explicit_mtime: *has_explicit_mtime, in_upper: *in_upper,
                        lower_ref: resolved_lref, opaque: *opaque,
                        ..InodeInit::new(FileType::Directory, parent_ino, base.clone(), *mode, *mtime)
                    }
                }
                SnapshotEntryKind::Symlink { target, mode, mtime, mtime_nsec, in_upper, is_managed_link } => InodeInit {
                    size: target.len() as u64, mtime_nsec: *mtime_nsec, in_upper: *in_upper,
                    symlink_target: Some(target.clone()), is_managed_link: *is_managed_link,
                    ..InodeInit::new(FileType::Symlink, parent_ino, base.clone(), *mode, *mtime)
                },
            };
            let node = self.slab.alloc(init);
            if let Some(wos) = whiteouts_opt && let Some(d) = node.state.lock().unwrap().dir.as_mut() {
                d.whiteouts = wos;
            }
            parent_node.state.lock().unwrap().dir.as_mut().ok_or(VfsError::NotDir)?.children.insert(base, node.ino);
        }

        // Always keep managed links intact across rollbacks/forks!
        self.reapply_managed_links()?;

        // Restore dirty paths & notify OverlapRegistry + FsMonitorLog.
        *self.dirty_paths.write().unwrap() = snap.dirty_paths.clone();
        self.sync_overlap_registry();
        let affected: HashSet<String> = old_dirty.union(&snap.dirty_paths).cloned().collect();
        self.fsmonitor.record_reset(affected);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Journal Replay
    // -------------------------------------------------------------------------

    fn replay_ops(&self, ops: &[JournalOp]) -> VfsResult<()> {
        // Pre-scan all journaled upper files so any allocation during replay never collides with a later `u_<seq>`.
        let mut max_replayed_upper_epoch: u64 = 0;
        {
            let mut ep = self.epochs.write().unwrap();
            for op in ops {
                match op {
                    JournalOp::Create { upper_file, epoch, .. }
                    | JournalOp::Write { upper_file, epoch, .. }
                    | JournalOp::Truncate { upper_file, epoch, .. } => {
                        ep.observe_replayed_upper(*epoch, upper_file);
                        max_replayed_upper_epoch = max_replayed_upper_epoch.max(*epoch);
                    }
                    _ => {}
                }
            }
        }
        for op in ops {
            match op {
                JournalOp::ManagedLink { path, target } => {
                    let norm = normalize_rel_path(path)?;
                    self.managed_links
                        .write()
                        .unwrap()
                        .insert(norm.clone(), target.clone());
                    let _ = self.materialize_managed_link(&norm, target);
                }
                JournalOp::RemoveManagedLink { path } => {
                    if let Ok(norm) = normalize_rel_path(path) {
                        self.managed_links.write().unwrap().remove(&norm);
                        if let Ok((p, b)) = self.resolve_parent_dir(&norm, false) {
                            let _ = self.detach_child_by_name(p, &b);
                        }
                    }
                }
                JournalOp::Create { path, upper_file, epoch, mode, mtime } => {
                    let norm = normalize_rel_path(path)?;
                    self.replay_upper_file(&norm, upper_file, *epoch, 0, *mode, *mtime)?;
                    self.mark_dirty_path(&norm);
                }
                JournalOp::Write { path, upper_file, epoch, size, mtime, mode } => {
                    let norm = normalize_rel_path(path)?;
                    self.replay_upper_file(&norm, upper_file, *epoch, *size, *mode, *mtime)?;
                    self.mark_dirty_path(&norm);
                }
                JournalOp::Truncate { path, upper_file, epoch, size, mtime } => {
                    let norm = normalize_rel_path(path)?;
                    let mode = self.resolve_path_ino(&norm).and_then(|i| self.slab.get(i)).map(|n| n.mode.load(Ordering::Acquire)).unwrap_or(0o644);
                    self.replay_upper_file(&norm, upper_file, *epoch, *size, mode, *mtime)?;
                    self.mark_dirty_path(&norm);
                }
                JournalOp::Mkdir {
                    path,
                    mode,
                    mtime,
                    opaque,
                } => {
                    let norm = normalize_rel_path(path)?;
                    let (parent_ino, base) = self.resolve_parent_dir(&norm, true)?;
                    let parent_node = self.slab.get(parent_ino).ok_or(VfsError::NotFound)?;
                    if let Ok(existing) = self.resolve_child(parent_ino, &base, false) {
                        if existing.kind == FileType::Directory {
                            existing.mode.store(*mode & 0o7777, Ordering::Release);
                            existing.mtime.store(*mtime, Ordering::Release);
                            existing.in_upper.store(true, Ordering::Release);
                            if *opaque {
                                if let Some(d) = existing.state.lock().unwrap().dir.as_mut() {
                                    d.opaque = true;
                                }
                            }
                            self.mark_dirty_path(&norm);
                            continue;
                        } else {
                            self.detach_child_by_name(parent_ino, &base)?;
                        }
                    }
                    let node = self.slab.alloc(InodeInit {
                        in_upper: true, opaque: *opaque,
                        ..InodeInit::new(FileType::Directory, parent_ino, base.clone(), *mode, *mtime)
                    });
                    let mut pst = parent_node.state.lock().unwrap();
                    let dir = pst.dir.as_mut().ok_or(VfsError::NotDir)?;
                    dir.whiteouts.remove(&base);
                    dir.children.insert(base, node.ino);
                    self.mark_dirty_path(&norm);
                }
                JournalOp::Unlink { path } | JournalOp::Rmdir { path } => {
                    if let Ok(norm) = normalize_rel_path(path) {
                        if let Ok((parent_ino, base)) = self.resolve_parent_dir(&norm, false) {
                            let parent_node = self.slab.get(parent_ino).ok_or(VfsError::NotFound)?;
                            let shadows = self.has_lower_entry(&parent_node, &base).unwrap_or(false);
                            let _ = self.detach_child_by_name(parent_ino, &base);
                            if shadows {
                                let mut pst = parent_node.state.lock().unwrap();
                                if let Some(d) = pst.dir.as_mut() {
                                    d.whiteouts.insert(base);
                                }
                            }
                        }
                        self.mark_dirty_path(&norm);
                    }
                }
                JournalOp::Rename { from, to } => {
                    if let (Ok(from_n), Ok(to_n)) =
                        (normalize_rel_path(from), normalize_rel_path(to))
                    {
                        if let (Ok((op, on)), Ok((np, nn))) = (
                            self.resolve_parent_dir(&from_n, false),
                            self.resolve_parent_dir(&to_n, true),
                        ) {
                            let _ = self.replay_rename_inner(op, &on, np, &nn);
                            self.mark_dirty_path(&from_n);
                            self.mark_dirty_path(&to_n);
                        }
                    }
                }
                JournalOp::Symlink {
                    path,
                    target,
                    mtime,
                } => {
                    let norm = normalize_rel_path(path)?;
                    let (parent_ino, base) = self.resolve_parent_dir(&norm, true)?;
                    self.detach_child_by_name(parent_ino, &base)?;
                    let parent_node = self.slab.get(parent_ino).ok_or(VfsError::NotFound)?;
                    let link = self.slab.alloc(InodeInit {
                        size: target.len() as u64, in_upper: true, symlink_target: Some(target.clone()),
                        ..InodeInit::new(FileType::Symlink, parent_ino, base.clone(), 0o777, *mtime)
                    });
                    let mut pst = parent_node.state.lock().unwrap();
                    let dir = pst.dir.as_mut().ok_or(VfsError::NotDir)?;
                    dir.whiteouts.remove(&base);
                    dir.children.insert(base, link.ino);
                    self.mark_dirty_path(&norm);
                }
                JournalOp::Chmod { path, mode } => {
                    if let Ok(norm) = normalize_rel_path(path) {
                        if let Some(ino) = self.resolve_path_ino(&norm) {
                            if let Some(n) = self.slab.get(ino) {
                                n.mode.store(*mode & 0o7777, Ordering::Release);
                            }
                        }
                        self.mark_dirty_path(&norm);
                    }
                }
                JournalOp::SetMtime {
                    path,
                    mtime,
                    mtime_nsec,
                } => {
                    if let Ok(norm) = normalize_rel_path(path) {
                        if let Some(ino) = self.resolve_path_ino(&norm) {
                            if let Some(n) = self.slab.get(ino) {
                                n.mtime.store(*mtime, Ordering::Release);
                                n.mtime_nsec.store(*mtime_nsec, Ordering::Release);
                                n.has_explicit_mtime.store(true, Ordering::Release);
                            }
                        }
                        self.mark_dirty_path(&norm);
                    }
                }
                JournalOp::EpochPush {
                    epoch_id,
                    label,
                    timestamp,
                } => {
                    let snap = self.capture_overlay_snapshot(label, *timestamp);
                    self.epochs
                        .write()
                        .unwrap()
                        .replay_push_checkpoint(*epoch_id, snap)?;
                }
                JournalOp::EpochRollback {
                    target_epoch,
                    new_active_epoch,
                } => {
                    let snap = self
                        .epochs
                        .write()
                        .unwrap()
                        .replay_rollback(*target_epoch, *new_active_epoch)?;
                    self.restore_overlay_snapshot(&snap)?;
                }
                JournalOp::Demote { .. } => {
                    self.detach_all_non_root_inodes(false);
                    if let Some(d) = self.slab.root().state.lock().unwrap().dir.as_mut() {
                        *d = DirState::default();
                    }
                    self.dirty_paths.write().unwrap().clear();
                    self.reapply_managed_links()?;
                }
            }
        }
        self.epochs.write().unwrap().ensure_active_epoch_at_least(max_replayed_upper_epoch)?;
        Ok(())
    }

    fn replay_upper_file(
        &self,
        rel_path: &str,
        upper_file: &str,
        epoch: u64,
        size: u64,
        mode: u32,
        mtime: i64,
    ) -> VfsResult<()> {
        let (parent_ino, base) = self.resolve_parent_dir(rel_path, true)?;
        let parent_node = self.slab.get(parent_ino).ok_or(VfsError::NotFound)?;

        if let Ok(existing) = self.resolve_child(parent_ino, &base, false) {
            if existing.kind == FileType::Regular {
                existing.size.store(size, Ordering::Release);
                existing.mode.store(mode & 0o7777, Ordering::Release);
                existing.mtime.store(mtime, Ordering::Release);
                existing.in_upper.store(true, Ordering::Release);
                let mut st = existing.state.lock().unwrap();
                st.upper_rel_path = Some(upper_file.to_string());
                st.upper_epoch = Some(epoch);
                return Ok(());
            } else {
                self.detach_child_by_name(parent_ino, &base)?;
            }
        }

        let node = self.slab.alloc(InodeInit {
            size, in_upper: true, upper_rel_path: Some(upper_file.to_string()), upper_epoch: Some(epoch),
            ..InodeInit::new(FileType::Regular, parent_ino, base.clone(), mode, mtime)
        });
        let mut pst = parent_node.state.lock().unwrap();
        let dir = pst.dir.as_mut().ok_or(VfsError::NotDir)?;
        dir.whiteouts.remove(&base);
        dir.children.insert(base, node.ino);
        Ok(())
    }

    fn replay_rename_inner(
        &self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
    ) -> VfsResult<()> {
        let old_pnode = self.slab.get(old_parent).ok_or(VfsError::NotFound)?;
        let new_pnode = self.slab.get(new_parent).ok_or(VfsError::NotFound)?;
        let src = self.resolve_child(old_parent, old_name, false)?;
        let src_shadows = self.has_lower_entry(&old_pnode, old_name).unwrap_or(false);
        let dst_had_lower = self.has_lower_entry(&new_pnode, new_name).unwrap_or(false);
        let promoted_link = if src.kind == FileType::Symlink && !src.in_upper.load(Ordering::Acquire) {
            Some(self.readlink_node(&src)?)
        } else {
            None
        };
        let _ = self.detach_child_by_name(new_parent, new_name);

        {
            let mut old_st = old_pnode.state.lock().unwrap();
            if let Some(d) = old_st.dir.as_mut() {
                d.children.remove(old_name);
                if src_shadows {
                    d.whiteouts.insert(old_name.to_string());
                }
            }
        }
        {
            let mut new_st = new_pnode.state.lock().unwrap();
            if let Some(d) = new_st.dir.as_mut() {
                d.whiteouts.remove(new_name);
                d.children.insert(new_name.to_string(), src.ino);
            }
        }
        if let Some(target) = promoted_link {
            src.state.lock().unwrap().symlink_target.get_or_insert(target);
            src.in_upper.store(true, Ordering::Release);
        }
        {
            let mut sst = src.state.lock().unwrap();
            sst.name = new_name.to_string();
            if src.kind == FileType::Directory && dst_had_lower && sst.lower_ref.is_none()
                && let Some(d) = sst.dir.as_mut()
            {
                d.opaque = true;
            }
        }
        src.parent_ino.store(new_parent, Ordering::Release);
        Ok(())
    }

    fn resolve_path_ino(&self, rel_path: &str) -> Option<u64> {
        let mut cur = ROOT_INO;
        for part in rel_path.split('/').filter(|s| !s.is_empty()) {
            let child = self.resolve_child(cur, part, false).ok()?;
            cur = child.ino;
        }
        Some(cur)
    }
}

impl Drop for LineVfs {
    fn drop(&mut self) {
        self.unmount();
    }
}

struct RefreshCtx<'a> {
    old_root: &'a [LowerDirBinding],
    new_root: &'a [LowerDirBinding],
    clear_paths: &'a [String],
    clear_set: &'a HashSet<&'a str>,
    dirty: &'a mut HashSet<String>,
    targets: &'a mut Vec<InvalidationTarget>,
    deferred_upper: &'a mut Vec<(String, u64)>,
}

enum ResolvedLower {
    Dir {
        entry: TreeEntry,
        default_mtime: i64,
        sub_bindings: Vec<LowerDirBinding>,
    },
    NonDir {
        entry: TreeEntry,
        binding: LowerDirBinding,
    },
}

fn layers_to_root_bindings(layers: &[LayerSpec]) -> Vec<LowerDirBinding> {
    layers
        .iter()
        .map(|spec| match &spec.source {
            LayerSource::GitTree {
                root_tree,
                default_mtime,
            } => LowerDirBinding {
                layer_name: spec.name.clone(),
                tree_ref: LowerTreeRef::Git(*root_tree),
                default_mtime: *default_mtime,
            },
            LayerSource::LayrTree { root_tree } => LowerDirBinding {
                layer_name: spec.name.clone(),
                tree_ref: LowerTreeRef::Plain(*root_tree),
                default_mtime: 0,
            },
            LayerSource::EncryptedTree {
                root_tree,
                layer_name,
                key,
            } => LowerDirBinding {
                layer_name: spec.name.clone(),
                tree_ref: LowerTreeRef::Encrypted {
                    id: *root_tree,
                    layer_name: layer_name.clone(),
                    key: key.clone(),
                },
                default_mtime: 0,
            },
        })
        .collect()
}

fn lower_ref_same(a: &LowerRef, b: &LowerRef) -> bool {
    match (a, b) {
        (LowerRef::GitBlob(x), LowerRef::GitBlob(y)) | (LowerRef::SymlinkGit(x), LowerRef::SymlinkGit(y)) => x == y,
        (LowerRef::PlainBlob(x), LowerRef::PlainBlob(y)) => x == y,
        (LowerRef::EncryptedBlob { id: x, layer_name: lx, .. }, LowerRef::EncryptedBlob { id: y, layer_name: ly, .. }) => x == y && lx == ly,
        (LowerRef::SymlinkInline(x), LowerRef::SymlinkInline(y)) => x == y,
        (LowerRef::Dirs(x), LowerRef::Dirs(y)) => lower_dirs_same(x, y),
        _ => false,
    }
}

fn lower_dirs_same(a: &[LowerDirBinding], b: &[LowerDirBinding]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.layer_name == y.layer_name && x.tree_ref.cache_key() == y.tree_ref.cache_key())
}

fn validate_name(name: &str) -> VfsResult<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(VfsError::InvalidInput(format!("invalid entry name '{name}'")));
    }
    Ok(())
}

fn normalize_rel_path(path: &str) -> VfsResult<String> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Err(VfsError::InvalidInput("empty relative path".into()));
    }
    for p in &parts {
        validate_name(p)?;
    }
    Ok(parts.join("/"))
}
