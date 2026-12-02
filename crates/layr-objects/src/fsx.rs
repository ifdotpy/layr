//! File system helpers without unsafe code: extended attributes and clones through `rustix`.

use anyhow::Result;
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Reuse initialized file-read scratch, lending at most 1 MiB and retaining earlier bytes.
/// Even an empty file needs a one-byte read buffer so a read can detect growth.
pub fn file_buffer(buf: &mut Vec<u8>, file_len: u64) -> &mut [u8] {
    let size = file_len.clamp(1, 1 << 20) as usize;
    if buf.len() < size {
        // Avoid geometric capacity growth beyond the cap, and only zero new bytes.
        buf.reserve_exact(size - buf.len());
        buf.resize(size, 0);
    }
    &mut buf[..size]
}

/// Storage semantics supplied by the filesystem reader, independent of the object format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Ordinary,
    /// An empty boundary entry whose times do not belong to persistent filesystem metadata.
    SubvolumePlaceholder,
}

impl EntryKind {
    pub(crate) fn time(self, meta: &std::fs::Metadata) -> Option<i64> {
        match self {
            Self::Ordinary => Some(crate::times::ns_of(meta)),
            Self::SubvolumePlaceholder => None,
        }
    }
}

pub use layr_object_format::tree::keep_xattr;

fn read_buffer(mut read: impl FnMut(&mut [u8]) -> rustix::io::Result<usize>) -> io::Result<Vec<u8>> {
    let mut size = 256;
    loop {
        let mut buf = vec![0u8; size];
        match read(&mut buf) {
            Ok(n) => {
                buf.truncate(n);
                return Ok(buf);
            }
            Err(rustix::io::Errno::RANGE) if size < 1 << 26 => size *= 4,
            Err(e) => return Err(e.into()),
        }
    }
}

fn unsupported(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(code) if code == rustix::io::Errno::NOTSUP.raw_os_error()
        || code == rustix::io::Errno::OPNOTSUPP.raw_os_error())
}

fn missing_attribute() -> rustix::io::Errno {
    #[cfg(target_os = "macos")]
    return rustix::io::Errno::NOATTR;
    #[cfg(not(target_os = "macos"))]
    rustix::io::Errno::NODATA
}

/// The kept extended attributes of `path` (not followed if it is a link), sorted by name.
pub fn xattrs(path: &Path) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let names = match read_buffer(|buf| rustix::fs::llistxattr(path, buf)) {
        Ok(names) => names,
        Err(e) if unsupported(&e) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    for name in names.split(|b| *b == 0) {
        if matches!(name, b"system.posix_acl_access" | b"system.posix_acl_default" | b"security.capability") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{} has {}: the object format cannot preserve it", path.display(), String::from_utf8_lossy(name)),
            ));
        }
    }
    let mut out = Vec::new();
    for name in names.split(|b| *b == 0).filter(|n| !n.is_empty() && keep_xattr(n)) {
        let cname = CString::new(name)?;
        match read_buffer(|buf| rustix::fs::lgetxattr(path, cname.as_c_str(), buf)) {
            Ok(value) => out.push((name.to_vec(), value)),
            // Removed between the list and the read.
            Err(e) if e.raw_os_error() == Some(missing_attribute().raw_os_error()) => {}
            Err(e) => return Err(e),
        }
    }
    out.sort();
    Ok(out)
}

/// Remove every extended attribute of the file `path` (a store copy of a file must not carry the
/// attributes of the one source it was cloned from). The file gets the owner write bit.
pub fn clear_xattrs(path: &Path) -> io::Result<()> {
    let names = match read_buffer(|buf| rustix::fs::llistxattr(path, buf)) {
        Ok(names) => names,
        Err(e) if unsupported(&e) => return Ok(()),
        Err(e) => return Err(e),
    };
    if !names.split(|b| *b == 0).any(|n| !n.is_empty() && keep_xattr(n)) {
        return Ok(());
    }
    // macOS removes no attribute of a read-only file, even for its owner.
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::symlink_metadata(path)?.permissions().mode();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode((mode & 0o7777) | 0o200))?;
    // Only the attributes that a tree keeps: a security label (SELinux) belongs to the file system,
    // and removing it is refused.
    for name in names.split(|b| *b == 0).filter(|n| !n.is_empty() && keep_xattr(n)) {
        let cname = CString::new(name)?;
        match rustix::fs::lremovexattr(path, cname.as_c_str()) {
            Ok(()) => {}
            Err(e) if e == missing_attribute() => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub fn set_xattrs(path: &Path, attrs: &[(Vec<u8>, Vec<u8>)]) -> Result<()> {
    for (name, value) in attrs {
        let cname = CString::new(name.clone())?;
        rustix::fs::lsetxattr(path, cname.as_c_str(), value, rustix::fs::XattrFlags::empty()).map_err(|e| {
            anyhow::anyhow!("cannot set extended attribute {} on {}: {e}", String::from_utf8_lossy(name), path.display())
        })?;
    }
    Ok(())
}

pub fn os(bytes: &[u8]) -> &OsStr {
    OsStr::from_bytes(bytes)
}

/// Why the file system made a byte copy where a clone was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback {
    /// The file system cannot clone (ext4, tmpfs, an old kernel).
    Unsupported,
    /// The source is on another file system.
    CrossDevice,
}

/// How `clone_or_copy_from` made its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Made {
    Clone,
    Copy(Fallback),
}

