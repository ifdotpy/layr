//! Single source of truth for local filesystem magic constants and `ctime` trust probes.

use std::fs::File;
use std::path::Path;

pub const EXT_SUPER_MAGIC: i64 = 0xEF53;
pub const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
pub const XFS_SUPER_MAGIC: i64 = 0x5846_5342;
pub const TMPFS_MAGIC: i64 = 0x0102_1994;
pub const ZFS_SUPER_MAGIC: i64 = 0x2FC1_2FC1;

#[cfg(target_os = "linux")]
fn is_trusted_statfs(st: &libc::statfs) -> bool {
    matches!(
        st.f_type as i64,
        EXT_SUPER_MAGIC | BTRFS_SUPER_MAGIC | XFS_SUPER_MAGIC | TMPFS_MAGIC | ZFS_SUPER_MAGIC
    )
}

#[cfg(target_os = "macos")]
fn is_trusted_statfs(st: &libc::statfs) -> bool {
    let name = unsafe { std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()) }
        .to_string_lossy()
        .to_ascii_lowercase();
    matches!(name.as_str(), "apfs" | "hfs")
}

/// Return true if `file` lives on a local filesystem whose kernel driver monotonically
/// updates `ctime` on content writes and `utimensat` (explicitly excluding FUSE and network FS).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn file_has_trusted_ctime(file: &File) -> bool {
    use std::os::unix::io::AsRawFd;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `st` is valid writable POD memory and `file` holds a live open fd.
    (unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } == 0) && is_trusted_statfs(&st)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn file_has_trusted_ctime(_file: &File) -> bool {
    false
}

/// Path-based variant of `file_has_trusted_ctime`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn path_has_trusted_ctime(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `cpath` is NUL-terminated and `st` is valid writable POD memory.
    (unsafe { libc::statfs(cpath.as_ptr(), &mut st) } == 0) && is_trusted_statfs(&st)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn path_has_trusted_ctime(_path: &Path) -> bool {
    false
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
