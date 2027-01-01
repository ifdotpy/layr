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
//! - `OverlapRegistry` dirty events + built-in `git fsmonitor` v2 (`FsMonitorLog`)

use crate::epoch::{
    EpochInfo, EpochManager, OverlaySnapshot, SnapshotEntry, SnapshotEntryKind, ensure_owner_dir, ensure_owner_rw_file,
};
use crate::{
    fd_cache::{DEFAULT_FD_CACHE_CAPACITY, FdCache, pread_into, pwrite},
    inode::{DirState, Inode, InodeInit, InodeSlab, LowerDirBinding, LowerRef},
    journal::{JournalOp, MetadataJournal},
    mtime::{MtimePolicy, ns_time, time_ns, wall_clock_now},
    overlap::{FsMonitorLog, OverlapRegistry},
    readdir::{DEFAULT_READDIR_CACHE_CAPACITY, DirEntry, ReaddirCache, ReaddirPage},
    tree_cache::{LowerTreeRef, TreeCache},
    types::*,
};
use layr_objects::{
    EntryKind::{self, Symlink as EntrySym},
    ObjectPool, TreeEntry,
};
#[cfg(unix)]
use std::io;
use std::mem::take;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fmt,
    fs::{self, File, OpenOptions, remove_file},
    io::Write,
    mem,
    path::{Path, PathBuf},
    ptr,
    sync::{
        Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{
            AtomicBool, AtomicU8, AtomicU64,
            Ordering::{AcqRel, Acquire, Relaxed, Release},
        },
    },
};

use FileType::*;
use JournalOp::{
    Chmod, Create, Demote, EpochPush, EpochRollback, ManagedLink, Mkdir, RemoveManagedLink, Rename, RetiredSymlink, Rmdir,
    SetMtime, Symlink as JSym, Truncate, Unlink, Write as JWrite,
};
use LayerSource::*;
use LowerRef::*;
use LowerTreeRef::*;
use ResolvedLower::*;
use SnapshotEntryKind::{Dir as SnapDir, LowerFileMeta, Symlink as SnapSym, UpperFile};
use SymView::*;
use VfsError::*;
use XattrPolicy::*;

const LIFECYCLE_OPEN: u8 = 0;
const LIFECYCLE_FREEZING: u8 = 1;
const LIFECYCLE_CLOSED: u8 = 2;

/// Limits of the in-memory extended attributes of one item (`XATTR_MAXNAMELEN` = 127 on macOS).
pub const XATTR_MAX_NAME_LEN: usize = 127;
pub const XATTR_MAX_VALUE_LEN: usize = 64 * 1024;
pub const XATTR_MAX_PER_INODE: usize = 256 * 1024;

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
    pub mount_path: Option<PathBuf>,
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
            mount_path: None,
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
    pub fn with_mount_path(mut self, path: impl AsRef<Path>) -> Self {
        self.mount_path = Some(path.as_ref().to_path_buf());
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
    /// Shared `read()` for path-bound mutations (`write`, `setattr`, `create`, `detach`);
    /// exclusive `write()` for `rename` so path capture + journal append never race moves.
    namespace_lock: RwLock<()>,
    epochs: RwLock<EpochManager>,
    slab: InodeSlab,
    fd_cache: FdCache,
    readdir_cache: ReaddirCache,
    /// Extended attributes by `(ino, generation)`, for the life of the mount (see [`Self::setxattr`]).
    xattrs: Mutex<HashMap<(u64, u64), BTreeMap<String, Vec<u8>>>>,
    journal: Mutex<MetadataJournal>,
    /// [`MetadataJournal::is_torn`], read without the journal lock by every write.
    journal_torn: AtomicBool,
    dirty_paths: RwLock<HashSet<String>>,
    /// Open descriptors with write access, by inode. A file in here can change through a shared
    /// mapping at any time without a `write` call, so every change answer lists it.
    open_writers: Mutex<BTreeMap<u64, u32>>,
    /// Inodes an FSKit volume holds open for writing (one entry per item, see
    /// [`Self::set_open_for_write`]). Its lock also orders those transitions.
    fskit_writers: Mutex<HashSet<u64>>,
    managed_links: RwLock<BTreeMap<String, String>>,
    managed_link_ids: RwLock<BTreeMap<String, u64>>,
    next_link_id: AtomicU64,
    overlap_registry: RwLock<Option<Arc<OverlapRegistry>>>,
    fsmonitor: FsMonitorLog,
    has_write_policy: AtomicBool,
    write_policy: RwLock<CompiledWritePolicy>,
    lifecycle: AtomicU8,
    mount_prefixes: RwLock<Vec<String>>,
    retired_symlinks: Mutex<HashSet<(String, String, bool)>>,
}

impl fmt::Debug for LineVfs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LineVfs")
            .field("line_name", &self.line_name())
            .field("state_dir", &self.state_dir)
            .field("live_inodes", &self.slab.live_count())
            .finish()
    }
}

impl LineVfs {
    /// `write_policy` is `cfg.write_policy` compiled, or the compiled policy a fork inherits.
    fn new_instance(cfg: LineConfig, epochs: EpochManager, journal: MetadataJournal, write_policy: CompiledWritePolicy) -> Self {
        let (uid, gid) = current_uid_gid();
        let root_lower_dirs = layers_to_root_bindings(&cfg.layers);
        let mount_prefixes = cfg.mount_path.as_deref().map(mount_prefix_strings).unwrap_or_default();
        Self {
            line_name: RwLock::new(cfg.line_name),
            state_dir: cfg.state_dir,
            pool: cfg.pool,
            tree_cache: cfg.tree_cache,
            layers: RwLock::new(cfg.layers),
            mtime_policy: MtimePolicy::new(cfg.baseline_mtime),
            uid,
            gid,
            epoch_lock: Default::default(),
            namespace_lock: Default::default(),
            epochs: RwLock::new(epochs),
            slab: InodeSlab::new_with_root(root_lower_dirs, cfg.baseline_mtime),
            fd_cache: FdCache::new(cfg.fd_cache_capacity),
            readdir_cache: ReaddirCache::new(cfg.readdir_cache_capacity),
            xattrs: Default::default(),
            journal: Mutex::new(journal),
            journal_torn: AtomicBool::new(false),
            dirty_paths: Default::default(),
            open_writers: Default::default(),
            fskit_writers: Default::default(),
            managed_links: Default::default(),
            managed_link_ids: Default::default(),
            next_link_id: AtomicU64::new(1),
            overlap_registry: RwLock::new(cfg.overlap_registry),
            fsmonitor: FsMonitorLog::new(),
            has_write_policy: AtomicBool::new(!write_policy.policy().is_unrestricted()),
            write_policy: RwLock::new(write_policy),
            lifecycle: AtomicU8::new(LIFECYCLE_OPEN),
            mount_prefixes: RwLock::new(mount_prefixes),
            retired_symlinks: Default::default(),
        }
    }

    pub fn set_mount_path(&self, path: impl AsRef<Path>) {
        *self.mount_prefixes.write().unwrap() = mount_prefix_strings(path.as_ref());
    }

    /// Open (or initialize) a `LineVfs` at `cfg.state_dir`, replaying any existing
    /// metadata journal cleanly.
    pub fn open(cfg: LineConfig) -> VfsResult<Self> {
        ensure_owner_dir(&cfg.state_dir)?;
        let epochs = EpochManager::open(&cfg.state_dir)?;
        let (journal, replayed_ops) = MetadataJournal::open_and_replay(cfg.state_dir.join("journal.bin"))?;
        let write_policy = cfg.write_policy.compile();
        let vfs = Self::new_instance(cfg, epochs, journal, write_policy);

        if !replayed_ops.is_empty() {
            vfs.replay_ops(&replayed_ops)?;
        }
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
    pub fn baseline_mtime(&self) -> i64 {
        self.mtime_policy.baseline_mtime()
    }
    pub fn set_baseline_mtime(&self, baseline: i64) {
        self.mtime_policy.set_baseline_mtime(baseline);
    }
    /// Return the active VFS-level [`WritePolicy`] for this line.
    pub fn write_policy(&self) -> WritePolicy {
        self.wp_r().policy().clone()
    }

    #[inline]
    fn ensure_open(&self) -> VfsResult<()> {
        if self.lifecycle.load(Acquire) == LIFECYCLE_CLOSED { Err(Stale) } else { Ok(()) }
    }

    #[inline]
    fn ensure_writable(&self) -> VfsResult<()> {
        match self.lifecycle.load(Acquire) {
            LIFECYCLE_OPEN if self.journal_torn.load(Acquire) => Err(Io("the journal ends in a torn frame".into())),
            LIFECYCLE_OPEN => Ok(()),
            LIFECYCLE_FREEZING => Err(ReadOnly),
            _ => Err(Stale),
        }
    }

    pub fn sync_journal(&self) -> VfsResult<()> {
        self.ensure_open()?;
        self.journal_l().sync()
    }

    fn attr(&self, node: &Inode) -> FileAttr {
        node.attr(self.uid, self.gid, &self.mtime_policy)
    }

    fn read_epoch(&self) -> RwLockReadGuard<'_, ()> {
        self.epoch_lock.read().unwrap()
    }

    fn node(&self, ino: u64) -> VfsResult<Arc<Inode>> {
        self.slab.get(ino).ok_or(NotFound)
    }

    fn open_node(&self, ino: u64) -> VfsResult<Arc<Inode>> {
        self.ensure_open()?;
        self.node(ino)
    }

    pub fn sync_inode(&self, ino: u64, datasync: bool) -> VfsResult<()> {
        let _eg = self.read_epoch();
        let node = self.open_node(ino)?;
        let upper = if node.kind == Regular && node.is_upper() {
            node.lock_state().upper_rel_path.as_ref().map(|r| self.epochs_r().resolve_upper_path(r))
        } else {
            None
        };
        if let Some(p) = upper {
            let f = File::open(&p)?;
            if datasync {
                f.sync_data()?;
            } else {
                f.sync_all()?;
                if let Some(parent) = p.parent() {
                    File::open(parent)?.sync_all()?;
                }
            }
        }
        self.journal_l().sync()
    }

