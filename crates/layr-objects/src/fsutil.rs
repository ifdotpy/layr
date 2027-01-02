//! Single source of truth for local filesystem magic constants and `ctime` trust probes.

use crate::cost::{Cost, inc};
use Cost::*;
use ErrorKind::*;
use anyhow::{Context, Result};
#[cfg(unix)]
use libc::{c_int, statfs};
use serde::{Deserialize, Serialize};
use sha2::Digest;
#[cfg(unix)]
use std::ffi::{CStr, CString, OsString};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::mem::zeroed;
#[cfg(unix)]
use std::os::{
    fd::FromRawFd,
    unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawFd, RawFd},
    },
};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs::{self, File, Metadata, OpenOptions},
    io::{Error as IoError, ErrorKind, Read, Result as IoResult, Write},
    iter,
    path::{Component, Path, PathBuf},
    process::{self, Command},
    str,
    sync::{LockResult, PoisonError},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
#[cfg(target_os = "linux")]
use std::{
    collections::HashMap,
    ptr::null_mut,
    sync::{Mutex, OnceLock},
};

/// Lowercase hex SHA-256 digest (shared SSOT across S3 SigV4 and release verification).
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

/// Closed set of non-network local system tools permitted outside the metered gateways.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalTool {
    Mount,
    Umount,
    Modprobe,
    Tar,
    Siso,
    Fusermount3,
    Fusermount,
    Launchctl,
    Plutil,
    SandboxExec,
}

impl LocalTool {
    pub const fn program(self) -> &'static str {
        match self {
            Self::Mount => "mount",
            Self::Umount => "umount",
            Self::Modprobe => "modprobe",
            Self::Tar => "tar",
            Self::Siso => "siso",
            Self::Fusermount3 => "fusermount3",
            Self::Fusermount => "fusermount",
            Self::Launchctl => "/bin/launchctl",
            Self::Plutil => "/usr/bin/plutil",
            Self::SandboxExec => "/usr/bin/sandbox-exec",
        }
    }
}

/// Spawn a fixed, non-network local system tool (cannot launch `env`, `sh`, `curl`, `aws`, `git`).
pub fn local_tool_cmd(tool: LocalTool) -> Command {
    inc(ExecTools);
    #[expect(clippy::disallowed_methods)]
    Command::new(tool.program())
}

/// Spawn an explicit user-configured command (`layr run`, `layr memo`, compiler wrapper, editor).
pub fn user_exec_cmd(program: impl AsRef<OsStr>) -> Command {
    inc(ExecTools);
    #[expect(clippy::disallowed_methods)]
    Command::new(program)
}

/// Metered `File::sync_all` wrapper (production code uses this instead of raw `sync_all`).
pub fn fsync_file(file: &File) -> IoResult<()> {
    inc(Fsyncs);
    #[expect(clippy::disallowed_methods)]
    file.sync_all()
}

/// Metered `File::sync_data` wrapper (production code uses this instead of raw `sync_data`).
pub fn fsync_data(file: &File) -> IoResult<()> {
    inc(Fsyncs);
    #[expect(clippy::disallowed_methods)]
    file.sync_data()
}

/// Re-execute the current `layr` binary (detached trash reaper, daemon restart, background worker).
/// Takes no program path so it cannot be misused to launch arbitrary tools, and clears
/// `LAYR_COST_HANDOFF` by default so nested spawns never double-decrement `in_flight`.
pub fn layr_self_cmd() -> IoResult<Command> {
    let exe = env::current_exe()?;
    #[expect(clippy::disallowed_methods)]
    let mut cmd = Command::new(exe);
    cmd.env_remove("LAYR_COST_HANDOFF");
    Ok(cmd)
}

/// Select an absolute local Unix socket path `<= 96` bytes (under `home`, falling back to
/// `temp_dir()` or `/tmp` when long/relative so macOS's 104-byte `sun_path` cap never fails).
pub fn short_uds_path(home: &Path, filename: &str, tmp_prefix: &str) -> PathBuf {
    let direct = home.join(filename);
    if direct.as_os_str().len() <= 96 {
        return direct;
    }
    let tag = &sha256_hex(direct.as_os_str().as_encoded_bytes())[..16];
    let short_name = format!("{tmp_prefix}-{tag}.sock");
    let td = env::temp_dir().join(&short_name);
    if td.is_absolute() && td.as_os_str().len() <= 96 {
        return td;
    }
    Path::new("/tmp").join(short_name)
}

