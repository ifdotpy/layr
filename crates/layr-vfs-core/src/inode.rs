//! Generational inode slab with true per-inode `nlookup` refcounting and
//! zero global locks on hot read/write/getattr paths.
//!
//! Fixes critical bugs from the LayrFS review:
//! - True per-inode `nlookup: AtomicU64` + `generation: u64`: `unlink` detaches an
//!   inode, but its backing upper file and slab slot are NEVER freed until
//!   `nlookup == 0` AND `!is_attached(ino)` (proper `FUSE_FORGET` / FSKit reclaim).
//! - Full ancestor-walk `is_attached(ino)` and `path_of(ino)` (fixes the Linux
//!   `parent != 0` orphan bug that corrupted journals after `switch_base`/`goto`).
//! - Per-inode atomics (`size`, `mtime`, `mode`, `in_upper`, `nlink`) + per-inode
//!   `Mutex<InodeState>` — ZERO global `Stats` lock or global `Overlay.mu` held
//!   across disk I/O.
//! - `st_nlink = 1` on all directories so GNU/BSD `find` / `fts` never skips lower
//!   subtrees due to leaf-directory optimization.
//! - Logical POSIX mode stored in `Inode::mode` (while host upper storage always
//!   uses owner-writable `0o700`/`0o600`), eliminating the `0555` parent chmod trap
//!   and `0444` git-pack `EACCES`.

use crate::{
    mtime::{MtimePolicy, ns_time, wall_clock_ns},
    tree_cache::LowerTreeRef,
    types::{FileAttr, FileType, FileType::*, ROOT_INO},
};
use layr_objects::{GitOid, LayerKey, ObjectId};
use std::mem::take;
use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    sync::atomic::Ordering::{AcqRel, Acquire, Release},
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64},
    sync::{Arc, Mutex, MutexGuard, RwLock},
};

/// Maximum directory depth guarded against cycles during ancestor walks.
const MAX_ANCESTOR_DEPTH: usize = 4096;

/// One lower-layer directory binding in a merged directory's layer stack.
#[derive(Clone, Debug)]
pub struct LowerDirBinding {
    pub layer_name: String,
    pub tree_ref: LowerTreeRef,
    pub default_mtime: i64,
}

/// Immutable read-only lower-layer backing reference for an inode.
#[derive(Clone, Debug)]
pub enum LowerRef {
    GitBlob(GitOid),
    PlainBlob(ObjectId),
    EncryptedBlob { id: ObjectId, layer_name: String, key: LayerKey },
    SymlinkGit(GitOid),
    SymlinkInline(String),
    Dirs(Vec<LowerDirBinding>),
}

/// Per-directory mutable overlay state protected by the directory's own `Inode::state` mutex.
#[derive(Clone, Debug, Default)]
pub struct DirState {
    /// Materialized child inodes (`basename -> child_ino`).
    pub children: BTreeMap<String, u64>,
    /// Deleted lower-layer child names (whiteouts).
    pub whiteouts: HashSet<String>,
    /// If true, lower layers beneath this directory are completely hidden.
    pub opaque: bool,
    /// Monotonic structural mutation counter.
    pub version: u64,
}

impl DirState {
    pub(crate) fn child_pairs(&self) -> Vec<(String, u64)> {
        self.children.iter().map(|(name, &ino)| (name.clone(), ino)).collect()
    }
}

/// Per-inode structured state protected by its own fine-grained `Mutex`.
#[derive(Debug)]
pub struct InodeState {
    pub name: String,
    pub attached: bool,
    /// Last parent inode recorded before detach (used to emit kernel invalidations for
    /// unlinked inodes that still have `nlookup > 0`).
    pub detached_parent_ino: u64,
    pub lower_ref: Option<LowerRef>,
    /// Relative path inside `<state_dir>/epochs/`, e.g. `e_0/files/u_1`.
    pub upper_rel_path: Option<String>,
    /// Epoch ID that owns `upper_rel_path`.
    pub upper_epoch: Option<u64>,
    /// Target string for upper symlinks and managed links.
    pub symlink_target: Option<String>,
    /// True if this symlink is a Layr managed link (`.git`, `target/`, `out/`).
    pub is_managed_link: bool,
    /// Present iff `Inode::kind == FileType::Directory`.
    pub dir: Option<DirState>,
}

