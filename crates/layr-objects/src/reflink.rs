//! Thin OS reflink acceleration helper (`clonefile` on macOS, `FICLONE` on Linux,
//! graceful copy fallback). Host filesystems are NEVER a storage format (ADR-0002).

use crate::{
    cost::{Cost, add, inc},
    fsutil,
};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::{
    fs::{self, File, create_dir, create_dir_all, metadata, read_dir, remove_dir_all, remove_file, set_permissions},
    io::{self, ErrorKind},
    path::{Component, Path, PathBuf, absolute},
    time::SystemTime,
};

#[cfg(target_os = "macos")]
fn try_clonefile(src: &Path, dst: &Path) -> io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let (Ok(csrc), Ok(cdst)) = (CString::new(src.as_os_str().as_bytes()), CString::new(dst.as_os_str().as_bytes())) else {
        return Ok(false);
    };
    // SAFETY: null-terminated C paths, flags=0.
    if unsafe { libc::clonefile(csrc.as_ptr(), cdst.as_ptr(), 0) } == 0 { Ok(true) } else { Err(io::Error::last_os_error()) }
}

/// Probe whether `dir`'s filesystem supports instant copy-on-write reflinks (`FICLONE` on Linux,
/// `clonefile` on macOS) without mutating any `Cost` counters.
pub fn supports_reflink(dir: &Path) -> bool {
    let pid = std::process::id();
    let (src, dst) = (dir.join(format!(".layr-cow-src-{pid}")), dir.join(format!(".layr-cow-dst-{pid}")));
    let ok = fs::write(&src, b"probe").is_ok() && {
        #[cfg(target_os = "macos")]
        {
            matches!(try_clonefile(&src, &dst), Ok(true))
        }
        #[cfg(target_os = "linux")]
        {
            File::open(&src).ok().zip(File::create(&dst).ok()).and_then(|(s, d)| try_ficlone_fd(&s, &d).ok()).unwrap_or(false)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            false
        }
    };
    let _ = (remove_file(&src), remove_file(&dst));
    ok
}

/// Clone a single file using OS copy-on-write reflink when available, falling back to copy.
/// Preserves permissions and best-effort modification time (`mtime`) across all platforms/filesystems.
pub fn reflink_file(src: &Path, dst: &Path) -> Result<()> {
    reflink_file_mode(src, dst, false)
}

/// Clone a single file and verify the filesystem kept the exact `mtime` (for mtime build caches).
pub fn reflink_file_exact(src: &Path, dst: &Path) -> Result<()> {
    reflink_file_mode(src, dst, true)
}

fn apply_file_mtime(file: &File, dst: &Path, time: SystemTime, exact: bool) -> Result<()> {
    if exact {
        fsutil::set_mtime(file, time).with_context(|| format!("set mtime of {}", dst.display()))
    } else {
        let _ = file.set_modified(time);
        Ok(())
    }
}

/// Clone extents from open `src` fd into open `dst` fd via Linux `FICLONE`.
/// Returns `Ok(true)` on success, or `Ok(false)` when unsupported on this filesystem.
pub fn try_ficlone_fd(src: &File, dst: &File) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        use libc::*;
        use std::os::unix::io::AsRawFd;
        const FICLONE: c_ulong = 0x4004_9409;
        // SAFETY: FICLONE ioctl takes source fd by value on two open regular-file descriptors.
        if unsafe { ioctl(dst.as_raw_fd(), FICLONE as _, src.as_raw_fd()) } == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(EOPNOTSUPP | EXDEV | EINVAL | ENOSYS | EROFS | EPERM | EACCES | ETXTBSY)) {
            return Ok(false);
        }
        Err(err)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (src, dst);
        Ok(false)
    }
}

