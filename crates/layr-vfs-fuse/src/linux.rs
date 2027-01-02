//! Linux FUSE adapter over `layr-vfs-core` (ADR-0005).
//!
//! Architecture & invariants:
//! - Thin `Filesystem` shim (`LayrFuseFs`) directly over `Arc<LineVfs>` with
//!   ZERO duplicate inode/tree/overlay state.
//! - Negotiates `FUSE_DIRECT_IO_ALLOW_MMAP`, `FUSE_NO_OPENDIR_SUPPORT`,
//!   `FUSE_DO_READDIRPLUS`, `FUSE_READDIRPLUS_AUTO`, `FUSE_PARALLEL_DIROPS`,
//!   `FUSE_HANDLE_KILLPRIV_V2`, `FUSE_CACHE_SYMLINKS`, and `FUSE_OVER_IO_URING` (only
//!   when `/sys/module/fuse/parameters/enable_uring == "Y"`, `io_uring_setup` is allowed,
//!   and the kernel advertises `FUSE_OVER_IO_URING`; otherwise falls back cleanly to
//!   `/dev/fuse`).
//! - `opendir` returns `ENOSYS` (when `FUSE_NO_OPENDIR_SUPPORT` is negotiated) so the
//!   kernel caches directories with zero `opendir`/`releasedir` RPCs.
//! - Read-only file handles keep the page cache. Writable handles use `FOPEN_DIRECT_IO` when the
//!   kernel can still map them (`FUSE_DIRECT_IO_ALLOW_MMAP`): a short or failed write then never
//!   leaves bytes in kernel pages that the upper file does not hold, and the kernel drops cached
//!   pages of the range before it sends the write.
//! - Stable immutable directory cursors in `readdir` and `readdirplus` (backed by
//!   `LineVfs::readdir` snapshots): never skip entries on concurrent `rm -rf`, report
//!   `d_ino == st_ino`, and roll back unused `nlookup` increments on buffer-full in
//!   `readdirplus`.
//! - Reusable thread-local read buffer on upper files (zero `vec![0u8; 1MiB]` per call).
//! - Exact `forget(ino, nlookup)` forwarding to `LineVfs::forget` (fixing premature
//!   deletion of open-unlinked files).
//! - Clears `suid`/`sgid` bits on `setattr` size/owner change and on `write` with
//!   `FUSE_WRITE_KILL_SUIDGID` (`FUSE_HANDLE_KILLPRIV_V2`).
//! - NO `.git/index` stat spoofing, NO global `SIGUSR2`, NO `FUSE_PASSTHROUGH`.
//! - [`FuseHub`] manages multiple mounted lines in one unprivileged `layr-host` process
//!   sharing ONE `Arc<TreeCache>` and ONE `Arc<OverlapRegistry>`, using transactional
//!   freeze + verified lazy detach + `fusectl` abort so busy CWDs never deadlock.

use crate::{FuseMountConfig, UnmountStatus, parse_fuse_conf_allow_other};
use DetachMode::*;
use FileType::*;
use MountOption::*;
use MountOwnership::*;
use VfsError::*;
use anyhow::{Context, Error, Result, anyhow, bail};
use fuser::{
    BackgroundSession, Config as FuserConfig, Errno, FileAttr as FuseFileAttr, FileHandle, FileType as FuseFileType, Filesystem,
    FopenFlags, Generation, INodeNo, InitFlags, KernelConfig, LockOwner, Mode, MountOption, Notifier, OpenFlags, Owner,
    RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatfs, ReplyWrite, Request, SecurityContext, Session, SessionACL, SetAttr as FuseSetAttr, TimeOrNow, WriteFlags,
};
use layr_objects::{
    fsutil::{LocalTool, linux_kernel_at_least, local_tool_cmd, lossy, time_parts, unpoison},
    mountinfo::{self, MountRow},
};
use layr_vfs_core::*;
use libc::{
    EACCES, ENODEV, ENOTCONN, EPERM, ESTALE, F_GETFL, F_SETFL, O_ACCMODE, O_NONBLOCK, O_RDONLY, RLIM_INFINITY, RLIMIT_NOFILE,
    SYS_io_uring_setup, close, fcntl, geteuid, getrlimit, major, minor, rlimit, statfs, syscall,
};
use rustix::mount::UnmountFlags;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, hash_map::RandomState},
    env,
    ffi::{CString, OsStr},
    fmt, fs,
    hash::{BuildHasher, Hasher},
    io::{self, Error as IoError, ErrorKind, Read, Result as IoResult},
    mem::MaybeUninit,
    ops::Range,
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    slice,
    sync::{
        Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard,
        atomic::{AtomicBool, AtomicU32, Ordering::*},
        mpsc::{Receiver, RecvTimeoutError::Timeout, sync_channel},
    },
    thread::{Builder, JoinHandle, available_parallelism, sleep},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Maximum single read/write payload negotiated with FUSE (1 MiB) — matches `fuser` io_uring
/// payload buffer size so replies never exceed the ring buffer (`EMSGSIZE`).
const MAX_IO_SIZE: u32 = 1024 * 1024;
const URING_PAYLOAD_SIZE: usize = MAX_IO_SIZE as usize;

/// Upper bound on retained thread-local read buffer capacity (4 MiB).
const MAX_RETAINED_READ_BUF: usize = 4 * 1024 * 1024;

/// Maximum concurrent in-flight multi-page directory enumerations cached per mount.
const DIR_CURSOR_CACHE_CAPACITY: usize = 1024;

/// Sentinel FUSE directory offset indicating EOF (strictly positive `i64`).
const EOF_OFFSET: u64 = i64::MAX as u64;

/// Valid directory cursor ids: `0` marks a fresh enumeration and `0x7FFF_FFFF` is part of [`EOF_OFFSET`].
const CURSOR_IDS: Range<u32> = 1..0x7FFF_FFFF;

thread_local! {
    /// Reusable per-worker read buffer to avoid allocating `vec![0u8; 1MiB]` per FUSE `read()`.
    static READ_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Check whether this Linux kernel supports `FUSE_DIRECT_IO_ALLOW_MMAP` (Linux 6.6+),
/// which live writable FUSE lines require for coherent direct I/O + shared mappings.
pub fn fuse_direct_io_mmap_available() -> bool {
    linux_kernel_at_least(6, 6)
}

/// Check whether Linux FUSE-over-`io_uring` is enabled in the kernel and `io_uring_setup(2)` is permitted.
pub fn fuse_uring_available() -> bool {
    let enabled = fs::read_to_string("/sys/module/fuse/parameters/enable_uring").is_ok_and(|s| matches!(s.trim(), "Y" | "1"));
    if !enabled {
        return false;
    }
    let mut params = [0u64; 15];
    // SAFETY: valid zeroed 120-byte `io_uring_params` struct passed to `io_uring_setup`.
    let fd = unsafe { syscall(SYS_io_uring_setup, 2u32, params.as_mut_ptr()) } as i32;
    if fd >= 0 {
        unsafe {
            close(fd);
        }
        true
    } else {
        false
    }
}

/// Require enough `RLIMIT_NOFILE` headroom for all possible-CPU io_uring queues plus 32 spare FDs
/// (`/dev/fuse` clones, `abort_fd`, `fusermount3`, and VFS reads) before enabling FUSE io_uring.
fn fuse_uring_has_fd_headroom() -> bool {
    let Some(queues) = fuser::uring_queue_count() else { return false };
    let mut lim = rlimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { getrlimit(RLIMIT_NOFILE, &mut lim) } != 0 || lim.rlim_cur == RLIM_INFINITY {
        return true;
    }
    let Ok(open) = fs::read_dir("/proc/self/fd").map(|d| d.count()) else { return true };
    open.saturating_add(queues).saturating_add(32) <= lim.rlim_cur as usize
}

fn build_fuser_config(fs_name: &str, allow_other: bool, use_uring: bool) -> FuserConfig {
    let mut fuser_cfg = FuserConfig::default();
    fuser_cfg.acl = if allow_other { SessionACL::All } else { SessionACL::Owner };
    fuser_cfg.n_threads = Some(available_parallelism().map_or(2, |n| n.get().clamp(2, 8)));
    fuser_cfg.clone_fd = true;
    fuser_cfg.uring_payload = if use_uring { URING_PAYLOAD_SIZE } else { 0 };
    fuser_cfg.mount_options = vec![FSName(fs_name.to_owned()), Subtype("layrfs".to_string()), RW, NoDev, NoSuid, NoAtime];
    if allow_other {
        fuser_cfg.mount_options.push(DefaultPermissions);
    }
    fuser_cfg
}

fn is_permission_denied(err: &io::Error) -> bool {
    err.kind() == ErrorKind::PermissionDenied || matches!(err.raw_os_error(), Some(EPERM | EACCES))
}

#[inline]
fn encode_dir_offset(cursor_id: u32, next_idx: u32) -> u64 {
    debug_assert!(CURSOR_IDS.contains(&cursor_id));
    (u64::from(cursor_id) << 32) | u64::from(next_idx)
}

/// Split a directory offset into its cursor id and entry index. `None` for `0`, [`EOF_OFFSET`]
/// and any offset that [`encode_dir_offset`] cannot produce.
#[inline]
fn decode_dir_offset(offset: u64) -> Option<(u32, usize)> {
    let cursor_id = (offset >> 32) as u32;
    CURSOR_IDS.contains(&cursor_id).then_some((cursor_id, offset as u32 as usize))
}

/// `mode` without suid, and without sgid if the group may execute the file.
#[inline]
fn clear_suid_sgid(mode: u32) -> u32 {
    let sgid = if mode & 0o0010 != 0 { 0o2000 } else { 0 };
    mode & !(0o4000 | sgid)
}

#[inline]
fn to_fuse_file_type(kind: FileType) -> FuseFileType {
    match kind {
        Regular => FuseFileType::RegularFile,
        Directory => FuseFileType::Directory,
        Symlink => FuseFileType::Symlink,
    }
}

#[inline]
fn vfs_err_to_errno(err: VfsError) -> Errno {
    Errno::from_i32(err.to_errno())
}

/// Names and symlink targets are UTF-8 in a line; any other name is `EINVAL`.
#[inline]
fn utf8(name: &OsStr) -> VfsResult<&str> {
    name.to_str().ok_or_else(|| InvalidInput("name is not UTF-8".into()))
}

fn unix_to_system_time(secs: i64, nsec: u32) -> SystemTime {
    let whole = Duration::from_secs(secs.unsigned_abs());
    let base = if secs >= 0 { UNIX_EPOCH + whole } else { UNIX_EPOCH.checked_sub(whole).unwrap_or(UNIX_EPOCH) };
    base + Duration::from_nanos(nsec.min(999_999_999).into())
}

/// Device of the filesystem visible at `path` (a final symlink is not followed).
fn device_of(path: &Path) -> IoResult<u64> {
    fs::symlink_metadata(path).map(|meta| meta.dev())
}

#[derive(Clone, Debug)]
struct DirSnapshot {
    parent_ino: u64,
    entries: Arc<Vec<DirEntry>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DirCursorKey {
    dir_ino: u64,
    cursor_id: u32,
}

/// One `readdir`/`readdirplus` request resolved to a snapshot and the first entry to send.
struct DirPage {
    key: DirCursorKey,
    start: usize,
    snapshot: DirSnapshot,
    from_cache: bool,
}

impl DirPage {
    /// Entry count including `.` and `..`.
    fn len(&self) -> usize {
        self.snapshot.entries.len().saturating_add(2)
    }

    /// Offset the kernel passes back to continue after entry `idx`.
    fn offset_after(&self, idx: usize) -> u64 {
        if idx + 1 >= self.len() { EOF_OFFSET } else { encode_dir_offset(self.key.cursor_id, (idx + 1) as u32) }
    }
}

/// Bounded LRU store of immutable directory enumeration snapshots keyed by `(dir_ino, cursor_id)`.
///
/// Guarantees that multi-page `readdir`/`readdirplus` enumerations remain stable across
/// concurrent `unlink` / `rm -rf` even with `opendir` disabled (`fh == 0`).
struct DirCursorCache {
    next_id: AtomicU32,
    inner: Mutex<StampedLru<DirCursorKey, DirSnapshot>>,
}

impl DirCursorCache {
    fn new() -> Self {
        Self { next_id: AtomicU32::new(1), inner: Mutex::new(StampedLru::with_capacity(64)) }
    }
    fn inner_l(&self) -> MutexGuard<'_, StampedLru<DirCursorKey, DirSnapshot>> {
        unpoison(self.inner.lock())
    }
    fn get(&self, key: DirCursorKey) -> Option<DirSnapshot> {
        self.inner_l().touch(&key).cloned()
    }
    fn insert(&self, key: DirCursorKey, snapshot: DirSnapshot) {
        let evicted = {
            let mut g = self.inner_l();
            let old = g.insert(key, snapshot);
            (old, g.evict_to_len(DIR_CURSOR_CACHE_CAPACITY))
        };
        drop(evicted);
    }
    fn remove(&self, key: DirCursorKey) {
        drop(self.inner_l().remove(&key));
    }
    fn clear(&self) {
        drop(self.inner_l().drain_values());
    }
}

fn silently(f: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}

fn remove_matching_line(mounted: &RwLock<HashMap<String, MountedLine>>, name: &str, vfs: &Arc<LineVfs>) -> Option<MountedLine> {
    let mut g = unpoison(mounted.write());
    g.get(name).is_some_and(|m| Arc::ptr_eq(&m.vfs, vfs)).then(|| g.remove(name)).flatten()
}

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn row_matches(r: &MountRow, dev: u64, key: &str, exact: bool) -> bool {
    r.dev == dev && if exact { r.is_layr_exact(key) } else { r.is_layr_source(key) }
}

struct StaleMount {
    mp: PathBuf,
    dev: u64,
    src: String,
    mode: DetachMode,
    sess: Option<BackgroundSession>,
}

struct StaleEntry {
    mp: PathBuf,
    inner: Arc<Mutex<Option<StaleMount>>>,
}

impl StaleMount {
    fn new(mp: PathBuf, dev: u64, src: String) -> Self {
        Self { mp, dev, src, mode: Closing, sess: None }
    }

    fn try_resolve_abort(&mut self) -> bool {
        let Ok(rows) = mountinfo::read() else { return false };
        let Some(r) = find_mount_row(&rows, &self.mp, &self.src) else { return true };
        self.dev = r.dev;
        if try_abort(open_verified_abort_fd(None, r.mount_id, self.dev, &self.src)) {
            self.mode = Dead;
        }
        false
    }

    fn detach_now(&self, no_threads: bool) -> bool {
        let mode = if no_threads && matches!(self.mode, Closing) { Unprobed } else { self.mode };
        self.dev != 0 && detach_layr_mounts_inner(&self.mp, self.dev, &self.src, true, mode).is_ok()
    }

    fn resolve_and_detach(&mut self, no_threads: bool) -> bool {
        ((self.dev == 0 || matches!(self.mode, Closing)) && self.try_resolve_abort()) || self.detach_now(no_threads)
    }
}

fn finish_stale(
    stale: &Mutex<Vec<StaleEntry>>,
    e: &Arc<Mutex<Option<StaleMount>>>,
    cleared: bool,
    sess: Option<BackgroundSession>,
    mut g: MutexGuard<'_, Option<StaleMount>>,
) -> Option<BackgroundSession> {
    let ret = if cleared {
        g.take().and_then(|mut m| m.sess.take())
    } else {
        if let Some(s) = sess
            && let Some(m) = g.as_mut()
        {
            m.sess = Some(s);
        }
        None
    };
    drop(g);
    if cleared {
        unpoison(stale.lock()).retain(|x| !Arc::ptr_eq(&x.inner, e));
    }
    ret
}

fn try_abort(fd: Option<fs::File>) -> bool {
    fd.is_some_and(|mut f| io::Write::write_all(&mut f, b"1").is_ok())
}

fn find_mount_row<'a>(rows: &'a [MountRow], mp: &Path, src: &str) -> Option<&'a MountRow> {
    rows.iter()
        .rev()
        .find(|r| r.mount_point == mp && r.is_layr_exact(src))
        .or_else(|| rows.iter().rev().find(|r| r.is_layr_exact(src)))
}

