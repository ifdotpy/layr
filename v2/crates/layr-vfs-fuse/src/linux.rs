//! Linux FUSE adapter over `layr-vfs-core` (ADR-0005).
//!
//! Architecture & invariants:
//! - Thin `fuser::Filesystem` shim (`LayrFuseFs`) directly over `Arc<LineVfs>` with
//!   ZERO duplicate inode/tree/overlay state.
//! - Negotiates `FUSE_NO_OPEN_SUPPORT` (when `cfg.no_open`), `FUSE_NO_OPENDIR_SUPPORT`,
//!   `FUSE_DO_READDIRPLUS`, `FUSE_READDIRPLUS_AUTO`, `FUSE_PARALLEL_DIROPS`,
//!   `FUSE_HANDLE_KILLPRIV_V2`, `FUSE_CACHE_SYMLINKS`, and `FUSE_OVER_IO_URING` (only
//!   when `/sys/module/fuse/parameters/enable_uring == "Y"`, `io_uring_setup` is allowed,
//!   and the kernel advertises `FUSE_OVER_IO_URING`; otherwise falls back cleanly to
//!   `/dev/fuse`).
//! - `opendir` returns `ENOSYS` (when `FUSE_NO_OPENDIR_SUPPORT` is negotiated) so the
//!   kernel caches directories with zero `opendir`/`releasedir` RPCs.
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

use crate::{parse_fuse_conf_allow_other, FuseMountConfig};
use anyhow::{anyhow, Context, Result};
use fuser::{
    AccessFlags, BackgroundSession, BsdFileFlags, Config as FuserConfig, Errno,
    FileAttr as FuseFileAttr, FileHandle, FileType as FuseFileType, Filesystem, FopenFlags,
    Generation, INodeNo, InitFlags, KernelConfig, LockOwner, MountOption, Notifier, OpenFlags,
    RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty,
    ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr, Request, Session, SessionACL,
    TimeOrNow, WriteFlags,
};
use layr_objects::mountinfo::{self, MountRow};
use layr_vfs_core::{
    wall_clock_now, DirEntry, FileAttr, FileType, InvalidationTarget, LayerSpec, LineVfs,
    OverlapRegistry, SetAttr, TreeCache, VfsError, ROOT_INO,
};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

thread_local! {
    /// Reusable per-worker read buffer to avoid allocating `vec![0u8; 1MiB]` per FUSE `read()`.
    static READ_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Check whether Linux FUSE-over-`io_uring` is enabled in the kernel
/// (`/sys/module/fuse/parameters/enable_uring == "Y"`) and `io_uring_setup(2)` is permitted
/// in the current process/container.
pub fn fuse_uring_available() -> bool {
    let enabled = fs::read_to_string("/sys/module/fuse/parameters/enable_uring")
        .map(|s| {
            let trimmed = s.trim();
            trimmed == "Y" || trimmed == "1"
        })
        .unwrap_or(false);
    if !enabled {
        return false;
    }

    // Probe `io_uring_setup(2)` so seccomp/restricted containers fall back cleanly to `/dev/fuse`
    // BEFORE negotiating `FUSE_OVER_IO_URING` in `FUSE_INIT`.
    // `struct io_uring_params` is 120 bytes (15 x u64, 8-byte aligned).
    let mut params = [0u64; 15];
    // SAFETY: valid zeroed 120-byte `io_uring_params` struct passed to `io_uring_setup`.
    let fd = unsafe { libc::syscall(libc::SYS_io_uring_setup, 2u32, params.as_mut_ptr()) } as i32;
    if fd >= 0 {
        // SAFETY: `fd` is a freshly created valid io_uring descriptor owned by this probe.
        unsafe {
            libc::close(fd);
        }
        true
    } else {
        false
    }
}

/// Determine whether FUSE3 mounts should attempt `allow_other` + `default_permissions`.
///
/// Precedence:
/// 1. `LAYR_FUSE_ALLOW_OTHER`: `"0"`/`"false"` -> `false`, `"1"`/`"true"` -> `true`.
/// 2. Running as root (`geteuid() == 0`) -> `true`.
/// 3. `/etc/fuse.conf` containing an uncommented `user_allow_other` directive -> `true`.
fn fuse_allow_other_enabled() -> bool {
    if let Ok(val) = std::env::var("LAYR_FUSE_ALLOW_OTHER") {
        let trimmed = val.trim();
        if trimmed == "0" || trimmed.eq_ignore_ascii_case("false") {
            return false;
        }
        if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
            return true;
        }
    }
    // SAFETY: `geteuid` is a thread-safe POSIX syscall taking no pointer arguments.
    if unsafe { libc::geteuid() == 0 } {
        return true;
    }
    fs::read_to_string("/etc/fuse.conf")
        .map(|content| parse_fuse_conf_allow_other(&content))
        .unwrap_or(false)
}

fn build_fuser_config(name: &str, allow_other: bool) -> FuserConfig {
    let mut fuser_cfg = FuserConfig::default();
    fuser_cfg.acl = if allow_other {
        SessionACL::All
    } else {
        SessionACL::Owner
    };
    let n_threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(2);
    fuser_cfg.n_threads = Some(n_threads);
    fuser_cfg.clone_fd = true;
    let mut mount_options = vec![
        MountOption::FSName(format!("layr:{name}")),
        MountOption::Subtype("layrfs".to_string()),
        MountOption::RW,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoAtime,
    ];
    if allow_other {
        mount_options.push(MountOption::DefaultPermissions);
    }
    fuser_cfg.mount_options = mount_options;
    fuser_cfg
}

fn is_permission_denied(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(libc::EPERM) | Some(libc::EACCES))
}

#[inline]
fn encode_dir_offset(cursor_id: u32, next_idx: u32) -> u64 {
    debug_assert!(cursor_id != 0 && cursor_id < 0x7FFF_FFFF);
    ((u64::from(cursor_id) & 0x7FFF_FFFF) << 32) | u64::from(next_idx)
}

#[inline]
fn decode_dir_offset(offset: u64) -> Option<(u32, usize)> {
    if offset == 0 || offset == EOF_OFFSET || (offset >> 63) != 0 {
        return None;
    }
    let cursor_id = ((offset >> 32) & 0x7FFF_FFFF) as u32;
    let idx = (offset & 0xFFFF_FFFF) as usize;
    if cursor_id == 0 || cursor_id >= 0x7FFF_FFFF {
        None
    } else {
        Some((cursor_id, idx))
    }
}

#[inline]
fn clear_suid_sgid(mode: u32) -> u32 {
    let mut m = mode & !0o4000;
    if m & 0o0010 != 0 {
        m &= !0o2000;
    }
    m
}

#[inline]
fn to_fuse_file_type(kind: FileType) -> FuseFileType {
    match kind {
        FileType::Regular => FuseFileType::RegularFile,
        FileType::Directory => FuseFileType::Directory,
        FileType::Symlink => FuseFileType::Symlink,
    }
}

#[inline]
fn vfs_err_to_errno(err: VfsError) -> Errno {
    Errno::from_i32(err.to_errno())
}

#[inline]
fn os_str_to_str(name: &OsStr) -> std::result::Result<&str, Errno> {
    name.to_str().ok_or(Errno::EINVAL)
}

fn unix_to_system_time(secs: i64, nsec: u32) -> SystemTime {
    let nsec = nsec.min(999_999_999);
    if secs >= 0 {
        UNIX_EPOCH + Duration::new(secs as u64, nsec)
    } else {
        let abs_secs = secs.unsigned_abs();
        let base = UNIX_EPOCH
            .checked_sub(Duration::from_secs(abs_secs))
            .unwrap_or(UNIX_EPOCH);
        base + Duration::from_nanos(u64::from(nsec))
    }
}

fn system_time_to_unix(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs().min(i64::MAX as u64) as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let secs = d.as_secs().min(i64::MAX as u64) as i64;
            if d.subsec_nanos() == 0 {
                (-secs, 0)
            } else {
                (-secs - 1, 1_000_000_000 - d.subsec_nanos())
            }
        }
    }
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

struct DirCursorSlot {
    snapshot: DirSnapshot,
    stamp: u64,
}

struct DirCursorInner {
    map: HashMap<DirCursorKey, DirCursorSlot>,
    order: VecDeque<(DirCursorKey, u64)>,
    next_stamp: u64,
}

/// Bounded LRU store of immutable directory enumeration snapshots keyed by `(dir_ino, cursor_id)`.
///
/// Guarantees that multi-page `readdir`/`readdirplus` enumerations remain stable across
/// concurrent `unlink` / `rm -rf` even with `opendir` disabled (`fh == 0`).
struct DirCursorCache {
    capacity: usize,
    next_id: AtomicU32,
    inner: Mutex<DirCursorInner>,
}

impl DirCursorCache {
    fn new(capacity: usize) -> Self {
        let capacity = capacity.max(16);
        Self {
            capacity,
            next_id: AtomicU32::new(1),
            inner: Mutex::new(DirCursorInner {
                map: HashMap::with_capacity(capacity.min(64)),
                order: VecDeque::with_capacity(capacity.min(128)),
                next_stamp: 1,
            }),
        }
    }