fn reflink_file_mode(src: &Path, dst: &Path, exact: bool) -> Result<()> {
    if let Some(parent) = dst.parent() {
        create_dir_all(parent)?;
    }
    if dst.exists() || dst.symlink_metadata().is_ok() {
        let _ = remove_file(dst);
    }

    #[cfg(target_os = "macos")]
    if matches!(try_clonefile(src, dst), Ok(true)) {
        inc(Cost::ReflinkFiles);
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    if let (Ok(s), Ok(d)) = (File::open(src), File::create(dst)) {
        if matches!(try_ficlone_fd(&s, &d), Ok(true)) {
            let meta = s.metadata()?;
            apply_file_mtime(&d, dst, meta.modified()?, exact)?;
            let _ = set_permissions(dst, meta.permissions());
            inc(Cost::ReflinkFiles);
            return Ok(());
        }
        drop(d);
        let _ = remove_file(dst);
    }

    let src_meta = metadata(src)?;
    let copied = fs::copy(src, dst).with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;
    inc(Cost::CopyFallbackFiles);
    add(Cost::CopyFallbackBytes, copied);
    let f = File::open(dst).or_else(|_| fs::OpenOptions::new().write(true).open(dst))?;
    apply_file_mtime(&f, dst, src_meta.modified()?, exact)
}

/// Clone a whole directory tree using OS reflink when possible (macOS `clonefile` supports
/// whole directories atomically; Linux clones files with `FICLONE`). Files keep their times;
/// directories and links keep theirs when `keep_times`, which a build tool comparing them needs.
pub fn reflink_dir(src: &Path, dst: &Path, keep_times: bool) -> Result<()> {
    reflink_dir_inner(src, dst, true, keep_times)
}

/// Clone a whole directory tree into a fresh destination with all its times, refusing to
/// overwrite if `dst` exists.
pub fn reflink_dir_no_replace(src: &Path, dst: &Path) -> Result<()> {
    reflink_dir_inner(src, dst, false, true)
}

fn reflink_dir_inner(src: &Path, dst: &Path, replace_existing: bool, keep_times: bool) -> Result<()> {
    if let Some(parent) = dst.parent() {
        create_dir_all(parent)?;
    }
    if dst.symlink_metadata().is_ok() {
        if !replace_existing {
            bail!("destination '{}' already exists", dst.display());
        }
        if dst.is_dir() && !dst.symlink_metadata()?.file_type().is_symlink() {
            remove_dir_all(dst)?;
        } else {
            remove_file(dst)?;
        }
    }

    #[cfg(target_os = "macos")]
    match try_clonefile(src, dst) {
        Ok(true) => {
            if keep_times && let Err(err) = restore_cloned_dir_times(src, dst) {
                remove_dir_tree_best_effort(dst);
                return Err(err);
            }
            inc(Cost::ReflinkDirs);
            return Ok(());
        }
        Err(e) if !replace_existing && e.raw_os_error() == Some(libc::EEXIST) => {
            bail!("destination '{}' already exists", dst.display());
        }
        _ => {}
    }

    create_tree(dst, || CopyPlan { keep_times, exact_times: keep_times, ..Default::default() }.copy(src, dst))
}

/// APFS `clonefile` keeps file and symlink times, but populating cloned child
/// entries advances every non-empty directory's mtime to `now`. Restore exact
/// directory mtimes deepest-first from `src` onto `dst`.
#[cfg(target_os = "macos")]
fn restore_cloned_dir_times(src: &Path, dst: &Path) -> Result<()> {
    fn walk(src: &Path, dst: &Path, dirs: &mut Vec<(PathBuf, SystemTime)>) -> Result<()> {
        for entry in read_dir(src)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                let sp = entry.path();
                let dp = dst.join(entry.file_name());
                walk(&sp, &dp, dirs)?;
                dirs.push((dp, entry.metadata()?.modified()?));
            }
        }
        Ok(())
    }
    let mut dirs = vec![];
    walk(src, dst, &mut dirs)?;
    dirs.push((dst.to_path_buf(), metadata(src)?.modified()?));
    for (dir, time) in dirs {
        let f = fsutil::open_nofollow(&dir, false, true).with_context(|| format!("open cloned dir {}", dir.display()))?;
        if !f.metadata()?.is_dir() {
            bail!("expected cloned directory at {}", dir.display());
        }
        apply_file_mtime(&f, &dir, time, true)?;
    }
    Ok(())
}

pub fn make_tree_removable(root: &Path) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(m) = fs::symlink_metadata(&d) else { continue };
        if m.file_type().is_symlink() {
            continue;
        }
        #[cfg(unix)]
        if m.is_dir() {
            use std::os::unix::fs::PermissionsExt;
            let mode = m.permissions().mode();
            if mode & 0o700 != 0o700
                && let Ok(f) = fsutil::open_nofollow(&d, false, true)
            {
                let _ = f.set_permissions(fs::Permissions::from_mode(mode | 0o700));
            }
            if let Ok(rd) = read_dir(&d) {
                stack.extend(rd.flatten().map(|e| e.path()));
            }
        }
        #[cfg(not(unix))]
        {
            let mut perms = m.permissions();
            if perms.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = set_permissions(&d, perms);
            }
            if m.is_dir()
                && let Ok(rd) = read_dir(&d)
            {
                stack.extend(rd.flatten().map(|e| e.path()));
            }
        }
    }
}