fn open_verified_abort_fd(f: Option<&mut fs::File>, id: u64, dev: u64, src: &str) -> Option<fs::File> {
    (dev != 0 && major(dev) == 0)
        .then(|| fs::OpenOptions::new().write(true).open(format!("/sys/fs/fuse/connections/{}/abort", minor(dev))).ok())
        .flatten()
        .filter(|_| {
            f.map_or_else(mountinfo::read, mountinfo::read_file)
                .ok()
                .is_some_and(|rows| rows.iter().any(|r| r.mount_id == id && row_matches(r, dev, src, true)))
        })
}

fn abort_and_reap(
    abort_fd: Option<fs::File>,
    mut sess: BackgroundSession,
    item: Option<StaleMount>,
    stale: Arc<Mutex<Vec<StaleEntry>>>,
) -> Option<(JoinHandle<()>, Receiver<Option<io::Error>>)> {
    let aborted = try_abort(abort_fd);
    sess.disarm_mount();
    // Publish pending cleanup ownership BEFORE spawning or signaling callers so an immediate
    // `unmount_all`/`Drop` or concurrent `mount_line` can never miss or bypass it.
    let entry = item.map(|mut m| {
        if aborted {
            m.mode = Dead;
        }
        let mp = m.mp.clone();
        let inner = Arc::new(Mutex::new(Some(m)));
        unpoison(stale.lock()).push(StaleEntry { mp, inner: inner.clone() });
        inner
    });
    let sess_slot = Arc::new(Mutex::new(Some(sess)));
    let (tx, rx) = sync_channel(1);
    let (slot_bg, entry_bg, stale_bg) = (sess_slot.clone(), entry.clone(), stale.clone());
    let Ok(h) = Builder::new().name("fuse-reap".into()).spawn(move || {
        let mut sess = unpoison(slot_bg.lock()).take();
        let join = |s: &mut Option<BackgroundSession>, w| {
            s.as_ref().is_some_and(|x| x.connection_ended(w)).then(|| s.take().unwrap().join().err()).flatten()
        };
        let Some(e) = entry_bg else {
            let _ = tx.send(join(&mut sess, ms(200)));
            return;
        };
        let mut g = unpoison(e.lock());
        // Resolve `dev == 0` and retry verified fusectl abort BEFORE computing `fast` so a slow
        // detach helper can never precede error delivery after a successful abort.
        if let Some(m) = g.as_mut()
            && (m.dev == 0 || matches!(m.mode, Closing))
            && m.try_resolve_abort()
        {
            *g = None;
        }
        let fast = g.as_ref().is_none_or(|m| matches!(m.mode, Dead)) || sess.as_ref().is_some_and(|s| s.connection_ended(ms(0)));
        if fast {
            let _ = tx.send(join(&mut sess, ms(200)));
        }
        let cleared = g.as_ref().is_none_or(|m| m.detach_now(false));
        if !fast {
            let _ = tx.send(join(&mut sess, if cleared { ms(200) } else { ms(0) }));
        }
        finish_stale(&stale_bg, &e, cleared, sess, g);
    }) else {
        // Thread spawn failed (e.g. RLIMIT_NPROC): try inline verified abort/detach without
        // spawning threads, keeping the entry visible in `stale` until verified cleared.
        if let Some(e) = entry {
            let mut g = unpoison(e.lock());
            let cleared = g.as_mut().is_none_or(|m| m.resolve_and_detach(true));
            finish_stale(&stale, &e, cleared, unpoison(sess_slot.lock()).take(), g);
        }
        return None;
    };
    Some((h, rx))
}

/// Thin Linux FUSE filesystem adapter implementing `Filesystem` directly over
/// [`Arc<LineVfs>`].
pub struct LayrFuseFs {
    vfs: Arc<LineVfs>,
    uid: u32,
    gid: u32,
    attr_ttl: Duration,
    use_uring_requested: bool,
    negotiated_no_opendir: AtomicBool,
    dir_cursors: DirCursorCache,
}

impl LayrFuseFs {
    /// Construct a new [`LayrFuseFs`] adapter over `vfs`.
    fn new(vfs: Arc<LineVfs>, cfg: &FuseMountConfig, use_uring_requested: bool) -> Self {
        Self {
            vfs,
            uid: cfg.uid,
            gid: cfg.gid,
            attr_ttl: Duration::from_secs(cfg.attr_ttl_secs),
            use_uring_requested,
            negotiated_no_opendir: AtomicBool::new(false),
            dir_cursors: DirCursorCache::new(),
        }
    }

    /// Writable handles use `FOPEN_DIRECT_IO` (with `FUSE_DIRECT_IO_ALLOW_MMAP` negotiated at init)
    /// so every write goes directly to the VFS without kernel page-cache staleness.
    fn file_open_flags(open_flags: i32) -> FopenFlags {
        if open_flags & O_ACCMODE != O_RDONLY {
            FopenFlags::FOPEN_KEEP_CACHE | FopenFlags::FOPEN_DIRECT_IO
        } else {
            FopenFlags::FOPEN_KEEP_CACHE
        }
    }

    /// Open `ino` with `open_flags`: the handle is `1` for a writable open, which the core tracks
    /// until `release`.
    fn open_handle(&self, ino: u64, open_flags: i32) -> (FileHandle, FopenFlags) {
        let writable = open_flags & O_ACCMODE != O_RDONLY;
        if writable {
            self.vfs.mark_ino_dirty_for_open(ino);
        }
        (FileHandle(u64::from(writable)), Self::file_open_flags(open_flags))
    }

    /// Mode that strips the suid/sgid bits of regular file `ino`, or `None` if it has none to strip.
    fn mode_without_suid_sgid(&self, ino: u64) -> VfsResult<Option<u32>> {
        let cur = self.vfs.getattr(ino)?;
        let cleared = clear_suid_sgid(cur.mode);
        Ok((cur.kind == Regular && cleared != cur.mode).then_some(cleared))
    }

    fn kill_suid_sgid(&self, ino: u64, kill: bool) -> VfsResult<()> {
        if kill && let Some(mode) = self.mode_without_suid_sgid(ino)? {
            self.vfs.setattr(ino, SetAttr { mode: Some(mode), ..Default::default() })?;
        }
        Ok(())
    }