impl InodeState {
    #[inline]
    pub(crate) fn dir_ref(&self) -> crate::VfsResult<&DirState> {
        self.dir.as_ref().ok_or(crate::VfsError::NotDir)
    }
    #[inline]
    pub(crate) fn dir_mut(&mut self) -> crate::VfsResult<&mut DirState> {
        self.dir.as_mut().ok_or(crate::VfsError::NotDir)
    }
}

/// Single virtual inode with lock-free hot-path attributes and per-inode mutex.
#[derive(Debug)]
pub struct Inode {
    pub ino: u64,
    pub generation: AtomicU64,
    pub kind: FileType,
    /// Kernel lookup reference count (incremented by `lookup`/`create`/`mkdir`/`symlink`,
    /// decremented by `forget`).
    pub nlookup: AtomicU64,
    pub size: AtomicU64,
    /// When `in_upper || has_explicit_mtime`, holds the exact `(secs, nsec)` mtime.
    /// When unmodified lower, holds the raw lower entry mtime (clamped dynamically by
    /// `MtimePolicy::lower_mtime` so baseline updates apply in O(1)). Guarded by a mutex
    /// so `attr()` never observes a torn `(secs, nsec)` pair across concurrent updates.
    mtime: Mutex<(i64, u32)>,
    /// Wall-clock nanoseconds of the last change to this inode's content or metadata, never taken
    /// from a caller's `mtime`. Invariant: every mutation must call `touch()` so external
    /// consumers (such as Git's `trustctime` index stat cache) observe every change.
    pub ctime_ns: AtomicU64,
    pub has_explicit_mtime: AtomicBool,
    /// True when a clean lower file retains its last write/rename/ctime timestamp across `layr snap`
    /// (unlike `has_explicit_mtime`, never forces copy-up preservation when the lower blob changes).
    pub snapped_mtime: AtomicBool,
    /// Logical POSIX permission bits (`0o7777`).
    pub mode: AtomicU32,
    /// Fast-path atomic flag: true once this file/dir/symlink lives in the upper layer.
    pub in_upper: AtomicBool,
    /// Link count for non-directory inodes (directories always report `nlink = 1`).
    pub nlink: AtomicU32,
    /// Parent inode number (`ROOT_INO` for root, `0` when detached).
    pub parent_ino: AtomicU64,
    /// Active writable FUSE open descriptors (`open`/`create` with write access until `release`).
    pub writable_opens: AtomicU32,
    /// True once local sibling blob read-ahead has been scheduled for this directory.
    pub siblings_prefetched: AtomicBool,
    /// Serializes per-inode upper-file writes/truncates with journal persistence and rollback.
    pub write_lock: Mutex<()>,
    pub state: Mutex<InodeState>,
}

impl Inode {
    /// Build `FileAttr` lock-free using per-inode atomics (zero disk `stat()` calls!).
    pub fn attr(&self, uid: u32, gid: u32, mtime_policy: &MtimePolicy) -> FileAttr {
        let size = self.size.load(Acquire);
        let in_upper = self.in_upper.load(Acquire);
        let explicit = self.has_explicit_mtime.load(Acquire) || self.snapped_mtime.load(Acquire);
        let raw = self.get_mtime();
        let (mtime, mtime_nsec) = if in_upper || explicit { raw } else { mtime_policy.lower_mtime(raw) };
        let (ctime, ctime_nsec) = ns_time(self.ctime_ns.load(Acquire));
        let nlink = match self.kind {
            // Merged directories MUST report st_nlink = 1 so GNU/BSD `find` & `fts`
            // disable subdirectory-count leaf optimization and descend into lower trees.
            Directory => 1,
            Regular | Symlink => self.nlink.load(Acquire),
        };
        FileAttr {
            ino: self.ino,
            generation: self.generation.load(Acquire),
            kind: self.kind,
            mode: self.mode.load(Acquire) & 0o7777,
            size,
            blocks: FileAttr::blocks_for_size(size),
            nlink,
            uid,
            gid,
            mtime,
            mtime_nsec,
            ctime,
            ctime_nsec,
            atime: mtime,
        }
    }

