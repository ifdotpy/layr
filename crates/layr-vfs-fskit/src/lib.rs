//! `layr-vfs-fskit`: C ABI static library and thin macOS FSKit adapter over
//! `layr-vfs-core::ProjectVfs` (ADR-0005).
//!
//! One FSKit volume per project exposes `/lines/*` and `/runs/*` through a single
//! `ProjectVfs` instance sharing one `Arc<TreeCache>`, one `ObjectPool`, and one
//! `OverlapRegistry` across all lines and runs.
//!
//! All exported `extern "C"` functions:
//! - Return `0` on success or a negative POSIX `-errno` on failure (except
//!   `layr_vfs_project_open` which returns `NULL` on failure and `layr_vfs_project_close`).
//! - Catch Rust panics with `std::panic::catch_unwind` so unwinding NEVER crosses FFI.

mod control;

use layr_objects::{GitOid, LayerKey, ObjectId, ObjectPool};
use layr_vfs_core::{
    DirEntry, FileAttr, FileType, LayerSpec, LineConfig, LineVfs, ProjectVfs, SetAttr, StatFs,
    TreeCache, VfsError, XattrPolicy, LINES_DIR_INO, PROJECT_ROOT_INO, RUNS_DIR_INO,
};
use libc::{c_char, c_int};
use std::ffi::CStr;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const LAYR_VFS_TYPE_REGULAR: u32 = 1;
pub const LAYR_VFS_TYPE_DIRECTORY: u32 = 2;
pub const LAYR_VFS_TYPE_SYMLINK: u32 = 3;

pub const LAYR_VFS_PROJECT_ROOT_INO: u64 = PROJECT_ROOT_INO;
pub const LAYR_VFS_LINES_DIR_INO: u64 = LINES_DIR_INO;
pub const LAYR_VFS_RUNS_DIR_INO: u64 = RUNS_DIR_INO;

pub const LAYR_VFS_MAX_NAME_LEN: usize = 256;
/// Bumped on every incompatible change to this C ABI. Must equal `LAYR_VFS_ABI_VERSION` in
/// `layr_vfs_fskit.h`; the Swift shim refuses to mount when `layr_vfs_abi_version` differs.
pub const LAYR_VFS_ABI_VERSION: u32 = 3;

pub const LAYR_VFS_SETATTR_MODE: u32 = 1 << 0;
pub const LAYR_VFS_SETATTR_SIZE: u32 = 1 << 1;
pub const LAYR_VFS_SETATTR_MTIME: u32 = 1 << 2;
pub const LAYR_VFS_SETATTR_ATIME: u32 = 1 << 3;

pub const LAYR_VFS_RENAME_NOREPLACE: u32 = 1 << 0;

pub const LAYR_VFS_XATTR_SET: u32 = 0;
pub const LAYR_VFS_XATTR_CREATE: u32 = 1;
pub const LAYR_VFS_XATTR_REPLACE: u32 = 2;
pub const LAYR_VFS_XATTR_DELETE: u32 = 3;
/// `LAYR_VFS_XATTR_MAX_VALUE_LEN` in the header.
const _: () = assert!(layr_vfs_core::XATTR_MAX_VALUE_LEN == 65536);

/// C-compatible file attributes (`include/layr_vfs_fskit.h::LayrVfsAttr`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayrVfsAttr {
    pub ino: u64,
    pub generation: u64,
    pub size: u64,
    pub blocks: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub file_type: u32,
    pub mode: u32,
    pub posix_mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub ctime_nsec: u32,
    pub ctime_sec: i64,
    pub atime_sec: i64,
}

impl From<FileAttr> for LayrVfsAttr {
    fn from(a: FileAttr) -> Self {
        Self {
            ino: a.ino, generation: a.generation, size: a.size, blocks: a.blocks,
            mtime_sec: a.mtime, mtime_nsec: a.mtime_nsec, file_type: file_type_to_c(a.kind),
            mode: a.mode, posix_mode: a.posix_mode(), nlink: a.nlink, uid: a.uid, gid: a.gid,
            ctime_nsec: a.ctime_nsec, ctime_sec: a.ctime, atime_sec: a.atime,
        }
    }
}

/// C-compatible directory entry (`include/layr_vfs_fskit.h::LayrVfsDirEntry`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct LayrVfsDirEntry {
    pub ino: u64,
    pub cookie: u64,
    pub file_type: u32,
    pub name_len: u32,
    pub name: [c_char; LAYR_VFS_MAX_NAME_LEN],
}

impl Default for LayrVfsDirEntry {
    fn default() -> Self {
        Self { ino: 0, cookie: 0, file_type: 0, name_len: 0, name: [0; LAYR_VFS_MAX_NAME_LEN] }
    }
}

/// C-compatible filesystem statistics (`include/layr_vfs_fskit.h::LayrVfsStatFs`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayrVfsStatFs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub namelen: u32,
    pub frsize: u32,
    pub _pad: u32,
}

impl From<StatFs> for LayrVfsStatFs {
    fn from(s: StatFs) -> Self {
        Self {
            blocks: s.blocks, bfree: s.bfree, bavail: s.bavail, files: s.files,
            ffree: s.ffree, bsize: s.bsize, namelen: s.namelen, frsize: s.frsize, _pad: 0,
        }
    }
}

/// C-compatible attribute update request (`include/layr_vfs_fskit.h::LayrVfsSetAttr`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayrVfsSetAttr {
    pub valid_mask: u32,
    pub mode: u32,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub _pad: u32,
    pub atime_sec: i64,
}

impl LayrVfsSetAttr {
    fn to_core(&self) -> SetAttr {
        let has = |bit: u32| self.valid_mask & bit != 0;
        SetAttr {
            mode: has(LAYR_VFS_SETATTR_MODE).then_some(self.mode),
            size: has(LAYR_VFS_SETATTR_SIZE).then_some(self.size),
            mtime: has(LAYR_VFS_SETATTR_MTIME).then_some(self.mtime_sec),
            mtime_nsec: has(LAYR_VFS_SETATTR_MTIME).then_some(self.mtime_nsec),
            atime: has(LAYR_VFS_SETATTR_ATIME).then_some(self.atime_sec),
        }
    }
}

pub(crate) struct ProjectState {
    pub(crate) project: ProjectVfs,
    pub(crate) pool: ObjectPool,
    pub(crate) project_dir: PathBuf,
    pub(crate) default_baseline_mtime: i64,
}

impl ProjectState {
    pub(crate) fn effective_baseline(&self, baseline_mtime: i64) -> i64 {
        if baseline_mtime == 0 { self.default_baseline_mtime } else { baseline_mtime }
    }
}

/// Opaque project handle exposed across the C ABI.
pub struct LayrProjectVfsHandle {
    state: Arc<ProjectState>,
    control: Mutex<Option<control::ControlServer>>,
}

impl Drop for LayrProjectVfsHandle {
    fn drop(&mut self) { self.stop_control(); }
}

impl LayrProjectVfsHandle {
    fn open(objects_root: &Path, project_dir: &Path, baseline_mtime: i64) -> Result<Self, VfsError> {
        let pool = ObjectPool::open(objects_root)?;
        let project_name = project_dir.file_name().and_then(|s| s.to_str()).filter(|s| !s.is_empty()).unwrap_or("project").to_string();
        let project = ProjectVfs::new(project_name, Arc::new(TreeCache::new()));
        let state = Arc::new(ProjectState {
            project, pool, project_dir: project_dir.to_path_buf(),
            default_baseline_mtime: baseline_mtime,
        });
        Ok(Self { state, control: Mutex::new(None) })
    }

    fn start_control(&self, sock_path: Option<&Path>) -> Result<(), c_int> {
        let target = sock_path.map_or_else(|| self.state.project_dir.join("layrfs2.sock"), Path::to_path_buf);
        let mut guard = self.control.lock().map_err(|_| -libc::EIO)?;
        if let Some(prev) = guard.take() { prev.stop(); }
        *guard = Some(control::ControlServer::start(self.state.clone(), target)?);
        Ok(())
    }

    fn stop_control(&self) {
        if let Ok(mut guard) = self.control.lock() && let Some(prev) = guard.take() { prev.stop(); }
    }
}

trait VfsResExt<T> {
    fn ffi(self) -> Result<T, c_int>;
}

impl<T> VfsResExt<T> for Result<T, VfsError> {
    #[inline]
    fn ffi(self) -> Result<T, c_int> { self.map_err(|e| err_to_neg_errno(&e)) }
}

#[inline]
unsafe fn write_opt_attr(out: *mut LayrVfsAttr, attr: FileAttr) {
    if !out.is_null() { unsafe { *out = LayrVfsAttr::from(attr); } }
}

#[inline]
unsafe fn write_req_attr(out: *mut LayrVfsAttr, attr: FileAttr) -> Result<(), c_int> {
    if out.is_null() { return Err(-libc::EINVAL); }
    unsafe { *out = LayrVfsAttr::from(attr); }
    Ok(())
}

#[inline]
fn file_type_to_c(kind: FileType) -> u32 {
    match kind {
        FileType::Regular => LAYR_VFS_TYPE_REGULAR,
        FileType::Directory => LAYR_VFS_TYPE_DIRECTORY,
        FileType::Symlink => LAYR_VFS_TYPE_SYMLINK,
    }
}

#[inline]
fn err_to_neg_errno(err: &VfsError) -> c_int {
    -err.to_errno().abs().max(1)
}

#[inline]
fn ffi_guard<F>(f: F) -> c_int
where
    F: FnOnce() -> Result<(), c_int>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => 0,
        Ok(Err(neg_errno)) => {
            if neg_errno < 0 {
                neg_errno
            } else if neg_errno > 0 {
                -neg_errno
            } else {
                -libc::EIO
            }
        }
        Err(_) => -libc::EIO,
    }
}

/// Borrow the handle's shared `ProjectState` safely; returns `-EINVAL` if NULL.
unsafe fn borrow_handle<'a>(handle: *mut LayrProjectVfsHandle) -> Result<&'a ProjectState, c_int> { unsafe {
    handle.as_ref().map(|h| &*h.state).ok_or(-libc::EINVAL)
}}

/// Parse a NUL-terminated C string as UTF-8; returns `-EINVAL` if NULL or invalid UTF-8.
unsafe fn cstr_to_str<'a>(ptr: *const c_char) -> Result<&'a str, c_int> { unsafe {
    if ptr.is_null() {
        return Err(-libc::EINVAL);
    }
    CStr::from_ptr(ptr).to_str().map_err(|_| -libc::EINVAL)
}}