    /// Convert a `layr-vfs-core` [`FileAttr`] into a `fuser::FileAttr` guaranteeing
    /// `st_ino == ino` and zero `.git/index` stat spoofing.
    #[inline]
    fn to_fuse_attr(&self, attr: &FileAttr) -> FuseFileAttr {
        FuseFileAttr {
            ino: INodeNo(attr.ino),
            size: attr.size,
            blocks: attr.blocks,
            atime: unix_to_system_time(attr.atime, 0),
            mtime: unix_to_system_time(attr.mtime, attr.mtime_nsec),
            ctime: unix_to_system_time(attr.ctime, attr.ctime_nsec),
            crtime: UNIX_EPOCH,
            kind: to_fuse_file_type(attr.kind),
            perm: (attr.mode & 0o7777) as u16,
            nlink: attr.nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    /// Load or resume a stable immutable directory snapshot for `(dir_ino, offset)`.
    ///
    /// Returns `Ok(None)` when `offset == EOF_OFFSET` (caller should reply empty immediately).
    fn load_dir_page(&self, dir_ino: u64, offset: u64) -> Result<Option<DirPage>, Errno> {
        if offset == EOF_OFFSET {
            return Ok(None);
        }
        let mut start = 0;
        if offset != 0 {
            let (cursor_id, idx) = decode_dir_offset(offset).ok_or(Errno::EINVAL)?;
            let key = DirCursorKey { dir_ino, cursor_id };
            if let Some(snapshot) = self.dir_cursors.get(key) {
                return Ok(Some(DirPage { key, start: idx, snapshot, from_cache: true }));
            }
            start = idx;
        }
        let entries = Arc::new(self.vfs.readdir(dir_ino, 0, 0).map_err(vfs_err_to_errno)?.entries);
        let snapshot = DirSnapshot { parent_ino: self.vfs.parent_of(dir_ino).unwrap_or(ROOT_INO), entries };
        let cursor_id = loop {
            let id = self.dir_cursors.next_id.fetch_add(1, Relaxed) & 0x7FFF_FFFF;
            if CURSOR_IDS.contains(&id) {
                break id;
            }
        };
        let key = DirCursorKey { dir_ino, cursor_id };
        Ok(Some(DirPage { key, start, snapshot, from_cache: false }))
    }

    /// Keep the snapshot of an unfinished enumeration, and drop it once every entry was sent.
    fn finish_dir_page(&self, page: DirPage, finished: bool) {
        match (finished, page.from_cache) {
            (true, true) => self.dir_cursors.remove(page.key),
            (false, false) => self.dir_cursors.insert(page.key, page.snapshot),
            _ => {}
        }
    }

    fn send_entry(&self, res: VfsResult<FileAttr>, reply: ReplyEntry) {
        match res {
            Ok(attr) => reply.entry(&self.attr_ttl, &self.to_fuse_attr(&attr), Generation(attr.generation)),
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn send_attr(&self, res: VfsResult<FileAttr>, reply: ReplyAttr) {
        match res {
            Ok(attr) => reply.attr(&self.attr_ttl, &self.to_fuse_attr(&attr)),
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn send_empty(res: VfsResult<()>, reply: ReplyEmpty) {
        match res {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }
}

impl Filesystem for LayrFuseFs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> IoResult<()> {
        let caps = config.capabilities();

        // Keep max_write and max_readahead within the 1 MiB io_uring payload window.
        let _ = config.set_max_write(MAX_IO_SIZE);
        let _ = config.set_max_readahead(MAX_IO_SIZE);
        // Preserve partial direct-write prefix semantics instead of turning short writes into EIO.
        config.remove_capabilities(InitFlags::FUSE_ASYNC_DIO);

        // Every open reaches `open`, which picks the handle's cache mode (no `FUSE_NO_OPEN_SUPPORT`).
        require_direct_io_mmap(caps)?;
        let _ = config.add_capabilities(InitFlags::FUSE_DIRECT_IO_ALLOW_MMAP);

        if caps.contains(InitFlags::FUSE_NO_OPENDIR_SUPPORT) {
            let _ = config.add_capabilities(InitFlags::FUSE_NO_OPENDIR_SUPPORT);
            self.negotiated_no_opendir.store(true, Release);
        }

        for flag in [
            InitFlags::FUSE_DO_READDIRPLUS,
            InitFlags::FUSE_READDIRPLUS_AUTO,
            InitFlags::FUSE_PARALLEL_DIROPS,
            InitFlags::FUSE_HANDLE_KILLPRIV_V2,
            InitFlags::FUSE_CACHE_SYMLINKS,
        ] {
            if caps.contains(flag) {
                let _ = config.add_capabilities(flag);
            }
        }

        // Explicitly NEVER request FUSE_PASSTHROUGH (ADR-0005).
        if self.use_uring_requested && caps.contains(InitFlags::FUSE_OVER_IO_URING) {
            let _ = config.add_capabilities(InitFlags::FUSE_OVER_IO_URING);
        }

        Ok(())
    }

    fn destroy(&self) {
        self.dir_cursors.clear();
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.send_entry(utf8(name).and_then(|name| self.vfs.lookup(parent.0, name)), reply);
    }

    /// Forward the EXACT `nlookup: u64` count directly to `LineVfs::forget`
    /// (fixing the premature-delete bug on open-unlinked files).
    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.vfs.forget(ino.0, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        self.send_attr(self.vfs.getattr(ino.0), reply);
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        changes: FuseSetAttr,
        _fh: Option<FileHandle>,
        kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let set = || -> VfsResult<_> {
            let mut set = SetAttr { mode: changes.mode.map(|m| m.bits().into()), size: changes.size, ..Default::default() };
            // `FUSE_HANDLE_KILLPRIV_V2` / `FATTR_KILL_SUIDGID`: a truncate or ownership change that
            // names no mode clears the suid/sgid bits.
            if changes.mode.is_none()
                && (kill_suid_gid || changes.size.is_some() || changes.uid.is_some() || changes.gid.is_some())
            {
                set.mode = self.mode_without_suid_sgid(ino.0)?;
            }
            let to_unix = |t| match t {
                TimeOrNow::SpecificTime(st) => time_parts(st),
                TimeOrNow::Now => wall_clock_now(),
            };
            (set.mtime, set.mtime_nsec) = changes.mtime.map(to_unix).unzip();
            set.atime = changes.atime.map(|at| to_unix(at).0);
            self.vfs.setattr(ino.0, set)
        };
        self.send_attr(set(), reply);
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.vfs.readlink(ino.0) {
            Ok(target) => reply.data(target.as_bytes()),
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        kind: FuseFileType,
        mode: Mode,
        _umask: Mode,
        _rdev: u32,
        _owner: Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        if kind != FuseFileType::RegularFile {
            reply.error(Errno::EPERM);
            return;
        }
        self.send_entry(utf8(name).and_then(|name| self.vfs.create(parent.0, name, mode.bits().into())), reply);
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _umask: Mode,
        _owner: Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        self.send_entry(utf8(name).and_then(|name| self.vfs.mkdir(parent.0, name, mode.bits().into())), reply);
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        Self::send_empty(utf8(name).and_then(|name| self.vfs.unlink(parent.0, name)), reply);
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        Self::send_empty(utf8(name).and_then(|name| self.vfs.rmdir(parent.0, name)), reply);
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let create = || self.vfs.symlink(parent.0, utf8(link_name)?, utf8(target.as_os_str())?);
        self.send_entry(create(), reply);
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        if flags.intersects(RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT) {
            reply.error(Errno::EINVAL);
            return;
        }
        let rename = || {
            let (name, newname) = (utf8(name)?, utf8(newname)?);
            if flags.contains(RenameFlags::RENAME_NOREPLACE)
                && let Ok(existing) = self.vfs.lookup(newparent.0, newname)
            {
                self.vfs.forget(existing.ino, 1);
                return Err(AlreadyExists);
            }
            self.vfs.rename(parent.0, name, newparent.0, newname)
        };
        Self::send_empty(rename(), reply);
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, kill_suid_gid: bool, reply: ReplyOpen) {
        if let Err(e) = self.kill_suid_sgid(ino.0, kill_suid_gid) {
            return reply.error(vfs_err_to_errno(e));
        }
        let (fh, open_flags) = self.open_handle(ino.0, flags.0);
        reply.opened(fh, open_flags);
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if size == 0 {
            reply.data(&[]);
            return;
        }
        // Reuse one per-worker thread-local buffer for BOTH upper and lower reads so 1 MiB FUSE
        // reads never allocate/munmap a fresh Vec per RPC (eliminating ~328k page faults/1.28 GiB).
        READ_BUF.with_borrow_mut(|buf| {
            let want = size as usize;
            buf.reserve(want);
            let dst = &mut buf.spare_capacity_mut()[..want];
            match self.vfs.read_into(ino.0, offset, dst) {
                Ok((n, _)) => {
                    // SAFETY: `LineVfs::read_into` initialized the first `n` bytes of `dst`.
                    let data = unsafe { slice::from_raw_parts(dst.as_ptr().cast::<u8>(), n) };
                    reply.data(data);
                }
                Err(e) => reply.error(vfs_err_to_errno(e)),
            }
            if buf.capacity() > MAX_RETAINED_READ_BUF {
                buf.shrink_to(MAX_RETAINED_READ_BUF);
            }
        });
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self
            .kill_suid_sgid(ino.0, write_flags.contains(WriteFlags::FUSE_WRITE_KILL_SUIDGID))
            .and_then(|()| self.vfs.write(ino.0, offset, data))
        {
            Ok(written) => reply.written(u32::try_from(written).unwrap_or(u32::MAX)),
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lock_owner: LockOwner, reply: ReplyEmpty) {
        // Returning ENOSYS instructs Linux FUSE to set `fc->no_flush = 1` and return 0 on close(2).
        reply.error(Errno::ENOSYS);
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if fh.0 == 1 {
            self.vfs.release_writable_open(ino.0);
        }
        reply.ok();
    }

    fn fsync(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, datasync: bool, reply: ReplyEmpty) {
        Self::send_empty(self.vfs.sync_inode(ino.0, datasync), reply);
    }

    /// Returns `ENOSYS` when `FUSE_NO_OPENDIR_SUPPORT` was negotiated so the kernel
    /// caches directories with zero `opendir`/`releasedir` RPCs (ADR-0005 benchmarks).
    fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        if self.negotiated_no_opendir.load(Acquire) {
            reply.error(Errno::ENOSYS);
        } else {
            reply.opened(FileHandle(0), FopenFlags::FOPEN_CACHE_DIR | FopenFlags::FOPEN_KEEP_CACHE);
        }
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let page = match self.load_dir_page(ino.0, offset) {
            Ok(Some(page)) => page,
            Ok(None) => return reply.ok(),
            Err(e) => return reply.error(e),
        };
        let finished = (page.start..page.len()).all(|idx| {
            let (entry_ino, kind, name) = match idx {
                0 => (ino.0, Directory, "."),
                1 => (page.snapshot.parent_ino, Directory, ".."),
                _ => {
                    let entry = &page.snapshot.entries[idx - 2];
                    (entry.ino, entry.kind, entry.name.as_str())
                }
            };
            !reply.add(INodeNo(entry_ino), page.offset_after(idx), to_fuse_file_type(kind), name)
        });
        self.finish_dir_page(page, finished);
        reply.ok();
    }

    fn readdirplus(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectoryPlus) {
        let dir_ino = ino.0;
        let page = match self.load_dir_page(dir_ino, offset) {
            Ok(Some(page)) => page,
            Ok(None) => return reply.ok(),
            Err(e) => return reply.error(e),
        };

        let mut finished = true;
        let mut added_any = false;
        for idx in page.start..page.len() {
            let (name, res, is_lookup): (&str, VfsResult<FileAttr>, bool) = match idx {
                0 => (".", self.vfs.getattr(dir_ino), false),
                1 => ("..", self.vfs.getattr(page.snapshot.parent_ino).or_else(|_| self.vfs.getattr(dir_ino)), false),
                _ => {
                    let entry = &page.snapshot.entries[idx - 2];
                    (&entry.name, self.vfs.lookup(dir_ino, &entry.name), true)
                }
            };
            match res {
                Ok(attr) => {
                    let fuse_attr = self.to_fuse_attr(&attr);
                    let next_off = page.offset_after(idx);
                    if reply.add(next_off, name, &self.attr_ttl, &fuse_attr, Generation(attr.generation)) {
                        if is_lookup {
                            self.vfs.forget(attr.ino, 1);
                        }
                        finished = false;
                        break;
                    }
                    added_any = true;
                }
                Err(NotFound) if is_lookup => continue,
                Err(e) => {
                    if !added_any {
                        reply.error(vfs_err_to_errno(e));
                        return;
                    }
                    finished = false;
                    break;
                }
            }
        }

        self.finish_dir_page(page, finished);
        reply.ok();
    }

    fn fsyncdir(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        Self::send_empty(self.vfs.sync_journal(), reply);
    }
    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        match self.vfs.statfs() {
            Ok(st) => reply.statfs(st.blocks, st.bfree, st.bavail, st.files, st.ffree, st.bsize, st.namelen, st.frsize),
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _umask: Mode,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        _owner: Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        match utf8(name).and_then(|name| self.vfs.create(parent.0, name, mode.bits().into())) {
            Ok(attr) => {
                let (fh, open_flags) = self.open_handle(attr.ino, flags.0);
                reply.created(&self.attr_ttl, &self.to_fuse_attr(&attr), Generation(attr.generation), fh, open_flags);
            }
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }
}

struct MountedLine {
    vfs: Arc<LineVfs>,
    mount_point: PathBuf,
    mount_dev: u64,
    mount_source: String,
    abort_fd: Option<fs::File>,
    notifier: Notifier,
    session: Option<BackgroundSession>,
}

/// Multi-line Linux FUSE session hub inside one unprivileged `layr-host` process.
///
/// Shares ONE [`Arc<TreeCache>`] and ONE [`Arc<OverlapRegistry>`] across all mounted
/// lines, and guarantees transactional token-checked detach without blocking on busy CWDs.
#[derive(Default)]
pub struct FuseHub {
    tree_cache: Arc<TreeCache>,
    overlap_registry: Arc<OverlapRegistry>,
    /// Serializes duplicate check, `Session::new`, `Session::spawn`, and readiness verification.
    mount_lock: Mutex<()>,
    /// Serializes detaches so `unmount_all` / concurrent unmounts never race past `FREEZING`.
    detach_lock: Mutex<()>,
    mounted: Arc<RwLock<HashMap<String, MountedLine>>>,
    /// Retains cleanup ownership of any failed startup mount whose detach could not finish yet.
    stale: Arc<Mutex<Vec<StaleEntry>>>,
}

impl fmt::Debug for FuseHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FuseHub").field("mounted_lines", &self.list_mounted()).finish()
    }
}

impl FuseHub {
    /// Create a [`FuseHub`] backed by a shared [`TreeCache`] and [`OverlapRegistry`].
    pub fn new(tree_cache: Arc<TreeCache>, overlap_registry: Arc<OverlapRegistry>) -> Self {
        let mut hub = Self::default();
        (hub.tree_cache, hub.overlap_registry) = (tree_cache, overlap_registry);
        hub
    }

    /// Retry verified abort/detach for any failed startup mounts whose cleanup could not finish yet.
    pub fn drain_stale(&self) {
        let entries: Vec<_> = unpoison(self.stale.lock()).iter().map(|e| e.inner.clone()).collect();
        for e in entries {
            let mut g = unpoison(e.lock());
            let cleared = g.as_mut().is_none_or(|m| m.resolve_and_detach(false));
            if let Some(sess) = finish_stale(&self.stale, &e, cleared, None, g) {
                let _ = abort_and_reap(None, sess, None, self.stale.clone());
            }
        }
    }

    /// Process-wide shared immutable [`TreeCache`].
    pub fn tree_cache(&self) -> &Arc<TreeCache> {
        &self.tree_cache
    }

    /// Process-wide shared dirty-event [`OverlapRegistry`].
    pub fn overlap_registry(&self) -> &Arc<OverlapRegistry> {
        &self.overlap_registry
    }

    fn mounted_r(&self) -> RwLockReadGuard<'_, HashMap<String, MountedLine>> {
        unpoison(self.mounted.read())
    }

    /// Mount `vfs` at `cfg.mount_point` under line name `name`, spawning the FUSE
    /// session and waiting until the mount is live and serving kernel requests.
    pub fn mount_line(&self, name: impl Into<String>, vfs: Arc<LineVfs>, cfg: FuseMountConfig) -> Result<()> {
        let name = name.into();
        if name.is_empty() {
            bail!("line name must not be empty");
        }
        if cfg.mount_point.as_os_str().is_empty() {
            bail!("mount_point must not be empty");
        }

        let try_allow_other = cfg.allow_other
            || match env::var("LAYR_FUSE_ALLOW_OTHER").ok().as_deref().map(str::trim) {
                Some(t) if t == "0" || t.eq_ignore_ascii_case("false") => false,
                Some(t) if t == "1" || t.eq_ignore_ascii_case("true") => true,
                _ => {
                    (unsafe { geteuid() == 0 })
                        || fs::read_to_string("/etc/fuse.conf").is_ok_and(|c| parse_fuse_conf_allow_other(&c))
                }
            };

        // Serialize duplicate check + session handshake + mount identity verification + hub
        // registration so two mounts of the same name never race.
        let _ml = unpoison(self.mount_lock.lock());
        if self.mounted_r().contains_key(&name) {
            bail!("line '{name}' is already mounted");
        }
        self.drain_stale();
        let has_stale = |p: &Path| unpoison(self.stale.lock()).iter().any(|s| s.mp == p);
        if has_stale(&cfg.mount_point) {
            bail!("previous failed FUSE mount at {} is still pending cleanup", cfg.mount_point.display());
        }
        fs::create_dir_all(&cfg.mount_point)
            .with_context(|| format!("failed to create mount point directory {}", cfg.mount_point.display()))?;
        let mount_point = fs::canonicalize(&cfg.mount_point).unwrap_or_else(|_| cfg.mount_point.clone());
        if mount_point != cfg.mount_point && has_stale(&mount_point) {
            bail!("previous failed FUSE mount at {} is still pending cleanup", mount_point.display());
        }
        // Pre-open `/proc/self/mountinfo` before mounting so post-mount identity verification needs
        // zero additional descriptors even under tight `RLIMIT_NOFILE`.
        let mut mountinfo_file = fs::File::open("/proc/self/mountinfo").context("open /proc/self/mountinfo")?;
        let want_uring = cfg.use_uring && fuse_uring_available() && fuse_uring_has_fd_headroom();
        let pre_mount_dev = device_of(&mount_point).ok();
        let mount_ctx = |what: &str| format!("{what} FUSE line '{name}' at {}", mount_point.display());
        let uring_fatal = Arc::new(AtomicBool::new(false));
        let open_session = |use_uring: bool| -> Result<(Session<LayrFuseFs>, String)> {
            let make = |allow_other: bool| -> io::Result<(Session<LayrFuseFs>, String)> {
                let mount_source = format!("layr@{:016x}:{name}", RandomState::new().build_hasher().finish());
                let mut s = Session::new(
                    LayrFuseFs::new(vfs.clone(), &cfg, use_uring),
                    &mount_point,
                    &build_fuser_config(&mount_source, allow_other, use_uring),
                )?;
                if use_uring {
                    let (mounted_ref, name_ref, vfs_ref, fatal_ref, stale_ref) =
                        (self.mounted.clone(), name.clone(), vfs.clone(), uring_fatal.clone(), self.stale.clone());
                    s.set_uring_fatal_handler(Arc::new(move || {
                        // Record fatal state first so startup always observes it before any VFS close.
                        fatal_ref.store(true, Release);
                        // Isolate each step so a panic in VFS cleanup never skips hub eviction.
                        silently(|| vfs_ref.mark_closed_and_unmount());
                        silently(|| {
                            if let Some(mut m) = remove_matching_line(&mounted_ref, &name_ref, &vfs_ref)
                                && let Some(sess) = m.session.take()
                            {
                                abort_and_reap(
                                    m.abort_fd.take(),
                                    sess,
                                    Some(StaleMount::new(m.mount_point, m.mount_dev, m.mount_source)),
                                    stale_ref.clone(),
                                );
                            }
                        });
                    }));
                }
                Ok((s, mount_source))
            };
            match make(try_allow_other) {
                Ok(v) => Ok(v),
                Err(err) if try_allow_other && is_permission_denied(&err) => make(false)
                    .with_context(|| format!("{} (fallback without allow_other after: {err})", mount_ctx("failed to mount"))),
                Err(err) => Err(Error::from(err).context(mount_ctx("failed to mount"))),
            }
        };
        let (session, mut mount_source) = open_session(want_uring)?;
        let negotiated_uring = session.negotiated_uring();
        let bg = match session.spawn_checked() {
            Ok(bg) => bg,
            Err((err, true))
                if want_uring && negotiated_uring && pre_mount_dev.is_some() && device_of(&mount_point).ok() == pre_mount_dev =>
            {
                // Ring creation/registration failed on one or more queues and the original mount
                // was verified detached; retry on `/dev/fuse`.
                eprintln!("warning: FUSE io_uring setup failed for '{name}' ({err}); falling back to /dev/fuse");
                let (fb, ms) = open_session(false)?;
                mount_source = ms;
                fb.spawn().with_context(|| mount_ctx("failed to spawn session thread for"))?
            }
            Err((err, _)) => return Err(Error::from(err).context(mount_ctx("failed to spawn session thread for"))),
        };
        let notifier = bg.notifier();
        let is_fatal = || uring_fatal.load(Acquire) || vfs.is_closed() || bg.connection_ended(ms(0));
        let find_our_row = |f: &mut fs::File, src: &str| -> IoResult<Option<(u64, u64, bool)>> {
            let rows = mountinfo::read_file(f)?;
            let Some(row) = find_mount_row(&rows, &mount_point, src) else { return Ok(None) };
            let owned = row.mount_point == mount_point
                && row.dev != 0
                && row.dev != pre_mount_dev.unwrap_or(0)
                && family_state_inner(&rows, row.dev, src, true) == Owned;
            Ok(Some((row.mount_id, row.dev, owned)))
        };
        let reap_err = |bg: BackgroundSession, abort_fd: Option<fs::File>, item: Option<StaleMount>| -> String {
            silently(|| vfs.mark_closed_and_unmount());
            abort_and_reap(abort_fd, bg, item, self.stale.clone())
                .and_then(|(_, rx)| rx.recv_timeout(ms(100)).ok().flatten())
                .map_or_else(String::new, |se| format!(" (session: {se})"))
        };
        let (mount_id, mount_dev) = match find_our_row(&mut mountinfo_file, &mount_source) {
            Ok(Some((id, dev, _))) => (id, dev),
            Ok(None) => bail!("{}{}", mount_ctx("failed to verify mount identity for"), reap_err(bg, None, None)),
            Err(err) => {
                let tail = reap_err(bg, None, Some(StaleMount::new(mount_point.clone(), 0, mount_source)));
                bail!("{}: {err}{tail}", mount_ctx("failed to read mountinfo for"));
            }
        };
        // Confirm our unique per-mount row stayed continuously live across `open_fuse_abort_fd`
        // so `mount_dev` could not have been freed and recycled to another connection.
        let abort_fd = open_verified_abort_fd(Some(&mut mountinfo_file), mount_id, mount_dev, &mount_source);
        if let Err(err) = wait_until_mount_ready(&mount_point, mount_dev, &is_fatal) {
            let tail = reap_err(bg, abort_fd, Some(StaleMount::new(mount_point.clone(), mount_dev, mount_source)));
            return Err(err).with_context(|| format!("{}{tail}", mount_ctx("mount did not become ready for")));
        }
        let verified = find_our_row(&mut mountinfo_file, &mount_source)
            .ok()
            .flatten()
            .is_some_and(|(id, dev, owned)| id == mount_id && dev == mount_dev && owned);
        let mut mounted = unpoison(self.mounted.write());
        if !verified || is_fatal() {
            drop(mounted);
            let tail = reap_err(bg, abort_fd, Some(StaleMount::new(mount_point.clone(), mount_dev, mount_source)));
            let what = if !verified { "failed to verify mount identity for" } else { "FUSE session ended during startup for" };
            bail!("{}{tail}", mount_ctx(what));
        }
        // Attach the hub's shared OverlapRegistry only after verification succeeds (under `mount_lock`)
        // so a failed or losing concurrent mount never sends dirty events.
        vfs.attach_overlap_registry(self.overlap_registry.clone());
        mounted.insert(name, MountedLine { vfs, mount_point, mount_dev, mount_source, abort_fd, notifier, session: Some(bg) });
        Ok(())
    }

    /// Cleanly detach line `name` without a token guard.
    #[cfg(test)]
    pub fn unmount_line(&self, name: &str) -> Result<()> {
        match self.unmount_line_checked(name, None)? {
            UnmountStatus::Detached { .. } => Ok(()),
            UnmountStatus::NotMounted => Err(anyhow!("line '{name}' is not mounted")),
            UnmountStatus::Stale => Err(anyhow!("line '{name}' changed concurrently")),
        }
    }

    /// Transactionally freeze, verify `expected_token` (if any), detach from the VFS namespace,
    /// close & sync `LineVfs`, and reap the FUSE session without deadlocking on lingering CWDs.
    pub fn unmount_line_checked(&self, name: &str, expected_token: Option<&str>) -> Result<UnmountStatus> {
        let (status, reap) = self.detach_inner(name, expected_token)?;
        if let Some(handle) = reap {
            wait_reap(handle, Instant::now() + ms(200));
        }
        Ok(status)
    }

    fn detach_inner(&self, name: &str, expected_token: Option<&str>) -> Result<(UnmountStatus, Option<JoinHandle<()>>)> {
        self.drain_stale();
        let _detach_guard = unpoison(self.detach_lock.lock());
        let Some((vfs, mount_point, mount_dev, mount_source)) =
            self.mounted_r().get(name).map(|m| (m.vfs.clone(), m.mount_point.clone(), m.mount_dev, m.mount_source.clone()))
        else {
            return Ok((UnmountStatus::NotMounted, None));
        };

        match vfs.freeze_for_detach(expected_token) {
            Ok(()) => {}
            Err(VfsError::Stale) => return Ok((UnmountStatus::Stale, None)),
            Err(e) => return Err(e.into()),
        }

        if let Err(err) = detach_layr_mounts_inner(&mount_point, mount_dev, &mount_source, true, Live) {
            vfs.unfreeze_detach();
            return Err(err);
        }

        // Permanently close & sync VFS BEFORE removing from `mounted` so a concurrent mount
        // of the same name can never open `journal.bin` while the old VFS is still syncing.
        vfs.mark_closed_and_unmount();
        let mounted = remove_matching_line(&self.mounted, name, &vfs);
        let reap = mounted.and_then(|mut m| {
            let (sess, abort_fd) = (m.session.take()?, m.abort_fd.take());
            drop(m);
            abort_and_reap(abort_fd, sess, None, self.stale.clone()).map(|(h, _)| h)
        });
        Ok((UnmountStatus::Detached { token_checked: expected_token.is_some() }, reap))
    }

    /// Cleanly detach all currently mounted lines with a bounded join wait on shutdown.
    pub fn unmount_all(&self) -> Result<()> {
        self.drain_stale();
        let (mut first_err, mut reaps) = (None, vec![]);
        for name in self.list_mounted() {
            match self.detach_inner(&name, None) {
                Ok((_, Some(h))) => reaps.push(h),
                Ok((_, None)) => {}
                Err(err) if first_err.is_none() => first_err = Some(err.context(format!("unmounting line '{name}'"))),
                Err(_) => {}
            }
        }
        let deadline = Instant::now() + ms(500);
        for h in reaps {
            wait_reap(h, deadline);
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Return deterministically sorted names of all currently mounted lines.
    pub fn list_mounted(&self) -> Vec<String> {
        let mut names: Vec<_> = self.mounted_r().keys().cloned().collect();
        names.sort();
        names
    }

    /// Look up the live [`Arc<LineVfs>`] for a mounted line.
    pub fn get_line(&self, name: &str) -> Option<Arc<LineVfs>> {
        self.mounted_r().get(name).map(|m| m.vfs.clone())
    }

    fn require_line(&self, name: &str) -> Result<Arc<LineVfs>> {
        self.get_line(name).ok_or_else(|| anyhow!("line '{name}' is not mounted"))
    }
    /// Query native `git fsmonitor` v2 string-token (`"layr:<gen>:<clock>"`) for mounted line `name`.
    pub fn fsmonitor_query_v2(&self, name: &str, token: &str) -> Result<(String, Vec<String>)> {
        Ok(self.require_line(name)?.fsmonitor_query_v2(token))
    }

    /// Roll back mounted line `name` to checkpoint `epoch` and immediately purge Linux kernel
    /// `dcache` and `pagecache` via `FUSE_NOTIFY_INVAL_ENTRY` / `FUSE_NOTIFY_INVAL_INODE`.
    ///
    /// Returns the number of invalidated targets.
    pub fn rollback_line(&self, name: &str, epoch: u64) -> Result<usize> {
        self.invalidate_after(name, |vfs| vfs.rollback_with_invalidations(epoch))
    }

    /// Switch the underlying read-only lower `LayerSpec` stack of mounted line `name` and
    /// immediately purge Linux kernel `dcache` and `pagecache` via `Notifier`.
    ///
    /// Returns the number of invalidated targets.
    pub fn switch_base_line(
        &self,
        name: &str,
        layers: Vec<LayerSpec>,
        baseline_mtime: Option<i64>,
        reset_upper: bool,
        clear_paths: &[String],
    ) -> Result<usize> {
        self.invalidate_after(name, |vfs| vfs.switch_base_clearing_paths(layers, baseline_mtime, reset_upper, clear_paths))
    }

    /// Run `op` on mounted line `name`, purge the kernel caches of the targets it returns, and
    /// return their count.
    fn invalidate_after(&self, name: &str, op: impl FnOnce(&LineVfs) -> VfsResult<Vec<InvalidationTarget>>) -> Result<usize> {
        let (vfs, notifier) = self
            .mounted_r()
            .get(name)
            .map(|m| (m.vfs.clone(), m.notifier.clone()))
            .ok_or_else(|| anyhow!("line '{name}' is not mounted"))?;
        let targets = op(&vfs)?;
        for t in &targets {
            if t.parent_ino != 0 && !t.name.is_empty() {
                ignore_inval_err(notifier.inval_entry(INodeNo(t.parent_ino), OsStr::new(&t.name)))?;
            }
            if let Some(ino) = t.ino {
                ignore_inval_err(notifier.inval_inode(INodeNo(ino), 0, 0))?;
            }
        }
        ignore_inval_err(notifier.inval_inode(INodeNo(ROOT_INO), 0, 0))?;
        Ok(targets.len())
    }
}

/// A connection that is already gone holds no cache to invalidate (`fuser` ignores `ENOENT` itself).
fn ignore_inval_err(res: IoResult<()>) -> IoResult<()> {
    match res {
        Err(e) if matches!(e.raw_os_error(), Some(ENOTCONN | ENODEV)) => Ok(()),
        res => res,
    }
}

impl Drop for FuseHub {
    fn drop(&mut self) {
        let _ = self.unmount_all();
        // Never let `Mount::drop` perform an unverified pathname unmount on a line whose
        // ownership-checked detach failed (for example, an overmounted path).
        for m in unpoison(self.mounted.write()).values_mut() {
            if let Some(s) = m.session.as_mut() {
                s.disarm_mount();
            }
        }
    }
}

/// A writable handle needs direct I/O that programs can still map: without it, the kernel would
/// cache bytes the core refused, and a save could take them. Such a kernel gets no writable mount.
fn require_direct_io_mmap(caps: InitFlags) -> IoResult<()> {
    if caps.contains(InitFlags::FUSE_DIRECT_IO_ALLOW_MMAP) {
        return Ok(());
    }
    Err(IoError::new(
        ErrorKind::Unsupported,
        "this kernel's FUSE lacks FUSE_DIRECT_IO_ALLOW_MMAP (Linux 6.6 or later), \
        which live lines need to keep written bytes coherent; upgrade the kernel, or use a native checkout \
        (`layr line new <name> --attach <dir>`)",
    ))
}

fn run_bounded<T: Send + 'static>(
    label: &str,
    deadline: Instant,
    is_fatal: &impl Fn() -> bool,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    if is_fatal() {
        bail!("FUSE io_uring queue failed during startup");
    }
    let (tx, rx) = sync_channel(1);
    Builder::new().name(label.into()).spawn(move || {
        let _ = tx.send(work());
    })?;
    loop {
        match rx.recv_timeout(ms(20)) {
            Ok(res) => return Ok(res),
            Err(Timeout) if is_fatal() || Instant::now() >= deadline => bail!("FUSE {label} timed out"),
            Err(Timeout) => {}
            Err(_) => bail!("FUSE {label} failed"),
        }
    }
}

fn wait_until_mount_ready(mount_point: &Path, mount_dev: u64, is_fatal: &impl Fn() -> bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mp = mount_point.to_path_buf();
        match run_bounded("fuse-ready", deadline, is_fatal, move || fs::symlink_metadata(&mp))? {
            Ok(meta) if meta.is_dir() && meta.dev() == mount_dev => return Ok(()),
            Ok(_) => {}
            Err(err) if is_fatal() || err.raw_os_error() == Some(ENOTCONN) || Instant::now() >= deadline => {
                return Err(err.into());
            }
            Err(_) => {}
        }
        if is_fatal() || Instant::now() >= deadline {
            bail!("FUSE mount {} did not become ready", mount_point.display());
        }
        sleep(ms(5));
    }
}

fn wait_reap(handle: JoinHandle<()>, deadline: Instant) {
    while !handle.is_finished() && Instant::now() < deadline {
        sleep(ms(2));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

#[derive(Debug, PartialEq, Eq)]
enum MountOwnership {
    /// Every mountinfo row of `(dev, layr:<key>)` is the topmost mount at its path.
    Owned,
    /// No row of `(dev, layr:<key>)` remains in `/proc/self/mountinfo`.
    Detached,
    /// Missing dev, overmounted row, or unreadable mountinfo: refuse pathname unmount.
    Ambiguous,
}

/// True when `target` is safe to detach: no non-ancestor row covers `target.mount_point` or
/// any ancestor directory of it, and no foreign child mount is nested beneath `target`.
fn row_is_visible(rows: &[MountRow], target: &MountRow, dev: u64, key: &str, exact: bool) -> bool {
    let mut ancestors = HashSet::new();
    let mut cur = target.mount_id;
    while ancestors.insert(cur) {
        let Some(r) = rows.iter().find(|r| r.mount_id == cur) else { break };
        cur = r.parent_id;
    }
    let covered = rows.iter().any(|r| {
        !ancestors.contains(&r.mount_id)
            && target.mount_point.starts_with(&r.mount_point)
            && !(r.mount_point == target.mount_point && row_matches(r, dev, key, exact))
    });
    // `MNT_DETACH` disconnects the entire subtree; refuse if a foreign mount sits beneath `target`.
    let has_foreign_child = rows.iter().any(|r| r.parent_id == target.mount_id && !row_matches(r, dev, key, exact));
    !covered && !has_foreign_child
}

/// Pure check over parsed `/proc/self/mountinfo` rows: every mount in our `(dev, key)` family
/// (including bind/propagated aliases) must be visible and uncovered at its path and
/// all of its ancestor directories.
fn family_state_inner(rows: &[MountRow], dev: u64, key: &str, exact: bool) -> MountOwnership {
    if dev == 0 {
        return Ambiguous;
    }
    let ours = |r: &MountRow| row_matches(r, dev, key, exact);
    if !rows.iter().any(ours) {
        return Detached;
    }
    if rows.iter().filter(|r| ours(r)).all(|r| row_is_visible(rows, r, dev, key, exact)) { Owned } else { Ambiguous }
}

#[cfg(test)]
fn family_state(rows: &[MountRow], dev: u64, key: &str) -> MountOwnership {
    family_state_inner(rows, dev, key, false)
}

fn reap_child_bounded(mut child: Child) {
    let _ = child.kill();
    let deadline = Instant::now() + ms(50);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => sleep(ms(2)),
        }
    }
    // Child may be stuck in uninterruptible kernel wait; reap off the caller's deadline.
    let _ = Builder::new().name("cmd-reap".into()).spawn(move || {
        let _ = child.wait();
    });
}

fn run_cmd_bounded(tool: LocalTool, args: &[&OsStr], timeout: Duration) -> Result<(), String> {
    run_cmd_bounded_inner(local_tool_cmd(tool), tool.program(), args, timeout)
}

fn run_cmd_bounded_inner(mut cmd: Command, bin: &str, args: &[&OsStr], timeout: Duration) -> Result<(), String> {
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{bin}: {e}"))?;
    let deadline = Instant::now() + timeout;
    let mut backoff = ms(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                let err = child.stderr.take().map_or_default(|mut stderr| {
                    let fd = stderr.as_raw_fd();
                    // SAFETY: `fd` is an open pipe descriptor owned by `stderr`.
                    unsafe {
                        let flags = fcntl(fd, F_GETFL);
                        if flags >= 0 {
                            let _ = fcntl(fd, F_SETFL, flags | O_NONBLOCK);
                        }
                    }
                    let mut buf = [0u8; 4096];
                    let n = stderr.read(&mut buf).unwrap_or(0);
                    lossy(&buf[..n]).trim().to_owned()
                });
                return Err(format!("{bin} exited {:?}: {err}", status.code()));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    reap_child_bounded(child);
                    return Err(format!("{bin} timed out after {} ms", timeout.as_millis()));
                }
                sleep(backoff);
                backoff = (backoff * 2).min(ms(20));
            }
            Err(e) => {
                reap_child_bounded(child);
                return Err(format!("{bin} wait failed: {e}"));
            }
        }
    }
}

fn is_enotconn(path: &Path) -> bool {
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = MaybeUninit::uninit();
    // FUSE can serve cached attributes/dentries after a crash; STATFS requires a live connection.
    // SAFETY: `cpath` is NUL-terminated and `stat` is writable storage for `statfs`.
    let rc = unsafe { statfs(cpath.as_ptr(), stat.as_mut_ptr()) };
    rc != 0 && IoError::last_os_error().raw_os_error() == Some(ENOTCONN)
}

#[derive(Clone, Copy)]
enum DetachMode {
    Live,
    Dead,
    Closing,
    Unprobed,
}

fn verify_target_visible(target: &Path, dev: u64, mode: DetachMode) -> bool {
    match mode {
        Live => device_of(target).is_ok_and(|d| d == dev),
        Dead => is_enotconn(target),
        Closing => {
            let p = target.to_path_buf();
            match run_bounded("fuse-stat", Instant::now() + Duration::from_secs(2), &|| false, move || fs::symlink_metadata(&p)) {
                Ok(Ok(m)) => m.dev() == dev,
                Ok(Err(e)) => matches!(e.raw_os_error(), Some(ESTALE | ENOTCONN)),
                Err(_) => false,
            }
        }
        Unprobed => true,
    }
}

/// Lazily detach every mount of live LayrFS connection `(dev, layr:<key>)` — bind/propagated
/// aliases first and `point` last — confirming visible mount identity before every detach.
pub fn detach_layr_mounts(point: &Path, dev: u64, key: &str) -> Result<()> {
    detach_layr_mounts_inner(point, dev, key, false, Live)
}

/// Lazily detach every mount of a disconnected (`ENOTCONN`) LayrFS connection `(dev, layr:<key>)`,
/// confirming `ENOTCONN` and uncovered mountinfo ownership before every detach.
pub fn detach_dead_layr_mounts(point: &Path, dev: u64, key: &str) -> Result<()> {
    detach_layr_mounts_inner(point, dev, key, false, Dead)
}

/// True when the exact mount row `(target_id, target, dev, key)` is still mounted at `target`.
fn target_row_matches(rows: &[MountRow], target_id: u64, target: &Path, dev: u64, key: &str, exact: bool) -> bool {
    rows.iter().any(|r| r.mount_id == target_id && r.mount_point == target && row_matches(r, dev, key, exact))
}

fn detach_layr_mounts_inner(point: &Path, dev: u64, key: &str, exact: bool, mode: DetachMode) -> Result<()> {
    let check_owned = |rows: &[MountRow], ctx: &str| -> Result<bool> {
        match family_state_inner(rows, dev, key, exact) {
            Detached => Ok(false),
            Ambiguous => Err(anyhow!("refusing to detach {}: mount ownership {ctx}", point.display())),
            Owned => Ok(true),
        }
    };
    let mut rows = mountinfo::read().context("read /proc/self/mountinfo")?;
    let max_passes = rows.iter().filter(|r| row_matches(r, dev, key, exact)).count().saturating_add(2);
    for _ in 0..max_passes {
        if !check_owned(&rows, "is ambiguous or overmounted")? {
            return Ok(());
        }
        // Detach bind/propagated aliases first so the primary mount remains live if an alias fails.
        let chosen = rows
            .iter()
            .rfind(|r| row_matches(r, dev, key, exact) && r.mount_point != point)
            .or_else(|| rows.iter().rfind(|r| row_matches(r, dev, key, exact)))
            .unwrap();
        let (target_id, target) = (chosen.mount_id, chosen.mount_point.clone());
        if !verify_target_visible(&target, dev, mode) {
            bail!("refusing to detach {}: visible mount identity did not match", target.display());
        }
        let mut last_err = String::new();
        if let Err(e) = rustix::mount::unmount(&target, UnmountFlags::DETACH | UnmountFlags::NOFOLLOW)
            && e != rustix::io::Errno::NOENT
        {
            let args = [OsStr::new("-u"), OsStr::new("-q"), OsStr::new("-z"), OsStr::new("--"), target.as_os_str()];
            // Re-verify mountinfo ownership and visible identity immediately before EACH helper.
            for bin in [LocalTool::Fusermount3, LocalTool::Fusermount] {
                rows = mountinfo::read().context("re-read /proc/self/mountinfo")?;
                if !check_owned(&rows, "became ambiguous before fallback")? {
                    return Ok(());
                }
                if !target_row_matches(&rows, target_id, &target, dev, key, exact) {
                    break;
                }
                if !verify_target_visible(&target, dev, mode) {
                    bail!("refusing to detach {}: visible mount identity changed before fallback", target.display());
                }
                match run_cmd_bounded(bin, &args, Duration::from_secs(3)) {
                    Ok(()) => break,
                    Err(fe) => {
                        last_err = fe;
                        if last_err.contains("timed out") {
                            break;
                        }
                    }
                }
            }
        }
        rows = mountinfo::read().context("re-read /proc/self/mountinfo")?;
        if family_state_inner(&rows, dev, key, exact) == Detached {
            return Ok(());
        }
        if target_row_matches(&rows, target_id, &target, dev, key, exact) {
            if last_err.is_empty() {
                last_err = "detach succeeded but mount remained active".to_string();
            }
            bail!("failed to detach FUSE mount point {}: {last_err}", target.display());
        }
    }
    bail!("failed to detach all LayrFS mount aliases for {}", point.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use layr_objects::{
        EntryKind, GitObjKind, GitOid, GitTreeEntry, LayerKey, ObjectId, ObjectPool, Tree, TreeEntry, encode_git_tree,
    };
    use layr_vfs_core::{LayerSpec, LineConfig, WritePolicy};
    use std::{
        collections::{BTreeMap, HashSet},
        fs::OpenOptions,
        io::{Read, Seek, SeekFrom, Write},
        os::unix::fs::{DirEntryExt, MetadataExt, PermissionsExt},
        process::Command,
    };

    fn tmp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("layr-vfs-fuse-{}-{}-{}", tag, std::process::id(), rand::random::<u32>()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// Check whether `/dev/fuse` is accessible and `fusermount3`/`fusermount` (or root mount)
    /// is available in this test environment.
    /// A strict test profile that requires the FUSE backend (`--profile ci-fuse`) fails here
    /// instead of skipping the test.
    fn fuse_mount_available() -> bool {
        let available = fuse_mount_probe();
        if !available && layr_testkit::TestConfig::current().requires_backend(layr_testkit::Backend::Fuse) {
            panic!("backend 'fuse' is required by strict test configuration but /dev/fuse or fusermount3 is unavailable");
        }
        available
    }

    fn fuse_mount_probe() -> bool {
        if !crate::fuse_direct_io_mmap_available() {
            return false;
        }
        if OpenOptions::new().read(true).write(true).open("/dev/fuse").is_err() {
            return false;
        }
        // Root can mount directly via mount(2); unprivileged users need fusermount3 or fusermount.
        // SAFETY: geteuid is a thread-safe syscall with no memory arguments.
        if unsafe { geteuid() } == 0 {
            return true;
        }
        for bin in ["fusermount3", "fusermount"] {
            if Command::new(bin).arg("-V").output().is_ok() {
                return true;
            }
        }
        false
    }

    fn build_sample_git_main(pool: &ObjectPool) -> GitOid {
        let readme_oid = pool.put_git_object(GitObjKind::Blob, b"hello from canonical main\n").unwrap();
        let lib_oid = pool.put_git_object(GitObjKind::Blob, b"pub fn answer() -> i32 { 42 }\n").unwrap();
        let link_oid = pool.put_git_object(GitObjKind::Blob, b"README.md").unwrap();

        let src_tree_oid = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "lib.rs".into(), oid: lib_oid }]),
            )
            .unwrap();

        pool.put_git_object(
            GitObjKind::Tree,
            &encode_git_tree(&[
                GitTreeEntry { mode: 0o100644, name: "README.md".into(), oid: readme_oid },
                GitTreeEntry { mode: 0o120000, name: "readme_link".into(), oid: link_oid },
                GitTreeEntry { mode: 0o040000, name: "src".into(), oid: src_tree_oid },
            ]),
        )
        .unwrap()
    }