    fn alloc_id(&self) -> u32 {
        loop {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed) & 0x7FFF_FFFF;
            if id != 0 && id < 0x7FFF_FFFF {
                return id;
            }
        }
    }

    fn get(&self, key: DirCursorKey) -> Option<DirSnapshot> {
        let mut g = self.inner.lock().unwrap();
        let stamp = g.next_stamp;
        if let Some(slot) = g.map.get_mut(&key) {
            slot.stamp = stamp;
            let snap = slot.snapshot.clone();
            g.next_stamp = g.next_stamp.wrapping_add(1).max(1);
            g.order.push_back((key, stamp));
            Some(snap)
        } else {
            None
        }
    }

    fn insert(&self, key: DirCursorKey, snapshot: DirSnapshot) {
        let mut g = self.inner.lock().unwrap();
        let stamp = g.next_stamp;
        g.next_stamp = g.next_stamp.wrapping_add(1).max(1);
        g.map.insert(key, DirCursorSlot { snapshot, stamp });
        g.order.push_back((key, stamp));

        while g.map.len() > self.capacity {
            if let Some((cand_key, cand_stamp)) = g.order.pop_front() {
                let stale = g
                    .map
                    .get(&cand_key)
                    .map(|s| s.stamp != cand_stamp)
                    .unwrap_or(true);
                if !stale {
                    g.map.remove(&cand_key);
                }
            } else {
                break;
            }
        }
    }

    fn remove(&self, key: DirCursorKey) {
        self.inner.lock().unwrap().map.remove(&key);
    }

    fn clear(&self) {
        let mut g = self.inner.lock().unwrap();
        g.map.clear();
        g.order.clear();
    }
}

/// Thin Linux FUSE filesystem adapter implementing `fuser::Filesystem` directly over
/// [`Arc<LineVfs>`].
pub struct LayrFuseFs {
    vfs: Arc<LineVfs>,
    cfg: FuseMountConfig,
    attr_ttl: Duration,
    use_uring_requested: bool,
    negotiated_no_open: AtomicBool,
    negotiated_no_opendir: AtomicBool,
    negotiated_uring: AtomicBool,
    dir_cursors: DirCursorCache,
}

impl std::fmt::Debug for LayrFuseFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayrFuseFs")
            .field("line_name", &self.vfs.line_name())
            .field("mount_point", &self.cfg.mount_point)
            .field("no_open", &self.negotiated_no_open.load(Ordering::Relaxed))
            .field(
                "no_opendir",
                &self.negotiated_no_opendir.load(Ordering::Relaxed),
            )
            .field("uring", &self.negotiated_uring.load(Ordering::Relaxed))
            .finish()
    }
}

impl LayrFuseFs {
    /// Construct a new [`LayrFuseFs`] adapter over `vfs`.
    pub fn new(vfs: Arc<LineVfs>, cfg: FuseMountConfig, use_uring_requested: bool) -> Self {
        let attr_ttl = Duration::from_secs(cfg.attr_ttl_secs);
        Self {
            vfs,
            cfg,
            attr_ttl,
            use_uring_requested,
            negotiated_no_open: AtomicBool::new(false),
            negotiated_no_opendir: AtomicBool::new(false),
            negotiated_uring: AtomicBool::new(false),
            dir_cursors: DirCursorCache::new(DIR_CURSOR_CACHE_CAPACITY),
        }
    }

    /// Return the underlying [`LineVfs`].
    pub fn vfs(&self) -> &Arc<LineVfs> {
        &self.vfs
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
            ctime: unix_to_system_time(attr.ctime, attr.mtime_nsec),
            crtime: UNIX_EPOCH,
            kind: to_fuse_file_type(attr.kind),
            perm: (attr.mode & 0o7777) as u16,
            nlink: attr.nlink,
            uid: self.cfg.uid,
            gid: self.cfg.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
            st_ino: attr.ino,
        }
    }

    /// Resolve the current parent inode of `dir_ino` without retaining any lookup references.
    fn resolve_parent_ino(&self, dir_ino: u64) -> u64 {
        if dir_ino == ROOT_INO {
            return ROOT_INO;
        }
        let Some(rel) = self.vfs.path_of(dir_ino) else {
            return ROOT_INO;
        };
        let Some((parent_path, _)) = rel.rsplit_once('/') else {
            return ROOT_INO;
        };
        let mut cur = ROOT_INO;
        for comp in parent_path.split('/') {
            if comp.is_empty() {
                continue;
            }
            match self.vfs.lookup(cur, comp) {
                Ok(attr) => {
                    let next = attr.ino;
                    self.vfs.forget(next, 1);
                    cur = next;
                }
                Err(_) => return ROOT_INO,
            }
        }
        cur
    }

    /// Load or resume a stable immutable directory snapshot for `(dir_ino, offset)`.
    ///
    /// Returns `Ok(None)` when `offset == EOF_OFFSET` (caller should reply empty immediately).
    fn load_dir_snapshot(
        &self,
        dir_ino: u64,
        offset: u64,
    ) -> std::result::Result<Option<(u32, usize, DirSnapshot, bool)>, Errno> {
        if offset == EOF_OFFSET {
            return Ok(None);
        }
        if offset == 0 {
            let page = self
                .vfs
                .readdir(dir_ino, 0, 0, 0)
                .map_err(vfs_err_to_errno)?;
            let parent_ino = self.resolve_parent_ino(dir_ino);
            let cursor_id = self.dir_cursors.alloc_id();
            let snapshot = DirSnapshot {
                parent_ino,
                entries: Arc::new(page.entries),
            };
            return Ok(Some((cursor_id, 0, snapshot, false)));
        }

        let Some((cursor_id, start_idx)) = decode_dir_offset(offset) else {
            return Err(Errno::EINVAL);
        };
        let key = DirCursorKey { dir_ino, cursor_id };
        if let Some(snapshot) = self.dir_cursors.get(key) {
            return Ok(Some((cursor_id, start_idx, snapshot, true)));
        }

        // Graceful fallback if a directory handle sat open across >1024 concurrent directory
        // enumerations and was LRU-evicted.
        let page = self
            .vfs
            .readdir(dir_ino, 0, 0, 0)
            .map_err(vfs_err_to_errno)?;
        let parent_ino = self.resolve_parent_ino(dir_ino);
        let new_cursor_id = self.dir_cursors.alloc_id();
        let snapshot = DirSnapshot {
            parent_ino,
            entries: Arc::new(page.entries),
        };
        Ok(Some((new_cursor_id, start_idx, snapshot, false)))
    }
}