    #[inline]
    pub fn lock_state(&self) -> MutexGuard<'_, InodeState> {
        self.state.lock().unwrap()
    }

    /// Record a change: every mutation of content, size, mode, times, name or children calls this.
    #[inline]
    pub fn touch(&self) {
        self.ctime_ns.store(wall_clock_ns(), Release);
    }

    #[inline]
    pub fn get_mtime(&self) -> (i64, u32) {
        *self.mtime.lock().unwrap()
    }
    #[inline]
    pub(crate) fn is_upper(&self) -> bool {
        self.in_upper.load(Acquire)
    }
    #[inline]
    pub(crate) fn set_upper(&self, v: bool) {
        self.in_upper.store(v, Release);
    }
    #[inline]
    pub(crate) fn explicit_mtime(&self) -> bool {
        self.has_explicit_mtime.load(Acquire)
    }
    #[inline]
    pub(crate) fn set_explicit_mtime(&self, v: bool) {
        self.has_explicit_mtime.store(v, Release);
    }
    #[inline]
    pub(crate) fn is_snapped(&self) -> bool {
        self.snapped_mtime.load(Acquire)
    }
    #[inline]
    pub(crate) fn set_snapped(&self, v: bool) {
        self.snapped_mtime.store(v, Release);
    }
    #[inline]
    pub(crate) fn writers(&self) -> u32 {
        self.writable_opens.load(Acquire)
    }
    #[inline]
    pub(crate) fn get_mode(&self) -> u32 {
        self.mode.load(Acquire)
    }
    #[inline]
    pub(crate) fn get_size(&self) -> u64 {
        self.size.load(Acquire)
    }

    #[inline]
    pub fn set_mtime(&self, pair: (i64, u32)) {
        *self.mtime.lock().unwrap() = pair;
    }

    /// This directory's entries changed at `(secs, nsec)`. Like a kernel filesystem, its `mtime`
    /// moves with its `ctime`, so a build tool that watches the directory sees the change.
    pub fn entries_changed(&self, pair: (i64, u32)) {
        self.set_mtime(pair);
        self.has_explicit_mtime.store(true, Release);
        self.touch();
    }

    #[inline]
    pub fn inc_lookup(&self, delta: u64) -> u64 {
        self.nlookup.fetch_add(delta, AcqRel).saturating_add(delta)
    }

    /// Saturating decrement of `nlookup`; returns the new count.
    #[inline]
    pub fn dec_lookup(&self, delta: u64) -> u64 {
        self.nlookup.update(AcqRel, Acquire, |n| n.saturating_sub(delta)).saturating_sub(delta)
    }

    #[inline]
    pub fn lookup_count(&self) -> u64 {
        self.nlookup.load(Acquire)
    }
}

/// Initialization parameters for allocating a new inode in [`InodeSlab`].
#[derive(Default)]
pub struct InodeInit {
    pub kind: FileType,
    pub parent_ino: u64,
    pub name: String,
    pub mode: u32,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nsec: u32,
    pub has_explicit_mtime: bool,
    pub snapped_mtime: bool,
    pub in_upper: bool,
    pub initial_nlookup: u64,
    pub lower_ref: Option<LowerRef>,
    pub upper_rel_path: Option<String>,
    pub upper_epoch: Option<u64>,
    pub symlink_target: Option<String>,
    pub is_managed_link: bool,
    pub opaque: bool,
}

impl InodeInit {
    pub fn new(kind: FileType, parent_ino: u64, name: String, mode: u32, mtime: i64) -> Self {
        Self { kind, parent_ino, name, mode, mtime, ..Default::default() }
    }

    fn into_inode(self, ino: u64, generation: u64, ctime_ns: u64) -> Arc<Inode> {
        Arc::new(Inode {
            ino,
            generation: AtomicU64::new(generation),
            kind: self.kind,
            nlookup: AtomicU64::new(self.initial_nlookup),
            size: AtomicU64::new(self.size),
            mtime: Mutex::new((self.mtime, self.mtime_nsec)),
            ctime_ns: AtomicU64::new(ctime_ns),
            has_explicit_mtime: AtomicBool::new(self.has_explicit_mtime),
            snapped_mtime: AtomicBool::new(self.snapped_mtime),
            mode: AtomicU32::new(self.mode & 0o7777),
            in_upper: AtomicBool::new(self.in_upper),
            nlink: AtomicU32::new(1),
            parent_ino: AtomicU64::new(self.parent_ino),
            writable_opens: AtomicU32::new(0),
            siblings_prefetched: AtomicBool::new(false),
            write_lock: Mutex::new(()),
            state: Mutex::new(InodeState {
                name: self.name,
                attached: true,
                detached_parent_ino: 0,
                lower_ref: self.lower_ref,
                upper_rel_path: self.upper_rel_path,
                upper_epoch: self.upper_epoch,
                symlink_target: self.symlink_target,
                is_managed_link: self.is_managed_link,
                dir: (self.kind == Directory).then(|| DirState { opaque: self.opaque, version: 1, ..DirState::default() }),
            }),
        })
    }
}