/// Parse a `(ptr, len)` UTF-8 slice; returns `-EINVAL` if `ptr` is NULL (for `len > 0`) or invalid UTF-8.
unsafe fn bytes_to_str<'a>(ptr: *const c_char, len: usize) -> Result<&'a str, c_int> { unsafe {
    if len == 0 {
        return Ok("");
    }
    if ptr.is_null() {
        return Err(-libc::EINVAL);
    }
    let bytes = std::slice::from_raw_parts(ptr as *const u8, len);
    std::str::from_utf8(bytes).map_err(|_| -libc::EINVAL)
}}

/// Parse `layers_json` into a `Vec<LayerSpec>`.
pub(crate) fn parse_layers_json(json_str: &str, default_mtime: i64) -> Result<Vec<LayerSpec>, c_int> {
    let trimmed = json_str.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).map_err(|_| -libc::EINVAL)?;
    parse_layers_value(&val, default_mtime)
}

pub(crate) fn parse_layers_value(
    val: &serde_json::Value,
    default_mtime: i64,
) -> Result<Vec<LayerSpec>, c_int> {
    let arr = val.as_array().ok_or(-libc::EINVAL)?;
    let mut specs = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object().ok_or(-libc::EINVAL)?;
        let kind = obj
            .get("kind")
            .and_then(|v| v.as_str())
            .ok_or(-libc::EINVAL)?;
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or(-libc::EINVAL)?;
        let root_tree_hex = obj
            .get("root_tree")
            .and_then(|v| v.as_str())
            .ok_or(-libc::EINVAL)?;

        match kind {
            "git" => {
                let oid = GitOid::from_hex(root_tree_hex).map_err(|_| -libc::EINVAL)?;
                let mtime = obj
                    .get("default_mtime")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(default_mtime);
                specs.push(LayerSpec::git(name, oid, mtime));
            }
            "layr" | "plain" => {
                let id = ObjectId::from_hex(root_tree_hex).map_err(|_| -libc::EINVAL)?;
                specs.push(LayerSpec::layr(name, id));
            }
            "encrypted" | "private" => {
                let id = ObjectId::from_hex(root_tree_hex).map_err(|_| -libc::EINVAL)?;
                let key_b64 = obj
                    .get("key_base64")
                    .or_else(|| obj.get("key"))
                    .and_then(|v| v.as_str())
                    .ok_or(-libc::EINVAL)?;
                let key = LayerKey::from_base64(key_b64).map_err(|_| -libc::EINVAL)?;
                specs.push(LayerSpec::encrypted(name, id, key));
            }
            _ => return Err(-libc::EINVAL),
        }
    }
    Ok(specs)
}

fn dir_entry_to_c(entry: &DirEntry) -> Result<LayrVfsDirEntry, c_int> {
    let bytes = entry.name.as_bytes();
    if bytes.len() >= LAYR_VFS_MAX_NAME_LEN {
        return Err(-libc::ENAMETOOLONG);
    }
    let mut out = LayrVfsDirEntry {
        ino: entry.ino,
        cookie: entry.cookie,
        file_type: file_type_to_c(entry.kind),
        name_len: bytes.len() as u32,
        name: [0; LAYR_VFS_MAX_NAME_LEN],
    };
    for (dst, &b) in out.name.iter_mut().zip(bytes.iter()) {
        *dst = b as c_char;
    }
    out.name[bytes.len()] = 0;
    Ok(out)
}

// =============================================================================
// Exported C ABI Functions
// =============================================================================

