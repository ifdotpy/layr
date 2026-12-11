//! Thin OS reflink acceleration helper (`clonefile` on macOS, `FICLONE` on Linux,
//! graceful copy fallback). Host filesystems are NEVER a storage format (ADR-0002).

use anyhow::{Context, Result};
use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Clone a single file using OS copy-on-write reflink when available, falling back to copy.
/// Preserves permissions and modification time (`mtime`) across all platforms/filesystems.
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
        unsafe extern "C" {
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
                    if let Ok(mtime) = meta.modified() {
                        let _ = d.set_modified(mtime);
                    }
                }
                return Ok(());
            }
            drop(d);
            let _ = fs::remove_file(dst);
        }
    }

    let src_meta = fs::metadata(src).ok();
    fs::copy(src, dst).with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;
    if let Some(meta) = src_meta {
        if let Ok(mtime) = meta.modified() {
            if let Ok(f) = fs::OpenOptions::new().write(true).open(dst) {
                let _ = f.set_modified(mtime);
            }
        }
    }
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
        unsafe extern "C" {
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
    let mut files: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut dirs_to_chmod: Vec<(PathBuf, fs::Permissions)> = Vec::new();
    collect_dir_copy_plan(src, dst, &mut files, &mut dirs_to_chmod)?;
    files
        .par_iter()
        .try_for_each(|(sp, dp)| reflink_file(sp, dp))?;
    #[cfg(unix)]
    for (dp, perms) in dirs_to_chmod {
        let _ = fs::set_permissions(&dp, fs::Permissions::from_mode(perms.mode()));
    }
    Ok(())
}

fn collect_dir_copy_plan(
    src: &Path,
    dst: &Path,
    files: &mut Vec<(PathBuf, PathBuf)>,
    dirs_to_chmod: &mut Vec<(PathBuf, fs::Permissions)>,
) -> Result<()> {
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
            collect_dir_copy_plan(&sp, &dp, files, dirs_to_chmod)?;
        } else if ft.is_file() {
            files.push((sp, dp));
        }
    }
    dirs_to_chmod.push((dst.to_path_buf(), src_meta.permissions()));
    Ok(())
}
