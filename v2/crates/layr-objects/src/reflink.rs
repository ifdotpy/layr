//! Thin OS reflink acceleration helper (`clonefile` on macOS, `FICLONE` on Linux,
//! graceful copy fallback). Host filesystems are NEVER a storage format (ADR-0002).

use anyhow::{Context, Result};
use std::fs;
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Clone a single file using OS copy-on-write reflink when available, falling back to copy.
pub fn reflink_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if dst.exists() || dst.symlink_metadata().is_ok() {
        let _ = fs::remove_file(dst);
    }

    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        extern "C" {
            fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
        }
        if let (Ok(csrc), Ok(cdst)) = (
            CString::new(src.as_os_str().as_bytes()),
            CString::new(dst.as_os_str().as_bytes()),
        ) {
            // SAFETY: null-terminated C paths, flags=0.
            let rc = unsafe { clonefile(csrc.as_ptr(), cdst.as_ptr(), 0) };
            if rc == 0 {
                return Ok(());
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        const FICLONE: libc::c_ulong = 0x4004_9409;
        if let (Ok(s), Ok(d)) = (fs::File::open(src), fs::File::create(dst)) {
            // SAFETY: FICLONE ioctl takes source fd by value.
            let rc = unsafe { libc::ioctl(d.as_raw_fd(), FICLONE as _, s.as_raw_fd()) };
            if rc == 0 {
                if let Ok(meta) = s.metadata() {
                    let _ = fs::set_permissions(dst, meta.permissions());
                }
                return Ok(());
            }
            drop(d);
            let _ = fs::remove_file(dst);
        }
    }

    fs::copy(src, dst).with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;
    Ok(())
}

/// Clone a whole directory tree using OS reflink when possible (macOS `clonefile` supports
/// whole directories atomically; Linux clones files with `FICLONE`).
pub fn reflink_dir(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if dst.symlink_metadata().is_ok() {
        if dst.is_dir() && !dst.symlink_metadata()?.file_type().is_symlink() {
            fs::remove_dir_all(dst)?;
        } else {
            fs::remove_file(dst)?;
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        extern "C" {
            fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
        }
        if let (Ok(csrc), Ok(cdst)) = (
            CString::new(src.as_os_str().as_bytes()),
            CString::new(dst.as_os_str().as_bytes()),
        ) {
            // SAFETY: null-terminated C paths; APFS clonefile clones whole directory trees CoW.
            let rc = unsafe { clonefile(csrc.as_ptr(), cdst.as_ptr(), 0) };
            if rc == 0 {
                return Ok(());
            }
        }
    }

    copy_dir_recursive(src, dst)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    let src_meta = fs::symlink_metadata(src)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            let target = fs::read_link(&sp)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &dp)?;
        } else if ft.is_dir() {
            copy_dir_recursive(&sp, &dp)?;
        } else if ft.is_file() {
            reflink_file(&sp, &dp)?;
        }
    }
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(src_meta.permissions().mode()));
    }
    Ok(())
}