impl Filesystem for LayrFuseFs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        let caps = config.capabilities();

        // Keep max_write and max_readahead within the 1 MiB io_uring payload window.
        let _ = config.set_max_write(MAX_IO_SIZE);
        let _ = config.set_max_readahead(MAX_IO_SIZE);

        if self.cfg.no_open && caps.contains(InitFlags::FUSE_NO_OPEN_SUPPORT) {
            let _ = config.add_capabilities(InitFlags::FUSE_NO_OPEN_SUPPORT);
            self.negotiated_no_open.store(true, Ordering::Release);
        }

        if caps.contains(InitFlags::FUSE_NO_OPENDIR_SUPPORT) {
            let _ = config.add_capabilities(InitFlags::FUSE_NO_OPENDIR_SUPPORT);
            self.negotiated_no_opendir.store(true, Ordering::Release);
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
            self.negotiated_uring.store(true, Ordering::Release);
        } else if self.use_uring_requested {
            // Kernel did not advertise FUSE_OVER_IO_URING -> fall back cleanly to `/dev/fuse`.
            fuser::set_uring(0);
        }

        Ok(())
    }

    fn destroy(&mut self) {
        self.dir_cursors.clear();
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = match os_str_to_str(name) {
            Ok(s) => s,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        match self.vfs.lookup(parent.0, name) {
            Ok(attr) => {
                let fuse_attr = self.to_fuse_attr(&attr);
                reply.entry(&self.attr_ttl, &fuse_attr, Generation(attr.generation));
            }
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    /// Forward the EXACT `nlookup: u64` count directly to `LineVfs::forget`
    /// (fixing the premature-delete bug on open-unlinked files).
    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.vfs.forget(ino.0, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.vfs.getattr(ino.0) {
            Ok(attr) => {
                let fuse_attr = self.to_fuse_attr(&attr);
                reply.attr(&self.attr_ttl, &fuse_attr);
            }
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let mut set = SetAttr::default();

        if let Some(m) = mode {
            set.mode = Some(m & 0o7777);
        } else if size.is_some() || uid.is_some() || gid.is_some() {
            // `FUSE_HANDLE_KILLPRIV_V2` / `FATTR_KILL_SUIDGID`: clear suid/sgid bits on
            // regular-file truncate (`FATTR_SIZE`) or ownership change when mode wasn't
            // explicitly specified.
            if let Ok(cur) = self.vfs.getattr(ino.0) {
                if cur.kind == FileType::Regular {
                    let cleared = clear_suid_sgid(cur.mode);
                    if cleared != cur.mode {
                        set.mode = Some(cleared);
                    }
                }
            }
        }

        if let Some(new_size) = size {
            set.size = Some(new_size);
        }

        if let Some(mt) = mtime {
            let (secs, nsec) = match mt {
                TimeOrNow::SpecificTime(st) => system_time_to_unix(st),
                TimeOrNow::Now => wall_clock_now(),
            };
            set.mtime = Some(secs);
            set.mtime_nsec = Some(nsec);
        }

        if let Some(at) = atime {
            let (secs, _) = match at {
                TimeOrNow::SpecificTime(st) => system_time_to_unix(st),
                TimeOrNow::Now => wall_clock_now(),
            };
            set.atime = Some(secs);
        }

        match self.vfs.setattr(ino.0, set) {
            Ok(attr) => {
                let fuse_attr = self.to_fuse_attr(&attr);
                reply.attr(&self.attr_ttl, &fuse_attr);
            }
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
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
        mode: u32,
        _umask: u32,
        _rdev: u32,
        reply: ReplyEntry,
    ) {
        let ftype = mode & libc::S_IFMT;
        if ftype != 0 && ftype != libc::S_IFREG {
            reply.error(Errno::EPERM);
            return;
        }
        let name = match os_str_to_str(name) {
            Ok(s) => s,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        match self.vfs.create(parent.0, name, mode & 0o7777) {
            Ok(attr) => {
                let fuse_attr = self.to_fuse_attr(&attr);
                reply.entry(&self.attr_ttl, &fuse_attr, Generation(attr.generation));
            }
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let name = match os_str_to_str(name) {
            Ok(s) => s,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        match self.vfs.mkdir(parent.0, name, mode & 0o7777) {
            Ok(attr) => {
                let fuse_attr = self.to_fuse_attr(&attr);
                reply.entry(&self.attr_ttl, &fuse_attr, Generation(attr.generation));
            }
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = match os_str_to_str(name) {
            Ok(s) => s,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        match self.vfs.unlink(parent.0, name) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = match os_str_to_str(name) {
            Ok(s) => s,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        match self.vfs.rmdir(parent.0, name) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        let name = match os_str_to_str(link_name) {
            Ok(s) => s,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        let target_str = match os_str_to_str(target.as_os_str()) {
            Ok(s) => s,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        match self.vfs.symlink(parent.0, name, target_str) {
            Ok(attr) => {
                let fuse_attr = self.to_fuse_attr(&attr);
                reply.entry(&self.attr_ttl, &fuse_attr, Generation(attr.generation));
            }
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        if flags.intersects(RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT) {
            reply.error(Errno::EINVAL);
            return;
        }
        let old_name = match os_str_to_str(name) {
            Ok(s) => s,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        let new_name = match os_str_to_str(newname) {
            Ok(s) => s,
            Err(e) => {
                reply.error(e);
                return;
            }
        };

        if flags.contains(RenameFlags::RENAME_NOREPLACE) {
            if let Ok(existing) = self.vfs.lookup(newparent.0, new_name) {
                self.vfs.forget(existing.ino, 1);
                reply.error(Errno::EEXIST);
                return;
            }
        }

        match self.vfs.rename(parent.0, old_name, newparent.0, new_name) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn open(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        if self.negotiated_no_open.load(Ordering::Acquire) {
            // Zero-message open: kernel sets `fc->no_open = 1` and skips future OPEN/RELEASE RPCs.
            reply.error(Errno::ENOSYS);
        } else {
            reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE);
        }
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

        // Fast path for upper files: positional read into reusable thread-local buffer
        // (zero `vec![0u8; 1MiB]` per call!).
        if let Some(upper_abs) = self.vfs.upper_file_path_for_ino(ino.0) {
            if let Ok(file) = self.vfs.fd_cache().get_or_open_read(ino.0, &upper_abs) {
                // Confirm no concurrent CoW epoch transition swapped `upper_abs` while opening.
                if self.vfs.upper_file_path_for_ino(ino.0).as_deref() == Some(upper_abs.as_path()) {
                    let want = size as usize;
                    READ_BUF.with(|cell| {
                        let mut buf = cell.borrow_mut();
                        if buf.len() < want {
                            buf.resize(want, 0);
                        }
                        let mut total = 0usize;
                        loop {
                            if total >= want {
                                reply.data(&buf[..total]);
                                break;
                            }
                            match file
                                .read_at(&mut buf[total..want], offset.saturating_add(total as u64))
                            {
                                Ok(0) => {
                                    reply.data(&buf[..total]);
                                    break;
                                }
                                Ok(n) => total += n,
                                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                                Err(e) => {
                                    reply.error(Errno::from(e));
                                    break;
                                }
                            }
                        }
                        if buf.capacity() > MAX_RETAINED_READ_BUF {
                            buf.clear();
                            buf.shrink_to(MAX_RETAINED_READ_BUF);
                        }
                    });
                    return;
                }
                self.vfs.fd_cache().drop_read_fd(ino.0);
            }
        }

        match self.vfs.read(ino.0, offset, size) {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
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
        if write_flags.contains(WriteFlags::FUSE_WRITE_KILL_SUIDGID) {
            if let Ok(cur) = self.vfs.getattr(ino.0) {
                if cur.kind == FileType::Regular {
                    let cleared = clear_suid_sgid(cur.mode);
                    if cleared != cur.mode {
                        let _ = self.vfs.setattr(
                            ino.0,
                            SetAttr {
                                mode: Some(cleared),
                                ..Default::default()
                            },
                        );
                    }
                }
            }
        }

        match self.vfs.write(ino.0, offset, data) {
            Ok(written) => reply.written(u32::try_from(written).unwrap_or(u32::MAX)),
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        // Returning ENOSYS instructs Linux FUSE to set `fc->no_flush = 1` and return 0 on close(2).
        reply.error(Errno::ENOSYS);
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    /// Returns `ENOSYS` when `FUSE_NO_OPENDIR_SUPPORT` was negotiated so the kernel
    /// caches directories with zero `opendir`/`releasedir` RPCs (ADR-0005 benchmarks).
    fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        if self.negotiated_no_opendir.load(Ordering::Acquire) {
            reply.error(Errno::ENOSYS);
        } else {
            reply.opened(
                FileHandle(0),
                FopenFlags::FOPEN_CACHE_DIR | FopenFlags::FOPEN_KEEP_CACHE,
            );
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let dir_ino = ino.0;
        let (cursor_id, start_idx, snapshot, from_cache) =
            match self.load_dir_snapshot(dir_ino, offset) {
                Ok(Some(v)) => v,
                Ok(None) => {
                    reply.ok();
                    return;
                }
                Err(e) => {
                    reply.error(e);
                    return;
                }
            };

        let total_len = 2usize.saturating_add(snapshot.entries.len());
        let mut finished = true;

        for idx in start_idx..total_len {
            let next_off = if idx + 1 >= total_len {
                EOF_OFFSET
            } else {
                encode_dir_offset(cursor_id, (idx + 1) as u32)
            };

            let full = match idx {
                0 => reply.add(INodeNo(dir_ino), next_off, FuseFileType::Directory, "."),
                1 => reply.add(
                    INodeNo(snapshot.parent_ino),
                    next_off,
                    FuseFileType::Directory,
                    "..",
                ),
                _ => {
                    let entry = &snapshot.entries[idx - 2];
                    reply.add(
                        INodeNo(entry.ino),
                        next_off,
                        to_fuse_file_type(entry.kind),
                        &entry.name,
                    )
                }
            };

            if full {
                finished = false;
                break;
            }
        }

        let key = DirCursorKey { dir_ino, cursor_id };
        if finished {
            if from_cache {
                self.dir_cursors.remove(key);
            }
        } else if !from_cache {
            self.dir_cursors.insert(key, snapshot);
        }

        reply.ok();
    }

    fn readdirplus(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        let dir_ino = ino.0;
        let (cursor_id, start_idx, snapshot, from_cache) =
            match self.load_dir_snapshot(dir_ino, offset) {
                Ok(Some(v)) => v,
                Ok(None) => {
                    reply.ok();
                    return;
                }
                Err(e) => {
                    reply.error(e);
                    return;
                }
            };

        let total_len = 2usize.saturating_add(snapshot.entries.len());
        let mut finished = true;
        let mut added_any = false;

        for idx in start_idx..total_len {
            let next_off = if idx + 1 >= total_len {
                EOF_OFFSET
            } else {
                encode_dir_offset(cursor_id, (idx + 1) as u32)
            };

            match idx {
                0 => {
                    // Kernel ignores `entry_out` and does NOT increment `nlookup` for `.`.
                    let attr = match self.vfs.getattr(dir_ino) {
                        Ok(a) => a,
                        Err(e) => {
                            if !added_any {
                                reply.error(vfs_err_to_errno(e));
                                return;
                            }
                            finished = false;
                            break;
                        }
                    };
                    let fuse_attr = self.to_fuse_attr(&attr);
                    if reply.add(
                        INodeNo(attr.ino),
                        next_off,
                        ".",
                        &self.attr_ttl,
                        &fuse_attr,
                        Generation(attr.generation),
                    ) {
                        finished = false;
                        break;
                    }
                    added_any = true;
                }
                1 => {
                    // Kernel ignores `entry_out` and does NOT increment `nlookup` for `..`.
                    let attr = match self
                        .vfs
                        .getattr(snapshot.parent_ino)
                        .or_else(|_| self.vfs.getattr(dir_ino))
                    {
                        Ok(a) => a,
                        Err(e) => {
                            if !added_any {
                                reply.error(vfs_err_to_errno(e));
                                return;
                            }
                            finished = false;
                            break;
                        }
                    };
                    let fuse_attr = self.to_fuse_attr(&attr);
                    if reply.add(
                        INodeNo(attr.ino),
                        next_off,
                        "..",
                        &self.attr_ttl,
                        &fuse_attr,
                        Generation(attr.generation),
                    ) {
                        finished = false;
                        break;
                    }
                    added_any = true;
                }
                _ => {
                    let entry = &snapshot.entries[idx - 2];
                    // Every non-dot entry returned via READDIRPLUS increments kernel `nlookup`
                    // by 1 (matching `LineVfs::lookup`).
                    match self.vfs.lookup(dir_ino, &entry.name) {
                        Ok(attr) => {
                            let fuse_attr = self.to_fuse_attr(&attr);
                            let full = reply.add(
                                INodeNo(attr.ino),
                                next_off,
                                &entry.name,
                                &self.attr_ttl,
                                &fuse_attr,
                                Generation(attr.generation),
                            );
                            if full {
                                // Buffer full: kernel never received this entry, so undo the lookup!
                                self.vfs.forget(attr.ino, 1);
                                finished = false;
                                break;
                            }
                            added_any = true;
                        }
                        Err(VfsError::NotFound) => {
                            // Concurrently unlinked after snapshot capture; skip cleanly.
                            continue;
                        }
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
            }
        }

        let key = DirCursorKey { dir_ino, cursor_id };
        if finished {
            if from_cache {
                self.dir_cursors.remove(key);
            }
        } else if !from_cache {
            self.dir_cursors.insert(key, snapshot);
        }

        reply.ok();
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn fsyncdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        match self.vfs.statfs() {
            Ok(st) => reply.statfs(
                st.blocks, st.bfree, st.bavail, st.files, st.ffree, st.bsize, st.namelen, st.frsize,
            ),
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }

    fn setxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _value: &[u8],
        _flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn getxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _size: u32,
        reply: ReplyXattr,
    ) {
        // Returning ENOSYS cleanly disables repeated kernel xattr lookups (e.g. security.capability).
        reply.error(Errno::ENOSYS);
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, _size: u32, reply: ReplyXattr) {
        reply.error(Errno::ENOSYS);
    }

    fn removexattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let name = match os_str_to_str(name) {
            Ok(s) => s,
            Err(e) => {
                reply.error(e);
                return;
            }
        };
        match self.vfs.create(parent.0, name, mode & 0o7777) {
            Ok(attr) => {
                let fuse_attr = self.to_fuse_attr(&attr);
                reply.created(
                    &self.attr_ttl,
                    &fuse_attr,
                    Generation(attr.generation),
                    FileHandle(0),
                    FopenFlags::FOPEN_KEEP_CACHE,
                );
            }
            Err(e) => reply.error(vfs_err_to_errno(e)),
        }
    }
}

struct MountedLine {
    vfs: Arc<LineVfs>,
    mount_point: PathBuf,
    mount_dev: u64,
    abort_fd: Option<fs::File>,
    notifier: Notifier,
    session: Option<BackgroundSession>,
}

/// Multi-line Linux FUSE session hub inside one unprivileged `layr-host` process.
///
/// Shares ONE [`Arc<TreeCache>`] and ONE [`Arc<OverlapRegistry>`] across all mounted
/// lines, and guarantees transactional token-checked detach without blocking on busy CWDs.
pub struct FuseHub {
    tree_cache: Arc<TreeCache>,
    overlap_registry: Arc<OverlapRegistry>,
    /// Serializes `fuser::set_uring` + `Session::new` + `Session::spawn` readiness probe.
    mount_lock: Mutex<()>,
    /// Serializes detaches so `unmount_all` / concurrent unmounts never race past `FREEZING`.
    detach_lock: Mutex<()>,
    mounted: RwLock<HashMap<String, MountedLine>>,
}

impl std::fmt::Debug for FuseHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FuseHub")
            .field("mounted_lines", &self.list_mounted())
            .finish()
    }
}

impl Default for FuseHub {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl FuseHub {
    /// Create a [`FuseHub`] backed by a shared [`TreeCache`] and [`OverlapRegistry`].
    pub fn new(tree_cache: Arc<TreeCache>, overlap_registry: Arc<OverlapRegistry>) -> Self {
        Self {
            tree_cache,
            overlap_registry,
            mount_lock: Mutex::new(()),
            detach_lock: Mutex::new(()),
            mounted: RwLock::new(HashMap::new()),
        }
    }

    /// Create a [`FuseHub`] with fresh shared [`TreeCache`] and [`OverlapRegistry`] instances.
    pub fn with_defaults() -> Self {
        Self::new(Arc::new(TreeCache::new()), Arc::new(OverlapRegistry::new()))
    }

    /// Process-wide shared immutable [`TreeCache`].
    pub fn tree_cache(&self) -> &Arc<TreeCache> {
        &self.tree_cache
    }

    /// Process-wide shared `O(dirty)` [`OverlapRegistry`].
    pub fn overlap_registry(&self) -> &Arc<OverlapRegistry> {
        &self.overlap_registry
    }

    /// Mount `vfs` at `cfg.mount_point` under line name `name`, spawning the FUSE
    /// session and waiting until the mount is live and serving kernel requests.
    pub fn mount_line(
        &self,
        name: impl Into<String>,
        vfs: Arc<LineVfs>,
        cfg: FuseMountConfig,
    ) -> Result<()> {
        let name = name.into();
        if name.is_empty() {
            return Err(anyhow!("line name must not be empty"));
        }
        if cfg.mount_point.as_os_str().is_empty() {
            return Err(anyhow!("mount_point must not be empty"));
        }

        // Guard against duplicate line mounts.
        {
            let g = self.mounted.read().unwrap();
            if g.contains_key(&name) {
                return Err(anyhow!("line '{name}' is already mounted"));
            }
        }

        fs::create_dir_all(&cfg.mount_point).with_context(|| {
            format!(
                "failed to create mount point directory {}",
                cfg.mount_point.display()
            )
        })?;

        let try_allow_other = cfg.allow_other || fuse_allow_other_enabled();

        // Serialize duplicate check + global `fuser::set_uring` + session handshake + mount
        // identity verification + hub registration so two mounts of the same name never race.
        let _ml = self.mount_lock.lock().unwrap();
        if self.mounted.read().unwrap().contains_key(&name) {
            return Err(anyhow!("line '{name}' is already mounted"));
        }
        let want_uring = cfg.use_uring && fuse_uring_available();
        fuser::set_uring(if want_uring { URING_PAYLOAD_SIZE } else { 0 });

        let mut mount_cfg = cfg.clone();
        mount_cfg.allow_other = try_allow_other;
        let fuser_cfg = build_fuser_config(&name, try_allow_other);
        let fs_adapter = LayrFuseFs::new(vfs.clone(), mount_cfg, want_uring);
        let session = match Session::new(fs_adapter, &cfg.mount_point, &fuser_cfg) {
            Ok(session) => session,
            Err(err) if try_allow_other && is_permission_denied(&err) => {
                // Graceful fallback for unprivileged hosts without `user_allow_other`:
                // retry cleanly without `allow_other` / `default_permissions`.
                fuser::set_uring(if want_uring { URING_PAYLOAD_SIZE } else { 0 });
                let mut fallback_cfg = cfg.clone();
                fallback_cfg.allow_other = false;
                let fallback_fuser_cfg = build_fuser_config(&name, false);
                let fallback_adapter = LayrFuseFs::new(vfs.clone(), fallback_cfg, want_uring);
                Session::new(fallback_adapter, &cfg.mount_point, &fallback_fuser_cfg)
                    .with_context(|| {
                        format!(
                            "failed to mount FUSE line '{name}' at {} (fallback without allow_other after: {err})",
                            cfg.mount_point.display()
                        )
                    })?
            }
            Err(err) => {
                return Err(anyhow::Error::from(err).context(format!(
                    "failed to mount FUSE line '{name}' at {}",
                    cfg.mount_point.display()
                )));
            }
        };
        let notifier = session.notifier();
        let mut bg = session.spawn().with_context(|| {
            format!(
                "failed to spawn FUSE session thread for line '{name}' at {}",
                cfg.mount_point.display()
            )
        })?;

        // Wait until the kernel mount is actively answering `getattr(ROOT_INO)` before
        // returning to the caller.
        if let Err(err) = wait_until_mount_ready(&cfg.mount_point) {
            let _ = bg.umount();
            let _ = bg.join();
            return Err(err).with_context(|| {
                format!(
                    "FUSE mount for line '{name}' at {} did not become ready",
                    cfg.mount_point.display()
                )
            });
        }

        let mount_point = fs::canonicalize(&cfg.mount_point).unwrap_or(cfg.mount_point);
        let mount_dev = {
            use std::os::unix::fs::MetadataExt;
            fs::symlink_metadata(&mount_point).map(|m| m.dev()).unwrap_or(0)
        };
        // Open fusectl abort fd while this session still holds `/dev/fuse` open, then verify
        // `(mount_dev, layr:<name>)` in mountinfo so `abort_fd` is bound to this kernel `fuse_conn`.
        let abort_fd = if mount_dev != 0 { open_fusectl_abort(mount_dev) } else { None };
        let verified = mount_dev != 0
            && mountinfo::read()
                .is_ok_and(|rows| family_state(&rows, mount_dev, &name) == MountOwnership::Owned)
            && {
                use std::os::unix::fs::MetadataExt;
                fs::symlink_metadata(&mount_point).is_ok_and(|m| m.dev() == mount_dev)
            };
        if !verified {
            drop(abort_fd);
            // Permanently close VFS so an unverified session can never stay writable outside the hub.
            vfs.mark_closed_and_unmount();
            bg.disarm_mount();
            let _ = std::thread::Builder::new().name("fuse-reap".into()).spawn(move || { let _ = bg.join(); });
            return Err(anyhow!(
                "failed to verify LayrFS mount identity for line '{name}' at {}",
                mount_point.display()
            ));
        }
        // Attach the hub's shared OverlapRegistry only after verification succeeds (under `mount_lock`)
        // so a failed or losing concurrent mount can never overwrite or unregister a live line.
        vfs.attach_overlap_registry(self.overlap_registry.clone());
        self.mounted.write().unwrap().insert(
            name,
            MountedLine {
                vfs,
                mount_point,
                mount_dev,
                abort_fd,
                notifier,
                session: Some(bg),
            },
        );
        Ok(())
    }

    /// Cleanly detach line `name` without a token guard.
    pub fn unmount_line(&self, name: &str) -> Result<()> {
        match self.unmount_line_checked(name, None)? {
            crate::UnmountStatus::Detached { .. } => Ok(()),
            crate::UnmountStatus::NotMounted => Err(anyhow!("line '{name}' is not mounted")),
            crate::UnmountStatus::Stale => Err(anyhow!("line '{name}' changed concurrently")),
        }
    }

    /// Transactionally freeze, verify `expected_token` (if any), detach from the VFS namespace,
    /// close & sync `LineVfs`, and reap the FUSE session without deadlocking on lingering CWDs.
    pub fn unmount_line_checked(
        &self,
        name: &str,
        expected_token: Option<&str>,
    ) -> Result<crate::UnmountStatus> {
        let (status, reap) = self.detach_inner(name, expected_token)?;
        if let Some(handle) = reap {
            wait_reap(handle, std::time::Instant::now() + Duration::from_millis(200));
        }
        Ok(status)
    }

    fn detach_inner(
        &self,
        name: &str,
        expected_token: Option<&str>,
    ) -> Result<(crate::UnmountStatus, Option<std::thread::JoinHandle<()>>)> {
        let _detach_guard = self.detach_lock.lock().unwrap();
        let Some((vfs, mount_point, mount_dev)) = self
            .mounted
            .read()
            .unwrap()
            .get(name)
            .map(|m| (m.vfs.clone(), m.mount_point.clone(), m.mount_dev))
        else {
            return Ok((crate::UnmountStatus::NotMounted, None));
        };

        match vfs.freeze_for_detach(expected_token) {
            Ok(()) => {}
            Err(VfsError::Stale) => return Ok((crate::UnmountStatus::Stale, None)),
            Err(e) => return Err(e.into()),
        }

        if let Err(err) = detach_layr_mounts(&mount_point, mount_dev, name) {
            vfs.unfreeze_detach();
            return Err(err);
        }

        // Permanently close & sync VFS BEFORE removing from `mounted` so a concurrent mount
        // of the same name can never open `journal.bin` while the old VFS is still syncing.
        vfs.mark_closed_and_unmount();
        let mounted = self.mounted.write().unwrap().remove(name);
        let reap = mounted.and_then(|mut m| {
            let mut session = m.session.take()?;
            let abort_fd = m.abort_fd.take();
            session.disarm_mount();
            drop(m);
            if let Some(mut f) = abort_fd { let _ = std::io::Write::write_all(&mut f, b"1"); }
            std::thread::Builder::new().name("fuse-reap".into()).spawn(move || { let _ = session.join(); }).ok()
        });
        Ok((crate::UnmountStatus::Detached { token_checked: expected_token.is_some() }, reap))
    }

    /// Cleanly detach all currently mounted lines with a bounded join wait on shutdown.
    pub fn unmount_all(&self) -> Result<()> {
        let (mut first_err, mut reaps) = (None, Vec::new());
        for name in self.list_mounted() {
            match self.detach_inner(&name, None) {
                Ok((_, Some(h))) => reaps.push(h),
                Ok((_, None)) => {}
                Err(err) if first_err.is_none() => first_err = Some(err.context(format!("unmounting line '{name}'"))),
                Err(_) => {}
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        for h in reaps { wait_reap(h, deadline); }
        first_err.map_or(Ok(()), Err)
    }

    /// Return deterministically sorted names of all currently mounted lines.
    pub fn list_mounted(&self) -> Vec<String> {
        let mut names: Vec<String> = self.mounted.read().unwrap().keys().cloned().collect();
        names.sort();
        names
    }

    /// Look up the live [`Arc<LineVfs>`] for a mounted line.
    pub fn get_line(&self, name: &str) -> Option<Arc<LineVfs>> {
        self.mounted
            .read()
            .unwrap()
            .get(name)
            .map(|m| m.vfs.clone())
    }

    /// Query `O(dirty)` overlapping modified files between `name` and all other active lines.
    pub fn overlaps_for(&self, name: &str) -> Vec<(String, Vec<String>)> {
        self.overlap_registry.overlaps_for(name)
    }

    /// Query native `git fsmonitor` changes since `token` for mounted line `name` in `O(dirty)`.
    pub fn fsmonitor_since(&self, name: &str, token: u64) -> Result<(u64, Vec<String>)> {
        let vfs = self
            .get_line(name)
            .ok_or_else(|| anyhow!("line '{name}' is not mounted"))?;
        Ok(vfs.fsmonitor_since(token))
    }

    /// Query native `git fsmonitor` v2 string-token (`"layr:<gen>:<clock>"`) for mounted line `name`.
    pub fn fsmonitor_query_v2(&self, name: &str, token: &str) -> Result<(String, Vec<String>)> {
        let vfs = self
            .get_line(name)
            .ok_or_else(|| anyhow!("line '{name}' is not mounted"))?;
        Ok(vfs.fsmonitor_query_v2(token))
    }

    /// Create a 1-ms stacked checkpoint on mounted line `name`, returning its frozen epoch ID.
    pub fn checkpoint_line(&self, name: &str, label: &str) -> Result<u64> {
        let vfs = self
            .get_line(name)
            .ok_or_else(|| anyhow!("line '{name}' is not mounted"))?;
        vfs.checkpoint(label).map_err(anyhow::Error::from)
    }

    /// Roll back mounted line `name` to checkpoint `epoch` and immediately purge Linux kernel
    /// `dcache` and `pagecache` via `FUSE_NOTIFY_INVAL_ENTRY` / `FUSE_NOTIFY_INVAL_INODE`.
    ///
    /// Returns the number of invalidated targets.
    pub fn rollback_line(&self, name: &str, epoch: u64) -> Result<usize> {
        let (vfs, notifier) = self.get_line_with_notifier(name)?;
        let targets = vfs.rollback_with_invalidations(epoch)?;
        invalidate_kernel_caches(&notifier, &targets)?;
        Ok(targets.len())
    }

    /// Switch the underlying read-only lower `LayerSpec` stack of mounted line `name` and
    /// immediately purge Linux kernel `dcache` and `pagecache` via `fuser::Notifier`.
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
        let (vfs, notifier) = self.get_line_with_notifier(name)?;
        let targets = vfs.switch_base_clearing_paths(layers, baseline_mtime, reset_upper, clear_paths)?;
        invalidate_kernel_caches(&notifier, &targets)?;
        Ok(targets.len())
    }

    fn get_line_with_notifier(&self, name: &str) -> Result<(Arc<LineVfs>, Notifier)> {
        let g = self.mounted.read().unwrap();
        let mounted = g
            .get(name)
            .ok_or_else(|| anyhow!("line '{name}' is not mounted"))?;
        Ok((mounted.vfs.clone(), mounted.notifier.clone()))
    }
}

fn ignore_inval_err(res: io::Result<()>) -> io::Result<()> {
    match res {
        Ok(()) => Ok(()),
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                || matches!(
                    e.raw_os_error(),
                    Some(libc::ENOENT) | Some(libc::ENOTCONN) | Some(libc::ENODEV)
                ) =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn invalidate_kernel_caches(notifier: &Notifier, targets: &[InvalidationTarget]) -> Result<()> {
    for t in targets {
        if t.parent_ino != 0 && !t.name.is_empty() {
            ignore_inval_err(notifier.inval_entry(INodeNo(t.parent_ino), OsStr::new(&t.name)))?;
        }
        if let Some(ino) = t.ino {
            ignore_inval_err(notifier.inval_inode(INodeNo(ino), 0, 0))?;
        }
    }
    // Also purge root directory attributes / cached readdir pages.
    ignore_inval_err(notifier.inval_inode(INodeNo(ROOT_INO), 0, 0))?;
    Ok(())
}

impl Drop for FuseHub {
    fn drop(&mut self) {
        let _ = self.unmount_all();
        // Never let `Mount::drop` perform an unverified pathname unmount on a line whose
        // ownership-checked detach failed (for example, an overmounted path).
        for m in self.mounted.write().unwrap().values_mut() {
            if let Some(s) = m.session.as_mut() { s.disarm_mount(); }
        }
    }
}

fn wait_until_mount_ready(mount_point: &Path) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match fs::metadata(mount_point) {
            Ok(meta) if meta.is_dir() => return Ok(()),
            Ok(_) => {
                return Err(anyhow!(
                    "mount point {} is not a directory",
                    mount_point.display()
                ));
            }
            Err(err) => {
                if std::time::Instant::now() >= deadline {
                    return Err(err.into());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn wait_reap(handle: std::thread::JoinHandle<()>, deadline: std::time::Instant) {
    while !handle.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    if handle.is_finished() { let _ = handle.join(); }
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
fn row_is_visible(rows: &[MountRow], target: &MountRow, dev: u64, key: &str) -> bool {
    let mut ancestors = std::collections::HashSet::new();
    let mut cur = target.mount_id;
    while ancestors.insert(cur) {
        let Some(r) = rows.iter().find(|r| r.mount_id == cur) else { break };
        cur = r.parent_id;
    }
    let covered = rows.iter().any(|r| {
        !ancestors.contains(&r.mount_id)
            && target.mount_point.starts_with(&r.mount_point)
            && !(r.mount_point == target.mount_point && r.is_layr(dev, key))
    });
    // `MNT_DETACH` disconnects the entire subtree; refuse if a foreign mount sits beneath `target`.
    let has_foreign_child = rows.iter().any(|r| r.parent_id == target.mount_id && !r.is_layr(dev, key));
    !covered && !has_foreign_child
}

/// Pure check over parsed `/proc/self/mountinfo` rows: every mount in our `(dev, layr:<key>)`
/// family (including bind/propagated aliases) must be visible and uncovered at its path and
/// all of its ancestor directories.
fn family_state(rows: &[MountRow], dev: u64, key: &str) -> MountOwnership {
    if dev == 0 { return MountOwnership::Ambiguous; }
    let ours = |r: &MountRow| r.is_layr(dev, key);
    if !rows.iter().any(ours) {
        return MountOwnership::Detached;
    }
    if rows.iter().filter(|r| ours(r)).all(|r| row_is_visible(rows, r, dev, key)) {
        MountOwnership::Owned
    } else {
        MountOwnership::Ambiguous
    }
}

fn open_fusectl_abort(mount_dev: u64) -> Option<fs::File> {
    if mount_dev == 0 || libc::major(mount_dev) != 0 { return None; }
    fs::OpenOptions::new().write(true).open(format!("/sys/fs/fuse/connections/{}/abort", libc::minor(mount_dev))).ok()
}

fn read_stderr_nonblocking(mut stderr: std::process::ChildStderr) -> String {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let fd = stderr.as_raw_fd();
    // SAFETY: `fd` is an open pipe descriptor owned by `stderr`.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    let mut buf = [0u8; 4096];
    let n = stderr.read(&mut buf).unwrap_or(0);
    String::from_utf8_lossy(&buf[..n]).trim().to_owned()
}

fn reap_child_bounded(mut child: std::process::Child) {
    let _ = child.kill();
    let deadline = std::time::Instant::now() + Duration::from_millis(50);
    while std::time::Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    // Child may be stuck in uninterruptible kernel wait; reap off the caller's deadline.
    let _ = std::thread::Builder::new()
        .name("cmd-reap".into())
        .spawn(move || { let _ = child.wait(); });
}

fn run_cmd_bounded(bin: &str, args: &[&OsStr], timeout: Duration) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{bin}: {e}"))?;
    let deadline = std::time::Instant::now() + timeout;
    let mut backoff = Duration::from_millis(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() { return Ok(()); }
                let err = child.stderr.take().map(read_stderr_nonblocking).unwrap_or_default();
                return Err(format!("{bin} exited {:?}: {err}", status.code()));
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    reap_child_bounded(child);
                    return Err(format!("{bin} timed out after {} ms", timeout.as_millis()));
                }
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(20));
            }
            Err(e) => {
                reap_child_bounded(child);
                return Err(format!("{bin} wait failed: {e}"));
            }
        }
    }
}

fn is_enotconn(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::uninit();
    // FUSE can serve cached attributes/dentries after a crash; STATFS requires a live connection.
    // SAFETY: `cpath` is NUL-terminated and `stat` is writable storage for `statfs`.
    let rc = unsafe { libc::statfs(cpath.as_ptr(), stat.as_mut_ptr()) };
    rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ENOTCONN)
}

fn verify_target_visible(target: &Path, dev: u64, dead: bool) -> bool {
    use std::os::unix::fs::MetadataExt;
    if dead {
        is_enotconn(target)
    } else {
        fs::symlink_metadata(target).is_ok_and(|m| m.dev() == dev)
    }
}

/// Lazily detach every mount of live LayrFS connection `(dev, layr:<key>)` — bind/propagated
/// aliases first and `point` last — confirming visible mount identity before every detach.
pub fn detach_layr_mounts(point: &Path, dev: u64, key: &str) -> Result<()> {
    detach_layr_mounts_inner(point, dev, key, false)
}

/// Lazily detach every mount of a disconnected (`ENOTCONN`) LayrFS connection `(dev, layr:<key>)`,
/// confirming `ENOTCONN` and uncovered mountinfo ownership before every detach.
pub fn detach_dead_layr_mounts(point: &Path, dev: u64, key: &str) -> Result<()> {
    detach_layr_mounts_inner(point, dev, key, true)
}

/// True when the exact mount row `(target_id, target, dev, layr:<key>)` is still mounted at `target`.
fn target_row_matches(rows: &[MountRow], target_id: u64, target: &Path, dev: u64, key: &str) -> bool {
    rows.iter().any(|r| r.mount_id == target_id && r.mount_point == target && r.is_layr(dev, key))
}

fn detach_layr_mounts_inner(point: &Path, dev: u64, key: &str, dead: bool) -> Result<()> {
    let initial = mountinfo::read().context("read /proc/self/mountinfo")?;
    let max_passes = initial.iter().filter(|r| r.is_layr(dev, key)).count().saturating_add(2);
    let mut rows = initial;
    for _ in 0..max_passes {
        match family_state(&rows, dev, key) {
            MountOwnership::Detached => return Ok(()),
            MountOwnership::Ambiguous => {
                return Err(anyhow!(
                    "refusing to detach {}: mount ownership is ambiguous or overmounted",
                    point.display()
                ));
            }
            MountOwnership::Owned => {}
        }
        // Detach bind/propagated aliases first so the primary mount remains live if an alias fails.
        let chosen = rows
            .iter()
            .rfind(|r| r.is_layr(dev, key) && r.mount_point != point)
            .or_else(|| rows.iter().rfind(|r| r.is_layr(dev, key)))
            .unwrap();
        let (target_id, target) = (chosen.mount_id, chosen.mount_point.clone());
        if !verify_target_visible(&target, dev, dead) {
            return Err(anyhow!(
                "refusing to detach {}: visible mount identity did not match",
                target.display()
            ));
        }
        let mut last_err = String::new();
        let flags = rustix::mount::UnmountFlags::DETACH | rustix::mount::UnmountFlags::NOFOLLOW;
        if let Err(e) = rustix::mount::unmount(&target, flags) && e != rustix::io::Errno::NOENT {
            let args = [OsStr::new("-u"), OsStr::new("-q"), OsStr::new("-z"), OsStr::new("--"), target.as_os_str()];
            // Re-verify mountinfo ownership and visible identity immediately before EACH helper.
            for bin in ["fusermount3", "fusermount"] {
                rows = mountinfo::read().context("re-read /proc/self/mountinfo")?;
                match family_state(&rows, dev, key) {
                    MountOwnership::Detached => return Ok(()),
                    MountOwnership::Ambiguous => {
                        return Err(anyhow!(
                            "refusing to detach {}: mount ownership became ambiguous before fallback",
                            target.display()
                        ));
                    }
                    MountOwnership::Owned => {}
                }
                if !target_row_matches(&rows, target_id, &target, dev, key) {
                    break;
                }
                if !verify_target_visible(&target, dev, dead) {
                    return Err(anyhow!(
                        "refusing to detach {}: visible mount identity changed before fallback",
                        target.display()
                    ));
                }
                match run_cmd_bounded(bin, &args, Duration::from_secs(3)) {
                    Ok(()) => break,
                    Err(fe) => {
                        let timed_out = fe.contains("timed out");
                        last_err = fe;
                        if timed_out { break; }
                    }
                }
            }
        }
        rows = mountinfo::read().context("re-read /proc/self/mountinfo")?;
        if family_state(&rows, dev, key) == MountOwnership::Detached {
            return Ok(());
        }
        if target_row_matches(&rows, target_id, &target, dev, key) {
            if last_err.is_empty() {
                last_err = "detach succeeded but mount remained active".to_string();
            }
            return Err(anyhow!("failed to detach FUSE mount point {}: {last_err}", target.display()));
        }
    }
    Err(anyhow!("failed to detach all LayrFS mount aliases for {}", point.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use layr_objects::{
        encode_git_tree, EntryKind, GitObjKind, GitOid, GitTreeEntry, LayerKey, ObjectId,
        ObjectPool, Tree, TreeEntry,
    };
    use layr_vfs_core::{LayerSpec, LineConfig, WritePolicy};
    use std::collections::{BTreeMap, HashSet};
    use std::fs::OpenOptions;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::fs::{DirEntryExt, MetadataExt, PermissionsExt};
    use std::process::Command;

    fn tmp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "layr-vfs-fuse-{}-{}-{}",
            tag,
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// Check whether `/dev/fuse` is accessible and `fusermount3`/`fusermount` (or root mount)
    /// is available in this test environment.
    fn fuse_mount_available() -> bool {
        if OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fuse")
            .is_err()
        {
            return false;
        }
        // Root can mount directly via mount(2); unprivileged users need fusermount3 or fusermount.
        // SAFETY: geteuid is a thread-safe syscall with no memory arguments.
        if unsafe { libc::geteuid() } == 0 {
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
        let readme_oid = pool
            .put_git_object(GitObjKind::Blob, b"hello from canonical main\n")
            .unwrap();
        let lib_oid = pool
            .put_git_object(GitObjKind::Blob, b"pub fn answer() -> i32 { 42 }\n")
            .unwrap();
        let link_oid = pool.put_git_object(GitObjKind::Blob, b"README.md").unwrap();

        let src_tree_oid = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry {
                    mode: 0o100644,
                    name: "lib.rs".into(),
                    oid: lib_oid,
                }]),
            )
            .unwrap();

        pool.put_git_object(
            GitObjKind::Tree,
            &encode_git_tree(&[
                GitTreeEntry {
                    mode: 0o100644,
                    name: "README.md".into(),
                    oid: readme_oid,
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
            ]),
        )
        .unwrap()
    }

    fn build_sample_private_layer(pool: &ObjectPool, key: &LayerKey) -> ObjectId {
        let secret_bytes = b"API_KEY=super-secret-fuse\n";
        let secret_id = pool
            .put_private_object(key, "private", "blob", secret_bytes)
            .unwrap();

        let priv_src_bytes = b"pub fn secret_fn() -> &'static str { \"ok\" }\n";
        let priv_src_blob_id = pool
            .put_private_object(key, "private", "blob", priv_src_bytes)
            .unwrap();

        let mut priv_src_entries = BTreeMap::new();
        priv_src_entries.insert(
            "secret.rs".into(),
            TreeEntry {
                name: "secret.rs".into(),
                kind: EntryKind::File,
                mode: 0o600,
                size: priv_src_bytes.len() as u64,
                mtime: 1_750_000_000,
                git_oid: None,
                object_id: Some(priv_src_blob_id),
                symlink_target: None,
            },
        );
        let priv_src_tree_id = pool
            .put_private_object(
                key,
                "private",
                "tree",
                &Tree {
                    entries: priv_src_entries,
                }
                .encode()
                .unwrap(),
            )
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
            "src".into(),
            TreeEntry {
                name: "src".into(),
                kind: EntryKind::Dir,
                mode: 0o755,
                size: 0,
                mtime: 1_750_000_000,
                git_oid: None,
                object_id: Some(priv_src_tree_id),
                symlink_target: None,
            },
        );
        pool.put_private_object(
            key,
            "private",
            "tree",
            &Tree {
                entries: root_entries,
            }
            .encode()
            .unwrap(),
        )
        .unwrap()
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
        assert_eq!(system_time_to_unix(t), (1_700_000_000, 123_456_789));
    }

    #[test]
    fn build_fuser_config_and_permission_denied_helpers() {
        let cfg_allow = build_fuser_config("alpha", true);
        assert_eq!(cfg_allow.acl, SessionACL::All);
        assert!(cfg_allow
            .mount_options
            .contains(&MountOption::DefaultPermissions));

        let cfg_owner = build_fuser_config("alpha", false);
        assert_eq!(cfg_owner.acl, SessionACL::Owner);
        assert!(!cfg_owner
            .mount_options
            .contains(&MountOption::DefaultPermissions));

        assert!(is_permission_denied(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "only allowed if 'user_allow_other' is set"
        )));
        assert!(is_permission_denied(&io::Error::from_raw_os_error(
            libc::EPERM
        )));
        assert!(is_permission_denied(&io::Error::from_raw_os_error(
            libc::EACCES
        )));
        assert!(!is_permission_denied(&io::Error::from_raw_os_error(
            libc::ENOENT
        )));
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

        let hub = FuseHub::with_defaults();
        let vfs = Arc::new(
            LineVfs::open(LineConfig::new(
                "read-line",
                dir.join("state"),
                pool,
                hub.tree_cache().clone(),
                vec![
                    LayerSpec::git("main", main_root, 1_720_000_000),
                    LayerSpec::encrypted("private", priv_root, priv_key),
                ],
                baseline,
            ))
            .unwrap(),
        );

        let mnt = dir.join("mnt");
        hub.mount_line("read-line", vfs, FuseMountConfig::new(&mnt))
            .unwrap();
        assert_eq!(hub.list_mounted(), vec!["read-line"]);

        // Read lower Git file
        assert_eq!(
            fs::read_to_string(mnt.join("README.md")).unwrap(),
            "hello from canonical main\n"
        );
        // Read Git symlink
        assert_eq!(
            fs::read_link(mnt.join("readme_link")).unwrap(),
            PathBuf::from("README.md")
        );
        // Read transparently decrypted encrypted private file
        assert_eq!(
            fs::read_to_string(mnt.join(".env.secret")).unwrap(),
            "API_KEY=super-secret-fuse\n"
        );
        // Merged `src/` directory exposes BOTH lower Git `lib.rs` and private `secret.rs`
        // and reports matching `d_ino == st_ino`!
        let mut src_names = Vec::new();
        for entry in fs::read_dir(mnt.join("src")).unwrap() {
            let entry = entry.unwrap();
            let st = fs::symlink_metadata(entry.path()).unwrap();
            assert_eq!(
                entry.ino(),
                st.ino(),
                "d_ino must match st_ino for {:?}",
                entry.file_name()
            );
            src_names.push(entry.file_name().to_string_lossy().into_owned());
        }
        src_names.sort();
        assert_eq!(src_names, vec!["lib.rs", "secret.rs"]);
        assert_eq!(
            fs::read_to_string(mnt.join("src/secret.rs")).unwrap(),
            "pub fn secret_fn() -> &'static str { \"ok\" }\n"
        );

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

        let hub = FuseHub::with_defaults();
        let layers = vec![
            LayerSpec::git("main", main_root, 1_720_000_000),
            LayerSpec::encrypted("private", priv_root, priv_key),
        ];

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
            LineVfs::open(LineConfig::new(
                "line-b",
                dir.join("state-b"),
                pool,
                hub.tree_cache().clone(),
                layers,
                baseline,
            ))
            .unwrap(),
        );

        let mnt_a = dir.join("mnt-a");
        let mnt_b = dir.join("mnt-b");
        hub.mount_line("line-a", vfs_a, FuseMountConfig::new(&mnt_a))
            .unwrap();
        hub.mount_line("line-b", vfs_b, FuseMountConfig::new(&mnt_b))
            .unwrap();

        let (tok0, _) = hub.fsmonitor_since("line-a", 0).unwrap();

        // Unmodified lower files MUST have deterministic mtime <= baseline.
        let readme_meta = fs::metadata(mnt_a.join("README.md")).unwrap();
        assert!(
            readme_meta.mtime() <= baseline,
            "lower git mtime {} > baseline {baseline}",
            readme_meta.mtime()
        );
        let secret_meta = fs::metadata(mnt_a.join(".env.secret")).unwrap();
        assert!(
            secret_meta.mtime() <= baseline,
            "lower private mtime {} > baseline {baseline}",
            secret_meta.mtime()
        );

        // Creating a new file gives real wall-clock mtime > baseline.
        let created_path = mnt_a.join("created.txt");
        fs::write(&created_path, b"hello new file\n").unwrap();
        assert_eq!(
            fs::read_to_string(&created_path).unwrap(),
            "hello new file\n"
        );
        assert!(fs::metadata(&created_path).unwrap().mtime() > baseline);

        // Modifying a lower file promotes to upper with mtime > baseline.
        fs::write(mnt_a.join("README.md"), b"modified in line-a\n").unwrap();
        assert_eq!(
            fs::read_to_string(mnt_a.join("README.md")).unwrap(),
            "modified in line-a\n"
        );
        assert!(fs::metadata(mnt_a.join("README.md")).unwrap().mtime() > baseline);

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
        assert_eq!(
            fs::metadata(&suid_path).unwrap().mode() & 0o4000,
            0,
            "S_ISUID must be cleared on truncate"
        );

        // Unmodified sibling still has mtime <= baseline.
        assert!(fs::metadata(mnt_a.join(".env.secret")).unwrap().mtime() <= baseline);

        // Editing README.md in line-b triggers shared O(dirty) OverlapRegistry radar!
        fs::write(mnt_b.join("README.md"), b"modified in line-b\n").unwrap();
        assert_eq!(
            hub.overlaps_for("line-a"),
            vec![("line-b".to_string(), vec!["README.md".to_string()])]
        );

        // fsmonitor_since tracks dirty changes in O(dirty).
        let (_tok1, changed) = hub.fsmonitor_since("line-a", tok0).unwrap();
        assert!(changed.contains(&"README.md".to_string()));
        assert!(changed.contains(&"created.txt".to_string()));

        // Clean unmount of both lines.
        hub.unmount_line("line-a").unwrap();
        hub.unmount_line("line-b").unwrap();
        assert!(hub.list_mounted().is_empty());
        let _ = fs::remove_dir_all(&dir);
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
        let bulk_entries: Vec<GitTreeEntry> = (0..150)
            .map(|i| GitTreeEntry {
                mode: 0o100644,
                name: format!("f_{i:04}.txt"),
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

        let hub = FuseHub::with_defaults();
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
        hub.mount_line("rmrf-line", vfs, FuseMountConfig::new(&mnt))
            .unwrap();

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
        assert!(
            !bulk_dir.exists(),
            "bulk directory must be completely removed"
        );

        // Open-unlinked file survival test through live FUSE mount before unmount.
        let ephemeral = mnt.join("open_unlinked.dat");
        {
            let mut f = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(&ephemeral)
                .unwrap();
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
        let v2_readme = pool
            .put_git_object(GitObjKind::Blob, b"switched base v2 readme\n")
            .unwrap();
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

        let hub = FuseHub::with_defaults();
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
        assert_eq!(
            fs::read_to_string(&readme).unwrap(),
            "hello from canonical main\n"
        );
        // 2. Edit file and read back -> kernel page cache holds checkpointed contents.
        fs::write(&readme, b"checkpointed contents v1\n").unwrap();
        assert_eq!(
            fs::read_to_string(&readme).unwrap(),
            "checkpointed contents v1\n"
        );

        // 3. Checkpoint!
        let cp0 = hub.checkpoint_line("inval-line", "before-overwrite").unwrap();

        // 4. Overwrite, read (polluting kernel page cache), then unlink + create junk.
        fs::write(&readme, b"CORRUPTED AFTER CHECKPOINT\n").unwrap();
        assert_eq!(
            fs::read_to_string(&readme).unwrap(),
            "CORRUPTED AFTER CHECKPOINT\n"
        );
        fs::remove_file(&readme).unwrap();
        assert!(!readme.exists());
        let junk = mnt.join("junk.tmp");
        fs::write(&junk, b"post-checkpoint junk\n").unwrap();
        assert_eq!(fs::read_to_string(&junk).unwrap(), "post-checkpoint junk\n");

        // 5. Rollback with explicit kernel invalidation!
        let invalidated = hub.rollback_line("inval-line", cp0).unwrap();
        assert!(invalidated >= 1);

        // 6. Immediately read through POSIX fs::read_to_string: ZERO stale kernel cache!
        assert_eq!(
            fs::read_to_string(&readme).unwrap(),
            "checkpointed contents v1\n"
        );
        assert!(!junk.exists());

        // 7. Also verify switch_base_line immediately invalidates kernel cache!
        let sb_invalidated = hub
            .switch_base_line(
                "inval-line",
                vec![LayerSpec::git("main", main_v2, 1_700_000_200)],
                Some(1_700_000_200),
                true,
                &[],
            )
            .unwrap();
        assert!(sb_invalidated >= 1);
        assert_eq!(
            fs::read_to_string(&readme).unwrap(),
            "switched base v2 readme\n"
        );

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

        let hub = FuseHub::with_defaults();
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
        hub.mount_line("policy-line", vfs, FuseMountConfig::new(&mnt))
            .unwrap();

        // Reads outside allow_write still succeed cleanly.
        assert_eq!(
            fs::read_to_string(mnt.join("README.md")).unwrap(),
            "hello from canonical main\n"
        );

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
        assert_eq!(
            fs::read_to_string(&allowed_file).unwrap(),
            "pub fn allowed() {}\n"
        );

        // Denied file inside `crates/foo/**` fails with EROFS.
        let err = fs::write(mnt.join("crates/foo/secret.key"), b"nope").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EROFS));

        // Rename out of allowed scope fails with EROFS; rename within scope succeeds.
        let err = fs::rename(&allowed_file, mnt.join("escaped.rs")).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EROFS));
        let renamed = mnt.join("crates/foo/mod.rs");
        fs::rename(&allowed_file, &renamed).unwrap();
        assert_eq!(
            fs::read_to_string(&renamed).unwrap(),
            "pub fn allowed() {}\n"
        );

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
        let hub = FuseHub::with_defaults();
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
        let mut holder = Command::new("sleep")
            .arg("30")
            .current_dir(&mnt)
            .spawn()
            .unwrap();

        // Capture token, then mutate concurrently: checked unmount must return Stale and keep mount live.
        let (stale_tok, _) = hub.fsmonitor_query_v2("busy-line", "0").unwrap();
        fs::write(mnt.join("concurrent.txt"), b"must-not-lose\n").unwrap();
        assert_eq!(
            hub.unmount_line_checked("busy-line", Some(&stale_tok)).unwrap(),
            crate::UnmountStatus::Stale
        );
        assert_eq!(hub.list_mounted(), vec!["busy-line".to_string()]);
        assert_eq!(fs::read_to_string(mnt.join("concurrent.txt")).unwrap(), "must-not-lose\n");

        // Fresh token succeeds fast even while `holder` retains CWD inside `mnt`.
        let (fresh_tok, _) = hub.fsmonitor_query_v2("busy-line", "0").unwrap();
        let mount_dev = fs::symlink_metadata(&mnt).unwrap().dev();
        let t0 = std::time::Instant::now();
        assert_eq!(
            hub.unmount_line_checked("busy-line", Some(&fresh_tok)).unwrap(),
            crate::UnmountStatus::Detached { token_checked: true }
        );
        assert!(t0.elapsed() < Duration::from_secs(2), "busy detach took {:?}", t0.elapsed());
        assert!(hub.list_mounted().is_empty());
        assert_eq!(
            family_state(&mountinfo::read().unwrap(), mount_dev, "busy-line"),
            MountOwnership::Detached
        );
        assert!(matches!(vfs.lookup(ROOT_INO, "README.md"), Err(VfsError::Stale)));

        // Mount a replacement under the same name, mark a dirty file, then drop the old `Arc<LineVfs>`:
        // dropping the old VFS must NOT unregister the replacement from `OverlapRegistry`!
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
        fs::write(mnt.join("new.txt"), b"replacement\n").unwrap();
        drop(vfs);
        assert_eq!(
            hub.overlap_registry().lines_for_path("new.txt", None),
            vec!["busy-line".to_string()]
        );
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
            "p/a"
        ));
        assert!(target_row_matches(&[root.clone(), work.clone(), ours.clone()], 10, Path::new("/work/lines/a"), 181, "p/a"));
        assert_eq!(family_state(&[root.clone(), work.clone()], 181, "p/a"), MountOwnership::Detached);
        assert_eq!(family_state(&[root.clone(), work.clone(), other_dev], 181, "p/a"), MountOwnership::Detached);
        assert_eq!(family_state(&[root, work, ours], 0, "p/a"), MountOwnership::Ambiguous);
    }

    #[test]
    fn run_cmd_bounded_enforces_timeout_and_reaps_child() {
        let t0 = std::time::Instant::now();
        let err = run_cmd_bounded("sleep", &[OsStr::new("10")], Duration::from_millis(50)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(t0.elapsed() < Duration::from_secs(2), "bounded wait took {:?}", t0.elapsed());

        // Non-blocking stderr drain must not hang when a grandchild inherits stderr.
        let t1 = std::time::Instant::now();
        let err2 = run_cmd_bounded(
            "sh",
            &[OsStr::new("-c"), OsStr::new("(sleep 5) & echo boom >&2; exit 1")],
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(err2.contains("boom"), "{err2}");
        assert!(t1.elapsed() < Duration::from_secs(1), "stderr drain hung: {:?}", t1.elapsed());
    }
}