struct Slot {
    generation: u64,
    min_ctime_ns: u64,
    node: Option<Arc<Inode>>,
}

struct SlabInner {
    /// Index 0 is unused sentinel; index 1 is `ROOT_INO`.
    slots: Vec<Slot>,
    free_list: Vec<usize>,
    upper_free_list: Vec<usize>,
    live_count: usize,
    /// Minimum generation assigned to newly allocated slots (bumped on rollback / switch_base).
    min_generation: u64,
    /// `ctime` of inodes in never-used slots: the slab's creation or last base change. A reused
    /// slot gets the current time instead, so its number never repeats an older `ctime`.
    base_ctime_ns: u64,
}

/// Generational inode slab with O(1) lookup and free-list reuse.
pub struct InodeSlab {
    inner: RwLock<SlabInner>,
}

impl fmt::Debug for InodeSlab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InodeSlab").field("live_count", &self.live_count()).finish()
    }
}

impl InodeSlab {
    pub fn new_with_root(root_lower_dirs: Vec<LowerDirBinding>, root_mtime: i64) -> Self {
        let mut init = InodeInit::new(Directory, ROOT_INO, String::new(), 0o755, root_mtime);
        init.initial_nlookup = 1;
        init.lower_ref = Some(LowerRef::Dirs(root_lower_dirs));
        let root = init.into_inode(ROOT_INO, 1, wall_clock_ns());
        Self {
            inner: RwLock::new(SlabInner {
                slots: vec![
                    Slot { generation: 0, min_ctime_ns: 0, node: None },
                    Slot { generation: 1, min_ctime_ns: 0, node: Some(root) },
                ],
                free_list: vec![],
                upper_free_list: vec![],
                live_count: 1,
                min_generation: 1,
                base_ctime_ns: wall_clock_ns(),
            }),
        }
    }

    /// Look up an inode by number in O(1) under a brief read lock.
    #[inline]
    pub fn get(&self, ino: u64) -> Option<Arc<Inode>> {
        let idx = usize::try_from(ino).ok()?;
        let g = self.inner.read().unwrap();
        g.slots.get(idx).and_then(|s| s.node.clone())
    }

    pub fn root(&self) -> Arc<Inode> {
        self.get(ROOT_INO).expect("root inode always present")
    }

    pub fn live_count(&self) -> usize {
        self.inner.read().unwrap().live_count
    }

    /// Allocate a fresh inode slot (reusing freed slots with incremented generation).
    pub fn alloc(&self, init: InodeInit) -> Arc<Inode> {
        let mut g = self.inner.write().unwrap();
        let (min_gen, base_ctime) = (g.min_generation, g.base_ctime_ns);
        let free_idx = if init.in_upper { g.upper_free_list.pop().or_else(|| g.free_list.pop()) } else { g.free_list.pop() };
        let (idx, generation, ctime_ns) = if let Some(free_idx) = free_idx {
            let slot = &mut g.slots[free_idx];
            slot.generation = slot.generation.saturating_add(1).max(min_gen).max(1);
            let floor = slot.min_ctime_ns.saturating_add(1);
            let ctime = if init.in_upper { wall_clock_ns().max(floor) } else { base_ctime.max(floor) };
            (free_idx, slot.generation, ctime)
        } else {
            let idx = g.slots.len();
            let generation = min_gen.max(1);
            g.slots.push(Slot { generation, min_ctime_ns: 0, node: None });
            (idx, generation, if init.in_upper { wall_clock_ns() } else { base_ctime })
        };

        let node = init.into_inode(idx as u64, generation, ctime_ns);
        g.slots[idx].node = Some(node.clone());
        g.live_count = g.live_count.saturating_add(1);
        node
    }

