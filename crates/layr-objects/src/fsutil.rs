//! Single source of truth for local filesystem magic constants and `ctime` trust probes.

use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const EXT_SUPER_MAGIC: i64 = 0xEF53;
pub const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
pub const XFS_SUPER_MAGIC: i64 = 0x5846_5342;
pub const ZFS_SUPER_MAGIC: i64 = 0x2FC1_2FC1;
pub const OVERLAYFS_SUPER_MAGIC: i64 = 0x794C_7630;
pub const FUSE_SUPER_MAGIC: i64 = 0x6573_5546;

/// How long the `ctime` of a filesystem's files can stand for their content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CtimeScope {
    /// Only while one mount stays mounted. overlayfs gives a written file the upper layer's
    /// `ctime`, but another mount can take its device number and show other lower files under
    /// the same keys. This also needs immutable lower layers and an upper layer whose driver
    /// keeps `ctime` for mapped writes (not tmpfs).
    Mount,
    /// Across commands: the kernel driver advances `ctime` on every write, mapped writes included.
    Durable,
}

/// Who keeps `ctime` on a filesystem: its kernel driver, or a LayrFS server (FUSE3 on Linux,
/// FSKit `layrfs2` on macOS) that only its host can vouch for.
enum Clock {
    Kernel(CtimeScope),
    Layrfs,
}