/// True if `s` contains any ASCII control byte (`< 0x20` or `0x7f`).
pub fn has_ctrl_byte(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Verify that the peer on a connected Unix stream socket runs as `uid` (fail-closed on unknown OS).
#[cfg(unix)]
pub fn unix_peer_uid_matches(fd: RawFd, uid: libc::uid_t) -> bool {
    #[cfg(target_os = "linux")]
    {
        use libc::*;
        let (mut c, mut l) = (ucred { pid: 0, uid: u32::MAX, gid: u32::MAX }, size_of::<ucred>() as _);
        unsafe { getsockopt(fd, SOL_SOCKET, SO_PEERCRED, (&mut c as *mut ucred).cast(), &mut l) == 0 && c.uid == uid }
    }
    #[cfg(target_os = "macos")]
    {
        let (mut u, mut g): (libc::uid_t, libc::gid_t) = (u32::MAX, u32::MAX);
        unsafe { libc::getpeereid(fd, &mut u, &mut g) == 0 && u == uid }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (fd, uid);
        false
    }
}

pub const EXT_SUPER_MAGIC: i64 = 0xEF53;
pub const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
pub const XFS_SUPER_MAGIC: i64 = 0x5846_5342;
pub const ZFS_SUPER_MAGIC: i64 = 0x2FC1_2FC1;
pub const TMPFS_MAGIC: i64 = 0x0102_1994;

/// Recover a mutex or rwlock guard even after a panic poisoned the lock.
pub fn unpoison<T>(res: LockResult<T>) -> T {
    res.unwrap_or_else(PoisonError::into_inner)
}

/// Map `ErrorKind::NotFound` to `Ok(None)`, preserving all other I/O errors (fail-closed).
pub fn opt_io<T>(res: IoResult<T>) -> IoResult<Option<T>> {
    match res {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// `symlink_metadata` returning `Ok(None)` when absent and propagating all other I/O errors.
pub fn lstat_opt(path: &Path) -> IoResult<Option<Metadata>> {
    opt_io(fs::symlink_metadata(path))
}

pub trait LstatExt {
    fn is_plain_dir(&self) -> bool;
    fn is_plain_file(&self) -> bool;
    fn lstat_exists(&self) -> bool;
}
impl LstatExt for Path {
    #[inline]
    fn is_plain_dir(&self) -> bool {
        self.symlink_metadata().is_ok_and(|m| m.is_dir())
    }
    #[inline]
    fn is_plain_file(&self) -> bool {
        self.symlink_metadata().is_ok_and(|m| m.is_file())
    }
    #[inline]
    fn lstat_exists(&self) -> bool {
        self.symlink_metadata().is_ok()
    }
}

#[cfg(any(windows, test))]
fn strip_win_verbatim_str(s: &str) -> Option<String> {
    let (out, tail) = if let Some(u) = s.strip_prefix(r"\\?\UNC\") {
        let (srv, rest) = u.split_once('\\')?;
        (u.len() < 246 && !srv.is_empty() && !rest.is_empty()).then(|| (format!(r"\\{u}"), u))?
    } else {
        let r = s.strip_prefix(r"\\?\")?;
        (r.len() < 248 && matches!(r.as_bytes(), [d, b':', b'\\', ..] if d.is_ascii_alphabetic()))
            .then(|| (r.to_owned(), &r[3..]))?
    };
    let ok = tail.split(['\\', '/']).all(|c| {
        let st = c.split('.').next().unwrap_or(c).to_ascii_uppercase();
        !c.ends_with(['.', ' '])
            && !matches!(
                st.as_bytes(),
                b"CON" | b"PRN" | b"AUX" | b"NUL" | [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
            )
    });
    ok.then_some(out)
}

/// Strip Windows verbatim prefixes when safe (`\\?\X:\...` or `\\?\UNC\server\share\...`,
/// `< 248` chars, no trailing dots/spaces or reserved DOS device names) so external tools
/// (`git.exe`, `cmd.exe`) accept canonicalized paths.
pub fn strip_win_verbatim(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    if let Some(stripped) = path.to_str().and_then(strip_win_verbatim_str) {
        return Cow::Owned(PathBuf::from(stripped));
    }
    Cow::Borrowed(path)
}

/// Open `path` without following symlinks (`O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` on Unix;
/// `FILE_FLAG_OPEN_REPARSE_POINT` plus `FILE_ATTRIBUTE_REPARSE_POINT` check on the opened handle on Windows),
/// optionally writable or requiring a directory (`O_DIRECTORY`).
pub fn open_nofollow(path: &Path, writable: bool, dir: bool) -> IoResult<File> {
    open_nofollow_with(path, writable, dir, false)
}

/// Open `path` without following symlinks with attribute-write access so `set_modified`
/// (`SetFileTime` on Windows, `futimens` on Unix) succeeds on regular files and directories.
pub fn open_nofollow_for_mtime(path: &Path, dir: bool) -> IoResult<File> {
    open_nofollow_with(path, false, dir, true)
}

fn open_nofollow_with(path: &Path, writable: bool, dir: bool, mtime: bool) -> IoResult<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    if writable {
        opts.write(true);
    }
    #[cfg(unix)]
    {
        let _ = mtime;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | if dir { libc::O_DIRECTORY } else { 0 });
        opts.open(path)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        const FILE_READ_ATTRIBUTES: u32 = 0x0080;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if mtime {
            opts.access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES);
        }
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | if dir { FILE_FLAG_BACKUP_SEMANTICS } else { 0 });
        let f = opts.open(path)?;
        let m = f.metadata()?;
        if (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || (dir && !m.is_dir()) {
            return Err(IoError::from(InvalidInput));
        }
        Ok(f)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (dir, mtime);
        let m = fs::symlink_metadata(path)?;
        if m.file_type().is_symlink() {
            return Err(IoError::from(InvalidInput));
        }
        opts.open(path)
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::unnecessary_cast)]
fn statfs_trusted_ctime(st: &statfs) -> bool {
    matches!(st.f_type as i64, EXT_SUPER_MAGIC | BTRFS_SUPER_MAGIC | XFS_SUPER_MAGIC | ZFS_SUPER_MAGIC)
}

#[cfg(target_os = "macos")]
fn statfs_fstype(st: &statfs) -> String {
    unsafe { CStr::from_ptr(st.f_fstypename.as_ptr()) }.to_string_lossy().to_ascii_lowercase()
}

#[cfg(target_os = "macos")]
fn statfs_trusted_ctime(st: &statfs) -> bool {
    matches!(statfs_fstype(st).as_str(), "apfs" | "hfs")
}

/// Where a stat was read: an open descriptor, or a path.
#[derive(Clone, Copy)]
pub enum StatAt<'a> {
    File(&'a File),
    Path(&'a Path),
}

/// Whether `ctime` on the filesystem of `at` stands for content across commands: the kernel driver
/// keeps durable keys across mounts and advances `ctime` on writes (including first-fault mapped
/// writes when no writable shared mapping stays open — guarded separately by
/// [`file_has_no_live_writer`]). Excludes FUSE, network mounts, overlayfs, and tmpfs.
///
/// Empirically verified on Linux 7.3.11 (`btrfs` vs `tmpfs` vs `overlayfs` vs `LayrFS`):
/// - On Linux `ext4`/`btrfs`/`XFS`/`ZFS`, `page_mkwrite` write-protects clean pages so read-then-write,
///   fault-around, `MAP_POPULATE`, and post-`msync`/`fsync` `MAP_SHARED` stores advance `ctime`.
/// - On Linux `tmpfs` (`mm/shmem.c`), there is no `page_mkwrite` and no writeback, so all four
///   read-then-write `MAP_SHARED` patterns modify file bytes without advancing `ctime` or `mtime`.
/// - Note on macOS: HFS+ updates timestamps lazily at page-out; APFS is closed-source.
/// - Note on Windows: `MapViewOfFile` timestamps are not guaranteed to advance -> always `false`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn statfs_of(at: StatAt<'_>) -> Option<statfs> {
    let mut st: statfs = unsafe { zeroed() };
    // SAFETY: open fd or NUL-terminated path, `st` is writable POD memory.
    let rc = match at {
        StatAt::File(file) => unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) },
        StatAt::Path(path) => {
            let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
            unsafe { libc::statfs(cpath.as_ptr(), &mut st) }
        }
    };
    (rc == 0).then_some(st)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn has_trusted_ctime(at: StatAt<'_>) -> bool {
    statfs_of(at).is_some_and(|st| statfs_trusted_ctime(&st))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn has_trusted_ctime(_at: StatAt<'_>) -> bool {
    false
}

pub fn path_has_trusted_ctime(path: &Path) -> bool {
    has_trusted_ctime(StatAt::Path(path))
}

/// Whether `file` currently has NO open write descriptors and NO live writable `MAP_SHARED`
/// mappings (even from a writer that already closed its file descriptor).
///
/// Why this is needed even on `btrfs`/`ext4`/`XFS`/`ZFS` (empirically reproduced on Linux 7.3.11):
/// if a process maps a file `MAP_SHARED | PROT_WRITE`, writes once (dirtying the page), and holds
/// the mapping open across a `layr status` scan, a second store into the already-dirty page does
/// NOT fault and does NOT advance `ctime` — leaving `stat_cache` stuck "clean" forever even after
/// the writer exits and calls `fsync`.
///
/// How this works without global signal handlers or root privileges:
/// - Linux `fcntl(F_SETLEASE, F_RDLCK)` atomically fails with `EAGAIN` whenever any open write fd
///   OR live writable `MAP_SHARED` mapping exists on the inode (dropping missed btrfs edits from
///   1000/2000 to 0/2000 in stress tests, at ~3 µs per stat-cache store and 0 µs on cache hits).
/// - We route any lease-break `SIGIO` strictly to this thread via `F_SETOWN_EX(F_OWNER_TID)` while
///   `SIGIO` is masked on this thread, immediately release `F_UNLCK`, and drain any raced `SIGIO`
///   with a zero-timeout `sigtimedwait` (treating a raced break as a live writer).
/// - When `allow_foreign_readonly` is true (e.g. `layr-cc` caching root-owned `/usr/include/*`
///   headers or `/usr/bin/clang`), `EACCES`/`EPERM` on a file owned by another UID with no
///   group/other write bits (`mode & 0o022 == 0`) is permitted; workspace `stat_cache` passes `false`.
#[cfg(target_os = "linux")]
pub fn file_has_no_live_writer(file: &File, allow_foreign_readonly: bool) -> bool {
    use libc::*;
    const F_SETOWN_EX: c_int = 15;
    const F_OWNER_TID: c_int = 0;
    #[repr(C)]
    struct FOwnerEx {
        kind: c_int,
        pid: pid_t,
    }
    let fd = file.as_raw_fd();
    // SAFETY: valid sigset_t operations on stack memory and valid open `fd`.
    unsafe {
        let (mut sigio, mut old_mask, mut pre_pending): (sigset_t, sigset_t, sigset_t) = zeroed();
        sigemptyset(&mut sigio);
        sigaddset(&mut sigio, SIGIO);
        if pthread_sigmask(SIG_BLOCK, &sigio, &mut old_mask) != 0 {
            return false;
        }
        let had_sigio = sigpending(&mut pre_pending) == 0 && sigismember(&pre_pending, SIGIO) == 1;
        let owner = FOwnerEx { kind: F_OWNER_TID, pid: syscall(SYS_gettid) as pid_t };
        let ok = if fcntl(fd, F_SETOWN_EX, &owner as *const FOwnerEx) == 0 && fcntl(fd, F_SETLEASE, F_RDLCK) == 0 {
            let unlocked = fcntl(fd, F_SETLEASE, F_UNLCK) == 0;
            // Fail closed if SIGIO was already pending (cannot distinguish a raced lease break) or
            // if unlock failed; otherwise retry EINTR and require explicit EAGAIN (no signal queued).
            let no_break = if had_sigio {
                false
            } else {
                loop {
                    let rc = sigtimedwait(&sigio, null_mut(), &timespec { tv_sec: 0, tv_nsec: 0 });
                    if rc == -1 {
                        let e = IoError::last_os_error().raw_os_error();
                        if e == Some(EINTR) {
                            continue;
                        }
                        break e == Some(EAGAIN);
                    }
                    break false;
                }
            };
            unlocked && no_break
        } else {
            // Permit root-owned read-only system files (`/usr/include/*`, `/usr/bin/clang`) only.
            matches!(IoError::last_os_error().raw_os_error(), Some(EACCES | EPERM))
                && allow_foreign_readonly
                && file.metadata().ok().is_some_and(|m| m.uid() == 0 && (m.mode() & 0o022) == 0)
        };
        let _ = pthread_sigmask(SIG_SETMASK, &old_mask, null_mut());
        ok
    }
}

#[cfg(not(target_os = "linux"))]
pub fn file_has_no_live_writer(_file: &File, _allow_foreign_readonly: bool) -> bool {
    true
}

/// Whether `dir`'s filesystem advances `ctime` on read-then-write `MAP_SHARED` stores within a
/// single command/run (used to gate `run --work` slots and manual `cache save` without disabling
/// working `overlayfs`-over-disk or `LayrFS` mounts).
///
/// Split from [`has_trusted_ctime`] because `overlayfs` and `LayrFS` do not keep cross-mount
/// durable `stat_cache` keys, yet DO advance `ctime` on every mapped write when backed by disk or
/// FUSE `FOPEN_DIRECT_IO` — whereas `tmpfs` (and `overlayfs` with a `tmpfs` upperdir) silently
/// drop `ctime` updates after a prior read fault.
///
/// Empirically verified on Linux 7.3.11:
/// - Fast path: `ext4`/`btrfs`/`XFS`/`ZFS` -> `true`; `tmpfs` (`TMPFS_MAGIC`) -> `false`.
/// - Other writable Linux filesystems (`overlayfs`, `FUSE`, etc.): runs a once-per-`st_dev` cached
///   **read-first** `MAP_SHARED` probe (a write-first probe would falsely pass `tmpfs` because
///   `mm/memory.c:fault_dirty_shared_page` updates `ctime` on the initial write fault!).
#[cfg(target_os = "linux")]
pub fn dir_tracks_mapped_writes(dir: &Path) -> bool {
    let Ok(meta) = fs::metadata(dir) else { return false };
    if !meta.is_dir() {
        return false;
    }
    let Some(st) = statfs_of(StatAt::Path(dir)) else { return false };
    if statfs_trusted_ctime(&st) {
        return true;
    }
    #[allow(clippy::unnecessary_cast)]
    if st.f_type as i64 == TMPFS_MAGIC {
        return false;
    }
    static CACHE: OnceLock<Mutex<HashMap<u64, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&cached) = unpoison(cache.lock()).get(&meta.dev()) {
        return cached;
    }
    let probe_dir = {
        let dot_git = dir.join(".git");
        if fs::metadata(&dot_git).ok().is_some_and(|m| m.is_dir() && m.dev() == meta.dev()) { dot_git } else { dir.to_path_buf() }
    };
    match probe_read_first_mmap_ctime(&probe_dir) {
        Some(tracked) => {
            unpoison(cache.lock()).insert(meta.dev(), tracked);
            tracked
        }
        None => false,
    }
}

#[cfg(target_os = "linux")]
fn probe_read_first_mmap_ctime(dir: &Path) -> Option<bool> {
    use libc::{MAP_FAILED, MAP_SHARED, PROT_READ, PROT_WRITE, mmap, munmap};
    use std::ptr::{read_volatile, write_volatile};
    let tag = format!("{}.{:016x}", process::id(), rand::random::<u64>());
    let (path, marker) = (dir.join(format!(".layr-mmap-probe.{tag}")), dir.join(format!(".layr-mmap-tick.{tag}")));
    let res = (|| -> Option<bool> {
        let mut o = OpenOptions::new();
        o.create_new(true).read(true).write(true);
        let mut f = o.open(&path).ok()?;
        f.write_all(b"a").ok()?;
        // Flush so the initial page is clean before mapping (disk FSes only fault on clean pages).
        fsync_file(&f).ok()?;
        let before = FileStatKey::of(&f.metadata().ok()?);
        // Advance the filesystem clock strictly past `before` using a separate marker file so
        // `path`'s own `ctime` is untouched prior to the mapped store.
        let _ = o.open(&marker).ok()?;
        advance_clock_marker(&marker)?;
        // SAFETY: `f` is a 1-byte writable regular file; mapping is unmapped before `f` closes.
        let ptr = unsafe { mmap(null_mut(), 1, PROT_READ | PROT_WRITE, MAP_SHARED, f.as_raw_fd(), 0) };
        if ptr == MAP_FAILED {
            return Some(false);
        }
        unsafe {
            // Read fault FIRST: exposes filesystems lacking `page_mkwrite` (e.g. tmpfs / tmpfs-backed overlayfs).
            let v = read_volatile(ptr.cast::<u8>());
            write_volatile(ptr.cast::<u8>(), v.wrapping_add(1));
            munmap(ptr, 1);
        }
        let after = FileStatKey::of(&f.metadata().ok()?);
        Some((after.ctime_secs, after.ctime_nanos) > (before.ctime_secs, before.ctime_nanos))
    })();
    let _ = (fs::remove_file(&path), fs::remove_file(&marker));
    res
}

#[cfg(target_os = "macos")]
pub fn dir_tracks_mapped_writes(dir: &Path) -> bool {
    statfs_of(StatAt::Path(dir)).is_some_and(|st| matches!(statfs_fstype(&st).as_str(), "apfs" | "hfs" | "layrfs"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn dir_tracks_mapped_writes(_dir: &Path) -> bool {
    false
}

fn touch_atime_marker(file: &File) -> Option<FileStatKey> {
    for _ in 0..2 {
        let meta = file.metadata().ok()?;
        // On macOS APFS, `futimens` with only `atime` (`mtime = UTIME_OMIT`) leaves `ctime`
        // unchanged; `fchmod` with the current mode advances `ctime` without touching `mtime`.
        #[cfg(target_os = "macos")]
        file.set_permissions(meta.permissions()).ok()?;
        #[cfg(not(target_os = "macos"))]
        file.set_times(fs::FileTimes::new().set_accessed(meta.accessed().ok()?)).ok()?;
    }
    let marker = FileStatKey::of(&file.metadata().ok()?);
    (marker.ctime_secs > 0).then_some(marker)
}

/// A reading of the file clock on `file`'s filesystem: setting the object's access time to itself
/// advances its `ctime` to the clock. Touched twice to defeat Linux multigrain timestamps. `None`
/// when the filesystem does not keep durable `ctime`, or the object cannot be touched.
pub fn ctime_marker(file: &File) -> Option<FileStatKey> {
    if !has_trusted_ctime(StatAt::File(file)) {
        return None;
    }
    touch_atime_marker(file)
}

fn clock_stamp(file: &File) -> Option<(i64, u32)> {
    let m = touch_atime_marker(file)?;
    u32::try_from(m.ctime_nanos).ok().filter(|&ns| ns < 1_000_000_000).map(|ns| (m.ctime_secs, ns))
}

/// A reading of the `ctime` clock on `path`'s filesystem (works on any writable POSIX filesystem
/// including ext4, btrfs, apfs, tmpfs, overlayfs, and LayrFS).
pub fn fs_clock_marker(path: &Path) -> Option<(i64, u32)> {
    clock_stamp(&File::open(path).ok()?)
}

/// Poll `read` (up to 50 ms at 1 ms steps) until the monotonic clock strictly advances past `start`.
pub fn poll_clock_advance<T: Ord>(start: T, mut read: impl FnMut() -> Option<T>) -> Option<T> {
    for _ in 0..50 {
        let cur = read()?;
        if cur > start {
            return Some(cur);
        }
        thread::sleep(Duration::from_millis(1));
    }
    None
}

/// Wait until the filesystem `ctime` clock on `path` strictly advances past its current tick
/// (zero sleep on multigrain kernels; 1–4 ms on coarse-jiffy kernels) so earlier writes are
/// strictly older than the returned marker. Returns `None` if the clock did not advance.
pub fn advance_clock_marker(path: &Path) -> Option<(i64, u32)> {
    let file = File::open(path).ok()?;
    poll_clock_advance(clock_stamp(&file)?, || clock_stamp(&file))
}

/// Whether the running Linux kernel version is at least `(min_major, min_minor)`.
#[cfg(target_os = "linux")]
pub fn linux_kernel_at_least(min_major: u32, min_minor: u32) -> bool {
    let mut uts: libc::utsname = unsafe { zeroed() };
    // SAFETY: `uts` is valid writable memory.
    if unsafe { libc::uname(&mut uts) } != 0 {
        return false;
    }
    // SAFETY: `uts.release` is NUL-terminated by `uname(2)`.
    let rel = unsafe { CStr::from_ptr(uts.release.as_ptr()) }.to_string_lossy();
    let mut parts = rel.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse::<u32>().ok());
    matches!((parts.next(), parts.next()), (Some(maj), Some(min)) if (maj, min) >= (min_major, min_minor))
}

/// Set the `mtime` of `file` and check the filesystem kept exactly that time. A later output time
/// can hide an input edit from a build tool, and an earlier one can reorder outputs built within
/// one second (Ninja `restat`), so a filesystem with coarser times fails the restore.
pub fn set_mtime(file: &File, time: SystemTime) -> IoResult<()> {
    file.set_modified(time)?;
    if file.metadata()?.modified()? != time {
        return Err(IoError::other("the filesystem did not keep the exact modification time"));
    }
    Ok(())
}

/// Set the `mtime` of the symlink `path` itself, never of its target. With `exact`, check the
/// filesystem kept exactly that time.
pub fn set_link_mtime(path: &Path, time: SystemTime) -> IoResult<()> {
    set_link_mtime_inner(path, time, true)
}

pub(crate) fn set_link_mtime_inner(path: &Path, mtime: SystemTime, exact: bool) -> IoResult<()> {
    #[cfg(unix)]
    {
        use libc::*;
        let (secs, nsec) = time_parts(mtime);
        let cpath = CString::new(path.as_os_str().as_bytes())?;
        let times = [timespec { tv_sec: 0, tv_nsec: UTIME_OMIT }, timespec { tv_sec: secs as time_t, tv_nsec: nsec as c_long }];
        // SAFETY: the path is NUL-terminated and `times` holds two initialized values.
        if unsafe { utimensat(AT_FDCWD, cpath.as_ptr(), times.as_ptr(), AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(IoError::last_os_error());
        }
        if exact && path.symlink_metadata()?.modified()? != mtime {
            return Err(IoError::other("the filesystem did not keep the exact link time"));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mtime, exact);
        Err(IoError::new(ErrorKind::Unsupported, "set_link_mtime unsupported on Windows"))
    }
}

/// `(secs, nsec)` of `time` since the Unix epoch, signed like `timespec`: before 1970 the seconds
/// are negative and the nanoseconds still count forward.
pub fn time_parts(time: SystemTime) -> (i64, u32) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let secs = -(d.as_secs() as i64);
            if d.subsec_nanos() == 0 { (secs, 0) } else { (secs - 1, 1_000_000_000 - d.subsec_nanos()) }
        }
    }
}

/// The stat fields that change on every write to a file, including an in-place rewrite that
/// puts the old `mtime` back: the kernel still advances `ctime`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStatKey {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    #[serde(default)]
    pub ctime_secs: i64,
    #[serde(default)]
    pub ctime_nanos: i64,
}