fn remove_dir_tree_best_effort(dst: &Path) {
    if remove_dir_all(dst).is_ok() {
        return;
    }
    make_tree_removable(dst);
    let _ = remove_dir_all(dst);
}

fn create_tree<T>(dst: &Path, fill: impl FnOnce() -> Result<T>) -> Result<T> {
    create_dir(dst)?;
    let result = fill();
    if result.is_err() {
        remove_dir_tree_best_effort(dst);
    }
    result
}

/// A fork must substitute managed targets during the walk, before any child
/// link can expose a writable parent cache. Ordinary copies retain clonefile.
pub fn reflink_workspace(src: &Path, dst: &Path, caches: &Path, workspace: Option<(&Path, &Path)>) -> Result<()> {
    reflink_workspace_with_links(src, dst, caches, workspace).map(drop)
}

/// Return the source links replaced by isolated cache copies, relative to the workspace root.
pub fn reflink_workspace_with_links(
    src: &Path,
    dst: &Path,
    caches: &Path,
    workspace: Option<(&Path, &Path)>,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    create_tree(dst, || populate_workspace(src, dst, caches, workspace, false))
}

/// Fill an empty directory already reserved by the caller.
pub fn populate_workspace(
    src: &Path,
    dst: &Path,
    caches: &Path,
    workspace: Option<(&Path, &Path)>,
    skip_git: bool,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let src = absolute(src)?;
    let dst = absolute(dst)?;
    let caches = absolute(caches)?;
    let canonical = caches.parent().context("missing project directory")?.canonicalize()?.join("caches");
    if caches.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
        bail!("unsafe project cache root {}", caches.display());
    }
    let mut plan = CopyPlan {
        skip_git,
        caches: Some((caches, canonical)),
        keep_times: true,
        exact_times: false,
        skip_root_mtime: true,
        ..Default::default()
    };
    if let Some((from, to)) = workspace {
        plan.roots.push(CopyRoot::new(from, to)?);
    }
    plan.roots.push(CopyRoot::new(&src, &dst)?);
    plan.copy(&src, &dst)?;
    Ok(plan.links)
}

#[derive(Default)]
struct CopyPlan {
    files: Vec<(PathBuf, PathBuf)>,
    /// Destination directories, children first, with their source metadata.
    dirs: Vec<(PathBuf, fs::Metadata)>,
    caches: Option<(PathBuf, PathBuf)>,
    // Source and destination of the workspace, then each enclosing cache.
    roots: Vec<CopyRoot>,
    links: Vec<(PathBuf, PathBuf)>,
    /// Give directories and plain links their source times.
    keep_times: bool,
    /// Fail when the filesystem does not retain exact nanosecond times (for mtime build caches).
    exact_times: bool,
    /// Do not lower the caller-reserved workspace root's mtime (preserves APFS birth time).
    skip_root_mtime: bool,
    skip_git: bool,
}

/// Resolve trusted roots once. Link targets may use either spelling, but
/// must never be canonicalized through untrusted links inside the cache.
struct CopyRoot {
    raw: PathBuf,
    physical: PathBuf,
    dst: PathBuf,
}

impl CopyRoot {
    fn new(src: &Path, dst: &Path) -> Result<Self> {
        Ok(Self { raw: absolute(src)?, physical: src.canonicalize()?, dst: absolute(dst)? })
    }
}

fn create_symlink(target: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, dst)
    }
    #[cfg(not(unix))]
    {
        let _ = (target, dst);
        Err(io::Error::new(ErrorKind::Unsupported, "symlink creation unsupported on this OS"))
    }
}

impl CopyPlan {
    fn copy(&mut self, src: &Path, dst: &Path) -> Result<()> {
        self.collect(src, dst)?;
        let exact = self.exact_times;
        self.files.par_iter().try_for_each(|(sp, dp)| reflink_file_mode(sp, dp, exact))?;
        for (dir, meta) in &self.dirs {
            if self.keep_times && (!self.skip_root_mtime || dir != dst) {
                apply_file_mtime(&fsutil::open_nofollow_for_mtime(dir, true)?, dir, meta.modified()?, exact)?;
            }
            let _ = set_permissions(dir, meta.permissions());
        }
        Ok(())
    }