/// The C ABI version this library implements (see [`LAYR_VFS_ABI_VERSION`]).
#[unsafe(no_mangle)]
pub extern "C" fn layr_vfs_abi_version() -> u32 { LAYR_VFS_ABI_VERSION }

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_project_open(
    objects_root: *const c_char, project_dir: *const c_char, baseline_mtime: i64,
) -> *mut LayrProjectVfsHandle { unsafe {
    catch_unwind(AssertUnwindSafe(|| -> Option<*mut LayrProjectVfsHandle> {
        let (obj_str, proj_str) = (cstr_to_str(objects_root).ok()?, cstr_to_str(project_dir).ok()?);
        if obj_str.is_empty() || proj_str.is_empty() { return None; }
        let handle = LayrProjectVfsHandle::open(Path::new(obj_str), Path::new(proj_str), baseline_mtime).ok()?;
        Some(Box::into_raw(Box::new(handle)))
    })).ok().flatten().unwrap_or(std::ptr::null_mut())
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_project_close(handle: *mut LayrProjectVfsHandle) { unsafe {
    if !handle.is_null() { let _ = catch_unwind(AssertUnwindSafe(|| drop(Box::from_raw(handle)))); }
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_project_start_control(handle: *mut LayrProjectVfsHandle, sock_path: *const c_char) -> c_int { unsafe {
    ffi_guard(|| {
        let h = handle.as_ref().ok_or(-libc::EINVAL)?;
        let path_opt = (!sock_path.is_null()).then(|| cstr_to_str(sock_path)).transpose()?.filter(|s| !s.is_empty()).map(Path::new);
        h.start_control(path_opt)
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_project_stop_control(handle: *mut LayrProjectVfsHandle) -> c_int { unsafe {
    ffi_guard(|| { handle.as_ref().ok_or(-libc::EINVAL)?.stop_control(); Ok(()) })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_add_line(
    handle: *mut LayrProjectVfsHandle, name: *const c_char, line_dir: *const c_char,
    layers_json: *const c_char, baseline_mtime: i64,
) -> c_int { unsafe {
    ffi_guard(|| {
        let (h, line_name, dir_str) = (borrow_handle(handle)?, cstr_to_str(name)?, cstr_to_str(line_dir)?);
        if dir_str.is_empty() { return Err(-libc::EINVAL); }
        let bm = h.effective_baseline(baseline_mtime);
        // Swift passes layersJSON through unchanged. A restricted line uses an
        // object so older extensions reject it instead of mounting it writable.
        let json = if layers_json.is_null() { "" } else { cstr_to_str(layers_json)? };
        let (layers, policy) = if json.trim_start().starts_with('{') {
            #[derive(serde::Deserialize)]
            struct RestrictedLine { layers: serde_json::Value, write_policy: layr_vfs_core::WritePolicy }
            let line: RestrictedLine = serde_json::from_str(json).map_err(|_| -libc::EINVAL)?;
            if line.write_policy.is_unrestricted() { return Err(-libc::EINVAL); }
            (parse_layers_value(&line.layers, bm)?, line.write_policy)
        } else {
            (parse_layers_json(json, bm)?, Default::default())
        };
        let cfg = LineConfig::new(line_name, Path::new(dir_str), h.pool.clone(), h.project.tree_cache(), layers, bm)
            .with_write_policy(policy);
        h.project.add_line(line_name, Arc::new(LineVfs::open(cfg).ffi()?)).ffi().map(|_| ())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_remove_line(handle: *mut LayrProjectVfsHandle, name: *const c_char) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let removed = h.project.remove_line(cstr_to_str(name)?).ffi()?;
        removed.map(|_| ()).ok_or(-libc::ENOENT)
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_fork_line(
    handle: *mut LayrProjectVfsHandle, src_name: *const c_char, dst_name: *const c_char, dst_dir: *const c_char,
) -> c_int { unsafe {
    ffi_guard(|| {
        let (h, src, dst, dir) = (borrow_handle(handle)?, cstr_to_str(src_name)?, cstr_to_str(dst_name)?, cstr_to_str(dst_dir)?);
        if dir.is_empty() { return Err(-libc::EINVAL); }
        h.project.fork_line(src, dst, Path::new(dir)).ffi().map(|_| ())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_add_run(
    handle: *mut LayrProjectVfsHandle, run_id: *const c_char, run_dir: *const c_char,
    layers_json: *const c_char, baseline_mtime: i64,
) -> c_int { unsafe {
    ffi_guard(|| {
        let (h, id, dir_str) = (borrow_handle(handle)?, cstr_to_str(run_id)?, cstr_to_str(run_dir)?);
        if dir_str.is_empty() { return Err(-libc::EINVAL); }
        let bm = h.effective_baseline(baseline_mtime);
        let layers = if layers_json.is_null() { Vec::new() } else { parse_layers_json(cstr_to_str(layers_json)?, bm)? };
        let cfg = LineConfig::new(id, Path::new(dir_str), h.pool.clone(), h.project.tree_cache(), layers, bm);
        h.project.add_run(id, Arc::new(LineVfs::open(cfg).ffi()?)).ffi().map(|_| ())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_remove_run(handle: *mut LayrProjectVfsHandle, run_id: *const c_char) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let removed = h.project.remove_run(cstr_to_str(run_id)?).ffi()?;
        removed.map(|_| ()).ok_or(-libc::ENOENT)
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_lookup(
    handle: *mut LayrProjectVfsHandle, parent_ino: u64, name: *const c_char, name_len: usize, out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_attr.is_null() { return Err(-libc::EINVAL); }
        write_req_attr(out_attr, h.project.lookup(parent_ino, bytes_to_str(name, name_len)?).ffi()?)
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_getattr(handle: *mut LayrProjectVfsHandle, ino: u64, out_attr: *mut LayrVfsAttr) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_attr.is_null() { return Err(-libc::EINVAL); }
        write_req_attr(out_attr, h.project.getattr(ino).ffi()?)
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_setattr(
    handle: *mut LayrProjectVfsHandle, ino: u64, set_attr: *const LayrVfsSetAttr, out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let req = set_attr.as_ref().ok_or(-libc::EINVAL)?;
        write_opt_attr(out_attr, h.project.setattr(ino, req.to_core()).ffi()?);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_readdir_v2(
    handle: *mut LayrProjectVfsHandle, dir_ino: u64, cookie: u64,
    out_entries: *mut LayrVfsDirEntry, max_entries: usize, out_count: *mut usize, out_eof: *mut u8,
) -> c_int { unsafe {
    layr_vfs_readdir_v3(handle, dir_ino, cookie, out_entries, std::ptr::null_mut(), max_entries, out_count, out_eof)
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_readdir_v3(
    handle: *mut LayrProjectVfsHandle, dir_ino: u64, cookie: u64,
    out_entries: *mut LayrVfsDirEntry, out_attrs: *mut LayrVfsAttr, max_entries: usize, out_count: *mut usize, out_eof: *mut u8,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_entries.is_null() || out_count.is_null() || out_eof.is_null() || max_entries == 0 { return Err(-libc::EINVAL); }
        if out_attrs.is_null() {
            let page = h.project.readdir(dir_ino, cookie, max_entries).ffi()?;
            let count = page.entries.len().min(max_entries);
            for (idx, entry) in page.entries.iter().take(count).enumerate() {
                out_entries.add(idx).write(dir_entry_to_c(entry)?);
            }
            *out_count = count;
            *out_eof = u8::from(page.eof && count == page.entries.len());
        } else {
            let (page, attrs) = h.project.readdir_with_attrs(dir_ino, cookie, max_entries).ffi()?;
            let count = page.entries.len().min(max_entries);
            for (idx, (entry, attr)) in page.entries.iter().zip(attrs.into_iter()).take(count).enumerate() {
                out_entries.add(idx).write(dir_entry_to_c(entry)?);
                out_attrs.add(idx).write(attr.map(LayrVfsAttr::from).unwrap_or_default());
            }
            *out_count = count;
            *out_eof = u8::from(page.eof && count == page.entries.len());
        }
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_read(
    handle: *mut LayrProjectVfsHandle, ino: u64, offset: u64, buf: *mut u8, len: usize, out_read: *mut usize,
) -> c_int { unsafe {
    layr_vfs_read_v2(handle, ino, offset, buf, len, out_read, std::ptr::null_mut())
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_read_v2(
    handle: *mut LayrProjectVfsHandle, ino: u64, offset: u64, buf: *mut u8, len: usize, out_read: *mut usize, out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_read.is_null() || (len > 0 && buf.is_null()) { return Err(-libc::EINVAL); }
        let dst = if len == 0 {
            &mut []
        } else {
            std::slice::from_raw_parts_mut(buf.cast::<std::mem::MaybeUninit<u8>>(), len)
        };
        let (n, attr) = h.project.read_into(ino, offset, dst).ffi()?;
        *out_read = n;
        write_opt_attr(out_attr, attr);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_write(
    handle: *mut LayrProjectVfsHandle, ino: u64, offset: u64, buf: *const u8, len: usize, out_written: *mut usize,
) -> c_int { unsafe {
    layr_vfs_write_v2(handle, ino, offset, buf, len, out_written, std::ptr::null_mut())
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_write_v2(
    handle: *mut LayrProjectVfsHandle, ino: u64, offset: u64, buf: *const u8, len: usize, out_written: *mut usize, out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_written.is_null() || (len > 0 && buf.is_null()) { return Err(-libc::EINVAL); }
        let slice = if len == 0 { &[] } else { std::slice::from_raw_parts(buf, len) };
        let (written, attr) = h.project.write_with_attr(ino, offset, slice).ffi()?;
        *out_written = written;
        write_opt_attr(out_attr, attr);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_create(
    handle: *mut LayrProjectVfsHandle, parent_ino: u64, name: *const c_char, name_len: usize, mode: u32, out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    layr_vfs_create_v2(handle, parent_ino, name, name_len, mode, out_attr, std::ptr::null_mut())
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_create_v2(
    handle: *mut LayrProjectVfsHandle, parent_ino: u64, name: *const c_char, name_len: usize, mode: u32,
    out_attr: *mut LayrVfsAttr, out_dir_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let (attr, dir) = h.project.create_with_parent(parent_ino, bytes_to_str(name, name_len)?, mode).ffi()?;
        write_opt_attr(out_attr, attr);
        write_opt_attr(out_dir_attr, dir);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_mkdir(
    handle: *mut LayrProjectVfsHandle, parent_ino: u64, name: *const c_char, name_len: usize, mode: u32, out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    layr_vfs_mkdir_v2(handle, parent_ino, name, name_len, mode, out_attr, std::ptr::null_mut())
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_mkdir_v2(
    handle: *mut LayrProjectVfsHandle, parent_ino: u64, name: *const c_char, name_len: usize, mode: u32,
    out_attr: *mut LayrVfsAttr, out_dir_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let (attr, dir) = h.project.mkdir_with_parent(parent_ino, bytes_to_str(name, name_len)?, mode).ffi()?;
        write_opt_attr(out_attr, attr);
        write_opt_attr(out_dir_attr, dir);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_unlink(handle: *mut LayrProjectVfsHandle, parent_ino: u64, name: *const c_char, name_len: usize) -> c_int { unsafe {
    layr_vfs_unlink_v2(handle, parent_ino, name, name_len, std::ptr::null_mut(), std::ptr::null_mut())
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_unlink_v2(
    handle: *mut LayrProjectVfsHandle, parent_ino: u64, name: *const c_char, name_len: usize,
    out_removed_attr: *mut LayrVfsAttr, out_dir_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let (removed, dir) = h.project.unlink_with_attrs(parent_ino, bytes_to_str(name, name_len)?).ffi()?;
        write_opt_attr(out_removed_attr, removed);
        write_opt_attr(out_dir_attr, dir);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_rmdir(handle: *mut LayrProjectVfsHandle, parent_ino: u64, name: *const c_char, name_len: usize) -> c_int { unsafe {
    layr_vfs_rmdir_v2(handle, parent_ino, name, name_len, std::ptr::null_mut(), std::ptr::null_mut())
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_rmdir_v2(
    handle: *mut LayrProjectVfsHandle, parent_ino: u64, name: *const c_char, name_len: usize,
    out_removed_attr: *mut LayrVfsAttr, out_dir_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let (removed, dir) = h.project.rmdir_with_attrs(parent_ino, bytes_to_str(name, name_len)?).ffi()?;
        write_opt_attr(out_removed_attr, removed);
        write_opt_attr(out_dir_attr, dir);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_rename(
    handle: *mut LayrProjectVfsHandle, old_parent: u64, old_name: *const c_char, old_len: usize,
    new_parent: u64, new_name: *const c_char, new_len: usize, flags: u32,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if flags & !LAYR_VFS_RENAME_NOREPLACE != 0 { return Err(-libc::ENOTSUP); }
        let (old_str, new_str) = (bytes_to_str(old_name, old_len)?, bytes_to_str(new_name, new_len)?);
        if flags & LAYR_VFS_RENAME_NOREPLACE != 0 {
            match h.project.lookup(new_parent, new_str) {
                Ok(existing) => { h.project.forget(existing.ino, 1); return Err(-libc::EEXIST); }
                Err(VfsError::NotFound) => {}
                Err(e) => return Err(err_to_neg_errno(&e)),
            }
        }
        h.project.rename(old_parent, old_str, new_parent, new_str).ffi()
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_symlink(
    handle: *mut LayrProjectVfsHandle, parent_ino: u64, name: *const c_char, name_len: usize,
    target: *const c_char, target_len: usize, out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    layr_vfs_symlink_v2(handle, parent_ino, name, name_len, target, target_len, out_attr, std::ptr::null_mut())
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_symlink_v2(
    handle: *mut LayrProjectVfsHandle, parent_ino: u64, name: *const c_char, name_len: usize,
    target: *const c_char, target_len: usize, out_attr: *mut LayrVfsAttr, out_dir_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let (attr, dir) = h.project.symlink_with_parent(parent_ino, bytes_to_str(name, name_len)?, bytes_to_str(target, target_len)?).ffi()?;
        write_opt_attr(out_attr, attr);
        write_opt_attr(out_dir_attr, dir);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_readlink(
    handle: *mut LayrProjectVfsHandle, ino: u64, buf: *mut c_char, buf_len: usize, out_len: *mut usize,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_len.is_null() || (buf_len > 0 && buf.is_null()) { return Err(-libc::EINVAL); }
        let target = h.project.readlink(ino).ffi()?;
        let bytes = target.as_bytes();
        *out_len = bytes.len();
        if bytes.len() > buf_len { return Err(-libc::ERANGE); }
        if !bytes.is_empty() { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf as *mut u8, bytes.len()); }
        if bytes.len() < buf_len { *buf.add(bytes.len()) = 0; }
        Ok(())
    })
}}

/// Copy `bytes` to `buf`; `-ERANGE` with `*out_len` set when it does not fit.
unsafe fn copy_out(bytes: &[u8], buf: *mut u8, buf_len: usize, out_len: *mut usize) -> Result<(), c_int> { unsafe {
    *out_len = bytes.len();
    if bytes.len() > buf_len { return Err(-libc::ERANGE); }
    if !bytes.is_empty() { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len()); }
    Ok(())
}}

/// Value of extended attribute `name`. `buf_len == 0` asks only for the size.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_getxattr(
    handle: *mut LayrProjectVfsHandle, ino: u64, name: *const c_char, name_len: usize, buf: *mut u8, buf_len: usize, out_len: *mut usize,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_len.is_null() || (buf_len > 0 && buf.is_null()) { return Err(-libc::EINVAL); }
        let value = h.project.getxattr(ino, bytes_to_str(name, name_len)?).ffi()?;
        copy_out(&value, buf, buf_len, out_len)
    })
}}

/// Names of the extended attributes of `ino`, each followed by a NUL byte.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_listxattr(
    handle: *mut LayrProjectVfsHandle, ino: u64, buf: *mut u8, buf_len: usize, out_len: *mut usize,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_len.is_null() || (buf_len > 0 && buf.is_null()) { return Err(-libc::EINVAL); }
        let mut packed = Vec::new();
        for n in h.project.listxattr(ino).ffi()? { packed.extend_from_slice(n.as_bytes()); packed.push(0); }
        copy_out(&packed, buf, buf_len, out_len)
    })
}}

/// Set (policy 0 always, 1 create, 2 replace) or delete (policy 3) extended attribute `name`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_setxattr(
    handle: *mut LayrProjectVfsHandle, ino: u64, name: *const c_char, name_len: usize, value: *const u8, value_len: usize, policy: u32,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let policy = match policy {
            LAYR_VFS_XATTR_SET => XattrPolicy::Set,
            LAYR_VFS_XATTR_CREATE => XattrPolicy::Create,
            LAYR_VFS_XATTR_REPLACE => XattrPolicy::Replace,
            LAYR_VFS_XATTR_DELETE => XattrPolicy::Delete,
            _ => return Err(-libc::EINVAL),
        };
        if value_len > 0 && value.is_null() { return Err(-libc::EINVAL); }
        let value = (policy != XattrPolicy::Delete).then(|| if value_len == 0 { &[][..] } else { std::slice::from_raw_parts(value, value_len) });
        h.project.setxattr(ino, bytes_to_str(name, name_len)?, value, policy).ffi()
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_set_open_for_write(handle: *mut LayrProjectVfsHandle, ino: u64, open: u8) -> c_int { unsafe {
    ffi_guard(|| borrow_handle(handle)?.project.set_open_for_write(ino, open != 0).ffi())
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_reclaim(handle: *mut LayrProjectVfsHandle, ino: u64, nlookup: u64) -> c_int { unsafe {
    ffi_guard(|| { borrow_handle(handle)?.project.forget(ino, nlookup); Ok(()) })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_statfs(handle: *mut LayrProjectVfsHandle, out_statfs: *mut LayrVfsStatFs) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_statfs.is_null() { return Err(-libc::EINVAL); }
        *out_statfs = LayrVfsStatFs::from(h.project.statfs().ffi()?);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_set_managed_link(
    handle: *mut LayrProjectVfsHandle, line_name: *const c_char, rel_path: *const c_char, target: *const c_char,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let (ln, rp, tgt) = (cstr_to_str(line_name)?, cstr_to_str(rel_path)?, cstr_to_str(target)?);
        let vfs = h.project.line(ln).ok_or(-libc::ENOENT)?;
        vfs.set_managed_link(rp, tgt).ffi().map(|_| ())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_checkpoint(
    handle: *mut LayrProjectVfsHandle, line_name: *const c_char, label: *const c_char, out_epoch: *mut u64,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let lbl = if label.is_null() { "" } else { cstr_to_str(label)? };
        let epoch = h.project.line(cstr_to_str(line_name)?).ok_or(-libc::ENOENT)?.checkpoint(lbl).ffi()?;
        if !out_epoch.is_null() { *out_epoch = epoch; }
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_rollback(handle: *mut LayrProjectVfsHandle, line_name: *const c_char, epoch: u64) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        h.project.line(cstr_to_str(line_name)?).ok_or(-libc::ENOENT)?.rollback(epoch).ffi()?;
        Ok(())
    })
}}

// =============================================================================
// End-to-End FFI Tests (calling REAL exported extern "C" symbols)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use layr_objects::{encode_git_tree, EntryKind, GitObjKind, GitTreeEntry, Tree, TreeEntry};
    use std::collections::{BTreeMap, HashSet};
    use std::ffi::CString;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn tmp_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "layr-vfs-fskit-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn cstr(s: &str) -> CString {
        CString::new(s).unwrap()
    }

    fn cpath(p: &Path) -> CString {
        CString::new(p.to_str().unwrap()).unwrap()
    }

    fn entry_name(e: &LayrVfsDirEntry) -> String {
        let len = e.name_len as usize;
        let bytes: Vec<u8> = e.name[..len].iter().map(|&c| c as u8).collect();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn c_abi_end_to_end_project_lines_runs_readdir_checkpoint_fork_reclaim() {
        let root = tmp_dir("e2e");
        let objects_dir = root.join("objects");
        let project_dir = root.join("demo-project");
        std::fs::create_dir_all(&project_dir).unwrap();

        // Populate canonical Git layer + encrypted private layer in ObjectPool.
        let pool = ObjectPool::open(&objects_dir).unwrap();
        let readme_oid = pool
            .put_git_object(GitObjKind::Blob, b"hello layr fskit\n")
            .unwrap();
        let git_root_oid = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry {
                    mode: 0o100644,
                    name: "README.md".into(),
                    oid: readme_oid,
                }]),
            )
            .unwrap();

        let priv_key = LayerKey::generate();
        let secret_bytes = b"SECRET_TOKEN=xyz\n";
        let secret_id = pool
            .put_private_object(&priv_key, "private", "blob", secret_bytes)
            .unwrap();
        let mut priv_entries = BTreeMap::new();
        priv_entries.insert(
            ".env.secret".into(),
            TreeEntry {
                name: ".env.secret".into(),
                kind: EntryKind::File,
                mode: 0o600,
                size: secret_bytes.len() as u64,
                mtime: 1_750_000_000, mtime_nsec: 0, epoch_mtime: false,
                git_oid: None,
                object_id: Some(secret_id),
                symlink_target: None,
            },
        );
        let priv_tree_id = pool
            .put_private_object(
                &priv_key,
                "private",
                "tree",
                &Tree {
                    entries: priv_entries,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();

        let baseline = 1_700_000_000i64;
        let layers_json = serde_json::json!([
            {
                "kind": "git",
                "name": "main",
                "root_tree": git_root_oid.to_hex(),
                "default_mtime": 1_720_000_000i64
            },
            {
                "kind": "encrypted",
                "name": "private",
                "root_tree": priv_tree_id.to_hex(),
                "key_base64": priv_key.to_base64()
            }
        ])
        .to_string();

        unsafe {
            // 1. Open ProjectVfs handle through real extern "C" API.
            let c_obj = cpath(&objects_dir);
            let c_proj = cpath(&project_dir);
            let handle = layr_vfs_project_open(c_obj.as_ptr(), c_proj.as_ptr(), baseline);
            assert!(!handle.is_null());

            // 2. Add two lines (`main`, `feature`) and one ephemeral run (`run-1`).
            let c_layers = cstr(&layers_json);
            let line1_dir = root.join("line-main");
            let line2_dir = root.join("line-feature");
            let run1_dir = root.join("run-1");
            assert_eq!(
                layr_vfs_add_line(
                    handle,
                    cstr("main").as_ptr(),
                    cpath(&line1_dir).as_ptr(),
                    c_layers.as_ptr(),
                    baseline
                ),
                0
            );
            assert_eq!(
                layr_vfs_add_line(
                    handle,
                    cstr("feature").as_ptr(),
                    cpath(&line2_dir).as_ptr(),
                    c_layers.as_ptr(),
                    0 // inherits default baseline
                ),
                0
            );
            assert_eq!(
                layr_vfs_add_run(
                    handle,
                    cstr("run-1").as_ptr(),
                    cpath(&run1_dir).as_ptr(),
                    c_layers.as_ptr(),
                    baseline
                ),
                0
            );
            // Duplicate line name returns -EEXIST.
            assert_eq!(
                layr_vfs_add_line(
                    handle,
                    cstr("main").as_ptr(),
                    cpath(&line1_dir).as_ptr(),
                    c_layers.as_ptr(),
                    baseline
                ),
                -libc::EEXIST
            );

            // 3. Lookup /lines, /lines/main, /runs/run-1 and lower/encrypted files.
            let mut lines_attr = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    LAYR_VFS_PROJECT_ROOT_INO,
                    b"lines".as_ptr() as *const c_char,
                    5,
                    &mut lines_attr
                ),
                0
            );
            assert_eq!(lines_attr.ino, LAYR_VFS_LINES_DIR_INO);
            assert_eq!(lines_attr.file_type, LAYR_VFS_TYPE_DIRECTORY);

            let mut main_root = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    LAYR_VFS_LINES_DIR_INO,
                    b"main".as_ptr() as *const c_char,
                    4,
                    &mut main_root
                ),
                0
            );

            let mut feat_root = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    LAYR_VFS_LINES_DIR_INO,
                    b"feature".as_ptr() as *const c_char,
                    7,
                    &mut feat_root
                ),
                0
            );

            let mut run_root = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    LAYR_VFS_RUNS_DIR_INO,
                    b"run-1".as_ptr() as *const c_char,
                    5,
                    &mut run_root
                ),
                0
            );

            // Read canonical Git file & encrypted private file via C ABI, verifying deterministic mtime <= baseline.
            let mut readme_attr = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    main_root.ino,
                    b"README.md".as_ptr() as *const c_char,
                    9,
                    &mut readme_attr
                ),
                0
            );
            assert!(readme_attr.mtime_sec <= baseline);
            let mut buf = [0u8; 64];
            let mut nread = 0usize;
            assert_eq!(
                layr_vfs_read(handle, readme_attr.ino, 0, buf.as_mut_ptr(), buf.len(), &mut nread),
                0
            );
            assert_eq!(&buf[..nread], b"hello layr fskit\n");

            let mut secret_attr = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    run_root.ino,
                    b".env.secret".as_ptr() as *const c_char,
                    11,
                    &mut secret_attr
                ),
                0
            );
            assert!(secret_attr.mtime_sec <= baseline);
            assert_eq!(
                layr_vfs_read(handle, secret_attr.ino, 0, buf.as_mut_ptr(), buf.len(), &mut nread),
                0
            );
            assert_eq!(&buf[..nread], b"SECRET_TOKEN=xyz\n");

            // 4. Create, write, read, setattr, mkdir, symlink, readlink, rename.
            let mut created = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_create(
                    handle,
                    main_root.ino,
                    b"notes.txt".as_ptr() as *const c_char,
                    9,
                    0o644,
                    &mut created
                ),
                0
            );
            assert!(created.mtime_sec > baseline);
            let payload = b"first draft of notes";
            let mut nwritten = 0usize;
            assert_eq!(
                layr_vfs_write(
                    handle,
                    created.ino,
                    0,
                    payload.as_ptr(),
                    payload.len(),
                    &mut nwritten
                ),
                0
            );
            assert_eq!(nwritten, payload.len());
            assert_eq!(
                layr_vfs_read(handle, created.ino, 0, buf.as_mut_ptr(), buf.len(), &mut nread),
                0
            );
            assert_eq!(&buf[..nread], payload);

            // Setattr: chmod + truncate to 5 bytes
            let set_req = LayrVfsSetAttr {
                valid_mask: LAYR_VFS_SETATTR_MODE | LAYR_VFS_SETATTR_SIZE,
                mode: 0o600,
                size: 5,
                ..Default::default()
            };
            let mut updated = LayrVfsAttr::default();
            assert_eq!(layr_vfs_setattr(handle, created.ino, &set_req, &mut updated), 0);
            assert_eq!(updated.mode, 0o600);
            assert_eq!(updated.size, 5);
            assert_eq!(
                layr_vfs_read(handle, created.ino, 0, buf.as_mut_ptr(), buf.len(), &mut nread),
                0
            );
            assert_eq!(&buf[..nread], b"first");

            // Symlink & readlink
            let mut sym_attr = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_symlink(
                    handle,
                    main_root.ino,
                    b"notes.lnk".as_ptr() as *const c_char,
                    9,
                    b"notes.txt".as_ptr() as *const c_char,
                    9,
                    &mut sym_attr
                ),
                0
            );
            assert_eq!(sym_attr.file_type, LAYR_VFS_TYPE_SYMLINK);
            let mut link_buf = [0 as c_char; 64];
            let mut link_len = 0usize;
            assert_eq!(
                layr_vfs_readlink(handle, sym_attr.ino, link_buf.as_mut_ptr(), link_buf.len(), &mut link_len),
                0
            );
            let link_bytes: Vec<u8> = link_buf[..link_len].iter().map(|&c| c as u8).collect();
            assert_eq!(link_bytes, b"notes.txt");

            // Rename + NOREPLACE collision check + cross-line EXDEV check
            assert_eq!(
                layr_vfs_rename(
                    handle,
                    main_root.ino,
                    b"notes.lnk".as_ptr() as *const c_char,
                    9,
                    main_root.ino,
                    b"notes.txt".as_ptr() as *const c_char,
                    9,
                    LAYR_VFS_RENAME_NOREPLACE
                ),
                -libc::EEXIST
            );
            assert_eq!(
                layr_vfs_rename(
                    handle,
                    main_root.ino,
                    b"notes.lnk".as_ptr() as *const c_char,
                    9,
                    main_root.ino,
                    b"notes_renamed.lnk".as_ptr() as *const c_char,
                    17,
                    0
                ),
                0
            );
            assert_eq!(
                layr_vfs_rename(
                    handle,
                    main_root.ino,
                    b"notes.txt".as_ptr() as *const c_char,
                    9,
                    feat_root.ino,
                    b"notes.txt".as_ptr() as *const c_char,
                    9,
                    0
                ),
                -libc::EXDEV
            );

            // Managed link (e.g., target/ -> /native/cache/target)
            assert_eq!(
                layr_vfs_set_managed_link(
                    handle,
                    cstr("main").as_ptr(),
                    cstr("target").as_ptr(),
                    cstr("/tmp/native-target").as_ptr()
                ),
                0
            );
            let mut mlink_attr = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    main_root.ino,
                    b"target".as_ptr() as *const c_char,
                    6,
                    &mut mlink_attr
                ),
                0
            );
            assert_eq!(mlink_attr.file_type, LAYR_VFS_TYPE_SYMLINK);
            assert_eq!(
                layr_vfs_readlink(handle, mlink_attr.ino, link_buf.as_mut_ptr(), link_buf.len(), &mut link_len),
                0
            );
            let mlink_bytes: Vec<u8> = link_buf[..link_len].iter().map(|&c| c as u8).collect();
            assert_eq!(mlink_bytes, b"/tmp/native-target");

            // 5. Multi-page readdir + concurrent unlink (120 files, page size 13) + rmdir!
            let mut bulk_attr = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_mkdir(
                    handle,
                    main_root.ino,
                    b"bulk".as_ptr() as *const c_char,
                    4,
                    0o755,
                    &mut bulk_attr
                ),
                0
            );
            assert_eq!(bulk_attr.nlink, 1);
            for i in 0..120usize {
                let fname = format!("item_{i:03}.txt");
                assert_eq!(
                    layr_vfs_create(
                        handle,
                        bulk_attr.ino,
                        fname.as_ptr() as *const c_char,
                        fname.len(),
                        0o644,
                        std::ptr::null_mut()
                    ),
                    0
                );
            }

            let mut deleted = HashSet::new();
            let mut cookie = 0u64;
            let mut page_buf = [LayrVfsDirEntry::default(); 13];
            loop {
                let mut count = 0usize;
                let mut eof = 0u8;
                assert_eq!(
                    layr_vfs_readdir_v2(handle, bulk_attr.ino, cookie, page_buf.as_mut_ptr(), page_buf.len(), &mut count, &mut eof),
                    0
                );
                for entry in &page_buf[..count] {
                    let n = entry_name(entry);
                    assert!(deleted.insert(n.clone()), "duplicate dir entry {n}");
                    assert_eq!(
                        layr_vfs_unlink(
                            handle,
                            bulk_attr.ino,
                            n.as_ptr() as *const c_char,
                            n.len()
                        ),
                        0
                    );
                    cookie = entry.cookie;
                }
                if eof != 0 {
                    // FSKit EOF-confirmation probe at final cookie must succeed with count == 0, eof == 1.
                    let mut confirm_count = 99usize;
                    let mut confirm_eof = 0u8;
                    assert_eq!(
                        layr_vfs_readdir_v2(handle, bulk_attr.ino, cookie, page_buf.as_mut_ptr(), page_buf.len(), &mut confirm_count, &mut confirm_eof),
                        0
                    );
                    assert_eq!(confirm_count, 0);
                    assert_eq!(confirm_eof, 1);
                    break;
                }
            }
            assert_eq!(deleted.len(), 120);

            // Cookies this library never produces (reserved for `.`/`..`, or overflowed) return -EINVAL.
            let mut dummy_cnt = 0usize;
            let mut dummy_eof = 0u8;
            for bad in [5, u64::MAX] {
                assert_eq!(
                    layr_vfs_readdir_v2(handle, bulk_attr.ino, bad, page_buf.as_mut_ptr(), page_buf.len(), &mut dummy_cnt, &mut dummy_eof),
                    -libc::EINVAL
                );
            }

            // Now rmdir("bulk") must succeed cleanly (zero skipped entries!).
            assert_eq!(
                layr_vfs_rmdir(handle, main_root.ino, b"bulk".as_ptr() as *const c_char, 4),
                0
            );

            // 6. 1-ms checkpoint & rollback across destructive mutations.
            let mut cp_epoch = 0u64;
            assert_eq!(
                layr_vfs_checkpoint(
                    handle,
                    cstr("main").as_ptr(),
                    cstr("before-rm").as_ptr(),
                    &mut cp_epoch
                ),
                0
            );
            assert_eq!(
                layr_vfs_unlink(handle, main_root.ino, b"notes.txt".as_ptr() as *const c_char, 9),
                0
            );
            assert_eq!(
                layr_vfs_unlink(handle, main_root.ino, b"README.md".as_ptr() as *const c_char, 9),
                0
            );
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    main_root.ino,
                    b"notes.txt".as_ptr() as *const c_char,
                    9,
                    &mut created
                ),
                -libc::ENOENT
            );

            assert_eq!(layr_vfs_rollback(handle, cstr("main").as_ptr(), cp_epoch), 0);
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    main_root.ino,
                    b"notes.txt".as_ptr() as *const c_char,
                    9,
                    &mut created
                ),
                0
            );
            assert_eq!(
                layr_vfs_read(handle, created.ino, 0, buf.as_mut_ptr(), buf.len(), &mut nread),
                0
            );
            assert_eq!(&buf[..nread], b"first");

            // 7. CoW fork_line (`main` -> `forked`) and verify isolation!
            let fork_dir = root.join("line-forked");
            assert_eq!(
                layr_vfs_fork_line(
                    handle,
                    cstr("main").as_ptr(),
                    cstr("forked").as_ptr(),
                    cpath(&fork_dir).as_ptr()
                ),
                0
            );
            let mut fork_root = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    LAYR_VFS_LINES_DIR_INO,
                    b"forked".as_ptr() as *const c_char,
                    6,
                    &mut fork_root
                ),
                0
            );
            let mut fork_notes = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    fork_root.ino,
                    b"notes.txt".as_ptr() as *const c_char,
                    9,
                    &mut fork_notes
                ),
                0
            );
            assert_eq!(
                layr_vfs_read(handle, fork_notes.ino, 0, buf.as_mut_ptr(), buf.len(), &mut nread),
                0
            );
            assert_eq!(&buf[..nread], b"first");
            // Mutate forked copy; source `main/notes.txt` stays untouched.
            assert_eq!(
                layr_vfs_write(handle, fork_notes.ino, 0, b"FORKED!".as_ptr(), 7, &mut nwritten),
                0
            );
            assert_eq!(
                layr_vfs_read(handle, created.ino, 0, buf.as_mut_ptr(), buf.len(), &mut nread),
                0
            );
            assert_eq!(&buf[..nread], b"first");

            // 8. Reclaim with nlookup > 1 on open-unlinked file!
            let mut open_attr = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_create(
                    handle,
                    feat_root.ino,
                    b"open.bin".as_ptr() as *const c_char,
                    8,
                    0o644,
                    &mut open_attr
                ),
                0
            ); // nlookup = 1
            let mut open_attr2 = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    feat_root.ino,
                    b"open.bin".as_ptr() as *const c_char,
                    8,
                    &mut open_attr2
                ),
                0
            ); // nlookup = 2
            assert_eq!(open_attr.ino, open_attr2.ino);
            assert_eq!(
                layr_vfs_write(handle, open_attr.ino, 0, b"alive".as_ptr(), 5, &mut nwritten),
                0
            );
            assert_eq!(
                layr_vfs_unlink(handle, feat_root.ino, b"open.bin".as_ptr() as *const c_char, 8),
                0
            );
            // Still readable while nlookup == 2
            assert_eq!(
                layr_vfs_read(handle, open_attr.ino, 0, buf.as_mut_ptr(), buf.len(), &mut nread),
                0
            );
            assert_eq!(&buf[..nread], b"alive");
            // Partial reclaim(1) -> nlookup drops 2 -> 1 -> STILL alive!
            assert_eq!(layr_vfs_reclaim(handle, open_attr.ino, 1), 0);
            assert_eq!(
                layr_vfs_read(handle, open_attr.ino, 0, buf.as_mut_ptr(), buf.len(), &mut nread),
                0
            );
            assert_eq!(&buf[..nread], b"alive");
            // Final reclaim(1) -> nlookup drops 1 -> 0 -> freed!
            assert_eq!(layr_vfs_reclaim(handle, open_attr.ino, 1), 0);
            let mut gone = LayrVfsAttr::default();
            assert_eq!(layr_vfs_getattr(handle, open_attr.ino, &mut gone), -libc::ENOENT);

            // 9. statfs, remove_run, remove_line, and error-path checks (zero panics!).
            let mut stfs = LayrVfsStatFs::default();
            assert_eq!(layr_vfs_statfs(handle, &mut stfs), 0);
            assert!(stfs.bsize > 0);
            assert!(stfs.namelen >= 255);

            assert_eq!(layr_vfs_remove_run(handle, cstr("run-1").as_ptr()), 0);
            assert_eq!(layr_vfs_remove_run(handle, cstr("run-1").as_ptr()), -libc::ENOENT);
            assert_eq!(layr_vfs_remove_line(handle, cstr("forked").as_ptr()), 0);
            assert_eq!(layr_vfs_remove_line(handle, cstr("forked").as_ptr()), -libc::ENOENT);

            // Read-only mutations at project root return -EROFS.
            assert_eq!(
                layr_vfs_create(
                    handle,
                    LAYR_VFS_PROJECT_ROOT_INO,
                    b"nope".as_ptr() as *const c_char,
                    4,
                    0o644,
                    std::ptr::null_mut()
                ),
                -libc::EROFS
            );

            // Null handle / invalid pointers return -EINVAL without panicking.
            assert_eq!(layr_vfs_getattr(std::ptr::null_mut(), 1, &mut gone), -libc::EINVAL);
            assert_eq!(layr_vfs_getattr(handle, 1, std::ptr::null_mut()), -libc::EINVAL);
            assert_eq!(layr_vfs_statfs(handle, std::ptr::null_mut()), -libc::EINVAL);
            assert!(layr_vfs_project_open(std::ptr::null(), c_proj.as_ptr(), 0).is_null());

            // 10. Close handle (and verify NULL close is a safe no-op).
            layr_vfs_project_close(handle);
            layr_vfs_project_close(std::ptr::null_mut());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn c_abi_xattrs_open_for_write_and_version() {
        let root = tmp_dir("xattr-abi");
        let project_dir = root.join("proj");
        std::fs::create_dir_all(&project_dir).unwrap();
        assert_eq!(layr_vfs_abi_version(), LAYR_VFS_ABI_VERSION);
        unsafe {
            let h = layr_vfs_project_open(cpath(&root.join("objects")).as_ptr(), cpath(&project_dir).as_ptr(), 1_700_000_000);
            assert!(!h.is_null());
            assert_eq!(layr_vfs_add_line(h, cstr("dev").as_ptr(), cpath(&root.join("dev")).as_ptr(), std::ptr::null(), 0), 0);
            let mut line = LayrVfsAttr::default();
            assert_eq!(layr_vfs_lookup(h, LAYR_VFS_LINES_DIR_INO, b"dev".as_ptr() as *const c_char, 3, &mut line), 0);
            let mut file = LayrVfsAttr::default();
            assert_eq!(layr_vfs_create(h, line.ino, b"f".as_ptr() as *const c_char, 1, 0o644, &mut file), 0);
            let (f, name) = (file.ino, b"user.k");
            let nm = name.as_ptr() as *const c_char;
            let set = |v: &[u8], policy: u32| layr_vfs_setxattr(h, f, nm, name.len(), v.as_ptr(), v.len(), policy);
            let mut len = 0usize;
            let mut buf = [0u8; 16];
            let no_attr = -VfsError::NoXattr.to_errno();

            // Missing attribute; bad arguments.
            assert_eq!(layr_vfs_getxattr(h, f, nm, name.len(), std::ptr::null_mut(), 0, &mut len), no_attr);
            assert_eq!(layr_vfs_getxattr(h, f, nm, name.len(), std::ptr::null_mut(), 0, std::ptr::null_mut()), -libc::EINVAL);
            assert_eq!(layr_vfs_getxattr(h, f, nm, name.len(), std::ptr::null_mut(), 4, &mut len), -libc::EINVAL);
            assert_eq!(layr_vfs_listxattr(h, f, std::ptr::null_mut(), 4, &mut len), -libc::EINVAL);
            assert_eq!(layr_vfs_setxattr(h, f, nm, name.len(), std::ptr::null(), 3, 0), -libc::EINVAL);
            assert_eq!(set(b"v", 9), -libc::EINVAL);
            assert_eq!(layr_vfs_setxattr(h, f, b"a\0b".as_ptr() as *const c_char, 3, b"v".as_ptr(), 1, 0), -libc::EINVAL);

            // The four policies.
            assert_eq!(set(b"v", LAYR_VFS_XATTR_REPLACE), no_attr);
            assert_eq!(set(b"v", LAYR_VFS_XATTR_DELETE), no_attr);
            assert_eq!(set(b"first", LAYR_VFS_XATTR_CREATE), 0);
            assert_eq!(set(b"v", LAYR_VFS_XATTR_CREATE), -libc::EEXIST);
            assert_eq!(set(b"second", LAYR_VFS_XATTR_REPLACE), 0);
            assert_eq!(set(b"third!", LAYR_VFS_XATTR_SET), 0);

            // Size query, a short buffer, then the value.
            assert_eq!(layr_vfs_getxattr(h, f, nm, name.len(), std::ptr::null_mut(), 0, &mut len), -libc::ERANGE);
            assert_eq!(len, 6);
            assert_eq!(layr_vfs_getxattr(h, f, nm, name.len(), buf.as_mut_ptr(), 2, &mut len), -libc::ERANGE);
            assert_eq!(layr_vfs_getxattr(h, f, nm, name.len(), buf.as_mut_ptr(), buf.len(), &mut len), 0);
            assert_eq!(&buf[..len], b"third!");
            assert_eq!(layr_vfs_listxattr(h, f, std::ptr::null_mut(), 0, &mut len), -libc::ERANGE);
            assert_eq!(layr_vfs_listxattr(h, f, buf.as_mut_ptr(), buf.len(), &mut len), 0);
            assert_eq!(&buf[..len], b"user.k\0");
            assert_eq!(set(&[], LAYR_VFS_XATTR_DELETE), 0);
            assert_eq!(layr_vfs_listxattr(h, f, std::ptr::null_mut(), 0, &mut len), 0);
            assert_eq!(len, 0);

            // Synthetic directories have no attributes; unknown items are not found.
            assert_eq!(layr_vfs_getxattr(h, LAYR_VFS_LINES_DIR_INO, nm, name.len(), std::ptr::null_mut(), 0, &mut len), no_attr);
            assert_eq!(layr_vfs_listxattr(h, 99, std::ptr::null_mut(), 0, &mut len), -libc::ENOENT);

            // Opening for write is idempotent and refused on directories.
            assert_eq!(layr_vfs_set_open_for_write(h, f, 1), 0);
            assert_eq!(layr_vfs_set_open_for_write(h, f, 1), 0);
            assert_eq!(layr_vfs_set_open_for_write(h, f, 0), 0);
            assert_eq!(layr_vfs_set_open_for_write(h, f, 0), 0);
            assert_eq!(layr_vfs_set_open_for_write(h, line.ino, 1), -libc::EISDIR);
            assert_eq!(layr_vfs_set_open_for_write(std::ptr::null_mut(), f, 1), -libc::EINVAL);

            // readdir_v2: cookies resume after the last entry returned.
            let mut ents = [LayrVfsDirEntry::default(); 1];
            let (mut count, mut eof) = (0usize, 0u8);
            assert_eq!(layr_vfs_readdir_v2(h, line.ino, 0, ents.as_mut_ptr(), 1, &mut count, &mut eof), 0);
            assert_eq!((count, entry_name(&ents[0])), (1, "f".to_string()));
            let after = ents[0].cookie;
            assert_eq!(layr_vfs_readdir_v2(h, line.ino, after, ents.as_mut_ptr(), 1, &mut count, &mut eof), 0);
            assert_eq!((count, eof), (0, 1));
            assert_eq!(layr_vfs_readdir_v2(h, line.ino, 0, ents.as_mut_ptr(), 0, &mut count, &mut eof), -libc::EINVAL);
            layr_vfs_project_close(h);
        }
    }

    #[test]
    fn c_abi_eof_tail_retry_readlink_erange_and_error_contracts() {
        let root = tmp_dir("edges");
        let objects_dir = root.join("objects");
        let project_dir = root.join("proj");
        std::fs::create_dir_all(&project_dir).unwrap();

        unsafe {
            let handle = layr_vfs_project_open(
                cpath(&objects_dir).as_ptr(),
                cpath(&project_dir).as_ptr(),
                1_700_000_000,
            );
            assert!(!handle.is_null());

            // Bad JSON & unknown layer kind -> -EINVAL
            assert_eq!(
                layr_vfs_add_line(
                    handle,
                    cstr("bad").as_ptr(),
                    cpath(&root.join("bad")).as_ptr(),
                    cstr("{not json").as_ptr(),
                    0
                ),
                -libc::EINVAL
            );
            assert_eq!(
                layr_vfs_add_line(
                    handle,
                    cstr("bad2").as_ptr(),
                    cpath(&root.join("bad2")).as_ptr(),
                    cstr(r#"[{"kind":"bogus","name":"x","root_tree":"00"}]"#).as_ptr(),
                    0
                ),
                -libc::EINVAL
            );

            // Valid empty line
            assert_eq!(
                layr_vfs_add_line(
                    handle,
                    cstr("dev").as_ptr(),
                    cpath(&root.join("dev")).as_ptr(),
                    std::ptr::null(),
                    0
                ),
                0
            );
            let mut dev_root = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    LAYR_VFS_LINES_DIR_INO,
                    b"dev".as_ptr() as *const c_char,
                    3,
                    &mut dev_root
                ),
                0
            );

            // Create 10 files so a 64-entry readdir hits eof=1 on call 1.
            for i in 0..10usize {
                let name = format!("f{i:02}.txt");
                assert_eq!(
                    layr_vfs_create(
                        handle,
                        dev_root.ino,
                        name.as_ptr() as *const c_char,
                        name.len(),
                        0o644,
                        std::ptr::null_mut()
                    ),
                    0
                );
            }
            let mut buf = [LayrVfsDirEntry::default(); 64];
            let mut cnt = 0usize;
            let mut eof = 0u8;
            assert_eq!(layr_vfs_readdir_v2(handle, dev_root.ino, 0, buf.as_mut_ptr(), buf.len(), &mut cnt, &mut eof), 0);
            assert_eq!(cnt, 10);
            assert_eq!(eof, 1);
            let first: Vec<String> = buf[..cnt].iter().map(entry_name).collect();

            // Simulate FSKit packer filling after 4 entries: resume at the 4th entry's cookie.
            let mut cnt2 = 0usize;
            let mut eof2 = 0u8;
            assert_eq!(layr_vfs_readdir_v2(handle, dev_root.ino, buf[3].cookie, buf.as_mut_ptr(), buf.len(), &mut cnt2, &mut eof2), 0);
            assert_eq!(cnt2, 6);
            assert_eq!(eof2, 1);
            assert_eq!(entry_name(&buf[0]), first[4]);

            // Symlink readlink buffer too small -> -ERANGE with exact required length.
            let mut sym = LayrVfsAttr::default();
            let target = "a/very/long/symlink/target/path";
            assert_eq!(
                layr_vfs_symlink(
                    handle,
                    dev_root.ino,
                    b"lnk".as_ptr() as *const c_char,
                    3,
                    target.as_ptr() as *const c_char,
                    target.len(),
                    &mut sym
                ),
                0
            );
            let mut tiny = [0 as c_char; 4];
            let mut need = 0usize;
            assert_eq!(
                layr_vfs_readlink(handle, sym.ino, tiny.as_mut_ptr(), tiny.len(), &mut need),
                -libc::ERANGE
            );
            assert_eq!(need, target.len());

            // Unsupported rename flag -> -ENOTSUP; invalid UTF-8 name -> -EINVAL.
            assert_eq!(
                layr_vfs_rename(
                    handle,
                    dev_root.ino,
                    b"lnk".as_ptr() as *const c_char,
                    3,
                    dev_root.ino,
                    b"lnk2".as_ptr() as *const c_char,
                    4,
                    0x8000
                ),
                -libc::ENOTSUP
            );
            let bad_utf8: [u8; 2] = [0xFF, 0xFE];
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    dev_root.ino,
                    bad_utf8.as_ptr() as *const c_char,
                    bad_utf8.len(),
                    &mut sym
                ),
                -libc::EINVAL
            );

            // Missing line for managed_link / checkpoint / rollback -> -ENOENT.
            assert_eq!(
                layr_vfs_set_managed_link(
                    handle,
                    cstr("missing").as_ptr(),
                    cstr("target").as_ptr(),
                    cstr("/tmp").as_ptr()
                ),
                -libc::ENOENT
            );
            assert_eq!(
                layr_vfs_checkpoint(
                    handle,
                    cstr("missing").as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut()
                ),
                -libc::ENOENT
            );
            assert_eq!(layr_vfs_rollback(handle, cstr("missing").as_ptr(), 1), -libc::ENOENT);

            layr_vfs_project_close(handle);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    fn unix_http_request(
        sock_path: &Path,
        method: &str,
        target: &str,
        body: Option<&serde_json::Value>,
    ) -> (u16, serde_json::Value) {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        let mut stream = UnixStream::connect(sock_path).expect("connect to control socket");
        let payload = body
            .map(|v| serde_json::to_vec(v).unwrap())
            .unwrap_or_default();
        let req = format!(
            "{method} {target} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        if !payload.is_empty() {
            stream.write_all(&payload).unwrap();
        }
        stream.flush().unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let sep = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response header separator");
        let header_str = std::str::from_utf8(&raw[..sep]).unwrap();
        let status_line = header_str.lines().next().unwrap();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let json_body: serde_json::Value =
            serde_json::from_slice(&raw[sep + 4..]).expect("JSON response body");
        (status, json_body)
    }

    #[test]
    fn unix_socket_control_server_end_to_end_http_and_live_vfs() {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        // Use /tmp directly so Unix socket path stays well below macOS 104-byte SUN_LEN limit.
        let root = PathBuf::from(format!("/tmp/layr2-ctrl-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let objects_dir = root.join("objects");
        let project_dir = root.join("proj");
        std::fs::create_dir_all(&project_dir).unwrap();

        // Populate two Git trees (v1 and v2) in ObjectPool for add-line and switch-base tests.
        let pool = ObjectPool::open(&objects_dir).unwrap();
        let blob_v1 = pool
            .put_git_object(GitObjKind::Blob, b"hello v1\n")
            .unwrap();
        let tree_v1 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry {
                    mode: 0o100644,
                    name: "app.txt".into(),
                    oid: blob_v1,
                }]),
            )
            .unwrap();
        let blob_v2 = pool
            .put_git_object(GitObjKind::Blob, b"hello v2 switched\n")
            .unwrap();
        let tree_v2 = pool
            .put_git_object(
                GitObjKind::Tree,
                &encode_git_tree(&[GitTreeEntry {
                    mode: 0o100644,
                    name: "app.txt".into(),
                    oid: blob_v2,
                }]),
            )
            .unwrap();

        let baseline = 1_700_000_000i64;
        let layers_v1 = serde_json::json!([{
            "kind": "git",
            "name": "main",
            "root_tree": tree_v1.to_hex(),
            "default_mtime": baseline
        }])
        .to_string();
        let layers_v2 = serde_json::json!([{
            "kind": "git",
            "name": "main",
            "root_tree": tree_v2.to_hex(),
            "default_mtime": baseline + 10
        }])
        .to_string();

        let sock_path = project_dir.join("layrfs2.sock");
        let line_main_dir = root.join("line-main");
        let line_fork_dir = root.join("line-fork");
        let run_dir = root.join("run-ci");

        unsafe {
            let handle = layr_vfs_project_open(
                cpath(&objects_dir).as_ptr(),
                cpath(&project_dir).as_ptr(),
                baseline,
            );
            assert!(!handle.is_null());

            // Start control server at default <project_dir>/layrfs2.sock (NULL sock_path).
            assert_eq!(layr_vfs_project_start_control(handle, std::ptr::null()), 0);
            assert!(sock_path.exists());

            // 1. GET /_host/health (initially empty).
            let (st, health) = unix_http_request(&sock_path, "GET", "/_host/health", None);
            assert_eq!(st, 200);
            assert_eq!(health["vfs_backend"], "macos-fskit");
            assert_eq!(health["pid"].as_u64(), Some(std::process::id() as u64));
            assert_eq!(health["mounted_lines"], serde_json::json!([]));
            assert_eq!(health["mounted_runs"], serde_json::json!([]));

            // 2. POST /_host/add-line with managed_links & optional write_policy field.
            let (st, added) = unix_http_request(
                &sock_path,
                "POST",
                "/_host/add-line",
                Some(&serde_json::json!({
                    "line_name": "main",
                    "state_dir": line_main_dir.to_str().unwrap(),
                    "layers_json": layers_v1,
                    "baseline_mtime": baseline,
                    "managed_links": { "target": "/tmp/layr-managed-target" },
                    "write_policy": { "mode": "allow" }
                })),
            );
            assert_eq!(st, 200, "add-line failed: {added}");
            assert_eq!(added["ok"], true);

            // POST /_host/add-run and verify health reports both line and run.
            let (st, added_run) = unix_http_request(
                &sock_path,
                "POST",
                "/_host/add-run",
                Some(&serde_json::json!({
                    "run_name": "ci-1",
                    "state_dir": run_dir.to_str().unwrap(),
                    "layers_json": layers_v1,
                    "baseline_mtime": baseline,
                    "managed_links": {}
                })),
            );
            assert_eq!(st, 200, "add-run failed: {added_run}");
            let (st, health) = unix_http_request(&sock_path, "GET", "/_host/health", None);
            assert_eq!(st, 200);
            assert_eq!(health["mounted_lines"], serde_json::json!(["main"]));
            assert_eq!(health["mounted_runs"], serde_json::json!(["ci-1"]));

            // Verify live VFS sees /lines/main/app.txt and managed link `target`.
            let mut main_root = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    LAYR_VFS_LINES_DIR_INO,
                    b"main".as_ptr() as *const c_char,
                    4,
                    &mut main_root
                ),
                0
            );
            let mut app_attr = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    main_root.ino,
                    b"app.txt".as_ptr() as *const c_char,
                    7,
                    &mut app_attr
                ),
                0
            );
            let mut buf = [0u8; 64];
            let mut nread = 0usize;
            assert_eq!(
                layr_vfs_read(handle, app_attr.ino, 0, buf.as_mut_ptr(), buf.len(), &mut nread),
                0
            );
            assert_eq!(&buf[..nread], b"hello v1\n");

            let mut mlink = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    main_root.ino,
                    b"target".as_ptr() as *const c_char,
                    6,
                    &mut mlink
                ),
                0
            );
            assert_eq!(mlink.file_type, LAYR_VFS_TYPE_SYMLINK);

            // Mutate app.txt via C ABI, then checkpoint over Unix socket!
            let mut nwritten = 0usize;
            assert_eq!(
                layr_vfs_write(handle, app_attr.ino, 0, b"saved-v1\n".as_ptr(), 9, &mut nwritten),
                0
            );
            let (st, ckpt) = unix_http_request(
                &sock_path,
                "POST",
                "/_host/checkpoint",
                Some(&serde_json::json!({
                    "line_name": "main",
                    "label": "pre-edit"
                })),
            );
            assert_eq!(st, 200, "checkpoint failed: {ckpt}");
            let cp_epoch = ckpt["epoch"].as_u64().expect("epoch u64");

            // Overwrite app.txt destructively, then rollback via HTTP (with omitted epoch -> latest frozen).
            assert_eq!(
                layr_vfs_write(handle, app_attr.ino, 0, b"CORRUPT!!\n".as_ptr(), 10, &mut nwritten),
                0
            );
            let (st, rb) = unix_http_request(
                &sock_path,
                "POST",
                "/_host/rollback",
                Some(&serde_json::json!({ "line_name": "main" })),
            );
            assert_eq!(st, 200, "rollback failed: {rb}");
            assert_eq!(rb["epoch"].as_u64(), Some(cp_epoch));

            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    main_root.ino,
                    b"app.txt".as_ptr() as *const c_char,
                    7,
                    &mut app_attr
                ),
                0
            );
            assert_eq!(
                layr_vfs_read(handle, app_attr.ino, 0, buf.as_mut_ptr(), buf.len(), &mut nread),
                0
            );
            assert_eq!(&buf[..nread], b"saved-v1\n");

            // 3. POST /_host/fork-line -> edit app.txt in fork -> verify GET /_host/who-else.
            let (st, forked) = unix_http_request(
                &sock_path,
                "POST",
                "/_host/fork-line",
                Some(&serde_json::json!({
                    "src_line": "main",
                    "dst_line": "feat",
                    "dst_state_dir": line_fork_dir.to_str().unwrap()
                })),
            );
            assert_eq!(st, 200, "fork-line failed: {forked}");

            let mut feat_root = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    LAYR_VFS_LINES_DIR_INO,
                    b"feat".as_ptr() as *const c_char,
                    4,
                    &mut feat_root
                ),
                0
            );
            let mut feat_app = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    feat_root.ino,
                    b"app.txt".as_ptr() as *const c_char,
                    7,
                    &mut feat_app
                ),
                0
            );
            assert_eq!(
                layr_vfs_write(handle, feat_app.ino, 0, b"feat-mod\n".as_ptr(), 9, &mut nwritten),
                0
            );

            let (st, who) =
                unix_http_request(&sock_path, "GET", "/_host/who-else?path=app.txt", None);
            assert_eq!(st, 200, "who-else failed: {who}");
            assert_eq!(who["write_dirty_tracking"], true);
            assert_eq!(who["tracks_writable_opens"], false);
            assert_eq!(who["dirty_lines"], serde_json::json!(["feat", "main"]));
            let (st_bad, _) = unix_http_request(&sock_path, "GET", "/_host/overlaps", None);
            assert_eq!(st_bad, 400);
            let (st_ov, ov) = unix_http_request(&sock_path, "GET", "/_host/overlaps?line=main", None);
            assert_eq!(st_ov, 200, "overlaps failed: {ov}");
            assert_eq!(ov["overlaps"]["app.txt"], serde_json::json!(["feat"]));
            // Every line's lower trees and dirty paths in one reply, for the overlap radar.
            let (st, live) = unix_http_request(&sock_path, "GET", "/_host/live-dirty", None);
            assert_eq!(st, 200, "live-dirty failed: {live}");
            for line in ["main", "feat"] {
                let one = &live["lines"][line];
                assert!(one["dirty_paths"].as_array().unwrap().iter().any(|p| p == "app.txt"), "{line}: {live}");
                assert!(one["lower"].as_object().is_some_and(|l| !l.is_empty()), "{line}: {live}");
            }

            // 4. GET /_host/fsmonitor (initial + incremental after creating a new file).
            let (st, fsm1) = unix_http_request(
                &sock_path,
                "GET",
                "/_host/fsmonitor?line=main&token=0",
                None,
            );
            assert_eq!(st, 200, "fsmonitor failed: {fsm1}");
            let tok1 = fsm1["token"].as_str().unwrap().to_string();
            assert!(fsm1["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "app.txt"));

            let mut new_file = LayrVfsAttr::default();
            assert_eq!(
                layr_vfs_create(
                    handle,
                    main_root.ino,
                    b"added.rs".as_ptr() as *const c_char,
                    8,
                    0o644,
                    &mut new_file
                ),
                0
            );
            let (st, fsm2) = unix_http_request(
                &sock_path,
                "GET",
                &format!("/_host/fsmonitor?line=main&token={tok1}"),
                None,
            );
            assert_eq!(st, 200, "fsmonitor incremental failed: {fsm2}");
            assert_eq!(fsm2["paths"], serde_json::json!(["added.rs"]));

            // 5. POST /_host/switch-base -> verify live VFS serves v2 content!
            let (st, sw) = unix_http_request(
                &sock_path,
                "POST",
                "/_host/switch-base",
                Some(&serde_json::json!({
                    "line_name": "main",
                    "layers_json": layers_v2,
                    "baseline_mtime": baseline + 10,
                    "reset_upper": true
                })),
            );
            assert_eq!(st, 200, "switch-base failed: {sw}");
            assert_eq!(
                layr_vfs_lookup(
                    handle,
                    main_root.ino,
                    b"app.txt".as_ptr() as *const c_char,
                    7,
                    &mut app_attr
                ),
                0
            );
            assert_eq!(
                layr_vfs_read(handle, app_attr.ino, 0, buf.as_mut_ptr(), buf.len(), &mut nread),
                0
            );
            assert_eq!(&buf[..nread], b"hello v2 switched\n");

            // 6. POST /_host/remove-run & POST /_host/remove-line.
            let (st, rm_run) = unix_http_request(
                &sock_path,
                "POST",
                "/_host/remove-run",
                Some(&serde_json::json!({ "run_name": "ci-1" })),
            );
            assert_eq!(st, 200, "remove-run failed: {rm_run}");
            let (st, rm_feat) = unix_http_request(
                &sock_path,
                "POST",
                "/_host/remove-line",
                Some(&serde_json::json!({ "line_name": "feat" })),
            );
            assert_eq!(st, 200, "remove-line failed: {rm_feat}");
            let (st, health2) = unix_http_request(&sock_path, "GET", "/_host/health", None);
            assert_eq!(st, 200);
            assert_eq!(health2["mounted_lines"], serde_json::json!(["main"]));
            assert_eq!(health2["mounted_runs"], serde_json::json!([]));

            // 7. Stop control server and close project -> socket file cleanly removed!
            assert_eq!(layr_vfs_project_stop_control(handle), 0);
            assert!(!sock_path.exists(), "socket file must be removed on stop");

            // Also verify Drop / layr_vfs_project_close cleans up if still running.
            assert_eq!(
                layr_vfs_project_start_control(handle, cpath(&sock_path).as_ptr()),
                0
            );
            assert!(sock_path.exists());
            layr_vfs_project_close(handle);
            assert!(!sock_path.exists(), "socket file must be removed on close");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn c_abi_v3_bundled_attrs_and_uninit_readdir_v3_roundtrip() {
        use std::mem::MaybeUninit;
        assert_eq!(layr_vfs_abi_version(), 3);
        let root = std::env::temp_dir().join(format!(
            "layr2-fskit-v3-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let objects_dir = root.join("objects");
        let proj_dir = root.join("proj");
        let line_dir = proj_dir.join("lines/main");
        std::fs::create_dir_all(&line_dir).unwrap();
        let _pool = ObjectPool::open(&objects_dir).unwrap();

        unsafe {
            let h = layr_vfs_project_open(cpath(&objects_dir).as_ptr(), cpath(&proj_dir).as_ptr(), 1_700_000_000);
            assert!(!h.is_null());
            assert_eq!(layr_vfs_add_line(h, c"main".as_ptr(), cpath(&line_dir).as_ptr(), c"[]".as_ptr(), 1_700_000_000), 0);

            let mut main_root = LayrVfsAttr::default();
            assert_eq!(layr_vfs_lookup(h, LAYR_VFS_LINES_DIR_INO, c"main".as_ptr(), 4, &mut main_root), 0);

            // create_v2 + write_v2 + read_v2
            let (mut file_attr, mut dir_attr) = (LayrVfsAttr::default(), LayrVfsAttr::default());
            assert_eq!(layr_vfs_create_v2(h, main_root.ino, c"f.txt".as_ptr(), 5, 0o644, &mut file_attr, &mut dir_attr), 0);
            assert_eq!(dir_attr.ino, main_root.ino);
            let mut written = 0usize;
            let mut after_write = LayrVfsAttr::default();
            assert_eq!(layr_vfs_write_v2(h, file_attr.ino, 0, b"hello v3".as_ptr(), 8, &mut written, &mut after_write), 0);
            assert_eq!((written, after_write.size), (8, 8));
            let mut buf = [MaybeUninit::<u8>::uninit(); 32];
            let mut read_n = 0usize;
            let mut after_read = LayrVfsAttr::default();
            assert_eq!(layr_vfs_read_v2(h, file_attr.ino, 0, buf.as_mut_ptr().cast(), buf.len(), &mut read_n, &mut after_read), 0);
            let read_slice = std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), read_n);
            assert_eq!((read_slice, after_read.size), (&b"hello v3"[..], 8));

            // mkdir_v2 + symlink_v2
            let (mut sub_attr, mut sub_parent) = (LayrVfsAttr::default(), LayrVfsAttr::default());
            assert_eq!(layr_vfs_mkdir_v2(h, main_root.ino, c"sub".as_ptr(), 3, 0o755, &mut sub_attr, &mut sub_parent), 0);
            assert_eq!((sub_attr.file_type, sub_parent.ino), (LAYR_VFS_TYPE_DIRECTORY, main_root.ino));
            let (mut link_attr, mut link_parent) = (LayrVfsAttr::default(), LayrVfsAttr::default());
            assert_eq!(layr_vfs_symlink_v2(h, main_root.ino, c"lnk".as_ptr(), 3, c"f.txt".as_ptr(), 5, &mut link_attr, &mut link_parent), 0);
            assert_eq!((link_attr.file_type, link_parent.ino), (LAYR_VFS_TYPE_SYMLINK, main_root.ino));

            // readdir_v3 writing into uninitialized buffers (matches Swift withUnsafeTemporaryAllocation)
            let mut entries = [MaybeUninit::<LayrVfsDirEntry>::uninit(); 16];
            let mut attrs = [MaybeUninit::<LayrVfsAttr>::uninit(); 16];
            let (mut count, mut eof) = (0usize, 0u8);
            assert_eq!(
                layr_vfs_readdir_v3(
                    h, main_root.ino, 0,
                    entries.as_mut_ptr().cast(), attrs.as_mut_ptr().cast(),
                    entries.len(), &mut count, &mut eof
                ),
                0
            );
            assert_eq!((count, eof), (3, 1));
            let mut found = std::collections::BTreeMap::new();
            for i in 0..count {
                let e = entries[i].assume_init();
                let a = attrs[i].assume_init();
                let name = std::str::from_utf8(std::slice::from_raw_parts(e.name.as_ptr().cast(), e.name_len as usize)).unwrap().to_owned();
                assert_eq!(a.ino, e.ino);
                found.insert(name, (e.file_type, a.size));
            }
            assert_eq!(found.get("f.txt"), Some(&(LAYR_VFS_TYPE_REGULAR, 8)));
            assert_eq!(found.get("sub").map(|v| v.0), Some(LAYR_VFS_TYPE_DIRECTORY));
            assert_eq!(found.get("lnk").map(|v| v.0), Some(LAYR_VFS_TYPE_SYMLINK));

            // unlink_v2 + rmdir_v2
            let (mut rm_attr, mut rm_dir) = (LayrVfsAttr::default(), LayrVfsAttr::default());
            assert_eq!(layr_vfs_unlink_v2(h, main_root.ino, c"f.txt".as_ptr(), 5, &mut rm_attr, &mut rm_dir), 0);
            assert_eq!((rm_attr.ino, rm_attr.nlink, rm_dir.ino), (file_attr.ino, 0, main_root.ino));
            assert_eq!(layr_vfs_rmdir_v2(h, main_root.ino, c"sub".as_ptr(), 3, &mut rm_attr, &mut rm_dir), 0);
            assert_eq!((rm_attr.ino, rm_attr.nlink, rm_dir.ino), (sub_attr.ino, 0, main_root.ino));

            layr_vfs_project_close(h);
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