#[cfg(target_os = "linux")]
fn statfs_clock(st: &libc::statfs) -> Option<Clock> {
    match st.f_type as i64 {
        EXT_SUPER_MAGIC | BTRFS_SUPER_MAGIC | XFS_SUPER_MAGIC | ZFS_SUPER_MAGIC => Some(Clock::Kernel(CtimeScope::Durable)),
        OVERLAYFS_SUPER_MAGIC => Some(Clock::Kernel(CtimeScope::Mount)),
        FUSE_SUPER_MAGIC => Some(Clock::Layrfs),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn statfs_clock(st: &libc::statfs) -> Option<Clock> {
    let name = unsafe { std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()) }
        .to_string_lossy()
        .to_ascii_lowercase();
    match name.as_str() {
        "apfs" | "hfs" => Some(Clock::Kernel(CtimeScope::Durable)),
        "layrfs2" => Some(Clock::Layrfs),
        _ => None,
    }
}

type LayrfsResolver = Box<dyn Fn(u64) -> bool + Send + Sync>;
static LAYRFS_RESOLVER: OnceLock<LayrfsResolver> = OnceLock::new();
static LAYRFS_TRUST: Mutex<BTreeMap<u64, bool>> = Mutex::new(BTreeMap::new());

/// Install, once per process, the check whether the LayrFS mount with a device keeps a real
/// per-inode `ctime`: its live host must report it for the line it serves at that device. Without
/// it, or when it says no (an older host, a foreign FUSE mount), such files are always hashed.
pub fn set_layrfs_resolver(resolver: impl Fn(u64) -> bool + Send + Sync + 'static) {
    let _ = LAYRFS_RESOLVER.set(Box::new(resolver));
}

/// Drop every remembered answer, so the next file on a LayrFS device asks its host again. Call
/// it when a mount comes or goes, and per request in a long-lived process that serves others.
pub fn forget_layrfs_trust() {
    LAYRFS_TRUST.lock().unwrap().clear();
}

fn layrfs_trusted(dev: u64) -> bool {
    if let Some(&known) = LAYRFS_TRUST.lock().unwrap().get(&dev) { return known; }
    let trusted = LAYRFS_RESOLVER.get().is_some_and(|resolve| resolve(dev));
    LAYRFS_TRUST.lock().unwrap().insert(dev, trusted);
    trusted
}

/// Where a stat was read: an open descriptor, or a path.
#[derive(Clone, Copy)]
pub enum StatAt<'a> {
    File(&'a File),
    Path(&'a Path),
}

/// How long `ctime` on the filesystem of `at` stands for content. `None`: nothing keeps it for
/// every content write (network filesystems, foreign or older FUSE servers, and tmpfs, whose
/// mapped writes keep both times). A LayrFS mount counts only as its host reports it (see
/// [`set_layrfs_resolver`]). A descriptor is asked directly, so the answer is about the opened
/// object.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn ctime_scope(at: StatAt<'_>) -> Option<CtimeScope> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::AsRawFd;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor is open, the path is NUL-terminated and `st` is writable POD memory.
    let rc = match at {
        StatAt::File(file) => unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) },
        StatAt::Path(path) => {
            let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
            unsafe { libc::statfs(cpath.as_ptr(), &mut st) }
        }
    };
    match (rc == 0).then(|| statfs_clock(&st)).flatten()? {
        Clock::Kernel(scope) => Some(scope),
        Clock::Layrfs => {
            let meta = match at { StatAt::File(file) => file.metadata(), StatAt::Path(path) => std::fs::metadata(path) };
            layrfs_trusted(meta.ok()?.dev()).then_some(CtimeScope::Durable)
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn ctime_scope(_at: StatAt<'_>) -> Option<CtimeScope> {
    None
}

/// Whether `ctime` on the filesystem of `at` stands for content across commands.
pub fn has_trusted_ctime(at: StatAt<'_>) -> bool {
    ctime_scope(at) == Some(CtimeScope::Durable)
}

pub fn path_has_trusted_ctime(path: &Path) -> bool {
    has_trusted_ctime(StatAt::Path(path))
}

/// A reading of the file clock on `file`'s filesystem: setting the object's access time to itself
/// advances its `ctime` to the clock. Every later write on that filesystem gets a `ctime` at or
/// after it. The object is touched twice: a kernel with multigrain timestamps gives the first
/// touch the time of the latest write to any file, and the second one, after the first was read,
/// a strictly newer time. With a coarse clock, writes in the same tick keep the marker's time.
/// On overlayfs the touch copies the object up, so the marker reads the upper layer's clock,
/// which later writes use. `None` when the filesystem does not keep `ctime` for `scope`, or the
/// object cannot be touched.
pub fn ctime_marker(file: &File, scope: CtimeScope) -> Option<FileStatKey> {
    if ctime_scope(StatAt::File(file)) < Some(scope) { return None; }
    for _ in 0..2 {
        let accessed = file.metadata().ok()?.accessed().ok()?;
        file.set_times(std::fs::FileTimes::new().set_accessed(accessed)).ok()?;
    }
    let marker = FileStatKey::of(&file.metadata().ok()?);
    (marker.ctime_secs > 0).then_some(marker)
}

/// Set the `mtime` of `file` and check the filesystem kept no later time: a later output time
/// can hide an input edit from a build tool. A coarser filesystem rounds down, which is safe.
pub fn set_mtime(file: &File, time: SystemTime) -> std::io::Result<()> {
    file.set_modified(time)?;
    if file.metadata()?.modified()? > time {
        return Err(std::io::Error::other("the filesystem did not keep the modification time"));
    }
    Ok(())
}

/// The stat fields that change on every write to a file, including an in-place rewrite that
/// puts the old `mtime` back: the kernel still advances `ctime`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStatKey {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub ctime_secs: i64,
    pub ctime_nanos: i64,
}

impl FileStatKey {
    pub fn of(meta: &Metadata) -> Self {
        let (mtime_secs, mtime_nanos) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos()));
        // Without `ctime` the key is never trusted.
        #[cfg(unix)]
        let (dev, ino, ctime_secs, ctime_nanos) = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
        };
        #[cfg(not(unix))]
        let (dev, ino, ctime_secs, ctime_nanos) = (0, 0, 0, 0);
        Self { dev, ino, size: meta.len(), mtime_secs, mtime_nanos, ctime_secs, ctime_nanos }
    }

    /// Whether this key of the open `file`, read no earlier than `now` (a clock read before the
    /// stat), can stand for the file's content: an unchanged key then means unchanged content.
    /// That needs a filesystem whose kernel keeps `ctime` across commands, a key outside the
    /// racy window ([`Self::settled`]) and a quiescent producer: bytes changed through a writable
    /// shared mapping keep both times.
    pub fn trusted(&self, file: &File, now: i64) -> bool {
        self.settled(now) && has_trusted_ctime(StatAt::File(file))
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
        self.dev == marker.dev && self.ctime_secs > 0 && (self.ctime_secs, self.ctime_nanos) < (marker.ctime_secs, marker.ctime_nanos)
    }
}

/// Normalize a strictly workspace-relative path into forward-slash form.
/// When `allow_parent_pop` is true, `.` is skipped and `..` pops a normal component
/// (returning `None` if it escapes above root). When false, only normal UTF-8 components
/// are permitted. Always rejects root/prefix components, NUL bytes, and empty results.
pub fn normalize_rel_path(path: &Path, allow_parent_pop: bool) -> Option<String> {
    use std::path::Component;
    let mut parts = Vec::new();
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let key = |dev, mtime_secs, ctime_secs, ctime_nanos| FileStatKey { dev, ino: 1, size: 1, mtime_secs, mtime_nanos: 0, ctime_secs, ctime_nanos };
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
            let Some(marker) = ctime_marker(&File::open(&dir).unwrap(), CtimeScope::Durable) else { break };
            // A coarse clock can give both the same tick, which `before` rejects.
            let earlier = FileStatKey::of(&std::fs::metadata(&file).unwrap());
            assert!(earlier.before(&marker) || (earlier.ctime_secs, earlier.ctime_nanos) == (marker.ctime_secs, marker.ctime_nanos));
            std::fs::write(&file, b"y").unwrap();
            assert!(!FileStatKey::of(&std::fs::metadata(&file).unwrap()).before(&marker));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