    fn collect(&mut self, src: &Path, dst: &Path) -> Result<()> {
        for entry in read_dir(src)? {
            let entry = entry?;
            if self.skip_git && self.roots.last().is_some_and(|r| src == r.raw) && entry.file_name().eq_ignore_ascii_case(".git")
            {
                continue;
            }
            let sp = entry.path();
            let dp = dst.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                let target = fs::read_link(&sp)?;
                if self.caches.is_some() && self.copy_link(src, &dp, &target)? {
                    continue;
                }
                create_symlink(&target, &dp)?;
                if self.keep_times {
                    fsutil::set_link_mtime_inner(&dp, entry.metadata()?.modified()?, self.exact_times)?;
                }
            } else if kind.is_dir() {
                create_dir(&dp)?;
                self.collect(&sp, &dp)?;
            } else if kind.is_file() {
                self.files.push((sp, dp));
            }
        }
        self.dirs.push((dst.into(), src.symlink_metadata()?));
        Ok(())
    }

    /// Return false for ordinary links. Never follow an external target to
    /// populate a managed directory, even through an intermediate symlink.
    fn copy_link(&mut self, parent: &Path, dst: &Path, target: &Path) -> Result<bool> {
        let (raw, canonical) = self.caches.as_ref().unwrap();
        let mut path = PathBuf::new();
        for part in parent.join(target).components() {
            match part {
                Component::ParentDir => {
                    path.pop();
                }
                Component::CurDir => {}
                _ => path.push(part),
            }
        }
        if self.roots.len() > 1 {
            for (depth, root) in self.roots.iter().rev().enumerate() {
                if let Ok(rel) = path.strip_prefix(&root.raw).or_else(|_| path.strip_prefix(&root.physical)) {
                    if target.is_relative() && depth == 0 {
                        return Ok(false);
                    }
                    create_symlink(&root.dst.join(rel), dst)?;
                    return Ok(true);
                }
            }
        }
        let Ok(rel) = path.strip_prefix(raw).or_else(|_| path.strip_prefix(canonical)) else { return Ok(false) };
        if self.roots.len() == 1 {
            self.links.push((dst.strip_prefix(&self.roots[0].dst)?.to_owned(), target.to_owned()));
        }
        if rel.components().count() < 2 || rel.starts_with("_unpacked") || self.roots.len() > 32 {
            bail!("invalid managed cache link {}", path.display());
        }
        let mut source = canonical.clone();
        for part in rel {
            source.push(part);
            match source.symlink_metadata() {
                Ok(m) if m.is_symlink() => bail!("unsafe symlink in cache target {}", source.display()),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    // Relative pnpm links can resolve only in the logical workspace.
                    if self.roots.len() > 1 && target.is_relative() {
                        return Ok(false);
                    }
                    create_dir(dst)?;
                    return Ok(true);
                }
                Err(e) => return Err(e.into()),
                _ => {}
            }
        }
        if source.is_file() {
            self.files.push((source, dst.into()));
        } else {
            create_dir(dst)?;
            self.roots.push(CopyRoot { raw: raw.join(rel), physical: source.clone(), dst: dst.into() });
            self.collect(&source, dst)?;
            self.roots.pop();
        }
        Ok(true)
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_reflink_tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn restore_cloned_dir_times_uses_nofollow_and_rejects_symlink_dst() {
        let base = std::env::temp_dir().join(format!("layr-reflink-nofollow-{}", rand::random::<u64>()));
        let (src, dst, outside) = (base.join("src"), base.join("dst"), base.join("outside"));
        create_dir_all(src.join("sub")).unwrap();
        create_dir_all(&dst).unwrap();
        create_dir_all(&outside).unwrap();
        let src_time = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let ext_time = UNIX_EPOCH + Duration::from_secs(1_650_000_000);
        fs::File::open(src.join("sub")).unwrap().set_modified(src_time).unwrap();
        fs::File::open(&src).unwrap().set_modified(src_time).unwrap();
        fs::File::open(&outside).unwrap().set_modified(ext_time).unwrap();

        // Symlink in destination must be rejected without modifying the external target's mtime.
        std::os::unix::fs::symlink(&outside, dst.join("sub")).unwrap();
        assert!(restore_cloned_dir_times(&src, &dst).is_err());
        assert_eq!(metadata(&outside).unwrap().modified().unwrap(), ext_time);

        // Regular directory destination succeeds and restores exact source directory mtimes.
        remove_file(dst.join("sub")).unwrap();
        create_dir(dst.join("sub")).unwrap();
        restore_cloned_dir_times(&src, &dst).unwrap();
        assert_eq!(metadata(dst.join("sub")).unwrap().modified().unwrap(), src_time);
        assert_eq!(metadata(&dst).unwrap().modified().unwrap(), src_time);

        let _ = remove_dir_all(&base);
    }
}