    fn build_sample_private_layer(pool: &ObjectPool, key: &LayerKey) -> ObjectId {
        let secret_bytes = b"API_KEY=super-secret-fuse\n";
        let secret_id = pool.put_private_object(key, "private", "blob", secret_bytes).unwrap();

        let priv_src_bytes = b"pub fn secret_fn() -> &'static str { \"ok\" }\n";
        let priv_src_blob_id = pool.put_private_object(key, "private", "blob", priv_src_bytes).unwrap();

        let mut priv_src_entries = BTreeMap::new();
        priv_src_entries.insert(
            "secret.rs".into(),
            TreeEntry {
                name: "secret.rs".into(),
                kind: EntryKind::File,
                mode: 0o600,
                size: priv_src_bytes.len() as u64,
                mtime: 1_750_000_000,
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(priv_src_blob_id),
                symlink_target: None,
            },
        );
        let priv_src_tree_id =
            pool.put_private_object(key, "private", "tree", &Tree { entries: priv_src_entries }.encode().unwrap()).unwrap();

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
                object_id: Some(priv_src_tree_id),
                symlink_target: None,
            },
        );
        pool.put_private_object(key, "private", "tree", &Tree { entries: root_entries }.encode().unwrap()).unwrap()
    }

    #[test]
    fn uring_tracked_capture_reply_preserves_response() {
        let dir = tmp_dir("uring-capture");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);
        let tc = Arc::new(TreeCache::new());
        let vfs = Arc::new(
            LineVfs::open(LineConfig::new(
                "uring-test",
                dir.join("state"),
                pool,
                tc,
                vec![LayerSpec::git("main", main_root, 1_720_000_000)],
                1_700_000_000,
            ))
            .unwrap(),
        );
        let fs_impl = LayrFuseFs::new(vfs, &FuseMountConfig::new(dir.join("mnt")), true);
        // Synthetic 8-byte-aligned FUSE_STATFS (opcode 17) request header (40 bytes).
        let mut words = [0u64; 5];
        let raw: &mut [u8] = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), 40) };
        raw[0..4].copy_from_slice(&40u32.to_ne_bytes()); // len
        raw[4..8].copy_from_slice(&17u32.to_ne_bytes()); // FUSE_STATFS
        raw[8..16].copy_from_slice(&0x1234_5678u64.to_ne_bytes()); // unique
        raw[16..24].copy_from_slice(&1u64.to_ne_bytes()); // nodeid (ROOT_INO)
        let reply = fuser::dispatch_captured_tracked(fs_impl, raw).unwrap();
        assert!(reply.len() > 16, "captured reply must contain header + statfs payload, got {} bytes", reply.len());
        let err = i32::from_ne_bytes(reply[4..8].try_into().unwrap());
        let unique = u64::from_ne_bytes(reply[8..16].try_into().unwrap());
        assert_eq!(err, 0, "tracked io_uring reply must succeed");
        assert_eq!(unique, 0x1234_5678);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dir_offset_encoding_and_suid_clearing_helpers() {
        assert_eq!(decode_dir_offset(0), None);
        assert_eq!(decode_dir_offset(EOF_OFFSET), None);
        assert_eq!(decode_dir_offset(1u64 << 63), None);

        let off = encode_dir_offset(42, 1337);
        assert!(off < EOF_OFFSET);
        assert_eq!(off >> 63, 0);
        assert_eq!(decode_dir_offset(off), Some((42, 1337)));

        assert_eq!(clear_suid_sgid(0o4755), 0o0755);
        assert_eq!(clear_suid_sgid(0o6755), 0o0755);
        assert_eq!(clear_suid_sgid(0o2755), 0o0755);
        assert_eq!(clear_suid_sgid(0o2644), 0o2644); // no S_IXGRP -> preserved per POSIX
        assert_eq!(clear_suid_sgid(0o0644), 0o0644);

        let t = unix_to_system_time(1_700_000_000, 123_456_789);
        assert_eq!(time_parts(t), (1_700_000_000, 123_456_789));
    }

    #[test]
    fn build_fuser_config_and_permission_denied_helpers() {
        let cfg_allow = build_fuser_config("alpha", true, true);
        assert_eq!(cfg_allow.acl, SessionACL::All);
        assert_eq!(cfg_allow.uring_payload, URING_PAYLOAD_SIZE);
        assert!(cfg_allow.mount_options.contains(&MountOption::DefaultPermissions));

        let cfg_owner = build_fuser_config("alpha", false, false);
        assert_eq!(cfg_owner.acl, SessionACL::Owner);
        assert_eq!(cfg_owner.uring_payload, 0);
        assert!(!cfg_owner.mount_options.contains(&MountOption::DefaultPermissions));

        assert!(is_permission_denied(&IoError::new(ErrorKind::PermissionDenied, "only allowed if 'user_allow_other' is set")));
        assert!(is_permission_denied(&IoError::from_raw_os_error(libc::EPERM)));
        assert!(is_permission_denied(&IoError::from_raw_os_error(libc::EACCES)));
        assert!(!is_permission_denied(&IoError::from_raw_os_error(libc::ENOENT)));
    }

    #[test]
    fn live_fuse_read_lower_git_and_encrypted_private_files_and_d_ino_matches_st_ino() {
        if !fuse_mount_available() {
            eprintln!("skipping live FUSE test: /dev/fuse or fusermount3 unavailable");
            return;
        }

        let dir = tmp_dir("live-read");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);
        let priv_key = LayerKey::generate();
        let priv_root = build_sample_private_layer(&pool, &priv_key);
        let baseline = 1_700_000_000i64;

        let hub = FuseHub::default();
        let vfs = Arc::new(
            LineVfs::open(LineConfig::new(
                "read-line",
                dir.join("state"),
                pool,
                hub.tree_cache().clone(),
                vec![LayerSpec::git("main", main_root, 1_720_000_000), LayerSpec::encrypted("private", priv_root, priv_key)],
                baseline,
            ))
            .unwrap(),
        );

        let mnt = dir.join("mnt");
        hub.mount_line("read-line", vfs, FuseMountConfig::new(&mnt)).unwrap();
        assert_eq!(hub.list_mounted(), vec!["read-line"]);

        // Read lower Git file
        assert_eq!(fs::read_to_string(mnt.join("README.md")).unwrap(), "hello from canonical main\n");
        // Read Git symlink
        assert_eq!(fs::read_link(mnt.join("readme_link")).unwrap(), PathBuf::from("README.md"));
        // Read transparently decrypted encrypted private file
        assert_eq!(fs::read_to_string(mnt.join(".env.secret")).unwrap(), "API_KEY=super-secret-fuse\n");
        // Merged `src/` directory exposes BOTH lower Git `lib.rs` and private `secret.rs`
        // and reports matching `d_ino == st_ino`!
        let mut src_names = Vec::new();
        for entry in fs::read_dir(mnt.join("src")).unwrap() {
            let entry = entry.unwrap();
            let st = fs::symlink_metadata(entry.path()).unwrap();
            assert_eq!(entry.ino(), st.ino(), "d_ino must match st_ino for {:?}", entry.file_name());
            src_names.push(entry.file_name().to_string_lossy().into_owned());
        }
        src_names.sort();
        assert_eq!(src_names, vec!["lib.rs", "secret.rs"]);
        assert_eq!(fs::read_to_string(mnt.join("src/secret.rs")).unwrap(), "pub fn secret_fn() -> &'static str { \"ok\" }\n");

        // Clean unmount without EBUSY
        hub.unmount_line("read-line").unwrap();
        assert!(hub.list_mounted().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_fuse_create_modify_truncate_deterministic_mtime_and_overlap_radar() {
        if !fuse_mount_available() {
            eprintln!("skipping live FUSE test: /dev/fuse or fusermount3 unavailable");
            return;
        }

        let dir = tmp_dir("live-mtime");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);
        let priv_key = LayerKey::generate();
        let priv_root = build_sample_private_layer(&pool, &priv_key);
        let baseline = 1_700_000_000i64;

        let hub = FuseHub::default();
        let layers = vec![LayerSpec::git("main", main_root, 1_720_000_000), LayerSpec::encrypted("private", priv_root, priv_key)];

        let vfs_a = Arc::new(
            LineVfs::open(LineConfig::new(
                "line-a",
                dir.join("state-a"),
                pool.clone(),
                hub.tree_cache().clone(),
                layers.clone(),
                baseline,
            ))
            .unwrap(),
        );
        let vfs_b = Arc::new(
            LineVfs::open(LineConfig::new("line-b", dir.join("state-b"), pool, hub.tree_cache().clone(), layers, baseline))
                .unwrap(),
        );

        let mnt_a = dir.join("mnt-a");
        let mnt_b = dir.join("mnt-b");
        hub.mount_line("line-a", vfs_a, FuseMountConfig::new(&mnt_a)).unwrap();
        hub.mount_line("line-b", vfs_b, FuseMountConfig::new(&mnt_b)).unwrap();

        let (tok0, _) = hub.get_line("line-a").unwrap().fsmonitor_since(0);

        // Unmodified lower files MUST have deterministic mtime <= baseline.
        let readme_meta = fs::metadata(mnt_a.join("README.md")).unwrap();
        assert!(readme_meta.mtime() <= baseline, "lower git mtime {} > baseline {baseline}", readme_meta.mtime());
        let secret_meta = fs::metadata(mnt_a.join(".env.secret")).unwrap();
        assert!(secret_meta.mtime() <= baseline, "lower private mtime {} > baseline {baseline}", secret_meta.mtime());

        // Creating a new file gives real wall-clock mtime > baseline.
        let created_path = mnt_a.join("created.txt");
        fs::write(&created_path, b"hello new file\n").unwrap();
        assert_eq!(fs::read_to_string(&created_path).unwrap(), "hello new file\n");
        assert!(fs::metadata(&created_path).unwrap().mtime() > baseline);

        // Creating a new file with O_CREAT|O_TRUNC must preserve requested suid/sgid bits.
        {
            use std::os::unix::fs::OpenOptionsExt;
            let suid_path = mnt_a.join("new-suid.bin");
            let _ = fs::OpenOptions::new().create(true).truncate(true).write(true).mode(0o4755).open(&suid_path).unwrap();
            assert_eq!(fs::metadata(&suid_path).unwrap().mode() & 0o7777, 0o4755);
            fs::remove_file(&suid_path).unwrap();
        }

        // Modifying a lower file promotes to upper with mtime > baseline.
        fs::write(mnt_a.join("README.md"), b"modified in line-a\n").unwrap();
        assert_eq!(fs::read_to_string(mnt_a.join("README.md")).unwrap(), "modified in line-a\n");
        assert!(fs::metadata(mnt_a.join("README.md")).unwrap().mtime() > baseline);

        // R5: the kernel sees a real ctime. A same-size overwrite with its old mtime put back, and
        // a rename (which returns no attributes), both move it forward.
        let ctime = |p: &Path| {
            let m = fs::metadata(p).unwrap();
            (m.ctime(), m.ctime_nsec(), m.mtime(), m.mtime_nsec(), m.len())
        };
        let readme = mnt_a.join("README.md");
        let before = ctime(&readme);
        sleep(std::time::Duration::from_millis(5));
        fs::write(&readme, b"MODIFIED IN LINE-A\n").unwrap();
        let old_mtime = std::time::UNIX_EPOCH + std::time::Duration::new(before.2 as u64, before.3 as u32);
        fs::File::options().write(true).open(&readme).unwrap().set_modified(old_mtime).unwrap();
        let after = ctime(&readme);
        assert_eq!((after.2, after.3, after.4), (before.2, before.3, before.4), "same size, mtime put back");
        assert!((after.0, after.1) > (before.0, before.1), "a backdated same-size overwrite must advance ctime");
        sleep(std::time::Duration::from_millis(5));
        fs::rename(&readme, mnt_a.join("README.moved")).unwrap();
        assert!(
            (ctime(&mnt_a.join("README.moved")).0, ctime(&mnt_a.join("README.moved")).1) > (after.0, after.1),
            "rename must advance ctime"
        );
        fs::rename(mnt_a.join("README.moved"), &readme).unwrap();

        // Truncating a file (including clearing suid/sgid on size change!)
        let suid_path = mnt_a.join("suid_test.bin");
        fs::write(&suid_path, b"0123456789abcdef").unwrap();
        fs::set_permissions(&suid_path, fs::Permissions::from_mode(0o4755)).unwrap();
        assert_eq!(fs::metadata(&suid_path).unwrap().mode() & 0o7777, 0o4755);
        {
            let f = OpenOptions::new().write(true).open(&suid_path).unwrap();
            f.set_len(4).unwrap();
        }
        assert_eq!(fs::read(&suid_path).unwrap(), b"0123");
        assert_eq!(fs::metadata(&suid_path).unwrap().mode() & 0o4000, 0, "S_ISUID must be cleared on truncate");

        // Unmodified sibling still has mtime <= baseline.
        assert!(fs::metadata(mnt_a.join(".env.secret")).unwrap().mtime() <= baseline);

        // Editing README.md in line-b notifies the shared OverlapRegistry listener, and the
        // O(dirty) radar names both lines.
        let (tx, rx) = std::sync::mpsc::channel();
        hub.overlap_registry().set_dirty_listener(Some(Arc::new(move |line, path, _| {
            let _ = tx.send((line.to_owned(), path.to_owned()));
        })));
        fs::write(mnt_b.join("README.md"), b"modified in line-b\n").unwrap();
        hub.overlap_registry().set_dirty_listener(None);
        assert!(rx.try_iter().any(|event| event == ("line-b".to_owned(), "README.md".to_owned())));
        let lines = ["line-a", "line-b"].map(|name| (name.to_owned(), hub.get_line(name).unwrap()));
        assert_eq!(layr_vfs_core::overlap::collect_line_who_else(lines, "README.md").1, ["line-a", "line-b"]);

        // fsmonitor_since tracks dirty changes in O(dirty).
        let (_tok1, changed) = hub.get_line("line-a").unwrap().fsmonitor_since(tok0);
        assert!(changed.contains(&"README.md".to_string()));
        assert!(changed.contains(&"created.txt".to_string()));

        // Clean unmount of both lines.
        hub.unmount_line("line-a").unwrap();
        hub.unmount_line("line-b").unwrap();
        assert!(hub.list_mounted().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A write the server applies only in part (here under its `RLIMIT_FSIZE`) or not at all must
    /// not leave its bytes in kernel pages (`rev5af3/instant4k.rs`, `instant_error.rs`). The writer
    /// reads right after its `pwrite` returns, on the same descriptor and on a read-only one whose
    /// pages were cached, with no delay. Both handle kinds still map shared and private.
    #[test]
    fn live_fuse_partial_write_keeps_kernel_pages_and_upper_file_coherent() {
        use std::os::{fd::AsRawFd, unix::fs::FileExt};
        if !fuse_mount_available() {
            eprintln!("skipping live FUSE test: /dev/fuse or fusermount3 unavailable");
            return;
        }
        let dir = tmp_dir("partial");
        let hub = FuseHub::default();
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let vfs = Arc::new(
            LineVfs::open(LineConfig::new("x", dir.join("state"), pool, hub.tree_cache().clone(), vec![], 1_700_000_000))
                .unwrap(),
        );
        let mnt = dir.join("mnt");
        hub.mount_line("x", vfs.clone(), FuseMountConfig::new(&mnt)).unwrap();
        let f = mnt.join("f");
        fs::write(&f, [b'd'; 4096]).unwrap();
        let (rw, ro) = (OpenOptions::new().read(true).write(true).open(&f).unwrap(), fs::File::open(&f).unwrap());
        let ino = fs::metadata(&f).unwrap().ino();
        // (server file size limit, write offset, what the writer sees)
        for (limit, at, seen) in [(3002, 3000, 2), (2, 0, 100 + libc::EIO)] {
            ro.read_exact_at(&mut [0; 4096], 0).unwrap(); // the kernel caches the pages
            // SAFETY: the child only sleeps, writes, reads into the stack and exits; the limit is
            // restored right after.
            let status = unsafe {
                let pid = libc::fork();
                if pid == 0 {
                    sleep(std::time::Duration::from_millis(100));
                    let wrote = rw.write_at(b"FFFF", at).map_or_else(|e| 100 + e.raw_os_error().unwrap_or(0), |n| n as i32);
                    let (mut same, mut other) = ([0; 4], [0; 4]);
                    let same_ok = rw.read_exact_at(&mut same, at).is_ok() && same == *b"FFdd";
                    let other_ok = ro.read_exact_at(&mut other, at).is_ok() && other == *b"FFdd";
                    libc::_exit(if !same_ok {
                        201
                    } else if !other_ok {
                        202
                    } else {
                        wrote
                    });
                }
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                let mut old: libc::rlimit = std::mem::zeroed();
                libc::getrlimit(libc::RLIMIT_FSIZE, &mut old);
                libc::setrlimit(libc::RLIMIT_FSIZE, &libc::rlimit { rlim_cur: limit, ..old });
                let mut status = 0;
                libc::waitpid(pid, &mut status, 0);
                libc::setrlimit(libc::RLIMIT_FSIZE, &old);
                libc::WEXITSTATUS(status)
            };
            assert_eq!(status, seen, "201: the writer read unwritten bytes, 202: a cached reader did");
            assert_eq!(vfs.read(ino, at, 4).unwrap(), b"FFdd", "the prefix up to the limit landed");
            let served = vfs.read(ino, 0, 8192).unwrap();
            assert_eq!(served.len(), 4096);
            assert_eq!(fs::read(&f).unwrap(), served, "kernel pages match the upper file");
            assert_eq!(fs::metadata(&f).unwrap().len(), vfs.getattr(ino).unwrap().size);
            // SAFETY: the descriptor is open.
            assert_eq!(unsafe { libc::posix_fadvise(ro.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) }, 0);
            assert_eq!(fs::read(&f).unwrap(), served, "evicted pages read back the same bytes");
        }
        // SAFETY: each mapping covers the open file's 4096 bytes and is unmapped before it closes.
        let map = |file: &fs::File, prot, flags| unsafe {
            let p = libc::mmap(std::ptr::null_mut(), 4096, prot, flags, file.as_raw_fd(), 0);
            assert_ne!(p, libc::MAP_FAILED, "{}", IoError::last_os_error());
            std::slice::from_raw_parts_mut(p.cast::<u8>(), 4096)
        };
        let unmap = |m: &mut [u8]| unsafe { assert_eq!(libc::munmap(m.as_mut_ptr().cast(), m.len()), 0) };
        let served = vfs.read(ino, 0, 4096).unwrap();
        for (file, flags) in
            [(&ro, libc::MAP_SHARED), (&ro, libc::MAP_PRIVATE), (&rw, libc::MAP_SHARED), (&rw, libc::MAP_PRIVATE)]
        {
            let m = map(file, libc::PROT_READ, flags);
            assert_eq!(&m[..], &served[..]);
            unmap(m);
        }
        let private = map(&rw, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE);
        private[1] = b'P';
        unmap(private);
        let shared = map(&rw, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED);
        shared[0] = b'M';
        // SAFETY: `shared` is a live mapping of 4096 bytes.
        assert_eq!(unsafe { libc::msync(shared.as_mut_ptr().cast(), 4096, libc::MS_SYNC) }, 0);
        unmap(shared);
        assert_eq!(vfs.read(ino, 0, 2).unwrap(), [b'M', served[1]], "a shared map writes back, a private one does not");
        assert_eq!(fs::read(&f).unwrap()[..2], [b'M', served[1]]);
        // Bytes past the recorded size that no record covers never reach the kernel, not even the
        // tail of a mapping's last page.
        rw.set_len(4094).unwrap();
        let (backing, _) = vfs.upper_file_for_ino(ino).unwrap();
        OpenOptions::new().append(true).open(&backing).unwrap().write_all(b"ZZ").unwrap();
        // SAFETY: the descriptor is open.
        assert_eq!(unsafe { libc::posix_fadvise(ro.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) }, 0);
        let m = map(&ro, libc::PROT_READ, libc::MAP_SHARED);
        assert_eq!(m[4094..], [0, 0]);
        unmap(m);
        drop((rw, ro));
        hub.unmount_line("x").unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    /// The upper file whose next `ftruncate` fails with `EIO`, as a host that cannot cut it would.
    #[cfg(target_env = "gnu")]
    static FAIL_TRUNCATE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

    /// Every `File::set_len` of this test binary comes here (`rev5af4/shrink.rs`).
    #[cfg(target_env = "gnu")]
    #[unsafe(no_mangle)]
    extern "C" fn ftruncate64(fd: libc::c_int, len: libc::off64_t) -> libc::c_int {
        let mut fail = FAIL_TRUNCATE.lock().unwrap();
        if fail.is_some() && fs::read_link(format!("/proc/self/fd/{fd}")).ok() == *fail {
            *fail = None;
            // SAFETY: `errno` is this thread's.
            unsafe { *libc::__errno_location() = libc::EIO };
            return -1;
        }
        drop(fail);
        // SAFETY: the plain system call with the caller's arguments.
        unsafe { libc::syscall(libc::SYS_ftruncate, fd, len) as libc::c_int }
    }

    /// A shrink whose upper file cannot be cut after its record has still happened: the kernel
    /// learns the new size at once, so a reader with cached pages and a direct reader agree before
    /// any `stat`, and so do a reopen and a later growth, which reads zeros (`rev5af4/shrink.rs`).
    #[cfg(target_env = "gnu")]
    #[test]
    fn live_fuse_committed_shrink_holds_when_the_host_cannot_cut() {
        use std::os::unix::fs::FileExt;
        if !fuse_mount_available() {
            eprintln!("skipping live FUSE test: /dev/fuse or fusermount3 unavailable");
            return;
        }
        for size in [0, 1] {
            let dir = tmp_dir("shrink");
            let hub = FuseHub::default();
            let pool = ObjectPool::open(dir.join("objects")).unwrap();
            let open = || {
                Arc::new(
                    LineVfs::open(LineConfig::new(
                        "x",
                        dir.join("state"),
                        pool.clone(),
                        hub.tree_cache().clone(),
                        vec![],
                        1_700_000_000,
                    ))
                    .unwrap(),
                )
            };
            let vfs = open();
            let mnt = dir.join("mnt");
            hub.mount_line("x", vfs.clone(), FuseMountConfig::new(&mnt)).unwrap();
            let f = mnt.join("f");
            fs::write(&f, b"abcd").unwrap();
            let (rw, ro) = (OpenOptions::new().read(true).write(true).open(&f).unwrap(), fs::File::open(&f).unwrap());
            let ino = ro.metadata().unwrap().ino();
            let read = |h: &fs::File| {
                let mut b = [0; 4];
                let n = h.read_at(&mut b, 0).unwrap();
                b[..n].to_vec()
            };
            assert_eq!(read(&ro), b"abcd"); // the kernel caches the pages
            let backing = fs::canonicalize(vfs.upper_file_for_ino(ino).unwrap().0).unwrap();
            *FAIL_TRUNCATE.lock().unwrap() = Some(backing.clone());
            rw.set_len(size).unwrap();
            assert!(FAIL_TRUNCATE.lock().unwrap().is_none(), "the host failed the cut");
            assert_eq!(fs::read(&backing).unwrap(), b"abcd");
            let kept = b"abcd"[..size as usize].to_vec();
            assert_eq!(
                (read(&ro), read(&rw), vfs.read(ino, 0, 4).unwrap()),
                (kept.clone(), kept.clone(), kept.clone()),
                "size {size}"
            );
            assert_eq!(ro.metadata().unwrap().len(), size);
            drop((rw, ro));
            hub.unmount_line("x").unwrap();
            drop(vfs);
            let vfs = open();
            let ino = vfs.lookup(ROOT_INO, "f").unwrap().ino;
            assert_eq!(vfs.read(ino, 0, 8).unwrap(), kept, "size {size}: reopen");
            vfs.setattr(ino, SetAttr { size: Some(4), ..Default::default() }).unwrap();
            let grown = [kept.as_slice(), &[0; 4][size as usize..]].concat();
            assert_eq!(vfs.read(ino, 0, 8).unwrap(), grown, "size {size}: growth reads zeros");
            vfs.unmount();
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn writable_mounts_require_direct_io_mmap() {
        let err = require_direct_io_mmap(InitFlags::empty()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
        assert!(err.to_string().contains("FUSE_DIRECT_IO_ALLOW_MMAP"), "{err}");
        require_direct_io_mmap(InitFlags::FUSE_DIRECT_IO_ALLOW_MMAP).unwrap();
        assert_eq!(LayrFuseFs::file_open_flags(libc::O_RDWR), FopenFlags::FOPEN_KEEP_CACHE | FopenFlags::FOPEN_DIRECT_IO);
        assert_eq!(LayrFuseFs::file_open_flags(libc::O_RDONLY), FopenFlags::FOPEN_KEEP_CACHE);
    }

    #[test]
    fn live_fuse_rm_rf_300_files_zero_skips_and_clean_unmount() {
        if !fuse_mount_available() {
            eprintln!("skipping live FUSE test: /dev/fuse or fusermount3 unavailable");
            return;
        }

        let dir = tmp_dir("live-rmrf");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();

        // Populate 150 lower Git files inside `bulk/`, then create 150 more upper files
        // through the live FUSE mount -> 300 total files to `rm -rf`!
        let blob_oid = pool.put_git_object(GitObjKind::Blob, b"payload").unwrap();
        let bulk_entries: Vec<GitTreeEntry> =
            (0..150).map(|i| GitTreeEntry { mode: 0o100644, name: format!("f_{i:04}.txt"), oid: blob_oid }).collect();
        let bulk_oid = pool.put_git_object(GitObjKind::Tree, &encode_git_tree(&bulk_entries)).unwrap();
        let root_oid = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o040000, name: "bulk".into(), oid: bulk_oid }]),
            )
            .unwrap();

        let hub = FuseHub::default();
        let vfs = Arc::new(
            LineVfs::open(LineConfig::new(
                "rmrf-line",
                dir.join("state"),
                pool,
                hub.tree_cache().clone(),
                vec![LayerSpec::git("main", root_oid, 1_700_000_000)],
                1_700_000_000,
            ))
            .unwrap(),
        );

        let mnt = dir.join("mnt");
        hub.mount_line("rmrf-line", vfs, FuseMountConfig::new(&mnt)).unwrap();

        let bulk_dir = mnt.join("bulk");
        for i in 150..300 {
            fs::write(bulk_dir.join(format!("f_{i:04}.txt")), b"upper").unwrap();
        }

        // Verify all 300 entries are enumerated with zero duplicates.
        let mut seen = HashSet::new();
        for entry in fs::read_dir(&bulk_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(seen.insert(name), "duplicate entry in readdir");
        }
        assert_eq!(seen.len(), 300);

        // Real recursive `rm -rf` through the live kernel FUSE mount!
        fs::remove_dir_all(&bulk_dir).unwrap();
        assert!(!bulk_dir.exists(), "bulk directory must be completely removed");

        // Open-unlinked file survival test through live FUSE mount before unmount.
        let ephemeral = mnt.join("open_unlinked.dat");
        {
            let mut f = OpenOptions::new().create(true).truncate(true).read(true).write(true).open(&ephemeral).unwrap();
            f.write_all(b"still-alive-after-unlink").unwrap();
            fs::remove_file(&ephemeral).unwrap();
            assert!(!ephemeral.exists());

            f.seek(SeekFrom::Start(0)).unwrap();
            let mut got = String::new();
            f.read_to_string(&mut got).unwrap();
            assert_eq!(got, "still-alive-after-unlink");
        }

        // Clean unmount without EBUSY!
        hub.unmount_line("rmrf-line").unwrap();
        assert!(hub.list_mounted().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_fuse_rollback_and_switch_base_invalidate_kernel_cache_immediately() {
        if !fuse_mount_available() {
            eprintln!("skipping live FUSE test: /dev/fuse or fusermount3 unavailable");
            return;
        }

        let dir = tmp_dir("live-inval");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_v1 = build_sample_git_main(&pool);
        let v2_readme = pool.put_git_object(GitObjKind::Blob, b"switched base v2 readme\n").unwrap();
        let main_v2 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "README.md".into(), oid: v2_readme }]),
            )
            .unwrap();

        let hub = FuseHub::default();
        let vfs = Arc::new(
            LineVfs::open(LineConfig::new(
                "inval-line",
                dir.join("state"),
                pool,
                hub.tree_cache().clone(),
                vec![LayerSpec::git("main", main_v1, 1_700_000_000)],
                1_700_000_000,
            ))
            .unwrap(),
        );

        let mnt = dir.join("mnt");
        // Keep full 3600s kernel attr/entry TTL to prove explicit Notifier invalidation works!
        let cfg = FuseMountConfig::new(&mnt);
        assert_eq!(cfg.attr_ttl_secs, 3600);
        hub.mount_line("inval-line", vfs, cfg).unwrap();

        let readme = mnt.join("README.md");
        // 1. Read lower file -> populates kernel dcache & page cache.
        assert_eq!(fs::read_to_string(&readme).unwrap(), "hello from canonical main\n");
        // 2. Edit file and read back -> kernel page cache holds checkpointed contents.
        fs::write(&readme, b"checkpointed contents v1\n").unwrap();
        assert_eq!(fs::read_to_string(&readme).unwrap(), "checkpointed contents v1\n");

        // 3. Checkpoint!
        let cp0 = hub.get_line("inval-line").unwrap().checkpoint("before-overwrite").unwrap();

        // 4. Overwrite, read (polluting kernel page cache), then unlink + create junk.
        fs::write(&readme, b"CORRUPTED AFTER CHECKPOINT\n").unwrap();
        assert_eq!(fs::read_to_string(&readme).unwrap(), "CORRUPTED AFTER CHECKPOINT\n");
        fs::remove_file(&readme).unwrap();
        assert!(!readme.exists());
        let junk = mnt.join("junk.tmp");
        fs::write(&junk, b"post-checkpoint junk\n").unwrap();
        assert_eq!(fs::read_to_string(&junk).unwrap(), "post-checkpoint junk\n");

        // 5. Rollback with explicit kernel invalidation!
        let invalidated = hub.rollback_line("inval-line", cp0).unwrap();
        assert!(invalidated >= 1);

        // 6. Immediately read through POSIX fs::read_to_string: ZERO stale kernel cache!
        assert_eq!(fs::read_to_string(&readme).unwrap(), "checkpointed contents v1\n");
        assert!(!junk.exists());

        // 7. Also verify switch_base_line immediately invalidates kernel cache!
        let sb_invalidated = hub
            .switch_base_line("inval-line", vec![LayerSpec::git("main", main_v2, 1_700_000_200)], Some(1_700_000_200), true, &[])
            .unwrap();
        assert!(sb_invalidated >= 1);
        assert_eq!(fs::read_to_string(&readme).unwrap(), "switched base v2 readme\n");

        hub.unmount_line("inval-line").unwrap();
        assert!(hub.list_mounted().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_fuse_write_policy_enforces_erofs_outside_allow_write() {
        if !fuse_mount_available() {
            eprintln!("skipping live FUSE test: /dev/fuse or fusermount3 unavailable");
            return;
        }

        let dir = tmp_dir("live-policy");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let main_root = build_sample_git_main(&pool);

        let policy = WritePolicy {
            read_only: false,
            allow_write: vec!["crates/foo/**".into()],
            deny_write: vec!["crates/foo/secret.key".into()],
        };

        let hub = FuseHub::default();
        let vfs = Arc::new(
            LineVfs::open(
                LineConfig::new(
                    "policy-line",
                    dir.join("state"),
                    pool,
                    hub.tree_cache().clone(),
                    vec![LayerSpec::git("main", main_root, 1_700_000_000)],
                    1_700_000_000,
                )
                .with_write_policy(policy),
            )
            .unwrap(),
        );

        let mnt = dir.join("mnt");
        hub.mount_line("policy-line", vfs, FuseMountConfig::new(&mnt)).unwrap();

        // Reads outside allow_write still succeed cleanly.
        assert_eq!(fs::read_to_string(mnt.join("README.md")).unwrap(), "hello from canonical main\n");

        // Creating or modifying files outside allow_write MUST return EROFS!
        let err = fs::write(mnt.join("blocked.txt"), b"nope").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EROFS));

        let err = fs::write(mnt.join("README.md"), b"overwrite blocked").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EROFS));

        let err = fs::remove_file(mnt.join("README.md")).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EROFS));

        // Creating intermediate parent dirs for `crates/foo/**` succeeds, while writing files
        // into `crates/` directly is blocked with EROFS!
        fs::create_dir_all(mnt.join("crates/foo")).unwrap();
        let err = fs::write(mnt.join("crates/outside.rs"), b"nope").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EROFS));

        // Writing inside `crates/foo/**` succeeds!
        let allowed_file = mnt.join("crates/foo/lib.rs");
        fs::write(&allowed_file, b"pub fn allowed() {}\n").unwrap();
        assert_eq!(fs::read_to_string(&allowed_file).unwrap(), "pub fn allowed() {}\n");

        // Denied file inside `crates/foo/**` fails with EROFS.
        let err = fs::write(mnt.join("crates/foo/secret.key"), b"nope").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EROFS));

        // Rename out of allowed scope fails with EROFS; rename within scope succeeds.
        let err = fs::rename(&allowed_file, mnt.join("escaped.rs")).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EROFS));
        let renamed = mnt.join("crates/foo/mod.rs");
        fs::rename(&allowed_file, &renamed).unwrap();
        assert_eq!(fs::read_to_string(&renamed).unwrap(), "pub fn allowed() {}\n");

        hub.unmount_line("policy-line").unwrap();
        assert!(hub.list_mounted().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_fuse_unmount_checked_from_busy_cwd_and_token_conflict() {
        if !fuse_mount_available() {
            eprintln!("skipping live FUSE test: /dev/fuse or fusermount3 unavailable");
            return;
        }

        let dir = tmp_dir("busy-unmount");
        let pool = ObjectPool::open(dir.join("objects")).unwrap();
        let root_tree = build_sample_git_main(&pool);
        let hub = FuseHub::default();
        let mnt = dir.join("mnt/busy");
        let cfg = LineConfig::new(
            "busy-line",
            dir.join("state/busy"),
            pool,
            hub.tree_cache().clone(),
            vec![LayerSpec::git("main", root_tree, 1_700_000_000)],
            1_700_000_000,
        );
        let vfs = Arc::new(LineVfs::open(cfg).unwrap());
        hub.mount_line("busy-line", vfs.clone(), FuseMountConfig::new(&mnt)).unwrap();

        // Hold CWD inside the live mount via a child process (simulating `dev land` / shell).
        let mut holder = Command::new("sleep").arg("30").current_dir(&mnt).spawn().unwrap();

        // Capture token, then mutate concurrently: checked unmount must return Stale and keep mount live.
        let (stale_tok, _) = hub.fsmonitor_query_v2("busy-line", "0").unwrap();
        fs::write(mnt.join("concurrent.txt"), b"must-not-lose\n").unwrap();
        assert_eq!(hub.unmount_line_checked("busy-line", Some(&stale_tok)).unwrap(), UnmountStatus::Stale);
        assert_eq!(hub.list_mounted(), vec!["busy-line".to_string()]);
        assert_eq!(fs::read_to_string(mnt.join("concurrent.txt")).unwrap(), "must-not-lose\n");

        // Fresh token succeeds fast even while `holder` retains CWD inside `mnt`.
        let (fresh_tok, _) = hub.fsmonitor_query_v2("busy-line", "0").unwrap();
        let mount_dev = fs::symlink_metadata(&mnt).unwrap().dev();
        let t0 = std::time::Instant::now();
        assert_eq!(
            hub.unmount_line_checked("busy-line", Some(&fresh_tok)).unwrap(),
            UnmountStatus::Detached { token_checked: true }
        );
        assert!(t0.elapsed() < Duration::from_secs(2), "busy detach took {:?}", t0.elapsed());
        assert!(hub.list_mounted().is_empty());
        assert_eq!(family_state(&mountinfo::read().unwrap(), mount_dev, "busy-line"), MountOwnership::Detached);
        assert!(matches!(vfs.lookup(ROOT_INO, "README.md"), Err(VfsError::Stale)));

        // Mount a replacement under the same name, then drop the old `Arc<LineVfs>`: the
        // replacement must still notify the `OverlapRegistry` listener.
        let cfg2 = LineConfig::new(
            "busy-line",
            dir.join("state/busy2"),
            ObjectPool::open(dir.join("objects")).unwrap(),
            hub.tree_cache().clone(),
            vec![LayerSpec::git("main", root_tree, 1_700_000_000)],
            1_700_000_000,
        );
        let vfs2 = Arc::new(LineVfs::open(cfg2).unwrap());
        hub.mount_line("busy-line", vfs2, FuseMountConfig::new(&mnt)).unwrap();
        drop(vfs);
        let (tx, rx) = std::sync::mpsc::channel();
        hub.overlap_registry().set_dirty_listener(Some(Arc::new(move |line, path, _| {
            let _ = tx.send((line.to_owned(), path.to_owned()));
        })));
        fs::write(mnt.join("new.txt"), b"replacement\n").unwrap();
        hub.overlap_registry().set_dirty_listener(None);
        assert!(rx.try_iter().any(|event| event == ("busy-line".to_owned(), "new.txt".to_owned())));
        hub.unmount_line("busy-line").unwrap();

        let _ = holder.kill();
        let _ = holder.wait();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn family_state_handles_shared_aliases_overmounts_and_foreign_devs() {
        let row = |mount_id: u64, parent_id: u64, dev: u64, mp: &str, fstype: &str, source: &str| MountRow {
            mount_id,
            parent_id,
            dev,
            mount_point: PathBuf::from(mp),
            fstype: fstype.to_owned(),
            source: source.to_owned(),
        };
        let root = row(1, 0, 10, "/", "ext4", "/dev/root");
        let work = row(2, 1, 20, "/work", "ext4", "/dev/work");
        let srv = row(3, 1, 20, "/srv/work", "ext4", "/dev/work");
        let ours = row(10, 2, 181, "/work/lines/a", "fuse.layrfs", "layr:p/a");
        let alias = row(11, 3, 181, "/srv/work/lines/a", "fuse.layrfs", "layr:p/a");
        let overmount_alias = row(12, 11, 999, "/srv/work/lines/a", "tmpfs", "tmpfs");
        let overmount_main = row(13, 10, 999, "/work/lines/a", "tmpfs", "tmpfs");
        let overmount_ancestor = row(14, 3, 999, "/srv/work", "tmpfs", "tmpfs");
        let overmount_mid_dir = row(15, 2, 999, "/work/lines", "tmpfs", "tmpfs");
        let nested_under_alias = row(16, 11, 999, "/srv/work/lines/a/sub", "tmpfs", "tmpfs");
        let other_dev = row(20, 2, 222, "/work/lines/a", "fuse.layrfs", "layr:p/a");

        assert_eq!(family_state(&[root.clone(), work.clone(), ours.clone()], 181, "p/a"), MountOwnership::Owned);
        assert_eq!(
            family_state(&[root.clone(), work.clone(), srv.clone(), ours.clone(), alias.clone()], 181, "p/a"),
            MountOwnership::Owned
        );
        assert_eq!(
            family_state(&[root.clone(), work.clone(), srv.clone(), ours.clone(), alias.clone(), overmount_alias], 181, "p/a"),
            MountOwnership::Ambiguous
        );
        assert_eq!(
            family_state(&[root.clone(), work.clone(), ours.clone(), overmount_main], 181, "p/a"),
            MountOwnership::Ambiguous
        );
        // Overmounting an ancestor of an alias or intermediate directory must be rejected.
        assert_eq!(
            family_state(&[root.clone(), work.clone(), srv.clone(), ours.clone(), alias.clone(), overmount_ancestor], 181, "p/a"),
            MountOwnership::Ambiguous
        );
        assert_eq!(
            family_state(&[root.clone(), work.clone(), ours.clone(), overmount_mid_dir], 181, "p/a"),
            MountOwnership::Ambiguous
        );
        // Foreign descendant mounted beneath an alias must also be rejected before MNT_DETACH.
        assert_eq!(
            family_state(&[root.clone(), work.clone(), srv.clone(), ours.clone(), alias.clone(), nested_under_alias], 181, "p/a"),
            MountOwnership::Ambiguous
        );
        // Moved mount + unrelated FUSE replacement at the original path must not match `target_row_matches`.
        let moved_ours = row(10, 2, 181, "/work/lines/moved", "fuse.layrfs", "layr:p/a");
        let replacement = row(99, 2, 222, "/work/lines/a", "fuse.layrfs", "layr:other/a");
        assert!(!target_row_matches(
            &[root.clone(), work.clone(), moved_ours, replacement],
            10,
            Path::new("/work/lines/a"),
            181,
            "p/a",
            false
        ));
        assert!(target_row_matches(
            &[root.clone(), work.clone(), ours.clone()],
            10,
            Path::new("/work/lines/a"),
            181,
            "p/a",
            false
        ));
        assert_eq!(family_state(&[root.clone(), work.clone()], 181, "p/a"), MountOwnership::Detached);
        assert_eq!(family_state(&[root.clone(), work.clone(), other_dev], 181, "p/a"), MountOwnership::Detached);
        assert_eq!(family_state(&[root, work, ours], 0, "p/a"), MountOwnership::Ambiguous);
    }

    #[test]
    fn run_cmd_bounded_enforces_timeout_and_reaps_child() {
        let t0 = std::time::Instant::now();
        let err =
            run_cmd_bounded_inner(std::process::Command::new("sleep"), "sleep", &[OsStr::new("10")], Duration::from_millis(50))
                .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(t0.elapsed() < Duration::from_secs(2), "bounded wait took {:?}", t0.elapsed());

        // Non-blocking stderr drain must not hang when a grandchild inherits stderr.
        let t1 = std::time::Instant::now();
        let err2 = run_cmd_bounded_inner(
            std::process::Command::new("sh"),
            "sh",
            &[OsStr::new("-c"), OsStr::new("(sleep 5) & echo boom >&2; exit 1")],
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(err2.contains("boom"), "{err2}");
        assert!(t1.elapsed() < Duration::from_secs(1), "stderr drain hung: {:?}", t1.elapsed());
    }

    /// Regression for the FUSE read fast-path generation race: capturing `inval_gen()` BEFORE
    /// `upper_file_for_ino` ensures a concurrent checkpoint + truncate cannot let a slow reader
    /// publish the frozen epoch's descriptor under the new generation.
    #[test]
    fn fuse_read_checked_generation_rejects_frozen_descriptor_after_truncate() {
        use std::os::unix::fs::FileExt;
        let dir = std::env::temp_dir().join(format!("layr-fuse-fdgen-{}", rand::random::<u64>()));
        let pool = layr_objects::ObjectPool::open(dir.join("pool")).unwrap();
        let tc = Arc::new(layr_vfs_core::TreeCache::new());
        let vfs = LineVfs::open(layr_vfs_core::LineConfig::new("a", dir.join("st"), pool, tc, vec![], 1_700_000_000)).unwrap();
        let attr = vfs.create(layr_vfs_core::ROOT_INO, "f", 0o644).unwrap();
        vfs.write(attr.ino, 0, b"OLD").unwrap();
        vfs.checkpoint("cp").unwrap();

        // Reader R1 samples fd_gen and upper path A BEFORE truncate.
        let gen1 = vfs.fd_cache().inval_gen();
        let (path_a, _) = vfs.upper_file_for_ino(attr.ino).unwrap();
        // Concurrent truncate allocates path B and invalidates fd_cache (without populating it).
        vfs.setattr(attr.ino, layr_vfs_core::SetAttr { size: Some(0), ..Default::default() }).unwrap();
        // R1 opens A with stale gen1 BEFORE any write populates fd_cache for B -> reads OLD, must NOT cache A.
        let fd_a = vfs.fd_cache().get_or_open_read_checked(attr.ino, &path_a, gen1).unwrap();
        let mut old_buf = [0u8; 3];
        fd_a.read_at(&mut old_buf, 0).unwrap();
        assert_eq!(&old_buf, b"OLD");
        // Write NEW directly to path B so the read descriptor cache is not pre-populated via write().
        let (path_b, _) = vfs.upper_file_for_ino(attr.ino).unwrap();
        assert_ne!(path_a, path_b);
        fs::write(&path_b, b"NEW").unwrap();
        // Reader R2 samples current gen2 and path B -> must NOT see stale cached fd_a (OLD).
        let gen2 = vfs.fd_cache().inval_gen();
        let fd_b = vfs.fd_cache().get_or_open_read_checked(attr.ino, &path_b, gen2).unwrap();
        let mut buf = [0u8; 3];
        fd_b.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf, b"NEW");
        vfs.unmount();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uring_parse_cpu_count_handles_ranges_gaps_and_rejects_malformed() {
        assert_eq!(fuser::parse_uring_cpu_count("0\n"), Some(1));
        assert_eq!(fuser::parse_uring_cpu_count("0-3"), Some(4));
        assert_eq!(fuser::parse_uring_cpu_count("0-1,4,6-7\n"), Some(5));
        assert_eq!(fuser::parse_uring_cpu_count(""), None);
        assert_eq!(fuser::parse_uring_cpu_count("3-1"), None);
        assert_eq!(fuser::parse_uring_cpu_count("0,,2"), None);
        assert_eq!(fuser::parse_uring_cpu_count("abc"), None);
    }

    #[test]
    fn live_fuse_uring_umount_and_join_returns_ok_not_enotconn() {
        if std::env::var("LAYR_TEST_FUSE").as_deref() != Ok("1") || !fuse_uring_available() || !fuse_uring_has_fd_headroom() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("layr-fuse-uring-umount-{}", rand::random::<u64>()));
        let mp = dir.join("mnt");
        fs::create_dir_all(&mp).unwrap();
        let pool = layr_objects::ObjectPool::open(dir.join("pool")).unwrap();
        let tc = Arc::new(layr_vfs_core::TreeCache::new());
        let vfs = Arc::new(
            LineVfs::open(layr_vfs_core::LineConfig::new("u", dir.join("st"), pool, tc, vec![], 1_700_000_000)).unwrap(),
        );
        let cfg = FuseMountConfig::new(mp.clone());
        let session =
            Session::new(LayrFuseFs::new(vfs.clone(), &cfg, true), &mp, &build_fuser_config("layr:u-test", false, true))
                .expect("mount io_uring session");
        assert!(session.negotiated_uring(), "expected FUSE_OVER_IO_URING negotiation");
        let bg = session.spawn().expect("spawn io_uring session");
        let dev = mountinfo::read()
            .unwrap()
            .iter()
            .rev()
            .find(|r| r.mount_point == mp && r.is_layr_source("u-test"))
            .expect("mountinfo row")
            .dev;
        wait_until_mount_ready(&mp, dev, &|| vfs.is_closed()).expect("mount ready");
        bg.umount_and_join().expect("clean io_uring umount_and_join must return Ok(()) instead of ENOTCONN");
        vfs.unmount();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_fuse_mount_line_accepts_execute_only_root_mode() {
        if std::env::var("LAYR_TEST_FUSE").as_deref() != Ok("1") || !fuse_mount_probe() {
            return;
        }
        let dir = tmp_dir("root-0111");
        let mp = dir.join("mnt");
        let pool = layr_objects::ObjectPool::open(dir.join("pool")).unwrap();
        let tc = Arc::new(layr_vfs_core::TreeCache::new());
        let vfs = Arc::new(
            LineVfs::open(layr_vfs_core::LineConfig::new("r", dir.join("st"), pool, tc, vec![], 1_700_000_000)).unwrap(),
        );
        vfs.setattr(1, SetAttr { mode: Some(0o111), ..Default::default() }).unwrap();
        let hub = FuseHub::default();
        hub.mount_line("r-0111", vfs, FuseMountConfig::new(mp.clone())).expect("mount 0111 root");
        assert_eq!(fs::symlink_metadata(&mp).unwrap().permissions().mode() & 0o777, 0o111);
        hub.unmount_line("r-0111").expect("unmount 0111 root");
        let _ = fs::remove_dir_all(&dir);
    }
}