impl FileStatKey {
    pub fn of(meta: &Metadata) -> Self {
        let (mtime_secs, mtime_nanos) = meta.modified().map_or((0, 0), time_parts);
        #[cfg(unix)]
        let (dev, ino, ctime_secs, ctime_nanos) = (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec());
        #[cfg(not(unix))]
        let (dev, ino, ctime_secs, ctime_nanos) = (0, 0, 0, 0);
        Self { dev, ino, size: meta.len(), mtime_secs, mtime_nanos, ctime_secs, ctime_nanos }
    }

    /// Whether this key of the open `file`, read no earlier than `now` (a clock read before the
    /// stat), can stand for the file's content: an unchanged key then means unchanged content.
    /// That needs a filesystem whose kernel keeps `ctime` across commands, a key outside the
    /// racy window ([`Self::settled`]) and no active writer/writable shared mapping
    /// ([`file_has_no_live_writer`]).
    pub fn trusted(&self, file: &File, now: i64) -> bool {
        self.settled(now) && has_trusted_ctime(StatAt::File(file)) && file_has_no_live_writer(file, true)
    }

    /// Both times are outside the one-second racy window before `now`, so a later write in the
    /// same clock tick cannot keep the key.
    pub fn settled(&self, now: i64) -> bool {
        self.mtime_secs > 0
            && self.mtime_secs.saturating_add(1) < now
            && self.ctime_secs > 0
            && self.ctime_secs.saturating_add(1) < now
    }