    fn epochs_r(&self) -> RwLockReadGuard<'_, EpochManager> {
        self.epochs.read().unwrap()
    }
    fn epochs_w(&self) -> RwLockWriteGuard<'_, EpochManager> {
        self.epochs.write().unwrap()
    }
    fn dirty_r(&self) -> RwLockReadGuard<'_, HashSet<String>> {
        self.dirty_paths.read().unwrap()
    }
    fn dirty_w(&self) -> RwLockWriteGuard<'_, HashSet<String>> {
        self.dirty_paths.write().unwrap()
    }
    fn epoch_w(&self) -> RwLockWriteGuard<'_, ()> {
        self.epoch_lock.write().unwrap()
    }
    fn journal_l(&self) -> MutexGuard<'_, MetadataJournal> {
        self.journal.lock().unwrap()
    }
    fn xattrs_l(&self) -> MutexGuard<'_, HashMap<(u64, u64), BTreeMap<String, Vec<u8>>>> {
        self.xattrs.lock().unwrap()
    }
    fn managed_r(&self) -> RwLockReadGuard<'_, BTreeMap<String, String>> {
        self.managed_links.read().unwrap()
    }
    fn managed_w(&self) -> RwLockWriteGuard<'_, BTreeMap<String, String>> {
        self.managed_links.write().unwrap()
    }
    fn layers_r(&self) -> RwLockReadGuard<'_, Vec<LayerSpec>> {
        self.layers.read().unwrap()
    }
    fn writers_l(&self) -> MutexGuard<'_, BTreeMap<u64, u32>> {
        self.open_writers.lock().unwrap()
    }
    fn retired_l(&self) -> MutexGuard<'_, HashSet<(String, String, bool)>> {
        self.retired_symlinks.lock().unwrap()
    }
    fn ns_r(&self) -> RwLockReadGuard<'_, ()> {
        self.namespace_lock.read().unwrap()
    }
    fn ns_w(&self) -> RwLockWriteGuard<'_, ()> {
        self.namespace_lock.write().unwrap()
    }
    fn wp_r(&self) -> RwLockReadGuard<'_, CompiledWritePolicy> {
        self.write_policy.read().unwrap()
    }
    fn link_ids_w(&self) -> RwLockWriteGuard<'_, BTreeMap<String, u64>> {
        self.managed_link_ids.write().unwrap()
    }
    fn root_bindings(&self) -> Vec<LowerDirBinding> {
        layers_to_root_bindings(&self.layers_r())
    }
    fn lower_sym(&self, entry: &TreeEntry, binding: &LowerDirBinding) -> VfsResult<String> {
        self.lower_symlink_target(lower_leaf(entry, &binding.tree_ref))
    }
    fn now(&self) -> (i64, u32) {
        self.mtime_policy.upper_mtime()
    }

    /// Acquire the `epoch_lock` barrier, verify `expected_token`, and atomically freeze new writes.
    /// Taking the write lock first ensures a rejected token never causes concurrent writes to see `EROFS`.
    pub fn freeze_for_detach(&self, expected_token: Option<&str>) -> VfsResult<()> {
        let _eg = self.epoch_w();
        if self.lifecycle.load(Acquire) != LIFECYCLE_OPEN {
            return Err(Stale);
        }
        if let Some(tok) = expected_token
            && self.fsmonitor.fsmonitor_query_v2(tok).0 != tok
        {
            return Err(Stale);
        }
        self.lifecycle.store(LIFECYCLE_FREEZING, Release);
        Ok(())
    }

    /// Roll back [`Self::freeze_for_detach`] when an OS detach fails.
    pub fn unfreeze_detach(&self) {
        let _ = self.lifecycle.compare_exchange(LIFECYCLE_FREEZING, LIFECYCLE_OPEN, AcqRel, Acquire);
    }

    /// Permanently close this VFS after confirmed OS detach, draining readers and syncing the journal.
    pub fn mark_closed_and_unmount(&self) {
        let _eg = self.epoch_w();
        self.lifecycle.store(LIFECYCLE_CLOSED, Release);
        self.unmount();
    }

    /// Dynamically update the VFS-level [`WritePolicy`] for this line, for tests.
    #[cfg(test)]
    pub(crate) fn set_write_policy(&self, policy: WritePolicy) {
        let active = !policy.is_unrestricted();
        let compiled = policy.compile();
        *self.write_policy.write().unwrap() = compiled;
        self.has_write_policy.store(active, Release);
    }

    /// Attach or swap the shared [`OverlapRegistry`] (used by [`ProjectVfs`]).
    pub fn attach_overlap_registry(&self, registry: Arc<OverlapRegistry>) {
        *self.overlap_registry.write().unwrap() = Some(registry);
    }

    pub(crate) fn set_line_name(&self, new_name: String) {
        *self.line_name.write().unwrap() = new_name;
    }

    /// Return the host path of the active upper file backing `ino` and the size recorded for it.
    pub fn upper_file_for_ino(&self, ino: u64) -> Option<(PathBuf, u64)> {
        self.ensure_open().ok()?;
        let node = self.slab.get(ino)?;
        let rel = node.lock_state().upper_rel_path.clone()?;
        Some((self.epochs_r().resolve_upper_path(&rel), node.get_size()))
    }

    /// Check whether `ino` is attached all the way to root (full ancestor walk).
    pub fn is_attached(&self, ino: u64) -> bool {
        self.slab.is_attached(ino)
    }

    /// Inode of the directory that holds `ino`, or `None` if detached. Root is its own parent.
    pub fn parent_of(&self, ino: u64) -> Option<u64> {
        self.slab.parent_of(ino)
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
        validate_name("entry", name)?;
        let _eg = self.read_epoch();
        self.ensure_open()?;
        Ok(self.attr(&*self.resolve_child(parent, name, true)?))
    }

    /// 2. `getattr`: return attributes of `ino` using lock-free per-inode atomics.
    pub fn getattr(&self, ino: u64) -> VfsResult<FileAttr> {
        let _eg = self.read_epoch();
        Ok(self.attr(&*self.open_node(ino)?))
    }

    /// Conservatively mark `ino` dirty and track active writable opens so shared writable mappings
    /// cannot escape sparse `O(dirty)` status even across base switches until released.
    pub fn mark_ino_dirty_for_open(&self, ino: u64) {
        let _eg = self.read_epoch();
        self.add_open_writer(ino);
    }

    /// Release one active writable open descriptor tracked by [`Self::mark_ino_dirty_for_open`].
    /// The path is recorded again: a write through a mapping just before the close may reach the
    /// volume only later, so Git must look at the file once more.
    pub fn release_writable_open(&self, ino: u64) {
        let _eg = self.read_epoch();
        self.remove_open_writer(ino);
    }

    /// Set whether an FSKit item holds `ino` open for writing. FSKit reports the open modes per
    /// item, not per descriptor, so this is idempotent: only a change of state counts as one
    /// writable open. Transitions are serialized, so a concurrent open and close keep the count
    /// right. Opening for writing obeys the line's write policy, as a write would.
    pub fn set_open_for_write(&self, ino: u64, open: bool) -> VfsResult<()> {
        let _eg = self.read_epoch();
        let mut held = self.fskit_writers.lock().unwrap();
        if open {
            let node = self.node(ino)?;
            match node.kind {
                Regular => {}
                Directory => return Err(IsDir),
                _ => return Err(InvalidInput("not a regular file".into())),
            }
            if self.has_write_policy.load(Acquire) {
                self.check_inode_write_allowed(self.slab.path_of(ino).as_deref())?;
            } else {
                self.ensure_writable()?;
            }
            if held.insert(ino) {
                self.add_open_writer(ino);
            }
        } else if held.remove(&ino) {
            self.remove_open_writer(ino);
        }
        Ok(())
    }

    /// Callers hold `epoch_lock`.
    fn add_open_writer(&self, ino: u64) {
        let Some(node) = self.slab.get(ino) else { return };
        {
            let mut w = self.writers_l();
            *w.entry(ino).or_default() += 1;
            node.writable_opens.fetch_add(1, AcqRel);
        }
        self.mark_open_path_dirty(&node);
    }

    /// Callers hold `epoch_lock`.
    fn remove_open_writer(&self, ino: u64) {
        let node = self.slab.get(ino);
        // Publish the close before retiring the writer. Readers sample writers first, so
        // they see either the open file or the change recorded here, even across a close.
        if let Some(node) = &node {
            self.mark_open_path_dirty(node);
        }
        let mut w = self.writers_l();
        if let Some(n) = w.get_mut(&ino) {
            *n -= 1;
            if *n == 0 {
                w.remove(&ino);
            }
        }
        if let Some(node) = node {
            let _ = node.writable_opens.try_update(AcqRel, Acquire, |n| Some(n.saturating_sub(1)));
        }
    }

    fn mark_open_path_dirty(&self, node: &Inode) {
        if !is_managed(node)
            && let Some(p) = self.slab.path_of(node.ino)
        {
            self.mark_dirty_path(&p);
        }
    }

    /// The paths of files open for writing now.
    fn open_writer_paths(&self) -> Vec<String> {
        let inos: Vec<_> = self.writers_l().keys().copied().collect();
        inos.into_iter()
            .filter_map(|ino| {
                let node = self.slab.get(ino)?;
                if is_managed(&node) {
                    return None;
                }
                self.slab.path_of(ino)
            })
            .collect()
    }

    /// Add the paths of files open for writing to a change answer that does not already say `/`.
    fn with_open_writers(mut paths: Vec<String>, open: Vec<String>) -> Vec<String> {
        if open.is_empty() || paths.first().is_some_and(|p| p == "/") {
            return paths;
        }
        paths.extend(open);
        paths.sort();
        paths.dedup();
        paths
    }

    /// 3. `setattr`: update mode, size (`truncate`), and/or `mtime`.
    ///
    /// - `truncate(0)` creates an empty upper file directly WITHOUT copying up the lower blob!
    /// - `chmod` updates logical virtual mode WITHOUT calling host `fchmod` on read-only lower
    ///   objects or host upper files (avoiding both lower corruption and `0444`/`0555` `EACCES`).
    pub fn setattr(&self, ino: u64, attr: SetAttr) -> VfsResult<FileAttr> {
        let _eg = self.read_epoch();
        let _ns = self.ns_r();
        let node = self.node(ino)?;
        let _wg = node.write_lock.lock().unwrap();
        let path_opt = self.slab.path_of(ino);
        self.check_inode_write_allowed(path_opt.as_deref())?;
        // Before the host truncate: a change that fails partway still changed the inode.
        if attr.mode.is_some() || attr.size.is_some() || attr.mtime.is_some() || attr.atime.is_some() {
            node.touch();
        }

        // Mode change (logical only — journal before updating live state).
        if let Some(new_mode) = attr.mode {
            let perm = new_mode & 0o7777;
            if let Some(ref p) = path_opt {
                self.append_journal(&Chmod { path: p.clone(), mode: perm })?;
            }
            node.mode.store(perm, Release);
            if let Some(ref p) = path_opt
                && !is_managed(&node)
            {
                self.mark_dirty_path(p);
            }
        }

        // Size change / truncate
        if let Some(new_size) = attr.size {
            require_regular(&node, "truncate")?;
            if let Some(ref p) = path_opt {
                self.record_dirty_local(p);
            }
            let (mtime_s, mtime_ns) = self.now();
            self.truncate_file(&node, new_size, |upper_file, epoch| {
                if let Some(ref p) = path_opt {
                    self.append_journal(&Truncate {
                        path: p.clone(),
                        upper_file,
                        epoch,
                        size: new_size,
                        mtime: mtime_s,
                        mtime_nsec: mtime_ns,
                    })?;
                }
                node.size.store(new_size, Release);
                node.set_mtime((mtime_s, mtime_ns));
                Ok(())
            })?;
            // Completion notification after visible truncation so fsmonitor tokens never certify pre-truncate bytes.
            if let Some(ref p) = path_opt {
                self.mark_dirty_path(p);
            }
        }

        // Explicit mtime change (journal before updating live state; hold dir state lock for dirs
        // so directory mtime publication orders strictly with create/detach `entries_changed`).
        if let Some(new_mtime) = attr.mtime {
            let nsec = attr.mtime_nsec.unwrap_or(0);
            let is_managed = {
                let st = node.lock_state();
                if let Some(ref p) = path_opt {
                    self.append_journal(&SetMtime { path: p.clone(), mtime: new_mtime, mtime_nsec: nsec, snapped: false })?;
                }
                node.set_mtime((new_mtime, nsec));
                node.set_explicit_mtime(true);
                node.set_snapped(false);
                st.is_managed_link
            };
            if let Some(ref p) = path_opt
                && !is_managed
            {
                self.fsmonitor.record_change(p);
            }
        }

        Ok(self.attr(&node))
    }

    fn get_dir(&self, ino: u64) -> VfsResult<Arc<Inode>> {
        let node = self.node(ino)?;
        (node.kind == Directory).then_some(node).ok_or(NotDir)
    }

    fn readdir_page(&self, dir_ino: u64, cookie: u64, max_entries: usize) -> VfsResult<ReaddirPage> {
        self.ensure_open()?;
        let dir_node = self.get_dir(dir_ino)?;
        // Read the key before listing: a change during the build keys a newer listing, never an older one.
        let version = dir_node.lock_state().dir.as_ref().map_or(0, |d| d.version);
        let key = (dir_ino, dir_node.generation.load(Acquire), version);
        self.readdir_cache.page(key, cookie, max_entries, || self.list_dir(dir_ino, &dir_node))
    }

    /// 4b. `readdir_with_attrs`: like `readdir`, holding the namespace read lock across listing and
    /// attribute collection so a concurrent unlink/create cannot reuse an inode slot in between.
    pub fn readdir_with_attrs(
        &self,
        dir_ino: u64,
        cookie: u64,
        max_entries: usize,
    ) -> VfsResult<(ReaddirPage, Vec<Option<FileAttr>>)> {
        let _eg = self.read_epoch();
        let _ns = self.ns_r();
        let page = self.readdir_page(dir_ino, cookie, max_entries)?;
        let attrs = page
            .entries
            .iter()
            .map(|entry| {
                self.slab
                    .get(entry.ino)
                    .filter(|n| n.parent_ino.load(Acquire) == dir_ino && n.kind == entry.kind)
                    .map(|n| self.attr(&n))
            })
            .collect();
        Ok((page, attrs))
    }

    /// 4. `readdir`: up to `max_entries` (0 = all) entries after `cookie` (see `readdir.rs`).
    ///
    /// An entry that stays in the directory during a multi-page enumeration is returned once.
    pub fn readdir(&self, dir_ino: u64, cookie: u64, max_entries: usize) -> VfsResult<ReaddirPage> {
        let _eg = self.read_epoch();
        self.readdir_page(dir_ino, cookie, max_entries)
    }

    /// Every entry of directory `dir_ino` now: upper children merged with the lower trees.
    fn list_dir(&self, dir_ino: u64, dir_node: &Inode) -> VfsResult<Vec<DirEntry>> {
        // Gather lower bindings and whiteouts without holding dir mutex across disk/network I/O.
        let (lower_dirs, opaque, whiteouts, existing_names) = {
            let st = dir_node.lock_state();
            let dir = st.dir_ref()?;
            (
                lower_dirs_of(&st.lower_ref),
                dir.opaque,
                dir.whiteouts.clone(),
                dir.children.keys().cloned().collect::<HashSet<_>>(),
            )
        };

        // Load lower trees OUTSIDE directory mutex.
        if !opaque && !lower_dirs.is_empty() {
            let mut missing_names = HashSet::new();
            let mut missing_git_oids = vec![];
            for binding in &lower_dirs {
                let tree = self.tree_cache.get_tree(&self.pool, &binding.tree_ref)?;
                let is_git = matches!(binding.tree_ref, Git(_));
                for (n, entry) in &tree.entries {
                    if whiteouts.contains(n) || existing_names.contains(n) || !missing_names.insert(n.clone()) {
                        continue;
                    }
                    if is_git
                        && entry.size == 0
                        && entry.kind != EntryKind::Dir
                        && let Some(oid) = entry.git_oid
                    {
                        missing_git_oids.push(oid);
                    }
                }
            }
            self.tree_cache.warm_git_blob_sizes(&self.pool, &missing_git_oids);
            // Lazily materialize missing lower entries for this directory only (nlookup = 0).
            for name in missing_names {
                self.find_child(dir_ino, &name)?;
            }
        }

        // Collect the live children; `ReaddirCache` orders them by cookie.
        let child_pairs = dir_node.lock_state().dir_ref()?.child_pairs();
        Ok(child_pairs
            .into_iter()
            .filter_map(|(name, cino)| self.slab.get(cino).map(|c| DirEntry { ino: c.ino, kind: c.kind, name, cookie: 0 }))
            .collect())
    }

    /// Writable opens of `ino`, for tests.
    #[cfg(test)]
    pub(crate) fn slab_inode_writable_opens(&self, ino: u64) -> u32 {
        self.slab.get(ino).map_or(0, |n| n.writers())
    }

    /// The recorded dirty set without the files open for writing, for tests.
    #[cfg(test)]
    pub(crate) fn dirty_paths_raw(&self) -> HashSet<String> {
        self.dirty_r().clone()
    }

    /// Isolate the open-writer set from recorded edits in tests.
    #[cfg(test)]
    pub(crate) fn clear_recorded_dirty_paths(&self) {
        self.dirty_w().clear();
    }

    /// Items with stored attributes, for tests that check nothing leaks.
    #[cfg(test)]
    pub(crate) fn xattr_items(&self) -> usize {
        self.xattrs_l().len()
    }

    fn xattr_key(&self, ino: u64) -> VfsResult<(u64, u64)> {
        let node = self.open_node(ino)?;
        Ok((ino, node.generation.load(Acquire)))
    }

    /// The value of extended attribute `name` of `ino`.
    pub fn getxattr(&self, ino: u64, name: &str) -> VfsResult<Vec<u8>> {
        let _eg = self.read_epoch();
        let key = self.xattr_key(ino)?;
        self.xattrs_l().get(&key).and_then(|m| m.get(name)).cloned().ok_or(NoXattr)
    }

    /// The names of the extended attributes of `ino`, sorted.
    pub fn listxattr(&self, ino: u64) -> VfsResult<Vec<String>> {
        let _eg = self.read_epoch();
        let key = self.xattr_key(ino)?;
        Ok(self.xattrs_l().get(&key).map(|m| m.keys().cloned().collect()).unwrap_or_default())
    }

    /// Set (`value = Some`) or remove (`XattrPolicy::Delete`) extended attribute `name` of `ino`.
    ///
    /// Extended attributes are file metadata, not content: they are not committed, not journaled,
    /// and do not mark the file dirty. They live in memory for the life of the mount. Without
    /// them macOS stores attributes such as `com.apple.provenance` in AppleDouble `._name` files
    /// inside the line, which would show up as new source files.
    pub fn setxattr(&self, ino: u64, name: &str, value: Option<&[u8]>, policy: XattrPolicy) -> VfsResult<()> {
        let _eg = self.read_epoch();
        self.ensure_writable()?;
        if name.is_empty() || name.len() > XATTR_MAX_NAME_LEN {
            return Err(InvalidInput(format!("xattr name length {}", name.len())));
        }
        // Names are listed NUL-separated, so a NUL inside a name would split it.
        if name.as_bytes().contains(&0) {
            return Err(InvalidInput("xattr name contains NUL".into()));
        }
        self.check_inode_write_allowed(self.slab.path_of(ino).as_deref())?;
        let key = self.xattr_key(ino)?;
        let mut all = self.xattrs_l();
        let exists = all.get(&key).is_some_and(|m| m.contains_key(name));
        match (policy, exists) {
            (XattrPolicy::Create, true) => return Err(AlreadyExists),
            (Replace | Delete, false) => return Err(NoXattr),
            _ => {}
        }
        if policy == Delete {
            if let Some(m) = all.get_mut(&key) {
                m.remove(name);
                if m.is_empty() {
                    all.remove(&key);
                }
            }
            return Ok(());
        }
        let value = value.ok_or_else(|| InvalidInput("xattr value missing".into()))?;
        if value.len() > XATTR_MAX_VALUE_LEN {
            return Err(InvalidInput(format!("xattr value of {} bytes exceeds {XATTR_MAX_VALUE_LEN}", value.len())));
        }
        let used: usize =
            all.get(&key).map_or(0, |m| m.iter().filter(|(k, _)| k.as_str() != name).map(|(k, v)| k.len() + v.len()).sum());
        if used + name.len() + value.len() > XATTR_MAX_PER_INODE {
            return Err(InvalidInput(format!("xattrs of one item exceed {XATTR_MAX_PER_INODE} bytes")));
        }
        all.entry(key).or_default().insert(name.to_owned(), value.to_vec());
        Ok(())
    }

    /// 5. `read`: read up to `size` bytes at `offset` from regular file `ino`.
    ///
    /// Executes zero-lock on `InodeSlab` and never holds per-inode mutex across disk I/O.
    pub fn read(&self, ino: u64, offset: u64, size: u32) -> VfsResult<Vec<u8>> {
        let cap = size as usize;
        let mut buf = Vec::with_capacity(cap);
        let (n, _) = self.read_into(ino, offset, &mut buf.spare_capacity_mut()[..cap])?;
        // SAFETY: `read_into` initialized the first `n` bytes of `buf`'s spare capacity.
        unsafe {
            buf.set_len(n);
        }
        Ok(buf)
    }

    /// 5b. `read_into`: zero-copy read directly into possibly uninitialized `dst`, returning `(bytes_read, FileAttr)`.
    pub fn read_into(&self, ino: u64, offset: u64, dst: &mut [mem::MaybeUninit<u8>]) -> VfsResult<(usize, FileAttr)> {
        let _eg = self.read_epoch();
        let node = self.open_node(ino)?;
        require_regular(&node, "read")?;
        if dst.is_empty() {
            return Ok((0, self.attr(&node)));
        }

        // Fast path: upper file served via bounded LRU FdCache (pread outside locks).
        if node.is_upper() {
            let file_size = node.get_size();
            let want = dst.len().min(file_size.saturating_sub(offset) as usize);
            if want == 0 {
                return Ok((0, self.attr(&node)));
            }
            let read_gen = self.fd_cache.inval_gen();
            let upper_abs = {
                let st = node.lock_state();
                let rel = st.upper_rel_path.as_deref().ok_or_else(|| Io("upper inode missing backing path".into()))?;
                self.epochs_r().resolve_upper_path(rel)
            };
            let file = self.fd_cache.get_or_open_read_checked(ino, &upper_abs, read_gen)?;
            let n = pread_into(&file, offset, &mut dst[..want])?;
            return Ok((n, self.attr(&node)));
        }

        // Lower read-only blob path (hits process-wide LRU ChunkCache on repeated reads).
        let lower_ref = node.lock_state().lower_ref.clone();
        if let Some(GitBlob(cur_oid)) = &lower_ref {
            let parent_ino = node.parent_ino.load(Acquire);
            if let Some(parent) = self.slab.get(parent_ino)
                && !parent.siblings_prefetched.load(Relaxed)
                && !parent.siblings_prefetched.swap(true, AcqRel)
            {
                let child_inos: Vec<_> = parent
                    .state
                    .lock()
                    .unwrap()
                    .dir
                    .as_ref()
                    .map(|d| d.children.values().copied().take(64).collect())
                    .unwrap_or_default();
                let sibling_oids: Vec<_> = child_inos
                    .into_iter()
                    .filter_map(|cino| {
                        let c = self.slab.get(cino)?;
                        if c.kind != Regular || c.in_upper.load(Relaxed) || c.size.load(Relaxed) > 128 * 1024 {
                            return None;
                        }
                        match c.lock_state().lower_ref {
                            Some(GitBlob(oid)) if oid != *cur_oid => Some(oid),
                            _ => None,
                        }
                    })
                    .collect();
                if !sibling_oids.is_empty() {
                    self.tree_cache.prefetch_local_git_blobs(&self.pool, sibling_oids);
                }
            }
        }
        let bytes = self.read_lower_blob(lower_ref.as_ref())?;
        let verified_len = bytes.len() as u64;
        if node.get_size() != verified_len && !node.is_upper() {
            let _st = node.lock_state();
            if !node.is_upper() {
                node.size.store(verified_len, Release);
            }
        }
        let attr = self.attr(&node);
        let Ok(start) = usize::try_from(offset) else {
            return Ok((0, attr));
        };
        if start >= bytes.len() {
            return Ok((0, attr));
        }
        let n = dst.len().min(bytes.len() - start);
        // SAFETY: `bytes[start..start + n]` is valid for `n` initialized bytes and non-overlapping with `dst`.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr().add(start), dst.as_mut_ptr().cast(), n);
        }
        Ok((n, attr))
    }

    /// 6. `write`: copy-up on demand (or CoW-clone from frozen epoch) and `pwrite` at `offset`.
    ///
    /// Executes per-inode locking only (parallel writes to different files never contend!).
    pub fn write(&self, ino: u64, offset: u64, data: &[u8]) -> VfsResult<usize> {
        self.write_with_attr(ino, offset, data).map(|(n, _)| n)
    }

    /// Check open lifecycle and write policy for Linux FUSE `open()`.
    pub fn check_open(&self, ino: u64, writable: bool) -> VfsResult<()> {
        let _eg = self.read_epoch();
        if !writable {
            let _ = self.open_node(ino)?;
            return Ok(());
        }
        let _ns = self.ns_r();
        let node = self.node(ino)?;
        if node.kind == Directory {
            return Err(IsDir);
        }
        let rel_path = self.slab.path_of(ino);
        self.check_inode_write_allowed(rel_path.as_deref())
    }

    /// 6b. `write_with_attr`: like `write`, returning the updated `FileAttr` in the same call.
    pub fn write_with_attr(&self, ino: u64, offset: u64, data: &[u8]) -> VfsResult<(usize, FileAttr)> {
        let _eg = self.read_epoch();
        let _ns = self.ns_r();
        let node = self.node(ino)?;
        require_regular(&node, "write to")?;
        let rel_path = self.slab.path_of(ino);
        self.check_inode_write_allowed(rel_path.as_deref())?;
        if data.is_empty() {
            return Ok((0, self.attr(&node)));
        }

        let _wg = node.write_lock.lock().unwrap();
        let (upper_rel, upper_epoch, upper_abs) = self.ensure_writable_upper(&node)?;
        let file = self.fd_cache.get_or_open_write(ino, &upper_abs)?;
        let old_size = node.get_size();
        if offset > old_size {
            trim_unrecorded(&file, old_size)?;
        }
        // Record locally in `dirty_paths` before writing so a partial/failed write is tracked
        // without firing fsmonitor or OverlapRegistry before bytes are visible.
        if let Some(rel) = &rel_path {
            self.record_dirty_local(rel);
        }
        node.touch();
        let written = pwrite(&file, offset, data)?;

        let end_pos = offset.saturating_add(written as u64);
        let new_size = old_size.max(end_pos);
        let (mtime_s, mtime_ns) = self.now();
        let mode = node.get_mode();

        // Journal BEFORE publishing new_size/mtime so concurrent readers stay clamped to old_size
        // if journal append fails.
        if let Some(rel) = &rel_path
            && let Err(e) = self.append_journal(&JWrite {
                path: rel.clone(),
                upper_file: upper_rel,
                epoch: upper_epoch,
                size: new_size,
                mtime: mtime_s,
                mode,
                mtime_nsec: mtime_ns,
            })
        {
            if new_size > old_size {
                let _ = file.set_len(old_size);
            }
            // Even on failed append, an in-place overwrite modified visible bytes; bump fsmonitor.
            if written > 0 && offset < old_size {
                self.fsmonitor.record_change(rel);
            }
            return Err(e);
        }
        node.size.store(new_size, Release);
        node.set_mtime((mtime_s, mtime_ns));
        node.ctime_ns.store(time_ns((mtime_s, mtime_ns)), Release);
        // Completion notification after bytes and metadata are visible (advances fsmonitor token).
        if let Some(rel) = &rel_path {
            self.mark_dirty_path(rel);
        }
        Ok((written, self.attr(&node)))
    }

    /// Create `name` in `parent`. As in `detach_child`, the parent lock orders the record of each
    /// entry with the time it gives the parent, and a failed record changes nothing.
    fn create_child_entry(
        &self,
        parent: u64,
        name: &str,
        is_dir: bool,
        init: impl FnOnce()
            -> VfsResult<(InodeInit, Option<(PathBuf, Option<File>)>, Box<dyn FnOnce(String, (i64, u32)) -> JournalOp>)>,
    ) -> VfsResult<(FileAttr, FileAttr)> {
        validate_name("entry", name)?;
        let _eg = self.read_epoch();
        let _ns = self.ns_w();
        let parent_node = self.get_dir(parent)?;
        self.check_child_write_allowed(parent, name, is_dir)?;
        if self.find_child(parent, name)?.is_some() {
            return Err(AlreadyExists);
        }
        let rel_path = self.slab.path_of(parent).map(|p| join_rel(&p, name));
        let (inode_init, cleanup_file, make_op) = init()?;
        let child = self.slab.alloc(inode_init);
        let added = (|| {
            let mut pst = parent_node.lock_state();
            let dir = pst.dir_mut()?;
            if dir.children.contains_key(name) {
                return Err(AlreadyExists);
            }
            let changed = self.now();
            // Only a recorded entry is a change: a failed record leaves the dirty set and monitor as they were.
            if let Some(path) = rel_path {
                self.append_journal(&make_op(path.clone(), changed))?;
                self.mark_dirty_path(&path);
            }
            child.set_mtime(changed);
            child.ctime_ns.store(time_ns(changed), Release);
            dir.whiteouts.remove(name);
            dir.children.insert(name.to_string(), child.ino);
            bump_dir(dir);
            parent_node.entries_changed(changed);
            Ok(())
        })();
        if let Err(e) = added {
            if let Some((p, open_file)) = cleanup_file {
                drop(open_file);
                let _ = remove_file(p);
            }
            self.slab.free(child.ino);
            return Err(e);
        }
        if let Some((_, Some(file))) = cleanup_file {
            self.fd_cache.seed_write_fd(child.ino, Arc::new(file));
        }
        Ok((self.attr(&child), self.attr(&parent_node)))
    }

    /// 7. `create`: create a new regular file in `parent` (`nlookup = 1`).
    pub fn create(&self, parent: u64, name: &str, mode: u32) -> VfsResult<FileAttr> {
        self.create_with_parent(parent, name, mode).map(|(c, _)| c)
    }

    pub fn create_with_parent(&self, parent: u64, name: &str, mode: u32) -> VfsResult<(FileAttr, FileAttr)> {
        let perm = mode_or(mode, 0o644);
        self.create_child_entry(parent, name, false, || {
            let (epoch, upper_rel, upper_abs) = self.epochs_r().alloc_upper_rel_path()?;
            #[cfg(unix)]
            let file = {
                use std::os::unix::fs::OpenOptionsExt;
                match OpenOptions::new().create_new(true).read(true).write(true).mode(0o600).open(&upper_abs) {
                    Ok(f) => f,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        ensure_owner_rw_file(&upper_abs)?;
                        OpenOptions::new().create(true).read(true).write(true).truncate(true).open(&upper_abs)?
                    }
                    Err(e) => return Err(e.into()),
                }
            };
            #[cfg(not(unix))]
            let file = OpenOptions::new().create(true).read(true).write(true).truncate(true).open(&upper_abs)?;
            let init = InodeInit {
                initial_nlookup: 1,
                ..upper_file_init(parent, name.to_string(), upper_rel.clone(), epoch, 0, perm, (0, 0))
            };
            Ok((
                init,
                Some((upper_abs, Some(file))),
                Box::new(move |path, (mtime, mtime_nsec)| Create {
                    path,
                    upper_file: upper_rel,
                    epoch,
                    mode: perm,
                    mtime,
                    mtime_nsec,
                }),
            ))
        })
    }

    /// 8. `mkdir`: create a new directory in `parent` (`nlookup = 1`).
    ///
    /// Invariant A: `mkdir` always creates an empty, opaque upper directory.
    pub fn mkdir(&self, parent: u64, name: &str, mode: u32) -> VfsResult<FileAttr> {
        self.mkdir_with_parent(parent, name, mode).map(|(c, _)| c)
    }

    pub fn mkdir_with_parent(&self, parent: u64, name: &str, mode: u32) -> VfsResult<(FileAttr, FileAttr)> {
        let perm = mode_or(mode, DEFAULT_DIR_MODE);
        self.create_child_entry(parent, name, true, || {
            let init = InodeInit {
                in_upper: true,
                initial_nlookup: 1,
                opaque: true,
                ..inode_init(Directory, parent, name.to_string(), perm, 0)
            };
            Ok((
                init,
                None,
                Box::new(move |path, (mtime, mtime_nsec)| Mkdir {
                    path,
                    mode: perm,
                    mtime,
                    opaque: true,
                    mtime_nsec,
                    clean: false,
                }),
            ))
        })
    }

    fn detach_inode(&self, node: &Arc<Inode>, parent: u64) {
        {
            let mut st = node.lock_state();
            st.attached = false;
            st.detached_parent_ino = parent;
        }
        node.parent_ino.store(0, Release);
        if node.kind != Directory {
            node.nlink.store(0, Release);
        }
        node.touch();
        if node.lookup_count() == 0 {
            self.reclaim_inode(node);
        }
    }

    /// Remove `name` from `parent` after recording it, so a failed record changes nothing.
    fn detach_child(&self, parent: u64, name: &str, expect_dir: bool) -> VfsResult<(FileAttr, FileAttr)> {
        validate_name("entry", name)?;
        let _eg = self.read_epoch();
        let _ns = self.ns_w();
        let parent_node = self.get_dir(parent)?;
        self.check_child_write_allowed(parent, name, false)?;
        let child = self.resolve_child(parent, name, false)?;
        if expect_dir {
            if child.kind != Directory {
                return Err(NotDir);
            }
            if !self.is_dir_empty(&child)? {
                return Err(NotEmpty);
            }
        } else if child.kind == Directory {
            return Err(IsDir);
        }
        let mut child_attr = self.attr(&child);
        let rel_path = self.slab.path_of(child.ino);
        let is_managed = !expect_dir && is_managed(&child);
        let shadows_lower = self.has_lower_entry(&parent_node, name)?;
        // A managed link is no content: only the lower entry it uncovers or hides is a change.
        let dirty = !is_managed || shadows_lower;
        // The parent lock orders the records of its entries as their times: replay sets the same.
        {
            let mut pst = parent_node.lock_state();
            let changed = self.now();
            let dir = pst.dir_mut()?;
            if dir.children.get(name).copied() != Some(child.ino) {
                return Err(NotFound);
            }
            if let Some(path) = rel_path.clone() {
                let mtime_ns = time_ns(changed);
                self.append_journal(&if is_managed {
                    RemoveManagedLink { path: path.clone(), mtime_ns, whiteout: shadows_lower }
                } else if expect_dir {
                    Rmdir { path: path.clone(), mtime_ns }
                } else {
                    Unlink { path: path.clone(), mtime_ns }
                })?;
                if dirty {
                    self.mark_dirty_path(&path);
                }
            }
            dir.children.remove(name);
            if shadows_lower {
                dir.whiteouts.insert(name.to_string());
            }
            bump_dir(dir);
            parent_node.entries_changed(changed);
        }
        if !is_managed && let Some(p) = &rel_path {
            self.record_retired_symlink(p, &child);
        }
        self.detach_inode(&child, parent);
        if is_managed && let Some(p) = &rel_path {
            self.forget_managed_link(p);
        }
        if !dirty {
            self.fsmonitor.bump_clock();
        }
        child_attr.nlink = 0;
        Ok((child_attr, self.attr(&parent_node)))
    }

    /// 9. `unlink`: detach a non-directory entry from `parent`.
    pub fn unlink(&self, parent: u64, name: &str) -> VfsResult<()> {
        self.detach_child(parent, name, false).map(|_| ())
    }

    pub fn unlink_with_attrs(&self, parent: u64, name: &str) -> VfsResult<(FileAttr, FileAttr)> {
        self.detach_child(parent, name, false)
    }

    /// 10. `rmdir`: remove an empty directory (checking BOTH upper children and unmasked lower entries).
    pub fn rmdir(&self, parent: u64, name: &str) -> VfsResult<()> {
        self.detach_child(parent, name, true).map(|_| ())
    }

    pub fn rmdir_with_attrs(&self, parent: u64, name: &str) -> VfsResult<(FileAttr, FileAttr)> {
        self.detach_child(parent, name, true)
    }

    /// 11. `rename`: move/replace an entry atomically (supporting case-only renames even on macOS APFS!).
    pub fn rename(&self, old_parent: u64, old_name: &str, new_parent: u64, new_name: &str) -> VfsResult<()> {
        self.rename_with_flags(old_parent, old_name, new_parent, new_name, false)
    }

    /// Atomic rename with optional `noreplace` (`RENAME_NOREPLACE`) checked under `namespace_lock`.
    pub fn rename_with_flags(
        &self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
        noreplace: bool,
    ) -> VfsResult<()> {
        validate_name("entry", old_name)?;
        validate_name("entry", new_name)?;

        let _eg = self.read_epoch();
        let _ns = self.ns_w();
        let old_pnode = self.node(old_parent)?;
        let new_pnode = self.node(new_parent)?;
        if old_pnode.kind != Directory || new_pnode.kind != Directory {
            return Err(NotDir);
        }
        self.check_child_write_allowed(old_parent, old_name, false)?;
        self.check_child_write_allowed(new_parent, new_name, false)?;

        if old_parent == new_parent && old_name == new_name {
            return if noreplace { Err(AlreadyExists) } else { Ok(()) };
        }

        let src = self.resolve_child(old_parent, old_name, false)?;
        if src.kind == Directory {
            if self.has_write_policy.load(Acquire) {
                let (old_p, new_p) =
                    (self.slab.path_of(old_parent).ok_or(ReadOnly)?, self.slab.path_of(new_parent).ok_or(ReadOnly)?);
                let (old_rel, new_rel) = (join_rel(&old_p, old_name), join_rel(&new_p, new_name));
                if !self.wp_r().is_dir_rename_allowed(&old_rel, &new_rel) {
                    return Err(ReadOnly);
                }
            }
            if self.slab.is_ancestor(src.ino, new_parent) {
                return Err(InvalidInput("cannot rename directory into its own descendant".into()));
            }
        }
        let dst_opt = self.find_child(new_parent, new_name)?;
        if let Some(ref dst) = dst_opt {
            if noreplace {
                return Err(AlreadyExists);
            }
            if dst.ino == src.ino {
                return Ok(());
            }
            match (src.kind == Directory, dst.kind == Directory) {
                (true, true) if !self.is_dir_empty(dst)? => return Err(NotEmpty),
                (true, false) => return Err(NotDir),
                (false, true) => return Err(IsDir),
                _ => {}
            }
        }
        let old_path = self.slab.path_of(src.ino);
        let new_path = self.slab.path_of(new_parent).map(|parent| join_rel(&parent, new_name));

        let src_shadows_lower = self.has_lower_entry(&old_pnode, old_name)?;
        let dst_had_lower = self.has_lower_entry(&new_pnode, new_name)?;
        let src_is_managed = is_managed(&src);
        let dst_is_managed = dst_opt.as_ref().is_some_and(|d| is_managed(d));
        let promoted_link = self.promoted_link_target(&src)?;

        // Lock parents in canonical inode order; revalidate and journal BEFORE mutating live state.
        let want_dst = dst_opt.as_ref().map(|d| d.ino);
        let mut changed = (0, 0);
        let mut commit_in_dirs = |old_dir: &mut DirState, new_dir: Option<&mut DirState>| -> VfsResult<()> {
            if old_dir.children.get(old_name).copied() != Some(src.ino) {
                return Err(NotFound);
            }
            let dst_cur = match new_dir.as_deref() {
                Some(d) => d.children.get(new_name).copied(),
                None => old_dir.children.get(new_name).copied(),
            };
            if dst_cur != want_dst {
                return Err(NotFound);
            }
            changed = self.now();
            if let (Some(from), Some(to)) = (&old_path, &new_path) {
                self.append_journal(&Rename { from: from.clone(), to: to.clone(), mtime_ns: time_ns(changed) })?;
            }
            old_dir.children.remove(old_name);
            if src_shadows_lower {
                old_dir.whiteouts.insert(old_name.to_string());
            }
            bump_dir(old_dir);
            let dst_dir = match new_dir {
                Some(d) => {
                    bump_dir(d);
                    d
                }
                None => old_dir,
            };
            dst_dir.whiteouts.remove(new_name);
            dst_dir.children.insert(new_name.to_string(), src.ino);
            Ok(())
        };
        if old_parent == new_parent {
            let mut pst = old_pnode.lock_state();
            commit_in_dirs(pst.dir_mut()?, None)?;
            old_pnode.entries_changed(changed);
        } else {
            let (mut old_st, mut new_st) = if old_parent < new_parent {
                (old_pnode.lock_state(), new_pnode.lock_state())
            } else {
                let n = new_pnode.lock_state();
                (old_pnode.lock_state(), n)
            };
            commit_in_dirs(old_st.dir_mut()?, Some(new_st.dir_mut()?))?;
            old_pnode.entries_changed(changed);
            new_pnode.entries_changed(changed);
        }

        self.finalize_renamed_inode(&src, new_parent, new_name, promoted_link, dst_had_lower);
        // FUSE `RENAME` returns no attributes; the kernel invalidates the moved inode's cached
        // `ctime` itself (`fuse_update_ctime`), so the next stat reads this one.
        src.touch();

        // Detach overwritten destination (respecting nlookup and dropping stale read FD!).
        if !src_is_managed && let Some(from) = &old_path {
            self.record_retired_symlink(from, &src);
        }
        if let Some(dst) = dst_opt {
            if !dst_is_managed && let Some(to) = &new_path {
                self.record_retired_symlink(to, &dst);
            }
            self.fd_cache.drop_read_fd(dst.ino);
            self.detach_inode(&dst, new_parent);
        }

        if let (Some(from), Some(to)) = (old_path, new_path) {
            self.move_managed_links(&from, &to, src.kind == Directory, src_is_managed, dst_is_managed);
            self.mark_dirty_path(&from);
            self.mark_dirty_path(&to);
        }
        Ok(())
    }

    /// 12. `symlink`: create a user symlink in `parent` (`nlookup = 1`).
    pub fn symlink(&self, parent: u64, name: &str, target: &str) -> VfsResult<FileAttr> {
        self.symlink_with_parent(parent, name, target).map(|(c, _)| c)
    }

    pub fn symlink_with_parent(&self, parent: u64, name: &str, target: &str) -> VfsResult<(FileAttr, FileAttr)> {
        if target.contains('\0') || target.len() > 4096 {
            return Err(InvalidInput("invalid symlink target".into()));
        }
        let target = target.to_string();
        self.create_child_entry(parent, name, false, || {
            let init =
                InodeInit { initial_nlookup: 1, ..sym_init(parent, name.to_string(), target.clone(), 0o777, (0, 0), false) };
            Ok((init, None, Box::new(move |path, (mtime, mtime_nsec)| JSym { path, target, mtime, mtime_nsec })))
        })
    }

    /// 13. `readlink`: read the target of symlink `ino`.
    pub fn readlink(&self, ino: u64) -> VfsResult<String> {
        let _eg = self.read_epoch();
        self.readlink_node(&self.open_node(ino)?)
    }

    fn readlink_node(&self, node: &Arc<Inode>) -> VfsResult<String> {
        if node.kind != Symlink {
            return Err(InvalidInput("not a symlink".into()));
        }
        let lower_ref = {
            let st = node.lock_state();
            if let Some(target) = &st.symlink_target {
                return Ok(target.clone());
            }
            st.lower_ref.clone()
        };
        self.lower_symlink_target(lower_ref)
    }

    fn lower_symlink_target(&self, lower_ref: Option<LowerRef>) -> VfsResult<String> {
        match lower_ref {
            Some(SymlinkInline(target)) => Ok(target),
            Some(SymlinkGit(oid)) => self.tree_cache.read_git_symlink(&self.pool, &oid),
            _ => Err(Io("symlink missing target".into())),
        }
    }

    /// The target a rename must store in `src`, when `src` is a symlink of the lower layers.
    fn promoted_link_target(&self, src: &Arc<Inode>) -> VfsResult<Option<String>> {
        if src.kind != Symlink || src.is_upper() {
            return Ok(None);
        }
        self.readlink_node(src).map(Some)
    }

    /// 14. `forget`: decrement kernel `nlookup` count on `ino`.
    ///
    /// Reclaims the inode and frees its backing upper file ONLY when `nlookup == 0`
    /// AND `!is_attached(ino)` (and the file's epoch is not frozen by a checkpoint).
    pub fn forget(&self, ino: u64, nlookup: u64) {
        let _eg = self.read_epoch();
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
                let mut st: libc::statvfs = unsafe { mem::zeroed() };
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
    /// Persisted in `ManagedLink` so it survives `save`, `goto`, `reset`,
    /// `switch_base`, `rollback`, compaction, and daemon restarts. Does NOT pollute
    /// `dirty_paths()` or `OverlapRegistry`.
    /// It excludes every other change, as [`Self::remove_managed_link`] does, so each record of a
    /// directory's entries comes in the order of their times.
    pub fn set_managed_link(&self, rel_path: &str, target: &str) -> VfsResult<FileAttr> {
        let rel_path = normalize_rel_path(rel_path)?;
        let _eg = self.epoch_w();
        self.ensure_writable()?;
        // Each mount installs its links again: the same link changes nothing.
        if self.managed_r().get(&rel_path).is_some_and(|t| t == target)
            && let Some(link) = self.resolve_path(&rel_path)
            && link.lock_state().symlink_target.as_deref() == Some(target)
        {
            return Ok(self.attr(&link));
        }
        // Recorded first, once the path can hold the link: a failed record changes nothing.
        match self.resolve_parent_dir(&rel_path, None) {
            Ok(_) | Err(NotFound) => {}
            Err(e) => return Err(e),
        }
        let changed = self.now();
        self.append_journal(&ManagedLink { path: rel_path.clone(), target: target.to_string(), mtime_ns: time_ns(changed) })?;
        self.install_managed_link_entry(rel_path.clone(), target.to_string());
        let attr = self.materialize_managed_link(&rel_path, target, Some(changed))?;
        self.fsmonitor.bump_clock();
        Ok(attr)
    }

    /// Record `rel_path -> target` with a fresh install ID and retire any descendant managed links
    /// beneath `rel_path/` (since `rel_path` is now a symlink, never a directory).
    fn install_managed_link_entry(&self, rel_path: String, target: String) {
        let id = self.next_link_id.fetch_add(1, Relaxed);
        let prefix = format!("{rel_path}/");
        let mut ml = self.managed_w();
        let mut ids = self.link_ids_w();
        for k in keys_under(&ml, &prefix) {
            ml.remove(&k);
            ids.remove(&k);
        }
        ml.insert(rel_path.clone(), target);
        ids.insert(rel_path, id);
    }

    fn forget_managed_link(&self, rel_path: &str) {
        self.managed_w().remove(rel_path);
        self.link_ids_w().remove(rel_path);
    }

    /// Remove a managed link. A lower entry it shadowed shows again, unlike after a POSIX unlink.
    /// A name that now holds anything else keeps it; only the registry forgets the link.
    #[cfg(test)]
    pub fn remove_managed_link(&self, rel_path: &str) -> VfsResult<()> {
        let rel_path = normalize_rel_path(rel_path)?;
        let _eg = self.epoch_w();
        self.ensure_writable()?;
        let link = self.resolve_path(&rel_path).filter(|node| is_managed(node));
        if link.is_none() && !self.managed_r().contains_key(&rel_path) {
            return Ok(());
        }
        let changed = self.now();
        // Recorded first: a failed record keeps the link, its registry entry and its parent's time.
        self.append_journal(&RemoveManagedLink {
            path: rel_path.clone(),
            mtime_ns: if link.is_some() { time_ns(changed) } else { 0 },
            whiteout: false,
        })?;
        self.forget_managed_link(&rel_path);
        if link.is_some() {
            let (parent, base) = self.resolve_parent_dir(&rel_path, None)?;
            self.detach_child_by_name(&parent, &base)?;
            parent.entries_changed(changed);
        }
        self.fsmonitor.bump_clock();
        Ok(())
    }

    pub fn managed_links(&self) -> BTreeMap<String, String> {
        self.managed_r().clone()
    }

    fn lower_root_trees(&self) -> BTreeMap<String, String> {
        self.layers
            .read()
            .unwrap()
            .iter()
            .map(|l| {
                (
                    l.name.clone(),
                    match &l.source {
                        GitTree { root_tree, .. } => root_tree.to_hex(),
                        LayrTree { root_tree } | EncryptedTree { root_tree, .. } => root_tree.to_hex(),
                    },
                )
            })
            .collect()
    }

    /// Atomically sample open state, lower root trees, and whether `rel_path` (or any ancestor
    /// prefix) is dirty on this VFS under `epoch_lock`, returning `None` if closed/freezing.
    pub fn who_else_snapshot(&self, rel_path: &str) -> Option<(BTreeMap<String, String>, bool)> {
        let _eg = self.read_epoch();
        if self.lifecycle.load(Acquire) != LIFECYCLE_OPEN {
            return None;
        }
        let dirty = {
            let open = self.open_writer_paths();
            let d = self.dirty_r();
            std::iter::successors(Some(rel_path.trim_matches('/')), |p| p.rsplit_once('/').map(|(parent, _)| parent))
                .any(|p| d.contains(p) || open.iter().any(|o| o == p))
        };
        Some((self.lower_root_trees(), dirty))
    }

    /// The root tree of each lower layer, by name, and every path that differs from them, read
    /// together: a base switch replaces both at once.
    pub fn dirty_against_lower(&self) -> (BTreeMap<String, String>, Vec<String>) {
        let _eg = self.read_epoch();
        (self.lower_root_trees(), self.dirty_paths())
    }

    /// Return the exact sorted list of dirty relative paths in `O(dirty)`.
    pub fn dirty_paths(&self) -> Vec<String> {
        let mut out = self.open_writer_paths();
        out.extend(self.dirty_r().iter().cloned());
        out.sort();
        out.dedup();
        out
    }

    /// Atomically sample sorted dirty paths under `epoch_lock`, returning `None` if freezing/closed.
    pub fn open_dirty_paths(&self) -> Option<Vec<String>> {
        let _eg = self.read_epoch();
        if self.lifecycle.load(Acquire) != LIFECYCLE_OPEN {
            return None;
        }
        Some(self.dirty_paths())
    }

    /// Native `git fsmonitor` query in `O(dirty)`.
    pub fn fsmonitor_since(&self, token: u64) -> (u64, Vec<String>) {
        let _eg = self.read_epoch();
        let open = self.open_writer_paths();
        let (now, paths) = self.fsmonitor.fsmonitor_since(token);
        (now, Self::with_open_writers(paths, open))
    }

    /// Native `git fsmonitor` v2 string-token query (`"layr:<gen>:<clock>"`) in `O(dirty)`.
    /// Files open for writing are always listed: a write through a shared mapping reaches the
    /// volume only when the kernel flushes it, so no change log entry marks it.
    pub fn fsmonitor_query_v2(&self, token: &str) -> (String, Vec<String>) {
        let _eg = self.read_epoch();
        let open = self.open_writer_paths();
        let (tok, paths) = self.fsmonitor.fsmonitor_query_v2(token);
        (tok, Self::with_open_writers(paths, open))
    }

    /// 1-ms checkpoint: freezes the active upper epoch read-only and opens a fresh empty
    /// writable epoch on top with zero file copies.
    pub fn checkpoint(&self, label: &str) -> VfsResult<u64> {
        let _eg = self.epoch_w();
        self.ensure_writable()?;
        let (ts, _) = wall_clock_now();
        let snapshot = self.capture_overlay_snapshot(label, ts);
        let frozen_epoch = {
            let ep = self.epochs_r();
            let (frozen, next) = ep.peek_checkpoint();
            ep.ensure_epoch_dir(next)?;
            frozen
        };
        // Journal before mutating live epoch state so a failed append never leaves an unreplayable epoch.
        self.append_journal(&EpochPush { epoch_id: frozen_epoch, label: label.to_string(), timestamp: ts })?;
        let pushed = self.epochs_w().push_checkpoint(snapshot)?;
        debug_assert_eq!(pushed, frozen_epoch);
        Ok(frozen_epoch)
    }

    /// 1-ms rollback: restores the exact line state captured at `epoch` (recovering even
    /// after `rm -rf` of lower or upper files!).
    pub fn rollback(&self, epoch: u64) -> VfsResult<()> {
        self.rollback_with_invalidations(epoch).map(drop)
    }

    /// 1-ms rollback returning all affected `(parent_ino, name, ino)` targets and bumping
    /// inode generations so kernel VFS adapters (e.g. Linux FUSE `Notifier`) can immediately
    /// purge cached dentries and pagecache.
    pub fn rollback_with_invalidations(&self, epoch: u64) -> VfsResult<Vec<InvalidationTarget>> {
        let _eg = self.epoch_w();
        self.ensure_writable()?;
        let (snap, new_active) = {
            let ep = self.epochs_r();
            let (snap, next) = ep.peek_rollback(epoch)?;
            ep.ensure_epoch_dir(next)?;
            (snap, next)
        };

        let mut extra_paths = self.dirty_r().clone();
        extra_paths.extend(snap.dirty_paths.iter().cloned());
        extra_paths.extend(snap.root_whiteouts.iter().cloned());
        extra_paths.extend(snap.entries.iter().map(|entry| entry.rel_path.clone()));
        let targets = self.collect_invalidation_targets(&extra_paths);

        // Journal and sync BEFORE discarding active backing files or mutating live state.
        self.append_journal(&EpochRollback { target_epoch: epoch, new_active_epoch: new_active })?;
        self.journal_l().sync()?;
        self.restore_overlay_snapshot(&snap, true)?;
        let live_epochs: HashSet<_> =
            self.slab.all_non_root_inodes().into_iter().filter_map(|n| n.lock_state().upper_epoch).collect();
        self.epochs_w().rollback(epoch, &live_epochs)?;
        debug_assert_eq!(self.epochs_r().active_epoch(), new_active);
        Ok(targets)
    }

    pub fn epochs(&self) -> Vec<EpochInfo> {
        self.epochs_r().list_epochs()
    }

    /// `< 1 ms` CoW fork of this live dirty line into `dst_state_dir` sharing the exact
    /// same process-wide `Arc<TreeCache>` and `ObjectPool`.
    pub fn fork_state(&self, dst_state_dir: impl AsRef<Path>, new_line_name: impl Into<String>) -> VfsResult<LineVfs> {
        let _eg = self.epoch_w();
        self.ensure_open()?;
        let dst_state_dir = dst_state_dir.as_ref().to_path_buf();
        ensure_owner_dir(&dst_state_dir)?;

        // Flush our journal so the fork's journal is completely up-to-date.
        self.journal_l().sync()?;

        // Clone epoch files CoW (`clonefile` / `FICLONE`) + snapshot metadata.
        let forked_epochs = self.epochs_r().clone_for_fork(&dst_state_dir)?;

        // Copy/reflink the journal file into dst_state_dir.
        let src_journal = self.state_dir.join("journal.bin");
        let dst_journal = dst_state_dir.join("journal.bin");
        if src_journal.is_file() {
            layr_objects::reflink_file(&src_journal, &dst_journal)?;
        }

        let (ts, _) = wall_clock_now();
        let snap = self.capture_overlay_snapshot("fork", ts);
        let managed = self.managed_r().clone();
        let (journal, _) = MetadataJournal::open_and_replay(&dst_journal)?;
        let layers = self.layers_r().clone();
        let cfg = LineConfig::new(
            new_line_name,
            dst_state_dir,
            self.pool.clone(),
            self.tree_cache.clone(),
            layers,
            self.baseline_mtime(),
        );
        let forked = Self::new_instance(cfg, forked_epochs, journal, self.wp_r().clone());

        forked.next_link_id.store(self.next_link_id.load(Acquire), Release);
        *forked.retired_l() = self.retired_l().clone();
        forked.restore_overlay_snapshot(&snap, false)?;
        // Managed targets belong to the parent. Durably clear inherited keys in the
        // copied journal without reinstalling them over the restored snapshot.
        for path in managed.keys() {
            forked.append_journal(&RemoveManagedLink { path: path.clone(), mtime_ns: 0, whiteout: false })?;
        }
        Ok(forked)
    }

    #[cfg(test)]
    pub(crate) fn switch_base(
        &self,
        new_layers: Vec<LayerSpec>,
        new_baseline_mtime: Option<i64>,
        reset_upper: bool,
    ) -> VfsResult<()> {
        self.switch_base_clearing_paths(new_layers, new_baseline_mtime, reset_upper, &[]).map(drop)
    }

    /// Switch the lower `LayerSpec` stack (used by `save`, `goto`, `rebase`, `reset`), optionally
    /// preserving uncommitted upper overlay entries while clearing only `clear_paths` (used by
    /// path-scoped & full `snap` on FUSE/FSKit lines). Always preserves all registered
    /// `ManagedLink`s (`.git`, `target/`). `reset_upper` bumps inode generations. Returns all
    /// affected `(parent_ino, name, ino)` targets for kernel cache invalidation.
    pub fn switch_base_clearing_paths(
        &self,
        new_layers: Vec<LayerSpec>,
        new_baseline_mtime: Option<i64>,
        reset_upper: bool,
        clear_paths: &[String],
    ) -> VfsResult<Vec<InvalidationTarget>> {
        let _eg = self.epoch_w();
        self.ensure_writable()?;
        let old_dirty = self.dirty_r().clone();
        let old_root_bindings = self.root_bindings();

        if reset_upper {
            if let Some(bm) = new_baseline_mtime {
                self.mtime_policy.set_baseline_mtime(bm);
            }
            let root_bindings = layers_to_root_bindings(&new_layers);
            let targets = self.collect_invalidation_targets(&old_dirty);
            *self.layers.write().unwrap() = new_layers;
            self.retired_l().clear();
            self.detach_all_non_root_inodes(true);
            {
                let root = self.slab.root();
                let mut rst = root.lock_state();
                rst.lower_ref = Some(Dirs(root_bindings));
                rst.dir = Some(DirState::default());
            }
            let obsolete = self.epochs_w().reset_all()?;
            self.dirty_w().clear();
            self.reapply_managed_links()?;
            self.fsmonitor.record_reset(old_dirty);
            self.compact_journal_locked()?;
            for p in obsolete {
                if p.is_dir() {
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = remove_file(&p);
                }
            }
            return Ok(targets);
        }

        let root_bindings = layers_to_root_bindings(&new_layers);

        // In-place base switch: keeps live/dirty/open inodes attached and demotes matched upper
        // entries in place without bumping generations so open FUSE descriptors keep working.
        let clear_set: HashSet<_> = clear_paths.iter().map(String::as_str).collect();
        let absent_before: HashSet<_> =
            clear_paths.iter().map(String::as_str).filter(|rel| !self.path_exists_in_overlay(rel)).collect();

        // Read-only pre-flight: verify every detached lower subtree and incoming destination tree
        // is readable BEFORE mutating any whiteout, upper file, or `self.layers`.
        self.preflight_detached_dirs(ROOT_INO, "", false, false, &old_root_bindings, &root_bindings, clear_paths)?;
        // Every path the new base shows differently is a change to Git's fsmonitor. Naming them
        // keeps older tokens answerable: a snap moves no visible file, so Git keeps trusting
        // every other index entry instead of checking all files again. Read here, before any
        // change, so a tree that cannot be read aborts the switch with nothing changed.
        let (mut moved, mut old_syms, mut new_syms) = (vec![], vec![], vec![]);
        self.lower_diff_paths(&old_root_bindings, &root_bindings, "", &mut moved, &mut old_syms, &mut new_syms)?;
        let old_baseline = self.baseline_mtime();
        if let Some(bm) = new_baseline_mtime {
            self.mtime_policy.set_baseline_mtime(bm);
        }

        let mut dirty = self.dirty_w();
        let mut targets = vec![];
        let mut deferred_upper = vec![];
        {
            let mut ctx = RefreshCtx {
                old_root: &old_root_bindings,
                new_root: &root_bindings,
                clear_paths,
                clear_set: &clear_set,
                preserve_upper_mtime: new_baseline_mtime.is_none(),
                old_baseline,
                new_baseline: new_baseline_mtime,
                dirty: &mut dirty,
                targets: &mut targets,
                deferred_upper: &mut deferred_upper,
            };
            self.refresh_dir_in_place(ROOT_INO, "", false, None, &mut ctx)?;
        }
        *self.layers.write().unwrap() = new_layers;
        self.readdir_cache.clear();
        // Paths not looked up yet now show the new base: advance `base_ctime_ns` whenever any
        // unlooked-up lower path changed or the baseline moved (not on a pure `snap`, where every
        // changed path was already in `clear_set` and untouched files keep their warm-cache times).
        let is_cleared = |p: &str| clear_set.contains(p) || clear_paths.iter().any(|c| path_under(p, c));
        let base_moved = new_baseline_mtime.is_some() || moved.iter().any(|p| !is_cleared(p));
        if base_moved {
            self.slab.restart_ctime();
        }
        let root = self.slab.root();
        root.lock_state().lower_ref = Some(Dirs(root_bindings.clone()));
        if base_moved {
            root.touch();
        }
        // Protect concurrent unlinks (absent in pre-switch overlay, present in new base, dirty
        // before switch) and clear dirty markers for committed deletions (absent in both).
        for &rel in &absent_before {
            if !self.has_lower(&root_bindings, rel) {
                dirty.remove(rel);
                continue;
            }
            let (mut cur_ino, mut prefix) = (ROOT_INO, String::new());
            for seg in rel.split('/').filter(|s| !s.is_empty()) {
                let seg_rel = join_rel(&prefix, seg);
                let Some(pnode) = self.slab.get(cur_ino) else {
                    break;
                };
                let mut pst = pnode.lock_state();
                let Some(d) = pst.dir.as_mut() else {
                    break;
                };
                if let Some(&next) = d.children.get(seg) {
                    cur_ino = next;
                    prefix = seg_rel;
                    continue;
                }
                if !d.opaque
                    && !d.whiteouts.contains(seg)
                    && old_dirty.contains(&seg_rel)
                    && (seg_rel == rel || !self.has_lower(&old_root_bindings, &seg_rel))
                {
                    d.whiteouts.insert(seg.to_string());
                    bump_dir(d);
                    dirty.insert(seg_rel);
                }
                break;
            }
        }
        let mut affected: HashSet<_> = old_dirty.union(&dirty).cloned().collect();
        drop(dirty);
        let mut keep = HashSet::new();
        for (l, t, p) in take(&mut *self.retired_l()) {
            if self.has_lower(&old_root_bindings, &l) || self.has_lower(&root_bindings, &l) {
                old_syms.push((l, t));
            } else if p {
                keep.insert((l, t, true));
            }
        }
        keep.extend(
            old_syms.iter().filter(|(l, _)| !self.has_lower(&root_bindings, l)).map(|(l, t)| (l.clone(), t.clone(), true)),
        );
        *self.retired_l() = keep;
        new_syms.retain(|(l, _)| self.has_lower(&old_root_bindings, l) || old_syms.iter().any(|(o, _)| path_under(o, l)));
        if !old_syms.is_empty() || !new_syms.is_empty() {
            self.stamp_changed_symlink_targets(
                &old_root_bindings,
                &root_bindings,
                &old_syms,
                &new_syms,
                &mut targets,
                &mut affected,
            );
        }
        affected.extend(moved);
        self.fsmonitor.record_changes(affected);
        // Live VFS checkpoints are scoped to the current lower base; expire rollback snapshots
        // without deleting epoch files that active overlay inodes or open descriptors still use.
        self.epochs_w().expire_checkpoints();
        self.compact_journal_locked()?;
        // Remove obsolete upper backing files ONLY AFTER the compacted journal is durably published.
        for (urel, uep) in deferred_upper {
            self.maybe_remove_upper_file(&urel, uep);
        }
        Ok(targets)
    }

    /// Explicitly close all cached FDs, clear cursors, and stop sending `OverlapRegistry` events
    /// (idempotent).
    pub fn unmount(&self) {
        self.fd_cache.clear();
        self.readdir_cache.clear();
        self.xattrs_l().clear();
        let _ = self.journal_l().sync();
        *self.overlap_registry.write().unwrap() = None;
    }

    // -------------------------------------------------------------------------
    // Internal Helpers
    // -------------------------------------------------------------------------

    fn append_snapshot_ops(snap: &OverlaySnapshot, ops: &mut Vec<JournalOp>) {
        for wo in &snap.root_whiteouts {
            ops.push(Unlink { path: wo.clone(), mtime_ns: 0 });
        }
        if snap.root_mode != DEFAULT_DIR_MODE {
            ops.push(Chmod { path: String::new(), mode: snap.root_mode });
        }
        // Replaying an entry sets its parent's time: directory times go last (after ManagedLink).
        let mut dir_times = vec![];
        if snap.root_explicit_mtime {
            let (mtime, mtime_nsec) = snap.root_mtime;
            dir_times.push(SetMtime { path: String::new(), mtime, mtime_nsec, snapped: false });
        }
        for entry in &snap.entries {
            match &entry.kind {
                UpperFile { upper_rel_path, upper_epoch, size, mode, mtime, mtime_nsec } => {
                    ops.push(JWrite {
                        path: entry.rel_path.clone(),
                        upper_file: upper_rel_path.clone(),
                        epoch: *upper_epoch,
                        size: *size,
                        mtime: *mtime,
                        mode: *mode,
                        mtime_nsec: *mtime_nsec,
                    });
                }
                LowerFileMeta { mode, mtime, mtime_nsec, has_explicit_mtime, snapped_mtime, has_explicit_mode, .. } => {
                    if *has_explicit_mode {
                        ops.push(Chmod { path: entry.rel_path.clone(), mode: *mode });
                    }
                    if *has_explicit_mtime || *snapped_mtime {
                        ops.push(SetMtime {
                            path: entry.rel_path.clone(),
                            mtime: *mtime,
                            mtime_nsec: *mtime_nsec,
                            snapped: *snapped_mtime && !*has_explicit_mtime,
                        });
                    }
                }
                SnapDir {
                    mode, mtime, mtime_nsec, in_upper, has_explicit_mtime, has_explicit_mode, opaque, whiteouts, ..
                } => {
                    if *in_upper || *opaque {
                        let clean = !snap.dirty_paths.contains(&entry.rel_path) && !*opaque;
                        ops.push(Mkdir {
                            path: entry.rel_path.clone(),
                            mode: *mode,
                            mtime: *mtime,
                            opaque: *opaque,
                            mtime_nsec: *mtime_nsec,
                            clean,
                        });
                    } else if *has_explicit_mode {
                        ops.push(Chmod { path: entry.rel_path.clone(), mode: *mode });
                    }
                    if *in_upper || *has_explicit_mtime {
                        dir_times.push(SetMtime {
                            path: entry.rel_path.clone(),
                            mtime: *mtime,
                            mtime_nsec: *mtime_nsec,
                            snapped: false,
                        });
                    }
                    ops.extend(whiteouts.iter().map(|wo| Unlink { path: format!("{}/{wo}", entry.rel_path), mtime_ns: 0 }));
                }
                SnapSym { target, mtime, mtime_nsec, .. } => {
                    ops.push(JSym {
                        path: entry.rel_path.clone(),
                        target: target.clone(),
                        mtime: *mtime,
                        mtime_nsec: *mtime_nsec,
                    });
                }
            }
        }
        ops.extend(snap.managed_links.iter().map(|(path, target)| ManagedLink {
            path: path.clone(),
            target: target.clone(),
            mtime_ns: 0,
        }));
        ops.extend(dir_times);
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
        for name in self.lower_names::<BTreeSet<_>>(bindings, |n| !whiteouts.contains(n))? {
            let rel = join_rel(dir_rel, &name);
            if existing.contains(&rel) {
                continue;
            }
            match self.resolve_from_lower_layers(bindings, &name)? {
                Some(Dir { entry, default_mtime, sub_bindings }) => {
                    let mode = mode_or(entry.mode, DEFAULT_DIR_MODE);
                    let (mtime, mtime_nsec) = lower_time(&entry, default_mtime);
                    out.push(SnapshotEntry {
                        rel_path: rel.clone(),
                        kind: SnapDir {
                            mode,
                            mtime,
                            mtime_nsec,
                            in_upper: true,
                            has_explicit_mtime: false,
                            has_explicit_mode: false,
                            opaque: true,
                            whiteouts: HashSet::new(),
                            lower_ref: None,
                        },
                    });
                    self.materialize_relocated_bindings(&rel, &sub_bindings, &HashSet::new(), existing, epoch, out)?;
                }
                Some(NonDir { entry, binding }) => {
                    let (mtime, mtime_nsec) = lower_time(&entry, binding.default_mtime);
                    let lref = lower_leaf(&entry, &binding.tree_ref);
                    let kind = if entry.kind == EntrySym {
                        let target = if lref.is_some() { self.lower_symlink_target(lref)? } else { String::new() };
                        SnapSym { target, mode: 0o777, mtime, mtime_nsec }
                    } else if lref.is_some() {
                        let (upper_rel_path, _, size) = self.copy_lower_to_upper(lref.as_ref(), epoch)?;
                        UpperFile { upper_rel_path, upper_epoch: epoch, size, mode: lower_file_mode(&entry), mtime, mtime_nsec }
                    } else {
                        continue;
                    };
                    out.push(SnapshotEntry { rel_path: rel, kind });
                }
                None => {}
            }
        }
        Ok(())
    }

    fn materialize_relocated_snapshot(
        &self,
        snap: &mut OverlaySnapshot,
        epoch: u64,
        cur_root: &[LowerDirBinding],
    ) -> VfsResult<()> {
        let existing: HashSet<_> = snap.entries.iter().map(|e| e.rel_path.clone()).collect();
        let mut opaque_prefixes = vec![];
        let mut out = Vec::with_capacity(snap.entries.len());
        for mut entry in take(&mut snap.entries) {
            let under_opaque = opaque_prefixes.iter().any(|p| entry.rel_path.starts_with(p));
            match &mut entry.kind {
                LowerFileMeta { lower_ref, mode, mtime, mtime_nsec, has_explicit_mtime, has_explicit_mode, .. } => {
                    let matches_cur = !under_opaque
                        && matches!(
                            self.resolve_lower_path(cur_root, &entry.rel_path)?,
                            Some(NonDir { entry: ref e, ref binding })
                                if lower_leaf(e, &binding.tree_ref).is_some_and(|r| lower_ref_same(lower_ref, &r))
                        );
                    if !matches_cur {
                        if !*has_explicit_mtime && !*has_explicit_mode {
                            continue;
                        }
                        let (upper_rel_path, _, size) = self.copy_lower_to_upper(Some(lower_ref), epoch)?;
                        entry.kind = UpperFile {
                            upper_rel_path,
                            upper_epoch: epoch,
                            size,
                            mode: *mode,
                            mtime: *mtime,
                            mtime_nsec: *mtime_nsec,
                        };
                    }
                }
                SnapDir { in_upper, opaque, whiteouts, lower_ref, .. } => {
                    let relocated = !*opaque
                        && match lower_ref {
                            Some(Dirs(b)) if !b.is_empty() => {
                                under_opaque
                                    || !matches!(
                                        self.resolve_lower_path(cur_root, &entry.rel_path)?,
                                        Some(Dir { sub_bindings, .. }) if lower_dirs_same(b, &sub_bindings)
                                    )
                            }
                            _ => false,
                        };
                    if relocated || *opaque {
                        opaque_prefixes.push(format!("{}/", entry.rel_path));
                    }
                    if relocated {
                        (*in_upper, *opaque) = (true, true);
                        let (dir_rel, whiteouts, bindings) =
                            (entry.rel_path.clone(), take(whiteouts), lower_dirs_of(&lower_ref.take()));
                        out.push(entry);
                        self.materialize_relocated_bindings(&dir_rel, &bindings, &whiteouts, &existing, epoch, &mut out)?;
                        continue;
                    }
                }
                UpperFile { .. } | SnapSym { .. } => {}
            }
            out.push(entry);
        }
        snap.entries = out;
        Ok(())
    }

    fn compact_journal_locked(&self) -> VfsResult<()> {
        let (ts, _) = wall_clock_now();
        let cur_root = self.root_bindings();
        let mut snap = self.capture_overlay_snapshot("compact", ts);
        let active_epoch = self.epochs_r().active_epoch();
        self.materialize_relocated_snapshot(&mut snap, active_epoch, &cur_root)?;
        let mut frozen = self.epochs_r().frozen_snapshots();
        let mut ops = vec![];

        // Public compaction (`switch_base`) expires rollback checkpoints first, so `frozen` is
        // normally empty; if any frozen checkpoint ever remained, note that compacted `ManagedLink`
        // records do not carry per-install IDs.
        for (idx, (epoch_id, fsnap)) in frozen.iter_mut().enumerate() {
            self.materialize_relocated_snapshot(fsnap, *epoch_id, &cur_root)?;
            self.epochs_w().replace_frozen_snapshot(*epoch_id, fsnap.clone());
            if idx > 0 {
                ops.push(Demote { path: String::new() });
            }
            Self::append_snapshot_ops(fsnap, &mut ops);
            ops.push(EpochPush { epoch_id: *epoch_id, label: fsnap.label.clone(), timestamp: fsnap.created_at });
            for path in fsnap.managed_links.keys() {
                ops.push(RemoveManagedLink { path: path.clone(), mtime_ns: 0, whiteout: false });
            }
        }
        if !frozen.is_empty() {
            ops.push(Demote { path: String::new() });
        }
        Self::append_snapshot_ops(&snap, &mut ops);
        let mut persisted: Vec<_> = self
            .retired_l()
            .iter()
            .filter(|(l, _, p)| *p || self.has_lower(&cur_root, l))
            .map(|(path, target, _)| (path.clone(), target.clone()))
            .collect();
        persisted.sort();
        ops.extend(persisted.into_iter().map(|(path, target)| RetiredSymlink { path, target }));
        self.journal_l().compact(&ops)?;
        self.journal_torn.store(false, Release);
        Ok(())
    }

    fn append_journal(&self, op: &JournalOp) -> VfsResult<()> {
        let mut journal = self.journal_l();
        journal.append(op).map(drop).inspect_err(|_| self.journal_torn.store(journal.is_torn(), Release))
    }

    fn record_dirty_local(&self, rel_path: &str) {
        if rel_path.is_empty() {
            return;
        }
        let mut g = self.dirty_w();
        if !g.contains(rel_path) {
            g.insert(rel_path.to_string());
        }
    }

    fn mark_dirty_path(&self, rel_path: &str) {
        if rel_path.is_empty() {
            return;
        }
        self.record_dirty_local(rel_path);
        // The callback runs outside this lock. Without a listener nothing is cloned.
        let reg = self.overlap_registry.read().unwrap().as_ref().filter(|r| r.has_listener()).cloned();
        if let Some(reg) = reg {
            reg.mark_dirty(&self.line_name(), rel_path);
        }
        self.fsmonitor.record_change(rel_path);
    }

    fn resolve_child(&self, parent: u64, name: &str, inc_lookup: bool) -> VfsResult<Arc<Inode>> {
        let parent_node = self.get_dir(parent)?;

        // Fast path: check already-materialized child under brief per-dir mutex.
        let lower_bindings = {
            let pst = parent_node.lock_state();
            let dir = pst.dir_ref()?;
            if let Some(&child_ino) = dir.children.get(name)
                && let Some(child) = self.slab.get(child_ino)
            {
                if inc_lookup {
                    child.inc_lookup(1);
                }
                return Ok(child);
            }
            if dir.opaque || dir.whiteouts.contains(name) {
                return Err(NotFound);
            }
            let bindings = lower_dirs_of(&pst.lower_ref);
            if bindings.is_empty() {
                return Err(NotFound);
            }
            bindings
        };

        // Resolve across stacked lower layers OUTSIDE parent directory mutex!
        let resolved = self.resolve_from_lower_layers(&lower_bindings, name)?.ok_or(NotFound)?;
        let candidate = self
            .slab
            .alloc(InodeInit { initial_nlookup: u64::from(inc_lookup), ..self.build_lower_inode_init(parent, name, resolved)? });

        // Insert into parent directory (handle concurrent lookup race cleanly).
        let mut pst = parent_node.lock_state();
        let dir = pst.dir_mut()?;
        if dir.opaque || dir.whiteouts.contains(name) {
            drop(pst);
            self.slab.free(candidate.ino);
            return Err(NotFound);
        }
        if let Some(&existing_ino) = dir.children.get(name)
            && let Some(existing) = self.slab.get(existing_ino)
        {
            if inc_lookup {
                existing.inc_lookup(1);
            }
            drop(pst);
            self.slab.free(candidate.ino);
            return Ok(existing);
        }
        dir.children.insert(name.to_string(), candidate.ino);
        Ok(candidate)
    }

    fn resolve_from_lower_layers(&self, bindings: &[LowerDirBinding], name: &str) -> VfsResult<Option<ResolvedLower>> {
        let mut merged_dirs = vec![];
        let mut top_dir_entry = None;

        // Walk highest priority -> lowest priority.
        for binding in bindings.iter().rev() {
            let tree = self.tree_cache.get_tree(&self.pool, &binding.tree_ref)?;
            let Some(entry) = tree.entries.get(name) else {
                continue;
            };

            if entry.kind != EntryKind::Dir {
                // A directory in a higher layer hides this file and every layer below it.
                if top_dir_entry.is_some() {
                    break;
                }
                return Ok(Some(NonDir { entry: entry.clone(), binding: binding.clone() }));
            }
            if top_dir_entry.is_none() {
                top_dir_entry = Some((entry.clone(), binding.default_mtime));
            }
            let tree_ref = match (&binding.tree_ref, entry.git_oid, entry.object_id) {
                (Git(_), Some(oid), _) => Git(oid),
                (Plain(_), _, Some(id)) => Plain(id),
                (Encrypted { layer_name, key, .. }, _, Some(id)) => {
                    Encrypted { id, layer_name: layer_name.clone(), key: key.clone() }
                }
                _ => continue,
            };
            merged_dirs.push(LowerDirBinding {
                layer_name: binding.layer_name.clone(),
                tree_ref,
                default_mtime: binding.default_mtime,
            });
        }

        let Some((entry, default_mtime)) = top_dir_entry else { return Ok(None) };
        // Restore lowest -> highest priority order.
        merged_dirs.reverse();
        Ok(Some(Dir { entry, default_mtime, sub_bindings: merged_dirs }))
    }

    fn build_lower_inode_init(&self, parent: u64, name: &str, resolved: ResolvedLower) -> VfsResult<InodeInit> {
        match resolved {
            Dir { entry, default_mtime, sub_bindings } => {
                let (mtime, mtime_nsec) = lower_time(&entry, default_mtime);
                Ok(InodeInit {
                    lower_ref: Some(Dirs(sub_bindings)),
                    mtime_nsec,
                    ..inode_init(Directory, parent, name.to_string(), mode_or(entry.mode, DEFAULT_DIR_MODE), mtime)
                })
            }
            NonDir { entry, binding } => {
                let (raw_mtime, mtime_nsec) = lower_time(&entry, binding.default_mtime);
                if entry.kind == EntrySym {
                    let (lower_ref, size) = if let Some(target) = entry.symlink_target {
                        let sz = target.len() as u64;
                        (SymlinkInline(target), sz)
                    } else if let Some(oid) = entry.git_oid {
                        (SymlinkGit(oid), self.tree_cache.git_blob_size(&self.pool, &oid)?)
                    } else {
                        (SymlinkInline(String::new()), 0)
                    };
                    return Ok(InodeInit {
                        size,
                        lower_ref: Some(lower_ref),
                        mtime_nsec,
                        ..inode_init(Symlink, parent, name.to_string(), 0o777, raw_mtime)
                    });
                }
                let lower_ref =
                    lower_leaf(&entry, &binding.tree_ref).ok_or_else(|| Io(format!("lower entry '{name}' missing object id")))?;
                let size = match &lower_ref {
                    GitBlob(oid) if entry.size == 0 => self.tree_cache.git_blob_size(&self.pool, oid)?,
                    _ => entry.size,
                };
                Ok(InodeInit {
                    size,
                    lower_ref: Some(lower_ref),
                    mtime_nsec,
                    ..inode_init(Regular, parent, name.to_string(), lower_file_mode(&entry), raw_mtime)
                })
            }
        }
    }

    /// `resolve_child` without a lookup reference, with `None` for a name that is not there.
    fn find_child(&self, parent: u64, name: &str) -> VfsResult<Option<Arc<Inode>>> {
        match self.resolve_child(parent, name, false) {
            Ok(child) => Ok(Some(child)),
            Err(NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The names that `keep` accepts in the trees of `bindings`.
    fn lower_names<'a, C: Default + Extend<String>>(
        &self,
        bindings: impl IntoIterator<Item = &'a LowerDirBinding>,
        keep: impl Fn(&String) -> bool,
    ) -> VfsResult<C> {
        let mut names = C::default();
        for b in bindings {
            let tree = self.tree_cache.get_tree(&self.pool, &b.tree_ref)?;
            names.extend(tree.entries.keys().filter(|n| keep(n)).cloned());
        }
        Ok(names)
    }

    fn has_lower_entry(&self, parent_node: &Arc<Inode>, name: &str) -> VfsResult<bool> {
        let bindings = {
            let st = parent_node.lock_state();
            if st.dir.as_ref().is_some_and(|d| d.opaque) {
                return Ok(false);
            }
            lower_dirs_of(&st.lower_ref)
        };
        for b in &bindings {
            if self.tree_cache.get_tree(&self.pool, &b.tree_ref)?.entries.contains_key(name) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn is_dir_empty(&self, dir_node: &Arc<Inode>) -> VfsResult<bool> {
        let (whiteouts, bindings) = {
            let st = dir_node.lock_state();
            let dir = st.dir_ref()?;
            if !dir.children.is_empty() {
                return Ok(false);
            }
            if dir.opaque {
                return Ok(true);
            }
            (dir.whiteouts.clone(), lower_dirs_of(&st.lower_ref))
        };
        for b in &bindings {
            let tree = self.tree_cache.get_tree(&self.pool, &b.tree_ref)?;
            if tree.entries.keys().any(|name| !whiteouts.contains(name)) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn read_lower_blob(&self, lower_ref: Option<&LowerRef>) -> VfsResult<Arc<Vec<u8>>> {
        match lower_ref {
            Some(GitBlob(oid)) => self.tree_cache.read_git_blob_cached(&self.pool, oid),
            Some(PlainBlob(id)) => self.tree_cache.read_plain_blob_cached(&self.pool, id),
            Some(EncryptedBlob { id, layer_name, key }) => {
                self.tree_cache.read_private_blob_cached(&self.pool, key, layer_name, id)
            }
            None => Ok(Arc::new(vec![])),
            _ => Err(Io("invalid lower ref for regular file".into())),
        }
    }

    fn check_inode_write_allowed(&self, rel_path: Option<&str>) -> VfsResult<()> {
        self.ensure_writable()?;
        if !self.has_write_policy.load(Acquire) {
            return Ok(());
        }
        let policy = self.wp_r();
        if policy.is_read_only() || rel_path.is_some_and(|rel| !policy.is_write_allowed(rel)) {
            return Err(ReadOnly);
        }
        Ok(())
    }

    fn check_child_write_allowed(&self, parent: u64, name: &str, is_mkdir: bool) -> VfsResult<()> {
        self.ensure_writable()?;
        if !self.has_write_policy.load(Acquire) {
            return Ok(());
        }
        let policy = self.wp_r();
        if policy.is_read_only() {
            return Err(ReadOnly);
        }
        let parent_rel = self.slab.path_of(parent).ok_or(ReadOnly)?;
        let child_rel = join_rel(&parent_rel, name);
        let allowed = if is_mkdir { policy.is_mkdir_allowed(&child_rel) } else { policy.is_write_allowed(&child_rel) };
        if allowed { Ok(()) } else { Err(ReadOnly) }
    }

    /// Collect all affected `(parent_ino, name, ino)` targets BEFORE tearing down the slab
    /// during `rollback_with_invalidations` or `switch_base_clearing_paths`.
    fn collect_invalidation_targets(&self, extra_paths: &HashSet<String>) -> Vec<InvalidationTarget> {
        let mut by_key: HashMap<(u64, String), (Option<u64>, bool)> = HashMap::new();

        let mut record = |parent_ino: u64, name: String, ino: Option<u64>, attached: bool| {
            if parent_ino == 0 || name.is_empty() {
                return;
            }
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
            if let Some(ref dir) = root.lock_state().dir {
                for wo in &dir.whiteouts {
                    record(ROOT_INO, wo.clone(), None, false);
                }
            }
        }

        for node in self.slab.all_non_root_inodes() {
            let cur_parent = node.parent_ino.load(Acquire);
            let (attached, detached_parent, name, whiteouts) = {
                let st = node.lock_state();
                let wos = st.dir.as_ref().map(|d| d.whiteouts.iter().cloned().collect::<Vec<_>>()).unwrap_or_default();
                (st.attached, st.detached_parent_ino, st.name.clone(), wos)
            };
            let parent_ino = if attached && cur_parent != 0 { cur_parent } else { detached_parent };
            if parent_ino != 0 && !name.is_empty() {
                record(parent_ino, name, Some(node.ino), attached);
            }
            if attached {
                for wo in whiteouts {
                    record(node.ino, wo, None, false);
                }
            }
        }

        for rel_path in extra_paths {
            let parts = path_parts(rel_path);
            if parts.is_empty() {
                continue;
            }
            let mut cur = ROOT_INO;
            for (idx, &comp) in parts.iter().enumerate() {
                let child_opt =
                    self.slab.get(cur).and_then(|p| p.lock_state().dir.as_ref().and_then(|d| d.children.get(comp).copied()));
                record(cur, comp.to_string(), child_opt, child_opt.is_some());
                if idx + 1 < parts.len() {
                    if let Some(next_ino) = child_opt {
                        cur = next_ino;
                    } else {
                        break;
                    }
                }
            }
        }

        let mut out: Vec<_> =
            by_key.into_iter().map(|((parent_ino, name), (ino, _))| InvalidationTarget { parent_ino, name, ino }).collect();
        out.sort_by(|a, b| b.parent_ino.cmp(&a.parent_ino).then_with(|| a.name.cmp(&b.name)));
        out
    }

    /// Copy a lower blob into a new upper file of `epoch`. Returns its relative path, path and size.
    fn copy_lower_to_upper(&self, lower_ref: Option<&LowerRef>, epoch: u64) -> VfsResult<(String, PathBuf, u64)> {
        let bytes = self.read_lower_blob(lower_ref)?;
        let (_, rel, abs) = self.epochs_r().alloc_upper_in_epoch(epoch)?;
        let mut f = File::create(&abs)?;
        ensure_owner_rw_file(&abs)?;
        f.write_all(&bytes)?;
        Ok((rel, abs, bytes.len() as u64))
    }

    /// Ensure `node` has a writable upper file inside `active_epoch`.
    /// Drops any stale read FDs on copy-up or CoW epoch transition!
    fn ensure_writable_upper(&self, node: &Arc<Inode>) -> VfsResult<(String, u64, PathBuf)> {
        let active_epoch = self.epochs_r().active_epoch();
        if node.is_upper() {
            let st = node.lock_state();
            if st.upper_epoch == Some(active_epoch)
                && let Some(ref rel) = st.upper_rel_path
            {
                return Ok((rel.clone(), active_epoch, self.epochs_r().resolve_upper_path(rel)));
            }
        }
        let (is_upper, old_rel, lower_ref) = {
            let st = node.lock_state();
            (node.is_upper(), st.upper_rel_path.clone(), st.lower_ref.clone())
        };
        let ((new_epoch, new_rel, new_abs), copied_size) = if is_upper {
            let old = old_rel.as_deref().ok_or_else(|| Io("upper file missing path".into()))?;
            (self.epochs_r().cow_clone_to_active(old)?, None)
        } else {
            let (rel, abs, size) = self.copy_lower_to_upper(lower_ref.as_ref(), active_epoch)?;
            ((active_epoch, rel, abs), Some(size))
        };
        let mut st = node.lock_state();
        if node.is_upper()
            && st.upper_epoch == Some(active_epoch)
            && let Some(ref w) = st.upper_rel_path
        {
            let _ = remove_file(&new_abs);
            return Ok((w.clone(), active_epoch, self.epochs_r().resolve_upper_path(w)));
        }
        // Sync verified lower length before exposing the upper file so copy-up write/truncate
        // can never trim verified content against a stale or damaged header size.
        if let Some(sz) = copied_size {
            node.size.store(sz, Release);
        }
        // Update upper backing path first, then drop cached FDs + bump inval_gen under lock
        // so concurrent readers cannot re-insert the old frozen backing descriptor.
        st.upper_rel_path = Some(new_rel.clone());
        st.upper_epoch = Some(new_epoch);
        node.set_upper(true);
        self.fd_cache.drop_all_for_ino(node.ino);
        Ok((new_rel, new_epoch, new_abs))
    }

    /// Truncate regular file `node` to `new_size`; `commit` records the upper file and epoch and
    /// sets the inode's size. A shrink commits before it cuts, so a failed record keeps every byte.
    /// Once committed, the shrink has happened: reads stop at the recorded size, so cutting the
    /// upper file only frees space, and a failed cut must not tell the kernel the old size holds.
    /// A growth first cuts bytes no record covers, so it exposes zeros, and gives back what it
    /// added when its record fails.
    ///
    /// Optimization (Review Linux bug #2): `truncate(0)` creates an empty upper file directly
    /// WITHOUT reading or copying up the lower blob (and without CoW-cloning a frozen epoch)!
    fn truncate_file(
        &self,
        node: &Arc<Inode>,
        new_size: u64,
        commit: impl FnOnce(String, u64) -> VfsResult<()>,
    ) -> VfsResult<()> {
        let active_epoch = self.epochs_r().active_epoch();

        if new_size == 0 {
            let mut st = node.lock_state();
            if node.is_upper()
                && st.upper_epoch == Some(active_epoch)
                && let Some(rel) = st.upper_rel_path.clone()
            {
                let abs = self.epochs_r().resolve_upper_path(&rel);
                let f = OpenOptions::new().write(true).open(&abs)?;
                commit(rel, active_epoch)?;
                self.fd_cache.drop_all_for_ino(node.ino);
                cut_committed(&f, 0);
                return Ok(());
            }
            // Lower file OR frozen epoch file -> directly create empty 0-byte upper file!
            let (ep, rel, abs) = self.epochs_r().alloc_upper_rel_path()?;
            File::create(&abs)?;
            ensure_owner_rw_file(&abs)?;
            if let Err(e) = commit(rel.clone(), ep) {
                let _ = remove_file(&abs);
                return Err(e);
            }
            self.fd_cache.drop_all_for_ino(node.ino);
            st.upper_rel_path = Some(rel);
            st.upper_epoch = Some(ep);
            node.set_upper(true);
            return Ok(());
        }

        let (rel, ep, abs) = self.ensure_writable_upper(node)?;
        let f = self.fd_cache.get_or_open_write(node.ino, &abs)?;
        let old_size = node.get_size();
        if new_size <= old_size {
            commit(rel, ep)?;
            cut_committed(&f, new_size);
        } else {
            trim_unrecorded(&f, old_size)?;
            f.set_len(new_size)?;
            if let Err(e) = commit(rel, ep) {
                f.set_len(old_size)?;
                return Err(e);
            }
        }
        Ok(())
    }

    fn maybe_remove_upper_file(&self, rel: &str, ep: u64) {
        let epochs = self.epochs_r();
        if !epochs.is_epoch_frozen(ep) {
            let _ = remove_file(epochs.resolve_upper_path(rel));
        }
    }

    fn reclaim_inode(&self, node: &Arc<Inode>) {
        if node.ino == ROOT_INO || node.lookup_count() > 0 || self.slab.is_attached(node.ino) {
            return;
        }
        self.fd_cache.drop_all_for_ino(node.ino);
        self.xattrs_l().remove(&(node.ino, node.generation.load(Acquire)));
        if node.kind == Directory {
            self.readdir_cache.evict_dir(node.ino);
        }
        let upper = {
            let st = node.lock_state();
            st.upper_rel_path.clone().zip(st.upper_epoch)
        };
        if let Some((rel, ep)) = upper {
            self.maybe_remove_upper_file(&rel, ep);
        }
        self.free_inode(node.ino);
    }

    fn free_inode(&self, ino: u64) {
        // Keep FSKit from reopening the item between clearing its state and freeing the slot.
        let mut held = self.fskit_writers.lock().unwrap();
        held.remove(&ino);
        self.writers_l().remove(&ino);
        self.slab.free(ino);
    }

    // -------------------------------------------------------------------------
    // Managed Links & Path Navigation Helpers
    // -------------------------------------------------------------------------

    /// The directory of `rel_path` and its last name. `create_at` creates missing directories, an
    /// entry change of their parent at that time, or now if it is `(0, 0)`.
    fn resolve_parent_dir(&self, rel_path: &str, create_at: Option<(i64, u32)>) -> VfsResult<(Arc<Inode>, String)> {
        let parts = path_parts(rel_path);
        let Some((base, parents)) = parts.split_last() else { return Err(InvalidInput("empty path".into())) };
        let mut cur = self.slab.root();
        for &dir_name in parents {
            cur = match self.resolve_child(cur.ino, dir_name, false) {
                Ok(child) if child.kind != Directory => return Err(NotDir),
                Ok(child) => child,
                Err(NotFound) if let Some(at) = create_at => {
                    let (mtime_s, mtime_ns) = if at == (0, 0) { self.now() } else { at };
                    let new_dir = self.slab.alloc(InodeInit {
                        mtime_nsec: mtime_ns,
                        in_upper: true,
                        ..inode_init(Directory, cur.ino, dir_name.to_string(), DEFAULT_DIR_MODE, mtime_s)
                    });
                    insert_dir_child(&cur, dir_name.to_string(), new_dir.ino)?;
                    new_dir.touch();
                    cur.entries_changed((mtime_s, mtime_ns));
                    new_dir
                }
                Err(e) => return Err(e),
            };
        }
        Ok((cur, base.to_string()))
    }

    fn detach_child_by_name(&self, parent: &Inode, name: &str) -> VfsResult<()> {
        let old_ino = {
            let mut pst = parent.lock_state();
            let dir = pst.dir_mut()?;
            let Some(old) = dir.children.remove(name) else { return Ok(()) };
            bump_dir(dir);
            old
        };
        if let Some(old) = self.slab.get(old_ino)
            && !is_managed(&old)
            && let Some(p) = self.slab.path_of(old_ino)
        {
            self.record_retired_symlink(&p, &old);
        }
        parent.touch();
        for detached in self.slab.detach_subtree(old_ino) {
            detached.touch();
            if detached.lookup_count() == 0 {
                self.reclaim_inode(&detached);
            }
        }
        Ok(())
    }

    /// `changed`: when the link was installed, which changes its parent's entries, or `None` when
    /// replay or a base switch puts back a link that did not change.
    fn materialize_managed_link(&self, rel_path: &str, target: &str, changed: Option<(i64, u32)>) -> VfsResult<FileAttr> {
        let (mtime_s, mtime_ns) = changed.unwrap_or_else(|| self.now());
        let (parent, base) = self.resolve_parent_dir(rel_path, Some((mtime_s, mtime_ns)))?;
        self.detach_child_by_name(&parent, &base)?;
        let link = self.slab.alloc(sym_init(parent.ino, base.clone(), target.to_string(), 0o777, (mtime_s, mtime_ns), true));
        insert_dir_child(&parent, base, link.ino)?;
        link.touch();
        if changed.is_some() {
            parent.entries_changed((mtime_s, mtime_ns));
        } else {
            parent.touch();
        }

        Ok(self.attr(&link))
    }

    fn reapply_managed_links(&self) -> VfsResult<()> {
        for (path, target) in self.managed_links() {
            self.materialize_managed_link(&path, &target, None)?;
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // O(dirty) Overlay Snapshot Capture & Restore (for Epochs & Fork)
    // -------------------------------------------------------------------------

    fn capture_overlay_snapshot(&self, label: &str, created_at: i64) -> OverlaySnapshot {
        let root = self.slab.root();
        let (root_opaque, root_whiteouts, root_children) = {
            let rst = root.lock_state();
            let dir = rst.dir.as_ref().expect("root is directory");
            (dir.opaque, dir.whiteouts.clone(), dir.child_pairs())
        };

        let cur_root = self.root_bindings();
        let mut entries = vec![];
        self.collect_snapshot_children(
            "",
            &root_children,
            &cur_root,
            if root_opaque { &[] } else { &cur_root },
            root_opaque,
            &mut entries,
        );

        OverlaySnapshot {
            epoch_id: self.epochs_r().active_epoch(),
            label: label.to_string(),
            created_at,
            root_opaque,
            root_whiteouts,
            root_mode: root.get_mode(),
            root_mtime: root.get_mtime(),
            root_explicit_mtime: root.explicit_mtime(),
            entries,
            dirty_paths: self.dirty_r().clone(),
            managed_links: self.managed_r().clone(),
            managed_link_ids: self.managed_link_ids.read().unwrap().clone(),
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
            let rel_path = join_rel(prefix, name);
            let in_upper = node.is_upper();
            let explicit_mtime = node.explicit_mtime();
            let snapped_mtime = node.is_snapped();
            let mode = node.get_mode();
            let size = node.get_size();
            let (mtime, mtime_nsec) = node.get_mtime();

            let kind = match node.kind {
                Regular if in_upper => {
                    let st = node.lock_state();
                    let (Some(rel), Some(upper_epoch)) = (&st.upper_rel_path, st.upper_epoch) else { continue };
                    UpperFile { upper_rel_path: rel.clone(), upper_epoch, size, mode, mtime, mtime_nsec }
                }
                Regular => {
                    let Some(lower_ref) = node.lock_state().lower_ref.clone() else { continue };
                    let differs_from_parent = match self.resolve_from_lower_layers(parent_bindings, name) {
                        Ok(Some(NonDir { ref entry, ref binding })) if entry.kind != EntrySym => {
                            (mode & PERM_MODE_MASK) != (entry.mode & PERM_MODE_MASK)
                                || !lower_leaf(entry, &binding.tree_ref)
                                    .is_some_and(|parent_ref| lower_ref_same(&lower_ref, &parent_ref))
                        }
                        _ => true,
                    };
                    let has_explicit_mode = differs_from_parent || self.dirty_r().contains(&rel_path);
                    if !explicit_mtime && !snapped_mtime && !has_explicit_mode {
                        continue;
                    }
                    LowerFileMeta {
                        lower_ref,
                        size,
                        mode,
                        mtime,
                        mtime_nsec,
                        has_explicit_mtime: explicit_mtime,
                        snapped_mtime,
                        has_explicit_mode,
                    }
                }
                Symlink => {
                    let st = node.lock_state();
                    if in_upper
                        && !st.is_managed_link
                        && let Some(target) = st.symlink_target.clone()
                    {
                        SnapSym { target, mode, mtime, mtime_nsec }
                    } else if !in_upper
                        && (explicit_mtime || snapped_mtime)
                        && let Some(lower_ref) = st.lower_ref.clone()
                    {
                        LowerFileMeta {
                            lower_ref,
                            size,
                            mode,
                            mtime,
                            mtime_nsec,
                            has_explicit_mtime: explicit_mtime,
                            snapped_mtime,
                            has_explicit_mode: false,
                        }
                    } else {
                        continue;
                    }
                }
                Directory => {
                    let (opaque, whiteouts, sub_children, lower_ref) = {
                        let st = node.lock_state();
                        let dir = st.dir.as_ref().expect("dir node has dir state");
                        (dir.opaque, dir.whiteouts.clone(), dir.child_pairs(), st.lower_ref.clone())
                    };
                    let is_relocated = match &lower_ref {
                        Some(Dirs(b)) if !opaque && !b.is_empty() => {
                            parent_relocated
                                || !matches!(
                                    self.resolve_lower_path(cur_root, &rel_path),
                                    Ok(Some(Dir { sub_bindings, .. })) if lower_dirs_same(b, &sub_bindings)
                                )
                        }
                        _ => false,
                    };
                    let own_bindings: &[LowerDirBinding] = match &lower_ref {
                        Some(Dirs(b)) if !opaque => b.as_slice(),
                        _ => &[],
                    };
                    let mut sub_entries = vec![];
                    self.collect_snapshot_children(
                        &rel_path,
                        &sub_children,
                        cur_root,
                        own_bindings,
                        parent_relocated || opaque || is_relocated,
                        &mut sub_entries,
                    );
                    let dir_mode_changed = match self.resolve_from_lower_layers(parent_bindings, name) {
                        Ok(Some(Dir { entry, .. })) => {
                            (mode & PERM_MODE_MASK) != (mode_or(entry.mode, DEFAULT_DIR_MODE) & PERM_MODE_MASK)
                        }
                        _ => (mode & PERM_MODE_MASK) != DEFAULT_DIR_MODE,
                    };
                    let relocated_lref = is_relocated.then_some(lower_ref).flatten();
                    if in_upper
                        || opaque
                        || !whiteouts.is_empty()
                        || explicit_mtime
                        || dir_mode_changed
                        || !sub_entries.is_empty()
                        || relocated_lref.is_some()
                        || self.dirty_r().contains(&rel_path)
                    {
                        out.push(SnapshotEntry {
                            rel_path,
                            kind: SnapDir {
                                mode,
                                mtime,
                                mtime_nsec,
                                in_upper,
                                has_explicit_mtime: explicit_mtime,
                                has_explicit_mode: dir_mode_changed,
                                opaque,
                                whiteouts,
                                lower_ref: relocated_lref,
                            },
                        });
                        out.extend(sub_entries);
                    }
                    continue;
                }
            };
            out.push(SnapshotEntry { rel_path, kind });
        }
    }

    /// Push each path whose lower entry differs between the stacks `old` and `new`, with every
    /// file below a directory that appeared or went away. Identical subtrees are skipped, so the
    /// cost follows the changed directories, not the tree size. Collects old and new symlinks.
    fn lower_diff_paths(
        &self,
        old: &[LowerDirBinding],
        new: &[LowerDirBinding],
        prefix: &str,
        out: &mut Vec<String>,
        old_syms: &mut Vec<(String, String)>,
        new_syms: &mut Vec<(String, String)>,
    ) -> VfsResult<()> {
        if same_bindings(old, new) {
            return Ok(());
        }
        for name in self.lower_names::<BTreeSet<_>>(old.iter().chain(new), |_| true)? {
            let rel = join_rel(prefix, &name);
            match (self.resolve_from_lower_layers(old, &name)?, self.resolve_from_lower_layers(new, &name)?) {
                (Some(Dir { sub_bindings: a, .. }), Some(Dir { sub_bindings: b, .. })) => {
                    self.lower_diff_paths(&a, &b, &rel, out, old_syms, new_syms)?;
                }
                (Some(NonDir { entry: a, .. }), Some(NonDir { entry: b, .. }))
                    if a.kind == b.kind
                        && a.mode == b.mode
                        && a.git_oid == b.git_oid
                        && a.object_id == b.object_id
                        && a.symlink_target == b.symlink_target => {}
                (None, None) => {}
                (a, b) => {
                    out.push(rel.clone());
                    for (side, is_new) in [(a, false), (b, true)] {
                        match side {
                            Some(NonDir { entry, binding }) if entry.kind == EntrySym => {
                                let tgt = self.lower_sym(&entry, &binding)?;
                                (if is_new { &mut *new_syms } else { &mut *old_syms }).push((rel.clone(), tgt));
                            }
                            Some(Dir { sub_bindings, .. }) => {
                                let (lo, hi): (&[_], &[_]) = if is_new { (&[], &sub_bindings) } else { (&sub_bindings, &[]) };
                                self.lower_diff_paths(lo, hi, &rel, out, old_syms, new_syms)?;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn inspect_sym_view(&self, old_root: Option<&[LowerDirBinding]>, rel: &str, skip_live: &str) -> Option<SymView> {
        if rel.is_empty() {
            return Some(Folder);
        }
        if let Some(root) = old_root {
            match self.resolve_lower_path(root, rel).ok()? {
                Some(Dir { .. }) => return Some(Folder),
                Some(NonDir { entry, binding }) if entry.kind == EntrySym => {
                    return self.lower_sym(&entry, &binding).ok().map(Link);
                }
                Some(NonDir { .. }) => return Some(Leaf),
                None if rel == skip_live => return None,
                None => {}
            }
        }
        let node = self.resolve_path(rel)?;
        match node.kind {
            Regular => Some(Leaf),
            Directory => Some(Folder),
            Symlink => self.readlink_node(&node).ok().map(Link),
        }
    }

    fn list_sym_dir(&self, old_root: Option<&[LowerDirBinding]>, rel: &str) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        if let Some(root) = old_root {
            let b = if rel.is_empty() {
                root.to_vec()
            } else if let Ok(Some(Dir { sub_bindings, .. })) = self.resolve_lower_path(root, rel) {
                sub_bindings
            } else {
                vec![]
            };
            if !b.is_empty() {
                names.extend(self.lower_names::<BTreeSet<_>>(&b, |_| true).unwrap_or_default());
            }
        }
        if let Some(node) = self.resolve_path(rel)
            && node.kind == Directory
        {
            let st = node.lock_state();
            if let Some(d) = st.dir.as_ref() {
                names.extend(d.children.keys().cloned());
                let (opaque, whiteouts, bindings) = (d.opaque, d.whiteouts.clone(), lower_dirs_of(&st.lower_ref));
                drop(st);
                if old_root.is_none() && !opaque && !bindings.is_empty() {
                    names.extend(self.lower_names::<BTreeSet<_>>(&bindings, |n| !whiteouts.contains(n)).unwrap_or_default());
                }
            }
        }
        names
    }

    fn record_retired_symlink(&self, rel: &str, node: &Arc<Inode>) {
        if node.kind == Symlink
            && let Ok(tgt) = self.readlink_node(node)
        {
            self.retired_l().insert((rel.into(), tgt, false));
        }
    }

    fn strip_mount_prefix<'a>(&self, abs: &'a str) -> Option<&'a str> {
        self.mount_prefixes
            .read()
            .unwrap()
            .iter()
            .find_map(|p| abs.strip_prefix(p.as_str()).and_then(|r| if r.is_empty() { Some("") } else { r.strip_prefix('/') }))
    }

    fn collect_lower_symlinks(&self, bindings: &[LowerDirBinding], prefix: &str, out: &mut Vec<(String, String)>) {
        for name in self.lower_names::<BTreeSet<_>>(bindings, |_| true).unwrap_or_default() {
            let rel = join_rel(prefix, &name);
            match self.resolve_from_lower_layers(bindings, &name) {
                Ok(Some(Dir { sub_bindings, .. })) => self.collect_lower_symlinks(&sub_bindings, &rel, out),
                Ok(Some(NonDir { entry, binding })) if entry.kind == EntrySym => {
                    if let Ok(t) = self.lower_sym(&entry, &binding) {
                        out.push((rel, t));
                    }
                }
                _ => {}
            }
        }
    }

    fn collect_symlink_targets(
        &self,
        old_root: Option<&[LowerDirBinding]>,
        seeds: &[(String, String)],
        extra_links: &HashMap<&str, Vec<&str>>,
        require_hit: Option<&HashSet<String>>,
        out: &mut BTreeSet<String>,
    ) {
        let (mut seen_dirs, mut seen_seeds, mut work) = (HashSet::new(), HashSet::new(), VecDeque::new());
        for (l, t) in seeds {
            let h = require_hit.is_none();
            if seen_seeds.insert((l.clone(), t.clone(), h)) {
                work.push_back((l.clone(), t.clone(), h));
            }
        }
        let push = |st: &mut (VecDeque<_>, HashSet<_>, usize),
                    mut base: Vec<String>,
                    tail: &VecDeque<String>,
                    tgt: &str,
                    hit: bool,
                    hops: usize,
                    spec: bool| {
            if tgt.is_empty() || hops > 40 || (spec && st.2 >= 512) {
                return;
            }
            let Some(ns) = (if tgt.starts_with('/') {
                base.clear();
                self.strip_mount_prefix(tgt)
            } else {
                Some(tgt)
            }) else {
                return;
            };
            let mut pend = tail.clone();
            for part in ns.split('/').rev() {
                pend.push_front(part.to_string());
            }
            let key = (base.join("/"), pend.clone(), hit);
            if (!spec || !st.1.contains(&(key.clone(), false))) && st.1.insert((key, spec)) {
                st.2 += usize::from(spec);
                let item = (base, pend, hit, hops, spec);
                if spec { st.0.push_back(item) } else { st.0.push_front(item) }
            }
        };
        let empty = VecDeque::new();
        while let Some((l, t, init_hit)) = work.pop_front() {
            let mut st = (VecDeque::new(), HashSet::new(), 0usize);
            let base = l.rsplit_once('/').map_or(vec![], |(p, _)| path_parts(p).into_iter().map(String::from).collect());
            push(&mut st, base, &empty, &t, init_hit, 0, false);
            while let Some((mut resolved, mut pending, mut hit, hops, in_spec)) = st.0.pop_front() {
                loop {
                    let Some(seg) = pending.pop_front() else {
                        let cur = resolved.join("/");
                        if hit && matches!(self.inspect_sym_view(old_root, &cur, &l), Some(Folder)) {
                            let mut dstack = vec![cur];
                            while let Some(drel) = dstack.pop() {
                                if !seen_dirs.insert(drel.clone()) {
                                    continue;
                                }
                                for child in self.list_sym_dir(old_root, &drel) {
                                    let crel = join_rel(&drel, &child);
                                    match self.inspect_sym_view(old_root, &crel, &l) {
                                        Some(Leaf) => {
                                            out.insert(crel);
                                        }
                                        Some(Folder) => dstack.push(crel),
                                        Some(Link(t)) if seen_seeds.insert((crel.clone(), t.clone(), true)) => {
                                            work.push_back((crel, t, true));
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        break;
                    };
                    if seg.is_empty() || seg == "." {
                        continue;
                    }
                    if seg == ".." {
                        if resolved.pop().is_none() {
                            break;
                        }
                        continue;
                    }
                    resolved.push(seg);
                    let cur = resolved.join("/");
                    let parent = &resolved[..resolved.len() - 1];
                    hit |= require_hit.is_some_and(|ch| ch.contains(&cur));
                    let view = self.inspect_sym_view(old_root, &cur, &l);
                    if let Some(Link(ref next)) = view {
                        push(&mut st, parent.to_vec(), &pending, next, hit, hops + 1, in_spec);
                    }
                    if let Some(alts) = extra_links.get(cur.as_str()) {
                        for &alt in alts {
                            push(&mut st, parent.to_vec(), &pending, alt, hit, hops + 1, true);
                        }
                    }
                    match view {
                        Some(Folder) => {}
                        Some(Leaf) if pending.is_empty() => {
                            if hit {
                                out.insert(cur);
                            }
                            break;
                        }
                        _ => break,
                    }
                }
            }
        }
    }

    fn reported_mtime(&self, node: &Inode) -> (i64, u32) {
        if node.is_upper() || node.explicit_mtime() || node.is_snapped() {
            node.get_mtime()
        } else {
            self.mtime_policy.lower_mtime(node.get_mtime())
        }
    }

    fn has_lower(&self, root: &[LowerDirBinding], rel: &str) -> bool {
        matches!(self.resolve_lower_path(root, rel), Ok(Some(_)))
    }

    fn stamp_changed_symlink_targets(
        &self,
        old_root: &[LowerDirBinding],
        new_root: &[LowerDirBinding],
        old_syms: &[(String, String)],
        new_syms: &[(String, String)],
        targets: &mut Vec<InvalidationTarget>,
        affected: &mut HashSet<String>,
    ) {
        let mut extra_links: HashMap<&str, Vec<&str>> = HashMap::new();
        for (l, t) in old_syms.iter().chain(new_syms) {
            extra_links.entry(l.as_str()).or_default().push(t.as_str());
        }
        let mut paths = BTreeSet::new();
        // Resolve old symlinks against both old base and live upper overrides, plus new symlinks.
        for view in [Some(old_root), None] {
            self.collect_symlink_targets(view, old_syms, &extra_links, None, &mut paths);
        }
        self.collect_symlink_targets(None, new_syms, &extra_links, None, &mut paths);
        // Also resolve unchanged tracked symlinks whose resolution traverses a changed symlink.
        let changed: HashSet<_> = old_syms.iter().chain(new_syms).map(|(l, _)| l.clone()).collect();
        let mut all_syms = vec![];
        self.collect_lower_symlinks(old_root, "", &mut all_syms);
        for n in self.slab.all_non_root_inodes() {
            if n.kind == Symlink
                && !is_managed(&n)
                && let Some(p) = self.slab.path_of(n.ino)
                && self.has_lower(old_root, &p)
                && let Ok(t) = self.readlink_node(&n)
            {
                all_syms.push((p, t));
            }
        }
        all_syms.retain(|(l, _)| !changed.contains(l));
        if !all_syms.is_empty() {
            for view in [Some(old_root), None] {
                self.collect_symlink_targets(view, &all_syms, &extra_links, Some(&changed), &mut paths);
            }
        }
        if paths.is_empty() {
            return;
        }
        // Files the new base does not hold (ignored build outputs, untracked files) keep their times.
        let tracked = |rel: &str| matches!(self.resolve_lower_path(new_root, rel), Ok(Some(NonDir { .. })));
        let mut set = BTreeMap::new();
        for rel in paths {
            let Some(node) = self.resolve_path(&rel).filter(|n| n.kind == Regular && tracked(&rel)) else { continue };
            set.insert(node.ino, (time_ns(self.reported_mtime(&node)), node, rel));
        }
        // Preserve relative ordering against tracked files modified/touched/snapped since baseline
        // that are newer than the oldest stamped target so stale outputs never overtake newer inputs.
        let Some(floor) = set.values().map(|v| v.0).min() else { return };
        for node in self.slab.all_non_root_inodes() {
            let at = time_ns(self.reported_mtime(&node));
            if node.kind == Regular
                && at > floor
                && (node.is_upper() || node.explicit_mtime() || node.is_snapped())
                && let Some(rel) = self.slab.path_of(node.ino)
                && tracked(&rel)
            {
                set.entry(node.ino).or_insert((at, node, rel));
            }
        }
        let mut order: Vec<_> = set.into_values().collect();
        order.sort_by_key(|v| v.0);
        let (mut next, mut prev) = (time_ns(self.now()), None);
        for (at, node, rel) in order {
            if prev.is_some_and(|p| p != at) {
                next = next.saturating_add(1);
            }
            (prev, next) = (Some(at), next.max(at.saturating_add(1)));
            if !node.is_upper() {
                node.set_explicit_mtime(false);
                node.set_snapped(true);
            }
            node.set_mtime(ns_time(next));
            node.touch();
            node.ctime_ns.fetch_max(next, AcqRel);
            let parent_ino = self.slab.parent_of(node.ino).unwrap_or(ROOT_INO);
            targets.push(inval(parent_ino, rel.rsplit('/').next().unwrap_or(&rel), Some(node.ino)));
            affected.insert(rel);
        }
    }

    fn resolve_lower_path(&self, root_bindings: &[LowerDirBinding], rel_path: &str) -> VfsResult<Option<ResolvedLower>> {
        let parts = path_parts(rel_path);
        let Some((&last, parents)) = parts.split_last() else {
            return Ok(None);
        };
        let mut cur = root_bindings.to_vec();
        for seg in parents {
            match self.resolve_from_lower_layers(&cur, seg)? {
                Some(Dir { sub_bindings, .. }) => cur = sub_bindings,
                _ => return Ok(None),
            }
        }
        self.resolve_from_lower_layers(&cur, last)
    }

    fn materialize_leaf_to_upper(&self, node: &Arc<Inode>) -> VfsResult<()> {
        node.touch();
        match node.kind {
            Regular if !node.is_upper() => {
                let _ = self.ensure_writable_upper(node)?;
            }
            Symlink if !node.is_upper() => {
                let target = self.readlink_node(node)?;
                node.lock_state().symlink_target.get_or_insert(target);
                node.set_upper(true);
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
                let Some(node) = self.slab.get(cur_ino) else {
                    return false;
                };
                let st = node.lock_state();
                let Some(d) = st.dir.as_ref() else {
                    return false;
                };
                if let Some(&cino) = d.children.get(seg) {
                    cur_ino = cino;
                    continue;
                }
                if d.opaque || d.whiteouts.contains(seg) {
                    return false;
                }
                match &st.lower_ref {
                    Some(Dirs(v)) if !v.is_empty() => v.clone(),
                    _ => return false,
                }
            };
            match self.resolve_from_lower_layers(&bindings, seg) {
                Ok(Some(Dir { sub_bindings, .. })) => lower_only = Some(sub_bindings),
                Ok(Some(NonDir { .. })) => lower_only = Some(vec![]),
                _ => return false,
            }
        }
        true
    }

    fn resolve_lower_leaf_ref(
        &self,
        node: &Arc<Inode>,
        new_root: &[LowerDirBinding],
        rel_path: &str,
    ) -> Option<(LowerRef, bool)> {
        let Ok(Some(NonDir { entry, binding })) = self.resolve_lower_path(new_root, rel_path) else {
            return None;
        };
        match node.kind {
            Regular if entry.kind != EntrySym => {
                let cur_mode = node.get_mode();
                let lower_exec = entry.kind == EntryKind::Executable || (entry.mode & 0o111) != 0;
                let mode_ok = match binding.tree_ref {
                    Git(_) => ((cur_mode & 0o111) != 0) == lower_exec,
                    _ => (cur_mode & 0o777) == (entry.mode & 0o777),
                };
                Some((lower_leaf(&entry, &binding.tree_ref)?, mode_ok))
            }
            Symlink if entry.kind == EntrySym && !is_managed(node) => Some((lower_leaf(&entry, &binding.tree_ref)?, true)),
            _ => None,
        }
    }

    fn lower_blob_matches_new(&self, node: &Arc<Inode>, new_root: &[LowerDirBinding], rel_path: &str) -> Option<bool> {
        let (new_lref, mode_ok) = self.resolve_lower_leaf_ref(node, new_root, rel_path)?;
        let old_lref = node.lock_state().lower_ref.clone()?;
        lower_ref_same(&old_lref, &new_lref).then_some(mode_ok)
    }

    fn preflight_lower_entry(&self, bindings: &[LowerDirBinding], name: &str) -> VfsResult<()> {
        match self.resolve_from_lower_layers(bindings, name)? {
            Some(Dir { sub_bindings, .. }) => {
                for n in self.lower_names::<BTreeSet<_>>(&sub_bindings, |_| true)? {
                    self.preflight_lower_entry(&sub_bindings, &n)?;
                }
            }
            Some(NonDir { entry, binding }) => match lower_leaf(&entry, &binding.tree_ref) {
                None | Some(SymlinkInline(_)) => {}
                Some(SymlinkGit(oid)) => {
                    self.tree_cache.read_git_symlink(&self.pool, &oid)?;
                }
                lref => {
                    self.read_lower_blob(lref.as_ref())?;
                }
            },
            None => {}
        }
        Ok(())
    }

    fn classify_dir_refresh(
        &self,
        dir_ino: u64,
        dir_node: &Inode,
        dir_rel: &str,
        parent_opaque: bool,
        old_root: &[LowerDirBinding],
        new_root: &[LowerDirBinding],
        is_anc: impl Fn(&str) -> bool,
    ) -> VfsResult<(
        bool,
        Vec<LowerDirBinding>,
        HashSet<String>,
        Vec<(String, u64)>,
        Option<Vec<LowerDirBinding>>,
        Option<u32>,
        bool,
        bool,
        bool,
        bool,
    )> {
        let (is_opaque, cur_bindings, whiteouts, child_pairs) = {
            let st = dir_node.lock_state();
            let d = st.dir_ref()?;
            (d.opaque, lower_dirs_of(&st.lower_ref), d.whiteouts.clone(), d.child_pairs())
        };
        let (mut new_bindings, mut new_dir_mode, mut same_as_new, mut dir_was_detached, mut dir_stays_opaque, mut dir_relocated) =
            (None, None, false, false, false, false);
        if dir_ino != ROOT_INO {
            if let Some(Dir { entry, sub_bindings, .. }) = self.resolve_lower_path(new_root, dir_rel)? {
                new_dir_mode = Some(mode_or(entry.mode, DEFAULT_DIR_MODE));
                new_bindings = Some(sub_bindings);
            }
            dir_relocated = !cur_bindings.is_empty()
                && !matches!(
                    self.resolve_lower_path(old_root, dir_rel)?,
                    Some(Dir { sub_bindings, .. }) if lower_dirs_same(&cur_bindings, &sub_bindings)
                );
            same_as_new = !parent_opaque
                && !is_opaque
                && !cur_bindings.is_empty()
                && new_bindings.as_deref().is_some_and(|nb| lower_dirs_same(&cur_bindings, nb));
            if !same_as_new {
                dir_was_detached = parent_opaque || is_opaque || dir_relocated;
                if dir_was_detached {
                    dir_stays_opaque = parent_opaque || new_bindings.is_none() || !is_anc(dir_rel);
                }
            }
        }
        Ok((
            is_opaque,
            cur_bindings,
            whiteouts,
            child_pairs,
            new_bindings,
            new_dir_mode,
            same_as_new,
            dir_was_detached,
            dir_stays_opaque,
            dir_relocated,
        ))
    }

    fn preflight_detached_dirs(
        &self,
        dir_ino: u64,
        dir_rel: &str,
        parent_opaque: bool,
        parent_reloc: bool,
        old_root: &[LowerDirBinding],
        new_root: &[LowerDirBinding],
        clear_paths: &[String],
    ) -> VfsResult<()> {
        let Some(dir_node) = self.slab.get(dir_ino) else {
            return Ok(());
        };
        let is_anc =
            |rel: &str| clear_paths.iter().any(|c| c.len() > rel.len() && c.starts_with(rel) && c.as_bytes()[rel.len()] == b'/');
        let (
            is_opaque,
            cur_bindings,
            whiteouts,
            child_pairs,
            new_bindings,
            _,
            _,
            dir_was_detached,
            dir_stays_opaque,
            dir_relocated,
        ) = self.classify_dir_refresh(dir_ino, &dir_node, dir_rel, parent_opaque, old_root, new_root, is_anc)?;
        let sub_reloc = parent_reloc || dir_relocated;
        if dir_was_detached {
            if !dir_stays_opaque && let Some(ref nb) = new_bindings {
                for b in nb {
                    let _ = self.tree_cache.get_tree(&self.pool, &b.tree_ref)?;
                }
            }
            if !is_opaque && !cur_bindings.is_empty() {
                let child_names: HashSet<_> = child_pairs.iter().map(|(k, _)| k.as_str()).collect();
                let unloaded = |n: &String| !whiteouts.contains(n) && !child_names.contains(n.as_str());
                for name in self.lower_names::<BTreeSet<_>>(&cur_bindings, unloaded)? {
                    self.preflight_lower_entry(&cur_bindings, &name)?;
                }
            }
        } else {
            if sub_reloc && !dir_stays_opaque && !is_opaque && !cur_bindings.is_empty() {
                let child_names: HashSet<_> = child_pairs.iter().map(|(k, _)| k.as_str()).collect();
                let need = |n: &String| {
                    !whiteouts.contains(n)
                        && !child_names.contains(n.as_str())
                        && ({
                            let full = join_rel(dir_rel, n);
                            clear_paths.iter().any(|c| c == &full) || is_anc(&full)
                        })
                };
                for name in self.lower_names::<BTreeSet<_>>(&cur_bindings, need)? {
                    self.preflight_lower_entry(&cur_bindings, &name)?;
                }
            }
            for w in &whiteouts {
                let full = join_rel(dir_rel, w);
                if clear_paths.iter().any(|c| c == &full) || is_anc(&full) {
                    let _ = self.resolve_lower_path(new_root, &full)?;
                }
            }
        }
        for (cname, cino) in child_pairs {
            let Some(child) = self.slab.get(cino) else {
                continue;
            };
            let crel = join_rel(dir_rel, &cname);
            if child.kind == Directory {
                self.preflight_detached_dirs(cino, &crel, dir_stays_opaque, sub_reloc, old_root, new_root, clear_paths)?;
            } else if !child.is_upper()
                && (dir_stays_opaque
                    || (self.lower_blob_matches_new(&child, new_root, &crel).is_none()
                        && (dir_was_detached
                            || clear_paths.iter().any(|c| c == &crel)
                            || self.dirty_r().contains(&crel)
                            || child.explicit_mtime()
                            || child.writers() > 0)))
            {
                if child.kind == Regular {
                    let _ = self.read_lower_blob(child.lock_state().lower_ref.as_ref())?;
                } else if child.kind == Symlink {
                    let _ = self.readlink_node(&child)?;
                }
            }
        }
        Ok(())
    }

    fn refresh_dir_in_place(
        &self,
        dir_ino: u64,
        dir_rel: &str,
        parent_opaque: bool,
        parent_reloc_ts: Option<(i64, u32)>,
        ctx: &mut RefreshCtx<'_>,
    ) -> VfsResult<()> {
        let Some(dir_node) = self.slab.get(dir_ino) else {
            return Ok(());
        };
        let is_anc = |rel: &str| {
            ctx.clear_paths.iter().any(|c| c.len() > rel.len() && c.starts_with(rel) && c.as_bytes()[rel.len()] == b'/')
        };
        let (
            is_opaque,
            cur_bindings,
            whiteouts,
            orig_children,
            new_bindings,
            new_dir_mode,
            same_as_new,
            dir_was_detached,
            dir_stays_opaque,
            dir_relocated,
        ) = self.classify_dir_refresh(dir_ino, &dir_node, dir_rel, parent_opaque, ctx.old_root, ctx.new_root, is_anc)?;
        let sub_reloc_ts = if dir_relocated {
            let dts = ns_time(dir_node.ctime_ns.load(Acquire)).max((self.baseline_mtime(), 1));
            Some(parent_reloc_ts.map_or(dts, |p| p.max(dts)))
        } else {
            parent_reloc_ts
        };

        if !is_opaque && !cur_bindings.is_empty() && (dir_was_detached || (sub_reloc_ts.is_some() && !dir_stays_opaque)) {
            let child_names: HashSet<_> = orig_children.iter().map(|(k, _)| k.as_str()).collect();
            let need = |n: &String| {
                !whiteouts.contains(n)
                    && !child_names.contains(n.as_str())
                    && (dir_was_detached || {
                        let full = join_rel(dir_rel, n);
                        ctx.clear_set.contains(full.as_str()) || is_anc(&full)
                    })
            };
            for name in self.lower_names::<BTreeSet<_>>(&cur_bindings, need)? {
                self.resolve_child(dir_ino, &name, false)?;
            }
        }
        if dir_ino != ROOT_INO && !same_as_new {
            if !ctx.preserve_upper_mtime || dir_was_detached || new_bindings.is_none() {
                dir_node.touch();
            }
            if !dir_was_detached {
                if new_bindings.is_none() {
                    dir_node.set_upper(true);
                }
                dir_node.lock_state().lower_ref = new_bindings.map(Dirs);
            } else if dir_stays_opaque {
                let mut st = dir_node.lock_state();
                if let Some(d) = st.dir.as_mut() {
                    d.opaque = true;
                    d.whiteouts.clear();
                }
                st.lower_ref = None;
                dir_node.set_upper(true);
            } else {
                let nb = new_bindings.as_ref().unwrap();
                let cur_children: HashSet<_> =
                    dir_node.state.lock().unwrap().dir.as_ref().map(|d| d.children.keys().cloned().collect()).unwrap_or_default();
                let comp_wos = self.lower_names(nb, |n| !cur_children.contains(n))?;
                let mut st = dir_node.lock_state();
                if let Some(d) = st.dir.as_mut() {
                    d.opaque = false;
                    d.whiteouts = comp_wos;
                }
                st.lower_ref = new_bindings.map(Dirs);
            }
        } else if dir_ino != ROOT_INO
            && ctx.new_baseline.is_some()
            && !dir_was_detached
            && let Some(nb) = new_bindings
        {
            dir_node.lock_state().lower_ref = Some(Dirs(nb));
        }

        // Phase 2: retain whiteouts (for non-detached dirs) and snapshot children.
        let child_pairs = {
            let mut st = dir_node.lock_state();
            let d = st.dir_mut()?;
            if !dir_was_detached {
                d.whiteouts.retain(|w| {
                    let full = join_rel(dir_rel, w);
                    let drop_wo = (ctx.clear_set.contains(full.as_str()) || is_anc(&full))
                        && matches!(self.resolve_lower_path(ctx.new_root, &full), Ok(None));
                    if drop_wo {
                        if !ctx.preserve_upper_mtime {
                            dir_node.touch();
                        }
                        ctx.dirty.remove(&full);
                        ctx.targets.push(inval(dir_ino, w.clone(), None));
                    }
                    !drop_wo
                });
            }
            bump_dir(d);
            d.child_pairs()
        };

        // Phase 3: reconcile children.
        for (cname, cino) in child_pairs {
            let crel = join_rel(dir_rel, &cname);
            let Some(child) = self.slab.get(cino) else {
                continue;
            };
            if child.kind == Directory {
                self.refresh_dir_in_place(cino, &crel, dir_stays_opaque, sub_reloc_ts, ctx)?;
                continue;
            }
            // A file open for writing can still change through a mapping: it stays attached and dirty.
            let open_rel = (child.writers() > 0).then(|| crel.clone());
            if ctx.clear_set.contains(crel.as_str()) && !dir_stays_opaque && child.writers() == 0 {
                if let Some((new_lref, new_size)) = self.inode_matches_new_lower(&child, ctx.new_root, &crel) {
                    self.fd_cache.drop_all_for_ino(cino);
                    let reported = self.reported_mtime(&child);
                    let was_upper = child.in_upper.swap(false, AcqRel);
                    let was_explicit = child.explicit_mtime();
                    let was_snapped = child.is_snapped();
                    let eff = reported.max(ns_time(child.ctime_ns.load(Acquire))).max(sub_reloc_ts.unwrap_or((0, 0)));
                    let keep_snapped = ctx.preserve_upper_mtime
                        && (was_upper || was_explicit || was_snapped || eff > (self.baseline_mtime(), 0));
                    let old_upper = {
                        let mut cst = child.lock_state();
                        cst.lower_ref = Some(new_lref);
                        cst.symlink_target = None;
                        if keep_snapped {
                            child.set_mtime(eff);
                        } else if let Some(nb) = ctx.new_baseline {
                            child.set_mtime((nb, 0));
                        }
                        child.set_explicit_mtime(false);
                        child.snapped_mtime.store(keep_snapped, Release);
                        child.size.store(new_size, Release);
                        cst.upper_rel_path.take().zip(cst.upper_epoch.take())
                    };
                    let _ = dir_node.lock_state().dir.as_mut().is_some_and(|d| d.whiteouts.remove(&cname));
                    if !keep_snapped {
                        child.touch();
                        dir_node.touch();
                    } else if eff > ns_time(child.ctime_ns.load(Acquire)) {
                        child.touch();
                    }
                    if let Some(u) = old_upper {
                        ctx.deferred_upper.push(u);
                    }
                    ctx.dirty.remove(&crel);
                    ctx.targets.push(inval(dir_ino, cname, Some(cino)));
                } else if !child.is_upper() {
                    if self.lower_blob_matches_new(&child, ctx.new_root, &crel).is_none() {
                        self.materialize_leaf_to_upper(&child)?;
                    }
                    ctx.dirty.insert(crel);
                }
            } else if !child.is_upper() {
                if dir_stays_opaque {
                    self.materialize_leaf_to_upper(&child)?;
                    ctx.dirty.insert(crel);
                } else if let Some(mode_ok) = self.lower_blob_matches_new(&child, ctx.new_root, &crel) {
                    if !ctx.preserve_upper_mtime {
                        let was_snapped = child.snapped_mtime.swap(false, AcqRel);
                        if !child.explicit_mtime()
                            && let Ok(Some(NonDir { entry, binding })) = self.resolve_lower_path(ctx.new_root, &crel)
                        {
                            let prev = child.get_mtime();
                            let old_rep = if was_snapped {
                                prev
                            } else {
                                (if prev > (0, 0) { prev } else { (ctx.old_baseline, 0) }).min((ctx.old_baseline, 0))
                            };
                            let new_t = lower_time(&entry, binding.default_mtime);
                            child.set_mtime(new_t);
                            if self.mtime_policy.lower_mtime(new_t) != old_rep {
                                child.touch();
                                ctx.targets.push(inval(dir_ino, cname.clone(), Some(cino)));
                            }
                        }
                    }
                    if dir_was_detached && !mode_ok {
                        ctx.dirty.insert(crel);
                    }
                } else if dir_was_detached
                    || ctx.dirty.contains(&crel)
                    || child.explicit_mtime()
                    || self.lower_blob_matches_new(&child, ctx.old_root, &crel).is_none()
                {
                    self.materialize_leaf_to_upper(&child)?;
                    ctx.dirty.insert(crel);
                } else if open_rel.is_some() {
                    self.materialize_leaf_to_upper(&child)?;
                } else {
                    if let Some(d) = dir_node.lock_state().dir.as_mut() {
                        d.children.remove(&cname);
                    }
                    self.detach_inode(&child, dir_ino);
                    dir_node.touch();
                    ctx.targets.push(inval(dir_ino, cname, Some(cino)));
                }
            }
            if let Some(rel) = open_rel {
                ctx.dirty.insert(rel);
            }
        }

        // Phase 4: demote directory `in_upper` without wiping explicit dir chmod/mtime.
        if dir_ino != ROOT_INO
            && !dir_stays_opaque
            && let Some(lower_mode) = new_dir_mode
            && (ctx.clear_set.contains(dir_rel) || is_anc(dir_rel))
        {
            let dir_clean = dir_node.lock_state().dir.as_ref().is_some_and(|d| {
                !d.opaque
                    && d.whiteouts.is_empty()
                    && d.children.iter().all(|(cname, &ino)| {
                        let crel = join_rel(dir_rel, cname);
                        self.slab.get(ino).is_none_or(|n| {
                            !n.is_upper()
                                && n.writers() == 0
                                && (n.kind == Directory || !n.explicit_mtime())
                                && !ctx.dirty.contains(&crel)
                        })
                    })
            });
            if dir_clean {
                if !ctx.preserve_upper_mtime {
                    dir_node.touch();
                }
                dir_node.set_upper(false);
                let mode_matches = (dir_node.get_mode() & 0o777) == (lower_mode & 0o777);
                if ctx.clear_set.contains(dir_rel) || mode_matches {
                    if ctx.clear_set.contains(dir_rel) && !ctx.preserve_upper_mtime {
                        dir_node.set_explicit_mtime(false);
                    }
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
    ) -> Option<(LowerRef, u64)> {
        let (new_lref, mode_ok) = self.resolve_lower_leaf_ref(node, new_root_bindings, rel_path)?;
        if !mode_ok {
            return None;
        }
        match node.kind {
            Regular => {
                if !node.is_upper() {
                    let old_lref = node.lock_state().lower_ref.clone()?;
                    if lower_ref_same(&old_lref, &new_lref) {
                        return Some((new_lref, node.get_size()));
                    }
                    let new_bytes = self.read_lower_blob(Some(&new_lref)).ok()?;
                    let old_bytes = self.read_lower_blob(Some(&old_lref)).ok()?;
                    return (*old_bytes == *new_bytes).then_some((new_lref, new_bytes.len() as u64));
                }
                let cur_sz = node.get_size();
                if let Ok(Some(NonDir { entry, .. })) = self.resolve_lower_path(new_root_bindings, rel_path)
                    && entry.size > 0
                    && cur_sz != entry.size
                {
                    return None;
                }
                let urel = node.lock_state().upper_rel_path.clone()?;
                let mut cur_bytes = fs::read(self.epochs_r().resolve_upper_path(&urel)).ok()?;
                cur_bytes.truncate(usize::try_from(cur_sz).ok()?);
                if let GitBlob(oid) = &new_lref {
                    return (layr_objects::git_hash_with(oid.algo(), layr_objects::GitObjKind::Blob, &cur_bytes) == *oid)
                        .then_some((new_lref, cur_bytes.len() as u64));
                }
                let new_bytes = self.read_lower_blob(Some(&new_lref)).ok()?;
                (cur_bytes == *new_bytes).then_some((new_lref, new_bytes.len() as u64))
            }
            Symlink => {
                if !node.is_upper() && node.lock_state().lower_ref.as_ref().is_some_and(|old| lower_ref_same(old, &new_lref)) {
                    return Some((new_lref, node.get_size()));
                }
                let cur_target = self.readlink_node(node).ok()?;
                let new_target = self.lower_symlink_target(Some(new_lref.clone())).ok()?;
                (cur_target == new_target).then_some((new_lref, new_target.len() as u64))
            }
            _ => None,
        }
    }

    fn detach_all_non_root_inodes(&self, clear_upper: bool) {
        self.fd_cache.clear();
        self.readdir_cache.clear();
        // Every generation changes below, so no stored attribute stays reachable.
        self.xattrs_l().clear();
        for node in self.slab.all_non_root_inodes() {
            let prev_parent = node.parent_ino.load(Acquire);
            {
                let mut st = node.lock_state();
                st.attached = false;
                if prev_parent != 0 {
                    st.detached_parent_ino = prev_parent;
                }
                if clear_upper {
                    st.upper_rel_path = None;
                    st.upper_epoch = None;
                    node.set_upper(false);
                }
            }
            node.parent_ino.store(0, Release);
            if node.lookup_count() == 0 {
                self.free_inode(node.ino);
            }
        }
        self.slab.bump_all_generations();
    }

    fn restore_overlay_snapshot(&self, snap: &OverlaySnapshot, reconcile_managed: bool) -> VfsResult<()> {
        let old_dirty = self.dirty_r().clone();
        self.detach_all_non_root_inodes(false);

        // Restore root directory state.
        let root_bindings = self.root_bindings();
        {
            let root = self.slab.root();
            root.mode.store(snap.root_mode, Release);
            root.set_mtime(snap.root_mtime);
            root.has_explicit_mtime.store(snap.root_explicit_mtime, Release);
            let mut rst = root.lock_state();
            rst.lower_ref = Some(Dirs(root_bindings.clone()));
            rst.dir = Some(DirState {
                children: BTreeMap::new(),
                whiteouts: snap.root_whiteouts.clone(),
                opaque: snap.root_opaque,
                version: 1,
            });
        }

        // Restore snapshot entries (already ordered parent-before-child by pre-order DFS).
        for entry in &snap.entries {
            let (parent, base) = self.resolve_parent_dir(&entry.rel_path, Some((0, 0)))?;
            let init = match &entry.kind {
                UpperFile { upper_rel_path, upper_epoch, size, mode, mtime, mtime_nsec } => upper_file_init(
                    parent.ino,
                    base.clone(),
                    upper_rel_path.clone(),
                    *upper_epoch,
                    *size,
                    *mode,
                    (*mtime, *mtime_nsec),
                ),
                LowerFileMeta { lower_ref, size, mode, mtime, mtime_nsec, has_explicit_mtime, snapped_mtime, .. } => {
                    let kind = if matches!(lower_ref, SymlinkGit(_) | SymlinkInline(_)) { Symlink } else { Regular };
                    InodeInit {
                        size: *size,
                        mtime_nsec: *mtime_nsec,
                        has_explicit_mtime: *has_explicit_mtime,
                        snapped_mtime: *snapped_mtime,
                        lower_ref: Some(lower_ref.clone()),
                        ..inode_init(kind, parent.ino, base.clone(), *mode, *mtime)
                    }
                }
                SnapDir { mode, mtime, mtime_nsec, in_upper, has_explicit_mtime, opaque, lower_ref, .. } => {
                    let resolved_lref = if lower_ref.is_some() || *opaque {
                        lower_ref.clone()
                    } else if let Ok(Some(Dir { sub_bindings, .. })) = self.resolve_lower_path(&root_bindings, &entry.rel_path) {
                        Some(Dirs(sub_bindings))
                    } else {
                        None
                    };
                    InodeInit {
                        mtime_nsec: *mtime_nsec,
                        has_explicit_mtime: *has_explicit_mtime,
                        in_upper: *in_upper,
                        lower_ref: resolved_lref,
                        opaque: *opaque,
                        ..inode_init(Directory, parent.ino, base.clone(), *mode, *mtime)
                    }
                }
                SnapSym { target, mode, mtime, mtime_nsec } => {
                    sym_init(parent.ino, base.clone(), target.clone(), *mode, (*mtime, *mtime_nsec), false)
                }
            };
            let node = self.slab.alloc(init);
            if let SnapDir { whiteouts, .. } = &entry.kind
                && let Some(d) = node.lock_state().dir.as_mut()
            {
                d.whiteouts = whiteouts.clone();
            }
            parent.lock_state().dir_mut()?.children.insert(base, node.ino);
        }

        // Reconcile line-owned managed links against the checkpoint without displacing restored data.
        if reconcile_managed {
            self.reconcile_managed_links_for_snapshot(snap)?;
        }

        // Restore dirty paths & notify FsMonitorLog.
        *self.dirty_w() = snap.dirty_paths.clone();
        let affected: HashSet<_> = old_dirty.union(&snap.dirty_paths).cloned().collect();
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
            let mut ep = self.epochs_w();
            for op in ops {
                match op {
                    Create { upper_file, epoch, .. } | JWrite { upper_file, epoch, .. } | Truncate { upper_file, epoch, .. } => {
                        ep.observe_replayed_upper(*epoch, upper_file);
                        max_replayed_upper_epoch = max_replayed_upper_epoch.max(*epoch);
                    }
                    _ => {}
                }
            }
        }
        for op in ops {
            match op {
                ManagedLink { path, target, mtime_ns } => {
                    let norm = normalize_rel_path(path)?;
                    self.install_managed_link_entry(norm.clone(), target.clone());
                    self.materialize_managed_link(&norm, target, Some(ns_time(*mtime_ns)).filter(|t| *t != (0, 0)))?;
                }
                RemoveManagedLink { path, mtime_ns, whiteout } => {
                    let Ok(norm) = normalize_rel_path(path) else { continue };
                    self.forget_managed_link(&norm);
                    // As live: a name that holds anything else keeps it.
                    if self.resolve_path(&norm).is_none_or(|n| is_managed(&n)) {
                        self.replay_unlink(&norm, *mtime_ns, *whiteout, true)?;
                    }
                }
                Create { path, upper_file, epoch, mode, mtime, mtime_nsec } => {
                    let norm = normalize_rel_path(path)?;
                    self.replay_upper_file(&norm, upper_file, *epoch, 0, *mode, (*mtime, *mtime_nsec))?;
                    self.replay_entries_changed(&norm, (*mtime, *mtime_nsec));
                    self.mark_dirty_path(&norm);
                }
                JWrite { path, upper_file, epoch, size, mtime, mode, mtime_nsec } => {
                    let norm = normalize_rel_path(path)?;
                    self.replay_upper_file(&norm, upper_file, *epoch, *size, *mode, (*mtime, *mtime_nsec))?;
                    self.mark_dirty_path(&norm);
                }
                Truncate { path, upper_file, epoch, size, mtime, mtime_nsec } => {
                    let norm = normalize_rel_path(path)?;
                    let mode = self.resolve_path(&norm).map_or(0o644, |n| n.get_mode());
                    self.replay_upper_file(&norm, upper_file, *epoch, *size, mode, (*mtime, *mtime_nsec))?;
                    self.mark_dirty_path(&norm);
                }
                Mkdir { path, mode, mtime, opaque, mtime_nsec, clean } => {
                    let norm = normalize_rel_path(path)?;
                    let (parent, base) = self.resolve_parent_dir(&norm, Some((*mtime, *mtime_nsec)))?;
                    if let Ok(existing) = self.resolve_child(parent.ino, &base, false) {
                        if existing.kind == Directory {
                            existing.mode.store(*mode & 0o7777, Release);
                            existing.set_mtime((*mtime, *mtime_nsec));
                            existing.set_upper(true);
                            if *opaque && let Some(d) = existing.lock_state().dir.as_mut() {
                                d.opaque = true;
                            }
                            if !*clean {
                                self.mark_dirty_path(&norm);
                            }
                            continue;
                        }
                        self.detach_child_by_name(&parent, &base)?;
                    }
                    let node = self.slab.alloc(InodeInit {
                        in_upper: true,
                        opaque: *opaque,
                        mtime_nsec: *mtime_nsec,
                        ..inode_init(Directory, parent.ino, base.clone(), *mode, *mtime)
                    });
                    insert_dir_child(&parent, base, node.ino)?;
                    self.replay_entries_changed(&norm, (*mtime, *mtime_nsec));
                    if !*clean {
                        self.mark_dirty_path(&norm);
                    }
                }
                Unlink { path, mtime_ns } | Rmdir { path, mtime_ns } => self.replay_unlink(path, *mtime_ns, true, false)?,
                Rename { from, to, mtime_ns } => {
                    let (Ok(from), Ok(to)) = (normalize_rel_path(from), normalize_rel_path(to)) else { continue };
                    let at = ns_time(*mtime_ns);
                    let (src, dst) = match (self.resolve_parent_dir(&from, None), self.resolve_parent_dir(&to, Some(at))) {
                        (Ok(src), Ok(dst)) => (src, dst),
                        (Err(NotFound), Ok(_) | Err(NotFound)) | (Ok(_), Err(NotFound)) => continue,
                        (Err(e), _) | (_, Err(e)) => return Err(e),
                    };
                    match self.replay_rename_inner(&src.0, &src.1, &dst.0, &dst.1, *mtime_ns) {
                        Ok((src_is_dir, src_is_managed, dst_is_managed)) => {
                            self.move_managed_links(&from, &to, src_is_dir, src_is_managed, dst_is_managed);
                        }
                        Err(NotFound) => {}
                        Err(e) => return Err(e),
                    }
                    for path in [&from, &to] {
                        self.replay_entries_changed(path, at);
                        self.mark_dirty_path(path);
                    }
                }
                JSym { path, target, mtime, mtime_nsec } => {
                    let norm = normalize_rel_path(path)?;
                    let (parent, base) = self.resolve_parent_dir(&norm, Some((*mtime, *mtime_nsec)))?;
                    self.detach_child_by_name(&parent, &base)?;
                    let link =
                        self.slab.alloc(sym_init(parent.ino, base.clone(), target.clone(), 0o777, (*mtime, *mtime_nsec), false));
                    insert_dir_child(&parent, base, link.ino)?;
                    self.replay_entries_changed(&norm, (*mtime, *mtime_nsec));
                    self.mark_dirty_path(&norm);
                }
                Chmod { path, mode } => {
                    if let Ok(norm) = normalize_meta_path(path) {
                        if let Some(n) = self.resolve_path(&norm) {
                            n.mode.store(*mode & 0o7777, Release);
                        }
                        self.mark_dirty_path(&norm);
                    }
                }
                SetMtime { path, mtime, mtime_nsec, snapped } => {
                    if let Ok(norm) = normalize_meta_path(path)
                        && let Some(n) = self.resolve_path(&norm)
                    {
                        if *snapped {
                            if !n.is_upper() && !n.explicit_mtime() {
                                n.set_mtime((*mtime, *mtime_nsec));
                                n.set_snapped(true);
                            }
                        } else {
                            n.set_mtime((*mtime, *mtime_nsec));
                            n.set_explicit_mtime(true);
                            n.set_snapped(false);
                        }
                    }
                }
                EpochPush { epoch_id, label, timestamp } => {
                    let snap = self.capture_overlay_snapshot(label, *timestamp);
                    self.epochs_w().replay_push_checkpoint(*epoch_id, snap)?;
                }
                EpochRollback { target_epoch, new_active_epoch } => {
                    let snap = self.epochs_w().replay_rollback(*target_epoch, *new_active_epoch)?;
                    self.restore_overlay_snapshot(&snap, true)?;
                }
                Demote { .. } => {
                    self.detach_all_non_root_inodes(false);
                    if let Some(d) = self.slab.root().lock_state().dir.as_mut() {
                        *d = DirState::default();
                    }
                    self.dirty_w().clear();
                    self.reapply_managed_links()?;
                }
                RetiredSymlink { path, target } => {
                    self.retired_l().insert((path.clone(), target.clone(), true));
                }
            }
        }
        self.epochs_w().ensure_active_epoch_at_least(max_replayed_upper_epoch)?;
        Ok(())
    }

    fn replay_upper_file(
        &self,
        rel_path: &str,
        upper_file: &str,
        epoch: u64,
        size: u64,
        mode: u32,
        (mtime, mtime_nsec): (i64, u32),
    ) -> VfsResult<()> {
        if upper_file.is_empty()
            || upper_file.contains('\0')
            || upper_file.starts_with('/')
            || upper_file.starts_with('\\')
            || !Path::new(upper_file).components().all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Err(InvalidInput(format!("unsafe upper_file path in journal: '{upper_file}'")));
        }
        let (parent, base) = self.resolve_parent_dir(rel_path, Some((mtime, mtime_nsec)))?;
        if let Ok(existing) = self.resolve_child(parent.ino, &base, false) {
            if existing.kind == Regular {
                existing.size.store(size, Release);
                existing.mode.store(mode & 0o7777, Release);
                existing.set_mtime((mtime, mtime_nsec));
                existing.set_upper(true);
                let mut st = existing.lock_state();
                st.upper_rel_path = Some(upper_file.to_string());
                st.upper_epoch = Some(epoch);
                return Ok(());
            }
            self.detach_child_by_name(&parent, &base)?;
        }

        let node = self.slab.alloc(upper_file_init(
            parent.ino,
            base.clone(),
            upper_file.to_string(),
            epoch,
            size,
            mode,
            (mtime, mtime_nsec),
        ));
        insert_dir_child(&parent, base, node.ino)
    }

    fn finalize_renamed_inode(
        &self,
        src: &Arc<Inode>,
        new_parent: u64,
        new_name: &str,
        promoted_link: Option<String>,
        dst_had_lower: bool,
    ) {
        {
            let mut sst = src.lock_state();
            if let Some(target) = promoted_link {
                sst.symlink_target.get_or_insert(target);
                src.set_upper(true);
            }
            sst.name = new_name.to_string();
            if src.kind == Directory
                && dst_had_lower
                && sst.lower_ref.is_none()
                && let Some(d) = sst.dir.as_mut()
            {
                d.opaque = true;
            }
        }
        src.parent_ino.store(new_parent, Release);
    }

    fn can_place_managed_link(&self, rel_path: &str, allow_existing_leaf: bool) -> bool {
        let mut cur = ROOT_INO;
        let parts = path_parts(rel_path);
        if parts.is_empty() {
            return false;
        }
        for (i, part) in parts.iter().enumerate() {
            match self.resolve_child(cur, part, false) {
                Ok(node) if i + 1 < parts.len() => {
                    if node.kind != Directory {
                        return false;
                    }
                    cur = node.ino;
                }
                Ok(_) => return allow_existing_leaf,
                Err(NotFound) => return true,
                Err(_) => return false,
            }
        }
        true
    }

    /// Reconcile managed links on rollback by per-install ID: links whose ID matches a snapshot
    /// link relocate back to their snapshot path unless that path is reserved by a staying link;
    /// newer or retargeted links (fresh ID) stay at their current path when free.
    fn reconcile_managed_links_for_snapshot(&self, snap: &OverlaySnapshot) -> VfsResult<()> {
        let cur = self.managed_r().clone();
        let cur_ids = self.managed_link_ids.read().unwrap().clone();
        if cur.is_empty() {
            return Ok(());
        }
        let snap_by_id: HashMap<_, _> = snap.managed_link_ids.iter().map(|(p, &id)| (id, p.as_str())).collect();
        let mut staying = HashSet::new();
        let mut plan: Vec<(&str, &str, u64, Option<&str>)> = Vec::with_capacity(cur.len());
        for (p, t) in &cur {
            let id = cur_ids.get(p).copied().unwrap_or(0);
            let reloc = snap_by_id.get(&id).copied().filter(|&sp| sp != p.as_str());
            if reloc.is_none() {
                staying.insert(p.as_str());
            }
            plan.push((p.as_str(), t.as_str(), id, reloc));
        }
        loop {
            let mut changed = false;
            for (p, _, _, reloc) in &mut plan {
                if reloc.is_some_and(|o| staying.contains(o)) {
                    *reloc = None;
                    changed |= staying.insert(*p);
                }
            }
            if !changed {
                break;
            }
        }
        let mut ordered: Vec<_> = plan
            .into_iter()
            .map(|(p, t, id, reloc)| {
                if let Some(o) = reloc {
                    (o.to_string(), t.to_string(), id, true)
                } else {
                    (p.to_string(), t.to_string(), id, snap.managed_links.contains_key(p))
                }
            })
            .collect();
        ordered.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
        let (mut next, mut next_ids) = (BTreeMap::new(), BTreeMap::new());
        for (path, target, id, allow_leaf) in ordered {
            if !next.contains_key(&path) && self.can_place_managed_link(&path, allow_leaf) {
                self.materialize_managed_link(&path, &target, None)?;
                next.insert(path.clone(), target);
                next_ids.insert(path, id);
            }
        }
        *self.managed_w() = next;
        *self.link_ids_w() = next_ids;
        Ok(())
    }

    fn move_managed_links(&self, from: &str, to: &str, src_is_dir: bool, src_is_managed: bool, dst_is_managed: bool) {
        let mut ml = self.managed_w();
        let mut ids = self.link_ids_w();
        if !src_is_dir {
            if src_is_managed || dst_is_managed {
                ml.remove(to);
                ids.remove(to);
                move_key(&mut ml, from, to);
                move_key(&mut ids, from, to);
            }
            return;
        }
        let prefix = format!("{from}/");
        for old in keys_under(&ml, &prefix) {
            let new = format!("{to}/{}", &old[prefix.len()..]);
            move_key(&mut ml, &old, &new);
            move_key(&mut ids, &old, &new);
        }
    }

    fn replay_rename_inner(
        &self,
        old_parent: &Arc<Inode>,
        old_name: &str,
        new_parent: &Arc<Inode>,
        new_name: &str,
        mtime_ns: u64,
    ) -> VfsResult<(bool, bool, bool)> {
        let src = self.resolve_child(old_parent.ino, old_name, false)?;
        let src_is_dir = src.kind == Directory;
        let src_is_managed = is_managed(&src);
        if !src_is_managed && let Some(p) = self.slab.path_of(src.ino) {
            self.record_retired_symlink(&p, &src);
        }
        let dst_had_lower = self.has_lower_entry(new_parent, new_name)?;
        let dst_is_managed = self.find_child(new_parent.ino, new_name)?.is_some_and(|d| is_managed(&d));
        let src_shadows = self.has_lower_entry(old_parent, old_name)?;
        let promoted_link = self.promoted_link_target(&src)?;
        let _ = self.detach_child_by_name(new_parent, new_name);

        if let Some(d) = old_parent.lock_state().dir.as_mut() {
            d.children.remove(old_name);
            if src_shadows {
                d.whiteouts.insert(old_name.to_string());
            }
        }
        insert_dir_child(new_parent, new_name.to_string(), src.ino)?;
        self.finalize_renamed_inode(&src, new_parent.ino, new_name, promoted_link, dst_had_lower);
        if mtime_ns != 0 {
            src.ctime_ns.store(mtime_ns, Release);
        }
        Ok((src_is_dir, src_is_managed, dst_is_managed))
    }

    /// Replay of a removal of `path`. `whiteout`: it hides the lower entry there and is a change.
    /// `explicit_whiteout`: `whiteout` was recorded explicitly (e.g. `RemoveManagedLink`) so honor
    /// it directly without converting a lower lookup error to `false`.
    fn replay_unlink(&self, path: &str, mtime_ns: u64, whiteout: bool, explicit_whiteout: bool) -> VfsResult<()> {
        let Ok(norm) = normalize_rel_path(path) else { return Ok(()) };
        match self.resolve_parent_dir(&norm, None) {
            Ok((parent, base)) => {
                let shadows = whiteout && (explicit_whiteout || self.has_lower_entry(&parent, &base)?);
                if shadows {
                    let _ = self.find_child(parent.ino, &base);
                }
                let _ = self.detach_child_by_name(&parent, &base);
                if shadows && let Some(d) = parent.lock_state().dir.as_mut() {
                    d.whiteouts.insert(base);
                }
            }
            Err(NotFound) => {}
            Err(e) => return Err(e),
        }
        self.replay_entries_changed(&norm, ns_time(mtime_ns));
        if whiteout {
            self.mark_dirty_path(&norm);
        }
        Ok(())
    }

    /// Replay of [`Inode::entries_changed`] on the parent of `rel_path`, unless `at` is unset.
    fn replay_entries_changed(&self, rel_path: &str, at: (i64, u32)) {
        let parent = rel_path.rsplit_once('/').map_or("", |(parent, _)| parent);
        if at != (0, 0)
            && let Some(dir) = self.resolve_path(parent)
        {
            dir.entries_changed(at);
        }
    }

    fn resolve_path(&self, rel_path: &str) -> Option<Arc<Inode>> {
        rel_path
            .split('/')
            .filter(|s| !s.is_empty())
            .try_fold(self.slab.root(), |dir, name| self.resolve_child(dir.ino, name, false).ok())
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
    preserve_upper_mtime: bool,
    old_baseline: i64,
    new_baseline: Option<i64>,
    dirty: &'a mut HashSet<String>,
    targets: &'a mut Vec<InvalidationTarget>,
    deferred_upper: &'a mut Vec<(String, u64)>,
}

enum ResolvedLower {
    Dir { entry: TreeEntry, default_mtime: i64, sub_bindings: Vec<LowerDirBinding> },
    NonDir { entry: TreeEntry, binding: LowerDirBinding },
}

enum SymView {
    Leaf,
    Folder,
    Link(String),
}

/// Whether two lower stacks name the same trees in the same order.
fn same_bindings(a: &[LowerDirBinding], b: &[LowerDirBinding]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.layer_name == y.layer_name
                && match (&x.tree_ref, &y.tree_ref) {
                    (Git(p), Git(q)) => p == q,
                    (Plain(p), Plain(q)) => p == q,
                    (Encrypted { id: p, .. }, Encrypted { id: q, .. }) => p == q,
                    _ => false,
                }
        })
}

fn mount_prefix_strings(path: &Path) -> Vec<String> {
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches('/').to_string();
    let mut out = vec![norm(path)];
    if let Ok(canon) = fs::canonicalize(path) {
        let c = norm(&canon);
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out.retain(|s| !s.is_empty());
    out
}

fn inval(parent_ino: u64, name: impl Into<String>, ino: Option<u64>) -> InvalidationTarget {
    InvalidationTarget { parent_ino, name: name.into(), ino }
}

fn layers_to_root_bindings(layers: &[LayerSpec]) -> Vec<LowerDirBinding> {
    layers
        .iter()
        .map(|spec| {
            let (tree_ref, default_mtime) = match &spec.source {
                GitTree { root_tree, default_mtime } => (Git(*root_tree), *default_mtime),
                LayrTree { root_tree } => (Plain(*root_tree), 0),
                EncryptedTree { root_tree, layer_name, key } => {
                    (Encrypted { id: *root_tree, layer_name: layer_name.clone(), key: key.clone() }, 0)
                }
            };
            LowerDirBinding { layer_name: spec.name.clone(), tree_ref, default_mtime }
        })
        .collect()
}

fn lower_leaf(entry: &TreeEntry, tree_ref: &LowerTreeRef) -> Option<LowerRef> {
    if entry.kind == EntrySym {
        entry.symlink_target.clone().map(SymlinkInline).or_else(|| entry.git_oid.map(SymlinkGit))
    } else {
        match (tree_ref, entry.git_oid, entry.object_id) {
            (Git(_), Some(oid), _) => Some(GitBlob(oid)),
            (Plain(_), _, Some(id)) => Some(PlainBlob(id)),
            (Encrypted { layer_name, key, .. }, _, Some(id)) => {
                Some(EncryptedBlob { id, layer_name: layer_name.clone(), key: key.clone() })
            }
            _ => None,
        }
    }
}

fn lower_ref_same(a: &LowerRef, b: &LowerRef) -> bool {
    match (a, b) {
        (GitBlob(x), GitBlob(y)) | (SymlinkGit(x), SymlinkGit(y)) => x == y,
        (PlainBlob(x), PlainBlob(y)) => x == y,
        (EncryptedBlob { id: x, layer_name: lx, .. }, EncryptedBlob { id: y, layer_name: ly, .. }) => x == y && lx == ly,
        (SymlinkInline(x), SymlinkInline(y)) => x == y,
        (Dirs(x), Dirs(y)) => lower_dirs_same(x, y),
        _ => false,
    }
}

const PERM_MODE_MASK: u32 = 0o7777;
const DEFAULT_DIR_MODE: u32 = 0o755;

fn inode_init(kind: FileType, parent: u64, name: String, perm: u32, mtime_s: i64) -> InodeInit {
    InodeInit::new(kind, parent, name, perm, mtime_s)
}

fn upper_file_init(
    parent: u64,
    name: String,
    upper_rel: String,
    epoch: u64,
    size: u64,
    mode: u32,
    (mtime, mtime_nsec): (i64, u32),
) -> InodeInit {
    InodeInit {
        size,
        mtime_nsec,
        in_upper: true,
        upper_rel_path: Some(upper_rel),
        upper_epoch: Some(epoch),
        ..inode_init(Regular, parent, name, mode, mtime)
    }
}

fn sym_init(parent: u64, name: String, target: String, mode: u32, (mtime, mtime_nsec): (i64, u32), managed: bool) -> InodeInit {
    InodeInit {
        size: target.len() as u64,
        mtime_nsec,
        in_upper: true,
        symlink_target: Some(target),
        is_managed_link: managed,
        ..inode_init(Symlink, parent, name, mode, mtime)
    }
}

fn lower_dirs_same(a: &[LowerDirBinding], b: &[LowerDirBinding]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| x.layer_name == y.layer_name && x.tree_ref.cache_key() == y.tree_ref.cache_key())
}

fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
}

fn path_under(anc: &str, path: &str) -> bool {
    path == anc || (path.starts_with(anc) && path.as_bytes().get(anc.len()) == Some(&b'/'))
}

fn mode_or(raw: u32, default: u32) -> u32 {
    if raw & 0o7777 != 0 { raw & 0o7777 } else { default }
}

fn lower_file_mode(entry: &TreeEntry) -> u32 {
    mode_or(entry.mode, if entry.kind == EntryKind::Executable { 0o755 } else { 0o644 })
}

/// A lower entry's own time, or the layer default when it has none: `(0, 0)` or before 1970.
fn lower_time(entry: &TreeEntry, default: i64) -> (i64, u32) {
    if (entry.mtime, entry.mtime_nsec) > (0, 0) { (entry.mtime, entry.mtime_nsec) } else { (default, 0) }
}

fn lower_dirs_of(lower_ref: &Option<LowerRef>) -> Vec<LowerDirBinding> {
    match lower_ref {
        Some(Dirs(v)) => v.clone(),
        _ => vec![],
    }
}

fn require_regular(node: &Inode, action: &str) -> VfsResult<()> {
    match node.kind {
        Regular => Ok(()),
        Directory => Err(IsDir),
        _ => Err(InvalidInput(format!("cannot {action} non-regular file"))),
    }
}

/// Free the bytes past a committed shrink to `size`. They stay unreadable when this fails, and the
/// next growth or write past `size` cuts them first ([`trim_unrecorded`]).
fn cut_committed(file: &File, size: u64) {
    if let Err(e) = file.set_len(size) {
        eprintln!("warning: layrfs: cannot free bytes past a truncate to {size}: {e}");
    }
}

/// Cut bytes past the recorded `size` (a write or truncate whose record failed can leave them), so
/// that a growth past `size` reads zeros there.
fn trim_unrecorded(file: &File, size: u64) -> VfsResult<()> {
    if file.metadata()?.len() > size {
        file.set_len(size)?;
    }
    Ok(())
}

fn is_managed(node: &Inode) -> bool {
    node.lock_state().is_managed_link
}

fn bump_dir(dir: &mut DirState) {
    dir.version = dir.version.saturating_add(1);
}

fn insert_dir_child(parent_node: &Inode, name: String, child_ino: u64) -> VfsResult<()> {
    let mut pst = parent_node.lock_state();
    let dir = pst.dir_mut()?;
    dir.whiteouts.remove(&name);
    dir.children.insert(name, child_ino);
    bump_dir(dir);
    Ok(())
}

/// The keys of `map` that start with `prefix`.
fn keys_under(map: &BTreeMap<String, String>, prefix: &str) -> Vec<String> {
    map.range(prefix.to_string()..).map(|(k, _)| k).take_while(|k| k.starts_with(prefix)).cloned().collect()
}

fn move_key<V>(map: &mut BTreeMap<String, V>, from: &str, to: &str) {
    if let Some(value) = map.remove(from) {
        map.insert(to.to_string(), value);
    }
}

/// Like [`normalize_rel_path`], but the empty path names the root, whose metadata can change too.
fn normalize_meta_path(path: &str) -> VfsResult<String> {
    if path.is_empty() { Ok(String::new()) } else { normalize_rel_path(path) }
}

/// `what` names the kind of name in the error.
pub(crate) fn validate_name(what: &str, name: &str) -> VfsResult<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(InvalidInput(format!("invalid {what} name '{name}'")));
    }
    Ok(())
}

fn path_parts(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

fn normalize_rel_path(path: &str) -> VfsResult<String> {
    let parts = path_parts(path);
    if parts.is_empty() {
        return Err(InvalidInput("empty relative path".into()));
    }
    for p in &parts {
        validate_name("entry", p)?;
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod wave4_vfs_tests {
    use super::*;
    use crate::journal::{JournalOp, MetadataJournal};
    use crate::types::WritePolicy;
    use layr_objects::{EntryKind, ObjectId, ObjectPool, Tree, TreeEntry};

    fn mk_file(name: &str, oid: ObjectId, size: u64) -> TreeEntry {
        TreeEntry {
            name: name.into(),
            kind: EntryKind::File,
            mode: 0o100644,
            size,
            mtime: 1_700_000_000,
            mtime_nsec: 0,
            epoch_mtime: false,
            git_oid: None,
            object_id: Some(oid),
            symlink_target: None,
        }
    }

    fn mk_dir(name: &str, oid: ObjectId) -> TreeEntry {
        TreeEntry {
            name: name.into(),
            kind: EntryKind::Dir,
            mode: 0o040755,
            size: 0,
            mtime: 1_700_000_000,
            mtime_nsec: 0,
            epoch_mtime: false,
            git_oid: None,
            object_id: Some(oid),
            symlink_target: None,
        }
    }

    #[test]
    fn write_policy_dir_rename_zero_len_write_check_open_noreplace_and_upper_file_guard() {
        let base = std::env::temp_dir().join(format!("layr-vfs-w4-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let pool = ObjectPool::open(base.join("objects")).unwrap();
        let file_oid = pool.put_blob(b"hello").unwrap();
        let mut wf_tree = Tree::default();
        wf_tree.entries.insert("ci.yml".into(), mk_file("ci.yml", file_oid, 5));
        let wf_oid = pool.put_blob(&wf_tree.encode().unwrap()).unwrap();
        let mut gh_tree = Tree::default();
        gh_tree.entries.insert("workflows".into(), mk_dir("workflows", wf_oid));
        let gh_oid = pool.put_blob(&gh_tree.encode().unwrap()).unwrap();
        let mut root_tree = Tree::default();
        root_tree.entries.insert(".github".into(), mk_dir(".github", gh_oid));
        root_tree.entries.insert("a.txt".into(), mk_file("a.txt", file_oid, 5));
        root_tree.entries.insert("b.txt".into(), mk_file("b.txt", file_oid, 5));
        let root_oid = pool.put_blob(&root_tree.encode().unwrap()).unwrap();

        let state_dir = base.join("state");
        let policy = WritePolicy { read_only: false, allow_write: vec![], deny_write: vec![".github/workflows/**".into()] };
        let cfg = LineConfig::new(
            "main",
            &state_dir,
            pool.clone(),
            Arc::new(TreeCache::new()),
            vec![LayerSpec { name: "main".into(), source: LayerSource::LayrTree { root_tree: root_oid } }],
            1_700_000_000,
        )
        .with_write_policy(policy);
        let vfs = LineVfs::open(cfg.clone()).unwrap();

        // 1. Renaming an ancestor of a denied subtree (`.github` -> `.github-old`) must be blocked.
        let err = vfs.rename(ROOT_INO, ".github", ROOT_INO, ".github-old").unwrap_err();
        assert!(matches!(err, VfsError::ReadOnly), "expected ReadOnly, got {err:?}");

        // 2. check_open(writable=true) must deny opening a policy-protected file for write.
        let gh = vfs.lookup(ROOT_INO, ".github").unwrap();
        let wf = vfs.lookup(gh.ino, "workflows").unwrap();
        let ci = vfs.lookup(wf.ino, "ci.yml").unwrap();
        assert!(matches!(vfs.check_open(ci.ino, true), Err(VfsError::ReadOnly)));
        assert!(vfs.check_open(ci.ino, false).is_ok());

        // 3. Zero-length write past EOF must NOT extend file size.
        let a = vfs.lookup(ROOT_INO, "a.txt").unwrap();
        let (written, attr) = vfs.write_with_attr(a.ino, 4096, &[]).unwrap();
        assert_eq!(written, 0);
        assert_eq!(attr.size, 5, "zero-length write past EOF must preserve file size");

        // 4. Atomic rename_with_flags(..., noreplace=true) fails with AlreadyExists when dst exists.
        let err = vfs.rename_with_flags(ROOT_INO, "a.txt", ROOT_INO, "b.txt", true).unwrap_err();
        assert!(matches!(err, VfsError::AlreadyExists), "expected AlreadyExists, got {err:?}");
        drop(vfs);

        // 5. Replaying a journal entry with a path-traversing upper_file must fail closed.
        let bad_state = base.join("bad-state");
        fs::create_dir_all(&bad_state).unwrap();
        {
            let (mut j, _) = MetadataJournal::open_and_replay(bad_state.join("journal.bin")).unwrap();
            j.append(&JournalOp::Write {
                path: "ok.txt".into(),
                upper_file: "../outside.txt".into(),
                epoch: 0,
                size: 1,
                mtime: 1,
                mode: 0o100644,
                mtime_nsec: 0,
            })
            .unwrap();
        }
        let mut bad_cfg = cfg;
        bad_cfg.state_dir = bad_state;
        assert!(LineVfs::open(bad_cfg).is_err());
        let _ = fs::remove_dir_all(&base);
    }
}