    /// Free an inode slot (never frees `ROOT_INO`), incrementing generation so stale handles fail.
    pub fn free(&self, ino: u64) -> Option<Arc<Inode>> {
        if ino == ROOT_INO || ino == 0 {
            return None;
        }
        let idx = usize::try_from(ino).ok()?;
        let mut g = self.inner.write().unwrap();
        let slot = g.slots.get_mut(idx)?;
        let removed = slot.node.take()?;
        slot.generation = slot.generation.saturating_add(1).max(1);
        slot.min_ctime_ns = slot.min_ctime_ns.max(removed.ctime_ns.load(Acquire));
        removed.generation.store(slot.generation, Release);
        if removed.in_upper.load(Acquire) {
            g.upper_free_list.push(idx);
        } else {
            g.free_list.push(idx);
        }
        g.live_count = g.live_count.saturating_sub(1);
        Some(removed)
    }

    /// The lower base changed: every inode allocated from a never-used slot from now on gets a
    /// `ctime` after this call, so a path first looked up after the change never shows an older one.
    pub fn restart_ctime(&self) {
        self.inner.write().unwrap().base_ctime_ns = wall_clock_ns();
    }

    /// Bump the generation epoch across all slots and live inodes (including `ROOT_INO`),
    /// guaranteeing that every inode allocated or queried after `rollback` or `switch_base`
    /// carries a strictly greater `generation` and a newer `ctime` than before.
    pub fn bump_all_generations(&self) {
        self.restart_ctime();
        let mut g = self.inner.write().unwrap();
        let recycled = take(&mut g.upper_free_list);
        g.free_list.extend(recycled);
        g.min_generation = g.min_generation.saturating_add(1).max(1);
        let floor = g.min_generation;
        for slot in g.slots.iter_mut().skip(1) {
            let next = slot.generation.saturating_add(1).max(floor);
            slot.generation = next;
            if let Some(ref node) = slot.node {
                node.generation.store(next, Release);
                node.touch();
            }
        }
    }

    /// Visit `ino` and every ancestor up to `ROOT_INO`. `None` if `visit` stops the walk, or if it
    /// meets a freed or detached inode before the root.
    #[inline]
    fn walk_to_root(&self, ino: u64, mut visit: impl FnMut(&Inode) -> Option<()>) -> Option<()> {
        let mut cur = ino;
        for _ in 0..MAX_ANCESTOR_DEPTH {
            let node = self.get(cur)?;
            visit(&node)?;
            if cur == ROOT_INO {
                return Some(());
            }
            let parent = node.parent_ino.load(Acquire);
            if parent == 0 || parent == cur {
                return None;
            }
            cur = parent;
        }
        None
    }

    /// Full ancestor-walk attachment check (fixes the `parent != 0` orphan bug!).
    ///
    /// Returns `true` iff `ino` and EVERY ancestor up to `ROOT_INO` is live and attached.
    pub fn is_attached(&self, ino: u64) -> bool {
        ino == ROOT_INO || self.walk_to_root(ino, |node| node.lock_state().attached.then_some(())).is_some()
    }

    /// Inode of the directory that holds `ino`, or `None` if `ino` is detached. Root is its own parent.
    pub fn parent_of(&self, ino: u64) -> Option<u64> {
        if ino == ROOT_INO {
            return Some(ROOT_INO);
        }
        let parent = self.get(ino)?.parent_ino.load(Acquire);
        self.is_attached(ino).then_some(parent)
    }

    /// Resolve the full canonical relative path (`"a/b/c"`, or `""` for root) by walking
    /// every ancestor to `ROOT_INO`. Returns `None` if `ino` or any ancestor is detached.
    pub fn path_of(&self, ino: u64) -> Option<String> {
        if ino == ROOT_INO {
            return Some(String::new());
        }
        let mut parts = Vec::with_capacity(8);
        self.walk_to_root(ino, |node| {
            let st = node.lock_state();
            if node.ino != ROOT_INO {
                if st.name.is_empty() {
                    return None;
                }
                parts.push(st.name.clone());
            }
            st.attached.then_some(())
        })?;
        parts.reverse();
        Some(parts.join("/"))
    }