/// The capability errors of a clone; any other error is a real failure.
fn fallback(e: rustix::io::Errno) -> Option<Fallback> {
    use rustix::io::Errno;
    if e == Errno::XDEV {
        return Some(Fallback::CrossDevice);
    }
    #[cfg(target_os = "linux")]
    let unsupported = [Errno::NOTSUP, Errno::OPNOTSUPP, Errno::INVAL, Errno::NOTTY];
    #[cfg(not(target_os = "linux"))]
    let unsupported = [Errno::NOTSUP];
    unsupported.contains(&e).then_some(Fallback::Unsupported)
}

/// Make `dst` (absent) a clone of the open file `source` (`clonefile` on APFS, a reflink on btrfs and XFS), or a
/// byte copy where the file system cannot clone it. Another clone error is returned, and `dst` is gone. The source
/// was opened by the caller, so the step that makes `dst` needs no right to the source's folder.
pub fn clone_or_copy_from(source: &File, dst: &Path) -> io::Result<Made> {
    use std::io::{Seek, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(target_os = "macos")]
    let reason = match rustix::fs::fclonefileat(source, rustix::fs::CWD, dst, rustix::fs::CloneFlags::NOOWNERCOPY) {
        Ok(()) => return Ok(Made::Clone),
        Err(e) => fallback(e).ok_or(e)?,
    };
    let mut target = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dst)?;
    #[cfg(target_os = "linux")]
    let reason = match rustix::fs::ioctl_ficlone(&target, source) {
        Ok(()) => return Ok(Made::Clone),
        Err(e) => match fallback(e) {
            Some(reason) => reason,
            None => {
                drop(target);
                std::fs::remove_file(dst)?;
                return Err(e.into());
            }
        },
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let reason = Fallback::Unsupported;
    let mut from = source;
    from.seek(SeekFrom::Start(0))?;
    io::copy(&mut from, &mut target)?;
    Ok(Made::Copy(reason))
}

#[cfg(test)]
mod clone_tests {
    use super::*;

    #[test]
    fn only_capability_errors_make_a_copy() {
        use rustix::io::Errno;
        assert_eq!(fallback(Errno::XDEV), Some(Fallback::CrossDevice));
        assert_eq!(fallback(Errno::NOTSUP), Some(Fallback::Unsupported));
        for hard in [Errno::IO, Errno::NOSPC, Errno::ACCESS, Errno::BADF] {
            assert_eq!(fallback(hard), None, "{hard:?} is a failure");
        }
    }

    /// A source on another file system (tmpfs) is copied, and says so.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_source_on_another_file_system_is_a_copy() -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let shm = Path::new("/dev/shm");
        let dir = crate::testutil::scratch("cross-device");
        let source = shm.join(format!("layr-objects-cross-{}", std::process::id()));
        let here = std::fs::metadata(&*dir)?.dev();
        let other = std::fs::metadata(shm).is_ok_and(|m| m.dev() != here);
        if !other || std::fs::write(&source, b"bytes on tmpfs").is_err() {
            return Ok(());
        }
        let made = clone_or_copy_from(&File::open(&source)?, &dir.join("copy"));
        std::fs::remove_file(&source)?;
        assert_eq!(made?, Made::Copy(Fallback::CrossDevice));
        assert_eq!(std::fs::read(dir.join("copy"))?, b"bytes on tmpfs");
        Ok(())
    }
}

#[cfg(test)]
mod buffer_tests {
    use super::file_buffer;

    #[test]
    fn file_buffer_reuses_initialized_storage_and_caps_growth() {
        let mut buf = Vec::new();
        assert_eq!(buf.capacity(), 0);
        assert_eq!(file_buffer(&mut buf, 0), &[0]);
        file_buffer(&mut buf, 700_000).fill(37);
        let bytes = file_buffer(&mut buf, u64::MAX);
        assert_eq!(bytes.len(), 1 << 20);
        assert!(bytes[..700_000].iter().all(|&b| b == 37));
        assert!(bytes[700_000..].iter().all(|&b| b == 0));
        let ptr = bytes.as_ptr();
        for len in [4096, 0, 1 << 20] {
            assert_eq!(file_buffer(&mut buf, len).as_ptr(), ptr);
        }
        assert_eq!(buf.capacity(), 1 << 20);
    }
}