    /// Whether this key, read after `marker` was taken on the same filesystem, can stand for the
    /// file's content: its `ctime` is strictly older than the marker, so any later write changes it.
    pub fn before(&self, marker: &FileStatKey) -> bool {
        self.dev == marker.dev
            && self.ctime_secs > 0
            && (self.ctime_secs, self.ctime_nanos) < (marker.ctime_secs, marker.ctime_nanos)
    }
}

/// Prefix-cached `O_NOFOLLOW` directory cursor for sorted relative paths: eliminates redundant
/// per-file ancestor `statx` syscalls while pinning each parent directory inode against symlink swaps.
#[cfg(unix)]
pub struct DirCursor {
    root: File,
    stack: Vec<(OsString, File)>,
}

#[cfg(unix)]
impl DirCursor {
    pub fn open(root: &Path) -> Option<Self> {
        open_nofollow(root, false, true).ok().map(|root| Self { root, stack: vec![] })
    }

    /// Open `name` in the deepest open directory.
    fn open_child(&self, name: &OsStr, kind: c_int) -> Option<File> {
        use libc::*;
        let parent = self.stack.last().map_or(&self.root, |(_, f)| f);
        let c = CString::new(name.as_bytes()).ok()?;
        // SAFETY: `parent` is open and `c` is NUL-terminated; a non-negative result is a new descriptor.
        let fd = unsafe { openat(parent.as_raw_fd(), c.as_ptr(), O_RDONLY | O_NOFOLLOW | O_CLOEXEC | kind) };
        (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) })
    }

    pub fn open_file(&mut self, rel: &str) -> Option<File> {
        let mut comps = vec![];
        for c in Path::new(rel).components() {
            match c {
                Component::Normal(s) => comps.push(s),
                _ => return None,
            }
        }
        let name = comps.pop()?;
        let common = self.stack.iter().zip(comps.iter()).take_while(|((a, _), b)| a.as_os_str() == **b).count();
        self.stack.truncate(common);
        for comp in &comps[common..] {
            let dir = self.open_child(comp, libc::O_DIRECTORY)?;
            self.stack.push((comp.to_os_string(), dir));
        }
        self.open_child(name, libc::O_NONBLOCK)
    }
}