    /// Check whether `potential_ancestor` is an ancestor of (or equal to) `ino`.
    pub fn is_ancestor(&self, potential_ancestor: u64, ino: u64) -> bool {
        let mut cur = ino;
        for _ in 0..MAX_ANCESTOR_DEPTH {
            if cur == potential_ancestor {
                return true;
            }
            if cur == ROOT_INO {
                return false;
            }
            match self.get(cur).map(|node| node.parent_ino.load(Acquire)) {
                Some(parent) if parent != 0 && parent != cur => cur = parent,
                _ => return false,
            }
        }
        false
    }

    /// Recursively detach `ino` and all loaded descendants, returning all detached inodes
    /// so the caller can reclaim any whose `nlookup == 0`.
    pub fn detach_subtree(&self, root_ino: u64) -> Vec<Arc<Inode>> {
        let mut detached = vec![];
        let mut stack = vec![root_ino];
        while let Some(ino) = stack.pop() {
            if ino == ROOT_INO {
                continue;
            }
            let Some(node) = self.get(ino) else {
                continue;
            };
            let prev_parent = node.parent_ino.load(Acquire);
            let children = {
                let mut st = node.lock_state();
                st.attached = false;
                if prev_parent != 0 {
                    st.detached_parent_ino = prev_parent;
                }
                st.dir.as_mut().map_or_default(|dir| take(&mut dir.children))
            };
            node.parent_ino.store(0, Release);
            if node.kind != Directory {
                node.nlink.store(0, Release);
            }
            detached.push(node);
            stack.extend(children.into_values());
        }
        detached
    }

    /// Collect all non-root live inodes currently in the slab.
    pub fn all_non_root_inodes(&self) -> Vec<Arc<Inode>> {
        self.inner.read().unwrap().slots.iter().skip(2).filter_map(|s| s.node.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_ancestor_walk_detects_orphaned_grandchildren() {
        let slab = InodeSlab::new_with_root(Vec::new(), 1_700_000_000);
        let dir = slab.alloc(InodeInit {
            kind: FileType::Directory,
            parent_ino: ROOT_INO,
            name: "sub".into(),
            mode: 0o755,
            size: 0,
            mtime: 100,
            mtime_nsec: 0,
            has_explicit_mtime: false,
            snapped_mtime: false,
            in_upper: true,
            initial_nlookup: 1,
            lower_ref: None,
            upper_rel_path: None,
            upper_epoch: None,
            symlink_target: None,
            is_managed_link: false,
            opaque: false,
        });
        let child = slab.alloc(InodeInit {
            kind: FileType::Regular,
            parent_ino: dir.ino,
            name: "leaf.rs".into(),
            mode: 0o644,
            size: 5,
            mtime: 100,
            mtime_nsec: 0,
            has_explicit_mtime: false,
            snapped_mtime: false,
            in_upper: true,
            initial_nlookup: 1,
            lower_ref: None,
            upper_rel_path: None,
            upper_epoch: None,
            symlink_target: None,
            is_managed_link: false,
            opaque: false,
        });
        assert!(slab.is_attached(child.ino));
        assert_eq!(slab.path_of(child.ino).as_deref(), Some("sub/leaf.rs"));

        // Even if ONLY `dir` is detached (without touching `child.parent_ino`),
        // full ancestor walk MUST detect `child` is orphaned!
        dir.lock_state().attached = false;
        dir.parent_ino.store(0, Release);
        assert!(!slab.is_attached(child.ino));
        assert_eq!(slab.path_of(child.ino), None);
    }

    /// A freed slot reused for another file never repeats the earlier file's `ctime`, while a
    /// never-used slot gets the slab's base time.
    #[test]
    fn a_reused_slot_gets_a_newer_ctime() {
        let slab = InodeSlab::new_with_root(Vec::new(), 1_700_000_000);
        let init = |name: &str| InodeInit::new(FileType::Regular, ROOT_INO, name.into(), 0o644, 100);
        let first = slab.alloc(init("a"));
        let fresh = slab.alloc(init("b"));
        assert_eq!(first.ctime_ns.load(Acquire), fresh.ctime_ns.load(Acquire), "fresh slots share the base time");
        first.touch();
        let seen = first.ctime_ns.load(Acquire);
        slab.free(first.ino);
        std::thread::sleep(std::time::Duration::from_millis(1));
        let reused = slab.alloc(init("c"));
        assert_eq!(reused.ino, first.ino);
        assert!(reused.ctime_ns.load(Acquire) > seen);
    }
}