/// Iterate parent directory prefixes of a slash-separated relative path (`"a/b/c"` -> `"a/b"`, `"a"`).
pub fn path_ancestors(p: &str) -> impl Iterator<Item = &str> {
    iter::successors(p.rsplit_once('/').map(|(d, _)| d), |d| d.rsplit_once('/').map(|(x, _)| x))
}

/// Decode raw bytes as UTF-8, replacing invalid sequences with U+FFFD.
pub fn lossy(b: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(b)
}

/// Convert a path or `OsStr` into an owned UTF-8 `String`, replacing invalid bytes with U+FFFD.
pub fn path_lossy(p: impl AsRef<OsStr>) -> String {
    p.as_ref().to_string_lossy().into_owned()
}

/// Create the parent directory of `path` (if non-empty) recursively.
pub fn ensure_parent_dir(path: &Path) -> IoResult<()> {
    if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(p)?;
    }
    Ok(())
}

/// Milliseconds elapsed since `t0`.
pub fn elapsed_ms(t0: Instant) -> u64 {
    t0.elapsed().as_millis() as u64
}

/// Current Unix timestamp in nanoseconds (0 if clock is before epoch).
pub fn now_unix_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()
}

/// Atomically write `bytes` to `path` via a short, destination-length-independent sibling temp
/// file (`create_new` + random nonce + `rename`), retrying on rare `AlreadyExists` collisions.
pub fn write_file_atomic(path: &Path, bytes: &[u8], tag: &str, mode: Option<u32>, sync: bool) -> Result<()> {
    const MAX_TEMP_ATTEMPTS: usize = 8;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("create parent dir {}", parent.display()))?;
    let pid = process::id();
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    if let Some(m) = mode {
        opts.mode(m);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut attempt = 0;
    let (tmp, mut file) = loop {
        attempt += 1;
        let cand = parent.join(format!(".layr-{tag}.tmp.{pid}.{:016x}", rand::random::<u64>()));
        match opts.open(&cand) {
            Ok(f) => break (cand, f),
            Err(e) if e.kind() == AlreadyExists && attempt < MAX_TEMP_ATTEMPTS => continue,
            Err(e) => return Err(e).with_context(|| format!("create temp {}", cand.display())),
        }
    };
    let res = file.write_all(bytes).and_then(|()| if sync { fsync_file(&file) } else { Ok(()) });
    drop(file);
    if let Err(e) = res.and_then(|()| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {} via {}", path.display(), tmp.display()));
    }
    Ok(())
}

/// Normalize a strictly workspace-relative path into forward-slash form.
/// When `allow_parent_pop` is true, `.` is skipped and `..` pops a normal component
/// (returning `None` if it escapes above root). When false, only normal UTF-8 components
/// are permitted. Always rejects root/prefix components, NUL bytes, and empty results.
pub fn normalize_rel_path(path: &Path, allow_parent_pop: bool) -> Option<String> {
    let mut parts = vec![];
    for comp in path.components() {
        match comp {
            Component::Normal(s) => {
                let st = s.to_str()?;
                if st.is_empty() || st.contains('\0') {
                    return None;
                }
                parts.push(st);
            }
            Component::CurDir if allow_parent_pop => {}
            Component::ParentDir if allow_parent_pop => {
                parts.pop()?;
            }
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode_with(s: &str, plus_as_space: bool) -> String {
    let (bytes, mut out, mut i) = (s.as_bytes(), Vec::with_capacity(s.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'+' && plus_as_space {
            out.push(b' ');
            i += 1;
            continue;
        }
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
            && let Ok(hex) = str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    lossy(&out).into_owned()
}

fn parse_query_with(query: &str, form: bool) -> BTreeMap<String, String> {
    query
        .split('&')
        .filter_map(|p| if form { (!p.is_empty()).then(|| p.split_once('=').unwrap_or((p, ""))) } else { p.split_once('=') })
        .map(|(k, v)| (percent_decode_with(k, form), percent_decode_with(v, form)))
        .collect()
}

/// Create a filesystem symlink `link -> target` across Unix and Windows.
pub fn create_symlink(target: &Path, link: &Path) -> IoResult<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        let probe =
            if target.is_absolute() { target.to_path_buf() } else { link.parent().unwrap_or(Path::new(".")).join(target) };
        if probe.is_dir() {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(IoError::new(Unsupported, "symlinks unsupported on this OS"))
    }
}

pub fn parse_query(query: &str) -> BTreeMap<String, String> {
    parse_query_with(query, false)
}

pub fn parse_query_form(query: &str) -> BTreeMap<String, String> {
    parse_query_with(query, true)
}

/// Blocking HTTP/1.1 JSON request/response exchange over any local `Read + Write` stream.
/// When `verify_content_length` is true, requires a matching `Content-Length` header.
pub fn http1_exchange<S: Read + Write>(
    stream: &mut S,
    method: &str,
    path_and_query: &str,
    auth_bearer: Option<&str>,
    payload: &[u8],
    verify_content_length: bool,
) -> IoResult<(u16, Vec<u8>)> {
    let auth = auth_bearer.map_or_default(|t| format!("Authorization: Bearer {t}\r\n"));
    let mut head = format!(
        "{method} {path_and_query} HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    ).into_bytes();
    // A small payload goes out in the same write as the head, so it never waits for a second TCP segment.
    let rest = if payload.len() <= 64 * 1024 {
        head.extend_from_slice(payload);
        &[][..]
    } else {
        payload
    };
    // A server may answer and close before it reads the body, like the node daemon's draining 503.
    // Its answer stays readable and carries the reason; the write error stands only without one.
    let sent = match stream.write_all(&head).and_then(|()| stream.write_all(rest)).and_then(|()| stream.flush()) {
        Err(e) if !matches!(e.kind(), BrokenPipe | ConnectionReset | NotConnected) => {
            return Err(e);
        }
        sent => sent,
    };
    let mut raw = vec![];
    // Closing with an unread body also resets the read. The answer then counts if `Content-Length` shows it is whole.
    let read = stream.read_to_end(&mut raw);
    let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        sent.and(read)?;
        return Err(IoError::new(InvalidData, "malformed HTTP response"));
    };
    let hdr = lossy(&raw[..pos]);
    let code: u16 = hdr
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| IoError::new(InvalidData, "missing HTTP status code"))?;
    let body = &raw[pos + 4..];
    let declared_len: Option<usize> = hdr.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
    });
    if verify_content_length || read.is_err() || declared_len.is_some() {
        let expected = declared_len.ok_or_else(|| IoError::new(InvalidData, "missing Content-Length"))?;
        if body.len() != expected {
            read?;
            return Err(IoError::new(UnexpectedEof, "truncated HTTP body"));
        }
    }
    Ok((code, body.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that answers from the headers and closes without reading the body breaks the
    /// client's body write; the client still returns the server's answer.
    #[cfg(unix)]
    #[test]
    fn http1_exchange_returns_an_answer_sent_before_the_body_was_read() {
        use std::{
            io::{Read, Write},
            os::unix::net::UnixStream,
        };
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                server.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let body = br#"{"error":"node daemon is draining"}"#;
            write!(server, "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
                .unwrap();
            server.write_all(body).unwrap();
        });
        // Larger than any socket buffer, so the write is still running when the server closes.
        let payload = vec![b'x'; 16 << 20];
        let (code, body) = http1_exchange(&mut client, "POST", "/v1/mount", None, &payload, true).unwrap();
        server.join().unwrap();
        assert_eq!((code, body.as_slice()), (503, br#"{"error":"node daemon is draining"}"#.as_slice()));
    }

    /// macOS Unix sockets can report ENOTCONN (`ErrorKind::NotConnected`) when the peer closes
    /// mid-write; `http1_exchange` must still read the response already buffered in the socket.
    #[test]
    fn http1_exchange_returns_an_answer_after_not_connected_write() {
        struct EarlyCloseStream {
            response: std::io::Cursor<Vec<u8>>,
        }
        impl std::io::Read for EarlyCloseStream {
            fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
                self.response.read(buf)
            }
        }
        impl std::io::Write for EarlyCloseStream {
            fn write(&mut self, _buf: &[u8]) -> IoResult<usize> {
                Err(IoError::new(std::io::ErrorKind::NotConnected, "Socket is not connected"))
            }
            fn flush(&mut self) -> IoResult<()> {
                Ok(())
            }
        }
        let body = br#"{"error":"node daemon is draining"}"#;
        let resp = format!("HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let mut raw = resp.into_bytes();
        raw.extend_from_slice(body);
        let mut s = EarlyCloseStream { response: std::io::Cursor::new(raw) };
        let (code, got) = http1_exchange(&mut s, "POST", "/v1/mount", None, b"{}", true).unwrap();
        assert_eq!((code, got.as_slice()), (503, body.as_slice()));

        // Without response headers, NotConnected must still be returned as an error.
        let mut empty = EarlyCloseStream { response: std::io::Cursor::new(Vec::new()) };
        let err = http1_exchange(&mut empty, "POST", "/v1/mount", None, b"{}", true).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotConnected);
    }

    /// A server that closes with unread request bytes resets the client's read after the answer.
    #[test]
    fn http1_exchange_accepts_only_a_whole_answer_before_a_read_reset() {
        struct ResetStream(std::io::Cursor<&'static [u8]>);
        impl std::io::Read for ResetStream {
            fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
                match self.0.read(buf)? {
                    0 => Err(std::io::ErrorKind::ConnectionReset.into()),
                    n => Ok(n),
                }
            }
        }
        impl std::io::Write for ResetStream {
            fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> IoResult<()> {
                Ok(())
            }
        }
        let exchange =
            |raw, verify| http1_exchange(&mut ResetStream(std::io::Cursor::new(raw)), "POST", "/x", None, b"{}", verify);
        for verify in [true, false] {
            assert_eq!(exchange(b"HTTP/1.1 503 Busy\r\nContent-Length: 2\r\n\r\nok", verify).unwrap(), (503, b"ok".to_vec()));
            for partial in [&b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nok"[..], b"HTTP/1.1 200 OK\r\nContent-Le"] {
                assert_eq!(exchange(partial, verify).unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
            }
        }
    }

    /// A key stands for content only once it is settled, and only where the kernel keeps `ctime`.
    #[test]
    fn a_stat_key_is_trusted_only_settled_on_a_ctime_filesystem() {
        let now = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        let settled = |key: FileStatKey| FileStatKey { mtime_secs: now - 10, ctime_secs: now - 10, ..key };
        let file = std::env::temp_dir().join(format!("stat-trust-{}", std::process::id()));
        std::fs::write(&file, b"x").unwrap();
        let open = File::open(&file).unwrap();
        let fresh = FileStatKey::of(&open.metadata().unwrap());
        assert!(!fresh.trusted(&open, now), "a key from this second can miss a write in the same tick");
        assert_eq!(settled(fresh).trusted(&open, now), path_has_trusted_ctime(&file));
        std::fs::remove_file(&file).unwrap();
        // procfs, like FUSE and network mounts, does not keep `ctime` for content writes.
        if let Ok(proc) = File::open("/proc/self/stat") {
            assert!(!settled(FileStatKey::of(&proc.metadata().unwrap())).trusted(&proc, now));
        }
    }

    /// A key read after a marker stands for its content only when its `ctime` is strictly older
    /// than the marker's, at nanosecond precision, on the marker's device.
    #[test]
    fn a_key_stands_for_its_content_only_strictly_before_the_marker() {
        let key = |dev, mtime_secs, ctime_secs, ctime_nanos| FileStatKey {
            dev,
            ino: 1,
            size: 1,
            mtime_secs,
            mtime_nanos: 0,
            ctime_secs,
            ctime_nanos,
        };
        let marker = key(7, 100, 100, 500);
        assert!(key(7, 100, 100, 499).before(&marker), "an output written just before");
        assert!(!key(7, 100, 100, 500).before(&marker), "an equal tick can hide a later write");
        assert!(!key(7, 100, 100, 501).before(&marker), "a fresh output");
        assert!(key(7, 1, 99, 0).before(&marker), "a backdated mtime with an older ctime");
        assert!(!key(7, 1, 100, 600).before(&marker), "a backdated mtime written after the marker");
        assert!(!key(7, 100, 0, 0).before(&marker), "no ctime");
        assert!(!key(8, 100, 50, 0).before(&marker), "another device");
    }

    #[cfg(unix)]
    #[test]
    fn a_marker_is_newer_than_every_earlier_write() {
        let dir = std::env::temp_dir().join(format!("ctime-marker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f");
        for _ in 0..100 {
            std::fs::write(&file, b"x").unwrap();
            let Some(marker) = ctime_marker(&File::open(&dir).unwrap()) else { break };
            // A coarse clock can give both the same tick, which `before` rejects.
            let earlier = FileStatKey::of(&std::fs::metadata(&file).unwrap());
            assert!(
                earlier.before(&marker) || (earlier.ctime_secs, earlier.ctime_nanos) == (marker.ctime_secs, marker.ctime_nanos)
            );
            std::fs::write(&file, b"y").unwrap();
            assert!(!FileStatKey::of(&std::fs::metadata(&file).unwrap()).before(&marker));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn percent_query_and_http1_exchange_roundtrip() {
        assert_eq!(percent_encode("a+b c~ü"), "a%2Bb%20c~%C3%BC");
        assert_eq!(percent_decode_with("a+b%2B%20%+1%ZZ", false), "a+b+ %+1%ZZ");
        let q = parse_query("k=a+b&k&p=c%2Bd");
        assert_eq!(q.get("k").map(String::as_str), Some("a+b"));
        assert_eq!(q.get("p").map(String::as_str), Some("c+d"));
        let qf = parse_query_form("a=x+y&b=x%2By&c=v&c");
        assert_eq!(qf.get("a").map(String::as_str), Some("x y"));
        assert_eq!(qf.get("b").map(String::as_str), Some("x+y"));
        assert_eq!(qf.get("c").map(String::as_str), Some(""));

        struct MockStream {
            written: Vec<u8>,
            resp: std::io::Cursor<Vec<u8>>,
        }
        impl std::io::Read for MockStream {
            fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
                self.resp.read(buf)
            }
        }
        impl std::io::Write for MockStream {
            fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
                self.written.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> IoResult<()> {
                Ok(())
            }
        }
        let mut s = MockStream {
            written: Vec::new(),
            resp: std::io::Cursor::new(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()),
        };
        let (code, body) = http1_exchange(&mut s, "POST", "/x", Some("tok"), b"{}", true).unwrap();
        assert_eq!((code, body), (200, b"ok".to_vec()));
        assert!(String::from_utf8_lossy(&s.written).contains("Authorization: Bearer tok\r\n"));
        let mut bad = MockStream {
            written: Vec::new(),
            resp: std::io::Cursor::new(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nok".to_vec()),
        };
        assert!(http1_exchange(&mut bad, "GET", "/x", None, b"", true).is_err());
        let mut eof = MockStream { written: Vec::new(), resp: std::io::Cursor::new(b"HTTP/1.1 200 OK\r\n\r\nok".to_vec()) };
        assert!(http1_exchange(&mut eof, "GET", "/x", None, b"", true).is_err());
        let mut eof2 = MockStream { written: Vec::new(), resp: std::io::Cursor::new(b"HTTP/1.1 200 OK\r\n\r\nok".to_vec()) };
        assert_eq!(http1_exchange(&mut eof2, "GET", "/x", None, b"", false).unwrap(), (200, b"ok".to_vec()));
    }

    #[test]
    fn write_file_atomic_handles_long_names_modes_and_cleans_up_on_rename_error() {
        let dir = std::env::temp_dir().join(format!("layr-fsutil-atomic-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        // Near-NAME_MAX (250-byte) ASCII destination must succeed because temp names are short.
        let long_path = dir.join("a".repeat(250));
        write_file_atomic(&long_path, b"payload", "cost", Some(0o600), true).unwrap();
        assert_eq!(std::fs::read(&long_path).unwrap(), b"payload");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&long_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode & 0o077, 0, "group/other bits must be cleared for mode 0600");
        }
        // Renaming onto an existing directory fails and must clean up the temp file.
        let blocked = dir.join("is-a-dir");
        std::fs::create_dir_all(&blocked).unwrap();
        assert!(write_file_atomic(&blocked, b"fail", "cost", None, false).is_err());
        let leftovers: Vec<_> =
            std::fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains(".tmp.")).collect();
        assert!(leftovers.is_empty(), "stray temp files left after failed rename: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opt_io_and_lstat_opt_distinguish_not_found_from_other_errors() {
        use std::io::{Error, ErrorKind};
        assert_eq!(opt_io(Ok::<_, Error>(7)).unwrap(), Some(7));
        assert_eq!(opt_io::<i32>(Err(Error::new(ErrorKind::NotFound, "missing"))).unwrap(), None);
        for kind in [ErrorKind::PermissionDenied, ErrorKind::NotADirectory] {
            let err = opt_io::<i32>(Err(Error::new(kind, "io"))).unwrap_err();
            assert_eq!(err.kind(), kind);
        }
        let dir = std::env::temp_dir().join(format!("layr-fsutil-lstat-{}", rand::random::<u64>()));
        let _guard = std::mem::DropGuard::new(dir.clone(), |p| _ = std::fs::remove_dir_all(p));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f");
        std::fs::write(&file, b"ok").unwrap();
        assert!(lstat_opt(&file).unwrap().is_some_and(|m| m.is_file()));
        assert!(lstat_opt(&dir.join("absent")).unwrap().is_none());
        #[cfg(unix)]
        {
            let dangling = dir.join("dangling");
            std::os::unix::fs::symlink(dir.join("missing"), &dangling).unwrap();
            assert!(lstat_opt(&dangling).unwrap().is_some_and(|m| m.file_type().is_symlink()));
        }
    }

    #[test]
    fn open_nofollow_for_mtime_updates_file_and_dir_times() {
        let dir = std::env::temp_dir().join(format!("layr-fsutil-mtime-{}", rand::random::<u64>()));
        let sub = dir.join("sub");
        let file = sub.join("f.txt");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(&file, b"ok").unwrap();
        let target = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let f = open_nofollow_for_mtime(&file, false).unwrap();
        f.set_modified(target).unwrap();
        assert_eq!(f.metadata().unwrap().modified().unwrap(), target);
        let d = open_nofollow_for_mtime(&sub, true).unwrap();
        d.set_modified(target).unwrap();
        assert_eq!(d.metadata().unwrap().modified().unwrap(), target);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_win_verbatim_guards_drive_unc_and_reserved_names() {
        for (input, expected) in [
            (r"\\?\C:\work\repo", Some(r"C:\work\repo")),
            (r"\\?\c:\", Some(r"c:\")),
            (r"\\?\UNC\srv\share\repo", Some(r"\\srv\share\repo")),
            (r"\\?\C:\dir\com0.txt", Some(r"C:\dir\com0.txt")),
            (r"\\?\C:\dir\null.txt", Some(r"C:\dir\null.txt")),
            (r"\\?\C:\dir\console", Some(r"C:\dir\console")),
        ] {
            assert_eq!(strip_win_verbatim_str(input).as_deref(), expected, "input={input}");
        }
        let long_drive = format!(r"\\?\C:\{}", "a".repeat(245));
        let long_unc = format!(r"\\?\UNC\srv\share\{}", "a".repeat(236));
        for input in [
            r"\\?\C:",
            r"\\?\C:rel",
            r"\\?\1:\foo",
            r"\\?\UNC\srv",
            r"\\?\UNC\srv\",
            r"\\?\Volume{abc}\x",
            r"\\?\C:\dir\nul",
            r"\\?\C:\dir\NUL.txt",
            r"\\?\C:\dir\Con",
            r"\\?\C:\dir\prn.dat",
            r"\\?\C:\dir\aux",
            r"\\?\C:\dir\com1",
            r"\\?\C:\dir\LPT9.log",
            r"\\?\C:\dir\trail.",
            r"\\?\C:\dir\space ",
            r"\\?\C:\dir\..\x",
            long_drive.as_str(),
            long_unc.as_str(),
        ] {
            assert_eq!(strip_win_verbatim_str(input), None, "expected None for {input}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lease_writer_check_and_read_first_mmap_probe_match_kernel_semantics() {
        let dir = std::env::temp_dir().join(format!("layr-fsutil-lease-{}", rand::random::<u64>()));
        let _guard = std::mem::DropGuard::new(dir.clone(), |p| _ = std::fs::remove_dir_all(p));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mapped.bin");
        std::fs::write(&file, b"AAAA").unwrap();

        let ro = File::open(&file).unwrap();
        assert!(file_has_no_live_writer(&ro, false));

        // Live writable MAP_SHARED mapping denies F_SETLEASE even after the writer fd closes.
        let rw = OpenOptions::new().read(true).write(true).open(&file).unwrap();
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), 4, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, rw.as_raw_fd(), 0)
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        drop(rw);
        assert!(!file_has_no_live_writer(&ro, false), "live writable MAP_SHARED must deny F_SETLEASE");
        unsafe { libc::munmap(ptr, 4) };
        assert!(file_has_no_live_writer(&ro, false), "after munmap, F_SETLEASE must succeed");

        if let Ok(sys) = File::open("/etc/hosts")
            && sys.metadata().is_ok_and(|m| m.uid() != unsafe { libc::geteuid() } && (m.mode() & 0o022) == 0)
        {
            assert!(!file_has_no_live_writer(&sys, false));
            assert!(file_has_no_live_writer(&sys, true));
        }

        if path_has_trusted_ctime(&dir) {
            assert!(dir_tracks_mapped_writes(&dir));
            assert_eq!(probe_read_first_mmap_ctime(&dir), Some(true));
        } else {
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            let cpath = CString::new(dir.as_os_str().as_bytes()).unwrap();
            #[allow(clippy::unnecessary_cast)]
            if unsafe { libc::statfs(cpath.as_ptr(), &mut st) } == 0 && st.f_type as i64 == TMPFS_MAGIC {
                assert!(!dir_tracks_mapped_writes(&dir));
                assert_eq!(probe_read_first_mmap_ctime(&dir), Some(false));
            }
        }
    }
}
