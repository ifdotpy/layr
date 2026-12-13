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
    TreeCache, VfsError, LINES_DIR_INO, PROJECT_ROOT_INO, RUNS_DIR_INO,
};
use libc::{c_char, c_int};
use std::collections::{HashMap, VecDeque};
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

pub const LAYR_VFS_SETATTR_MODE: u32 = 1 << 0;
pub const LAYR_VFS_SETATTR_SIZE: u32 = 1 << 1;
pub const LAYR_VFS_SETATTR_MTIME: u32 = 1 << 2;
pub const LAYR_VFS_SETATTR_ATIME: u32 = 1 << 3;

pub const LAYR_VFS_RENAME_NOREPLACE: u32 = 1 << 0;

/// Maximum valid directory cursor cookie (matches `layr-vfs-core::readdir`).
const MAX_VALID_COOKIE: u64 = 1u64 << 48;

/// Bounded LRU capacity for EOF tail pages (allows FSKit partial-packer retry and
/// final EOF-confirmation calls after `ReaddirCache` evicts an EOF cursor).
const EOF_TAIL_CACHE_CAPACITY: usize = 128;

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
    pub _pad: u32,
    pub ctime_sec: i64,
    pub atime_sec: i64,
}

impl From<FileAttr> for LayrVfsAttr {
    fn from(a: FileAttr) -> Self {
        let posix_mode = a.posix_mode();
        Self {
            ino: a.ino,
            generation: a.generation,
            size: a.size,
            blocks: a.blocks,
            mtime_sec: a.mtime,
            mtime_nsec: a.mtime_nsec,
            file_type: file_type_to_c(a.kind),
            mode: a.mode,
            posix_mode,
            nlink: a.nlink,
            uid: a.uid,
            gid: a.gid,
            _pad: 0,
            ctime_sec: a.ctime,
            atime_sec: a.atime,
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
        Self {
            ino: 0,
            cookie: 0,
            file_type: 0,
            name_len: 0,
            name: [0; LAYR_VFS_MAX_NAME_LEN],
        }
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
            blocks: s.blocks,
            bfree: s.bfree,
            bavail: s.bavail,
            files: s.files,
            ffree: s.ffree,
            bsize: s.bsize,
            namelen: s.namelen,
            frsize: s.frsize,
            _pad: 0,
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
        SetAttr {
            mode: if self.valid_mask & LAYR_VFS_SETATTR_MODE != 0 {
                Some(self.mode)
            } else {
                None
            },
            size: if self.valid_mask & LAYR_VFS_SETATTR_SIZE != 0 {
                Some(self.size)
            } else {
                None
            },
            mtime: if self.valid_mask & LAYR_VFS_SETATTR_MTIME != 0 {
                Some(self.mtime_sec)
            } else {
                None
            },
            mtime_nsec: if self.valid_mask & LAYR_VFS_SETATTR_MTIME != 0 {
                Some(self.mtime_nsec)
            } else {
                None
            },
            atime: if self.valid_mask & LAYR_VFS_SETATTR_ATIME != 0 {
                Some(self.atime_sec)
            } else {
                None
            },
        }
    }
}

struct EofTailSlot {
    start_cookie: u64,
    end_cookie: u64,
    entries: Vec<DirEntry>,
    stamp: u64,
}

/// Small bounded cache retaining the final page of an `eof == true` readdir response
/// keyed by `(dir_ino, verifier)` so FSKit's partial-packer retries and EOF-confirmation
/// probe succeed without re-enumerating the directory or spuriously returning `-ESTALE`.
struct EofTailCache {
    map: HashMap<(u64, u64), EofTailSlot>,
    order: VecDeque<((u64, u64), u64)>,
    next_stamp: u64,
}

impl EofTailCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            next_stamp: 1,
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    fn insert(&mut self, dir_ino: u64, verifier: u64, start_cookie: u64, entries: Vec<DirEntry>) {
        let end_cookie = entries
            .last()
            .map(|e| e.cookie)
            .unwrap_or(start_cookie);
        let stamp = self.next_stamp;
        self.next_stamp = self.next_stamp.wrapping_add(1).max(1);
        let key = (dir_ino, verifier);
        self.map.insert(
            key,
            EofTailSlot {
                start_cookie,
                end_cookie,
                entries,
                stamp,
            },
        );
        self.order.push_back((key, stamp));
        while self.map.len() > EOF_TAIL_CACHE_CAPACITY {
            if let Some((cand_key, cand_stamp)) = self.order.pop_front() {
                let stale = self
                    .map
                    .get(&cand_key)
                    .map(|s| s.stamp != cand_stamp)
                    .unwrap_or(true);
                if !stale {
                    self.map.remove(&cand_key);
                }
            } else {
                break;
            }
        }
    }

    fn read_tail(
        &mut self,
        dir_ino: u64,
        cookie: u64,
        verifier: u64,
        max_entries: usize,
    ) -> Result<(Vec<DirEntry>, bool), VfsError> {
        if cookie > MAX_VALID_COOKIE {
            return Err(VfsError::InvalidCookie);
        }
        let key = (dir_ino, verifier);
        let Some(slot) = self.map.get(&key) else {
            return Err(VfsError::InvalidVerifier);
        };
        if cookie < slot.start_cookie || cookie > slot.end_cookie {
            return Err(VfsError::InvalidCookie);
        }
        if cookie == slot.end_cookie {
            // Final EOF confirmation from FSKit; release slot now.
            self.map.remove(&key);
            return Ok((Vec::new(), true));
        }
        let offset = (cookie - slot.start_cookie) as usize;
        if offset >= slot.entries.len() {
            self.map.remove(&key);
            return Ok((Vec::new(), true));
        }
        let end = offset.saturating_add(max_entries).min(slot.entries.len());
        let slice = slot.entries[offset..end].to_vec();
        let eof = end >= slot.entries.len();
        Ok((slice, eof))
    }
}

pub(crate) struct ProjectState {
    pub(crate) project: ProjectVfs,
    pub(crate) pool: ObjectPool,
    pub(crate) project_dir: PathBuf,
    pub(crate) default_baseline_mtime: i64,
    pub(crate) eof_tails: Mutex<EofTailCache>,
}

impl ProjectState {
    pub(crate) fn effective_baseline(&self, baseline_mtime: i64) -> i64 {
        if baseline_mtime == 0 {
            self.default_baseline_mtime
        } else {
            baseline_mtime
        }
    }

    pub(crate) fn clear_eof_tails(&self) {
        if let Ok(mut g) = self.eof_tails.lock() {
            g.clear();
        }
    }
}

/// Opaque project handle exposed across the C ABI.
pub struct LayrProjectVfsHandle {
    state: Arc<ProjectState>,
    control: Mutex<Option<control::ControlServer>>,
}

impl Drop for LayrProjectVfsHandle {
    fn drop(&mut self) {
        self.stop_control();
    }
}

impl LayrProjectVfsHandle {
    fn open(objects_root: &Path, project_dir: &Path, baseline_mtime: i64) -> Result<Self, VfsError> {
        let pool = ObjectPool::open(objects_root)?;
        let project_name = project_dir
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("project")
            .to_string();
        let tree_cache = Arc::new(TreeCache::new());
        let project = ProjectVfs::new(project_name, tree_cache);
        let state = Arc::new(ProjectState {
            project,
            pool,
            project_dir: project_dir.to_path_buf(),
            default_baseline_mtime: baseline_mtime,
            eof_tails: Mutex::new(EofTailCache::new()),
        });
        Ok(Self {
            state,
            control: Mutex::new(None),
        })
    }

    fn start_control(&self, sock_path: Option<&Path>) -> Result<(), c_int> {
        let target = sock_path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.state.project_dir.join("layrfs2.sock"));
        let mut guard = self.control.lock().map_err(|_| -libc::EIO)?;
        if let Some(prev) = guard.take() {
            prev.stop();
        }
        let server = control::ControlServer::start(self.state.clone(), target)?;
        *guard = Some(server);
        Ok(())
    }

    fn stop_control(&self) {
        if let Ok(mut guard) = self.control.lock() {
            if let Some(prev) = guard.take() {
                prev.stop();
            }
        }
    }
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
    let code = match err {
        VfsError::InvalidVerifier => libc::ESTALE,
        _ => err.to_errno(),
    };
    -code.abs().max(1)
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

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_project_open(
    objects_root: *const c_char,
    project_dir: *const c_char,
    baseline_mtime: i64,
) -> *mut LayrProjectVfsHandle { unsafe {
    let res = catch_unwind(AssertUnwindSafe(|| -> Option<*mut LayrProjectVfsHandle> {
        let obj_str = cstr_to_str(objects_root).ok()?;
        let proj_str = cstr_to_str(project_dir).ok()?;
        if obj_str.is_empty() || proj_str.is_empty() {
            return None;
        }
        let handle = LayrProjectVfsHandle::open(
            Path::new(obj_str),
            Path::new(proj_str),
            baseline_mtime,
        )
        .ok()?;
        Some(Box::into_raw(Box::new(handle)))
    }));
    res.ok().flatten().unwrap_or(std::ptr::null_mut())
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_project_close(handle: *mut LayrProjectVfsHandle) { unsafe {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let boxed = Box::from_raw(handle);
        drop(boxed);
    }));
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_project_start_control(
    handle: *mut LayrProjectVfsHandle,
    sock_path: *const c_char,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = handle.as_ref().ok_or(-libc::EINVAL)?;
        let path_opt = if sock_path.is_null() {
            None
        } else {
            let s = cstr_to_str(sock_path)?;
            if s.is_empty() {
                None
            } else {
                Some(Path::new(s))
            }
        };
        h.start_control(path_opt)
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_project_stop_control(
    handle: *mut LayrProjectVfsHandle,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = handle.as_ref().ok_or(-libc::EINVAL)?;
        h.stop_control();
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_add_line(
    handle: *mut LayrProjectVfsHandle,
    name: *const c_char,
    line_dir: *const c_char,
    layers_json: *const c_char,
    baseline_mtime: i64,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let line_name = cstr_to_str(name)?;
        let dir_str = cstr_to_str(line_dir)?;
        if dir_str.is_empty() {
            return Err(-libc::EINVAL);
        }
        let bm = h.effective_baseline(baseline_mtime);
        // Swift passes layersJSON through unchanged. A restricted line uses an
        // object so older extensions reject it instead of mounting it writable.
        let json = if layers_json.is_null() { "" } else { cstr_to_str(layers_json)? };
        let (layers, policy) = if json.trim_start().starts_with('{') {
            #[derive(serde::Deserialize)]
            struct RestrictedLine {
                layers: serde_json::Value,
                write_policy: layr_vfs_core::WritePolicy,
            }
            let line: RestrictedLine = serde_json::from_str(json).map_err(|_| -libc::EINVAL)?;
            if line.write_policy.is_unrestricted() { return Err(-libc::EINVAL); }
            (parse_layers_value(&line.layers, bm)?, line.write_policy)
        } else {
            (parse_layers_json(json, bm)?, Default::default())
        };
        let cfg = LineConfig::new(
            line_name,
            Path::new(dir_str),
            h.pool.clone(),
            h.project.tree_cache(),
            layers,
            bm,
        ).with_write_policy(policy);
        let vfs = Arc::new(LineVfs::open(cfg).map_err(|e| err_to_neg_errno(&e))?);
        h.project
            .add_line(line_name, vfs)
            .map_err(|e| err_to_neg_errno(&e))?;
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_remove_line(
    handle: *mut LayrProjectVfsHandle,
    name: *const c_char,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let line_name = cstr_to_str(name)?;
        let removed = h
            .project
            .remove_line(line_name)
            .map_err(|e| err_to_neg_errno(&e))?;
        h.clear_eof_tails();
        if removed.is_some() {
            Ok(())
        } else {
            Err(-libc::ENOENT)
        }
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_fork_line(
    handle: *mut LayrProjectVfsHandle,
    src_name: *const c_char,
    dst_name: *const c_char,
    dst_dir: *const c_char,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let src = cstr_to_str(src_name)?;
        let dst = cstr_to_str(dst_name)?;
        let dir = cstr_to_str(dst_dir)?;
        if dir.is_empty() {
            return Err(-libc::EINVAL);
        }
        h.project
            .fork_line(src, dst, Path::new(dir))
            .map_err(|e| err_to_neg_errno(&e))?;
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_add_run(
    handle: *mut LayrProjectVfsHandle,
    run_id: *const c_char,
    run_dir: *const c_char,
    layers_json: *const c_char,
    baseline_mtime: i64,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let id = cstr_to_str(run_id)?;
        let dir_str = cstr_to_str(run_dir)?;
        if dir_str.is_empty() {
            return Err(-libc::EINVAL);
        }
        let bm = h.effective_baseline(baseline_mtime);
        let layers = if layers_json.is_null() {
            Vec::new()
        } else {
            parse_layers_json(cstr_to_str(layers_json)?, bm)?
        };
        let cfg = LineConfig::new(
            id,
            Path::new(dir_str),
            h.pool.clone(),
            h.project.tree_cache(),
            layers,
            bm,
        );
        let vfs = Arc::new(LineVfs::open(cfg).map_err(|e| err_to_neg_errno(&e))?);
        h.project
            .add_run(id, vfs)
            .map_err(|e| err_to_neg_errno(&e))?;
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_remove_run(
    handle: *mut LayrProjectVfsHandle,
    run_id: *const c_char,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let id = cstr_to_str(run_id)?;
        let removed = h
            .project
            .remove_run(id)
            .map_err(|e| err_to_neg_errno(&e))?;
        h.clear_eof_tails();
        if removed.is_some() {
            Ok(())
        } else {
            Err(-libc::ENOENT)
        }
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_lookup(
    handle: *mut LayrProjectVfsHandle,
    parent_ino: u64,
    name: *const c_char,
    name_len: usize,
    out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_attr.is_null() {
            return Err(-libc::EINVAL);
        }
        let name_str = bytes_to_str(name, name_len)?;
        let attr = h
            .project
            .lookup(parent_ino, name_str)
            .map_err(|e| err_to_neg_errno(&e))?;
        *out_attr = LayrVfsAttr::from(attr);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_getattr(
    handle: *mut LayrProjectVfsHandle,
    ino: u64,
    out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_attr.is_null() {
            return Err(-libc::EINVAL);
        }
        let attr = h
            .project
            .getattr(ino)
            .map_err(|e| err_to_neg_errno(&e))?;
        *out_attr = LayrVfsAttr::from(attr);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_setattr(
    handle: *mut LayrProjectVfsHandle,
    ino: u64,
    set_attr: *const LayrVfsSetAttr,
    out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let req = set_attr.as_ref().ok_or(-libc::EINVAL)?;
        let attr = h
            .project
            .setattr(ino, req.to_core())
            .map_err(|e| err_to_neg_errno(&e))?;
        if !out_attr.is_null() {
            *out_attr = LayrVfsAttr::from(attr);
        }
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_readdir(
    handle: *mut LayrProjectVfsHandle,
    dir_ino: u64,
    cookie: u64,
    verifier: u64,
    out_verifier: *mut u64,
    out_entries: *mut LayrVfsDirEntry,
    max_entries: usize,
    out_count: *mut usize,
    out_eof: *mut u8,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_verifier.is_null()
            || out_entries.is_null()
            || out_count.is_null()
            || out_eof.is_null()
            || max_entries == 0
        {
            return Err(-libc::EINVAL);
        }
        if cookie > MAX_VALID_COOKIE {
            return Err(-libc::EINVAL);
        }

        let (res_verifier, entries, eof) = match h
            .project
            .readdir(dir_ino, cookie, verifier, max_entries)
        {
            Ok(page) => {
                if page.eof && !page.entries.is_empty() {
                    if let Ok(mut tails) = h.eof_tails.lock() {
                        tails.insert(dir_ino, page.verifier, cookie, page.entries.clone());
                    }
                }
                (page.verifier, page.entries, page.eof)
            }
            Err(VfsError::InvalidVerifier) if cookie > 0 && verifier != 0 => {
                let mut tails = h.eof_tails.lock().map_err(|_| -libc::EIO)?;
                let (tail_entries, tail_eof) = tails
                    .read_tail(dir_ino, cookie, verifier, max_entries)
                    .map_err(|e| err_to_neg_errno(&e))?;
                (verifier, tail_entries, tail_eof)
            }
            Err(e) => return Err(err_to_neg_errno(&e)),
        };

        let out_slice = std::slice::from_raw_parts_mut(out_entries, max_entries);
        let count = entries.len().min(max_entries);
        for (dst, entry) in out_slice.iter_mut().zip(entries.iter().take(count)) {
            *dst = dir_entry_to_c(entry)?;
        }

        *out_verifier = res_verifier;
        *out_count = count;
        *out_eof = u8::from(eof);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_read(
    handle: *mut LayrProjectVfsHandle,
    ino: u64,
    offset: u64,
    buf: *mut u8,
    len: usize,
    out_read: *mut usize,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_read.is_null() || (len > 0 && buf.is_null()) {
            return Err(-libc::EINVAL);
        }
        let req_len = len.min(u32::MAX as usize) as u32;
        let data = h
            .project
            .read(ino, offset, req_len)
            .map_err(|e| err_to_neg_errno(&e))?;
        let n = data.len().min(len);
        if n > 0 {
            std::ptr::copy_nonoverlapping(data.as_ptr(), buf, n);
        }
        *out_read = n;
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_write(
    handle: *mut LayrProjectVfsHandle,
    ino: u64,
    offset: u64,
    buf: *const u8,
    len: usize,
    out_written: *mut usize,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_written.is_null() || (len > 0 && buf.is_null()) {
            return Err(-libc::EINVAL);
        }
        let slice = if len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(buf, len)
        };
        let written = h
            .project
            .write(ino, offset, slice)
            .map_err(|e| err_to_neg_errno(&e))?;
        *out_written = written;
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_create(
    handle: *mut LayrProjectVfsHandle,
    parent_ino: u64,
    name: *const c_char,
    name_len: usize,
    mode: u32,
    out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let name_str = bytes_to_str(name, name_len)?;
        let attr = h
            .project
            .create(parent_ino, name_str, mode)
            .map_err(|e| err_to_neg_errno(&e))?;
        if !out_attr.is_null() {
            *out_attr = LayrVfsAttr::from(attr);
        }
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_mkdir(
    handle: *mut LayrProjectVfsHandle,
    parent_ino: u64,
    name: *const c_char,
    name_len: usize,
    mode: u32,
    out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let name_str = bytes_to_str(name, name_len)?;
        let attr = h
            .project
            .mkdir(parent_ino, name_str, mode)
            .map_err(|e| err_to_neg_errno(&e))?;
        if !out_attr.is_null() {
            *out_attr = LayrVfsAttr::from(attr);
        }
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_unlink(
    handle: *mut LayrProjectVfsHandle,
    parent_ino: u64,
    name: *const c_char,
    name_len: usize,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let name_str = bytes_to_str(name, name_len)?;
        h.project
            .unlink(parent_ino, name_str)
            .map_err(|e| err_to_neg_errno(&e))?;
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_rmdir(
    handle: *mut LayrProjectVfsHandle,
    parent_ino: u64,
    name: *const c_char,
    name_len: usize,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let name_str = bytes_to_str(name, name_len)?;
        h.project
            .rmdir(parent_ino, name_str)
            .map_err(|e| err_to_neg_errno(&e))?;
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_rename(
    handle: *mut LayrProjectVfsHandle,
    old_parent: u64,
    old_name: *const c_char,
    old_len: usize,
    new_parent: u64,
    new_name: *const c_char,
    new_len: usize,
    flags: u32,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if flags & !LAYR_VFS_RENAME_NOREPLACE != 0 {
            return Err(-libc::ENOTSUP);
        }
        let old_str = bytes_to_str(old_name, old_len)?;
        let new_str = bytes_to_str(new_name, new_len)?;
        if flags & LAYR_VFS_RENAME_NOREPLACE != 0 {
            match h.project.lookup(new_parent, new_str) {
                Ok(existing) => {
                    h.project.forget(existing.ino, 1);
                    return Err(-libc::EEXIST);
                }
                Err(VfsError::NotFound) => {}
                Err(e) => return Err(err_to_neg_errno(&e)),
            }
        }
        h.project
            .rename(old_parent, old_str, new_parent, new_str)
            .map_err(|e| err_to_neg_errno(&e))?;
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_symlink(
    handle: *mut LayrProjectVfsHandle,
    parent_ino: u64,
    name: *const c_char,
    name_len: usize,
    target: *const c_char,
    target_len: usize,
    out_attr: *mut LayrVfsAttr,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let name_str = bytes_to_str(name, name_len)?;
        let target_str = bytes_to_str(target, target_len)?;
        let attr = h
            .project
            .symlink(parent_ino, name_str, target_str)
            .map_err(|e| err_to_neg_errno(&e))?;
        if !out_attr.is_null() {
            *out_attr = LayrVfsAttr::from(attr);
        }
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_readlink(
    handle: *mut LayrProjectVfsHandle,
    ino: u64,
    buf: *mut c_char,
    buf_len: usize,
    out_len: *mut usize,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_len.is_null() || (buf_len > 0 && buf.is_null()) {
            return Err(-libc::EINVAL);
        }
        let target = h
            .project
            .readlink(ino)
            .map_err(|e| err_to_neg_errno(&e))?;
        let bytes = target.as_bytes();
        *out_len = bytes.len();
        if bytes.len() > buf_len {
            return Err(-libc::ERANGE);
        }
        if !bytes.is_empty() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf as *mut u8, bytes.len());
        }
        if bytes.len() < buf_len {
            *buf.add(bytes.len()) = 0;
        }
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_reclaim(
    handle: *mut LayrProjectVfsHandle,
    ino: u64,
    nlookup: u64,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        h.project.forget(ino, nlookup);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_statfs(
    handle: *mut LayrProjectVfsHandle,
    out_statfs: *mut LayrVfsStatFs,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        if out_statfs.is_null() {
            return Err(-libc::EINVAL);
        }
        let st = h.project.statfs().map_err(|e| err_to_neg_errno(&e))?;
        *out_statfs = LayrVfsStatFs::from(st);
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_set_managed_link(
    handle: *mut LayrProjectVfsHandle,
    line_name: *const c_char,
    rel_path: *const c_char,
    target: *const c_char,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let line = cstr_to_str(line_name)?;
        let rel = cstr_to_str(rel_path)?;
        let tgt = cstr_to_str(target)?;
        let vfs = h.project.line(line).ok_or(-libc::ENOENT)?;
        vfs.set_managed_link(rel, tgt)
            .map_err(|e| err_to_neg_errno(&e))?;
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_checkpoint(
    handle: *mut LayrProjectVfsHandle,
    line_name: *const c_char,
    label: *const c_char,
    out_epoch: *mut u64,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let line = cstr_to_str(line_name)?;
        let lbl = if label.is_null() {
            ""
        } else {
            cstr_to_str(label)?
        };
        let vfs = h.project.line(line).ok_or(-libc::ENOENT)?;
        let epoch = vfs.checkpoint(lbl).map_err(|e| err_to_neg_errno(&e))?;
        if !out_epoch.is_null() {
            *out_epoch = epoch;
        }
        Ok(())
    })
}}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn layr_vfs_rollback(
    handle: *mut LayrProjectVfsHandle,
    line_name: *const c_char,
    epoch: u64,
) -> c_int { unsafe {
    ffi_guard(|| {
        let h = borrow_handle(handle)?;
        let line = cstr_to_str(line_name)?;
        let vfs = h.project.line(line).ok_or(-libc::ENOENT)?;
        vfs.rollback(epoch).map_err(|e| err_to_neg_errno(&e))?;
        h.clear_eof_tails();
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
                mtime: 1_750_000_000,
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
            let mut verifier = 0u64;
            let mut page_buf = [LayrVfsDirEntry::default(); 13];
            loop {
                let mut out_ver = 0u64;
                let mut count = 0usize;
                let mut eof = 0u8;
                assert_eq!(
                    layr_vfs_readdir(
                        handle,
                        bulk_attr.ino,
                        cookie,
                        verifier,
                        &mut out_ver,
                        page_buf.as_mut_ptr(),
                        page_buf.len(),
                        &mut count,
                        &mut eof
                    ),
                    0
                );
                assert_ne!(out_ver, 0);
                verifier = out_ver;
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
                    let mut confirm_ver = 0u64;
                    let mut confirm_count = 99usize;
                    let mut confirm_eof = 0u8;
                    assert_eq!(
                        layr_vfs_readdir(
                            handle,
                            bulk_attr.ino,
                            cookie,
                            verifier,
                            &mut confirm_ver,
                            page_buf.as_mut_ptr(),
                            page_buf.len(),
                            &mut confirm_count,
                            &mut confirm_eof
                        ),
                        0
                    );
                    assert_eq!(confirm_count, 0);
                    assert_eq!(confirm_eof, 1);
                    break;
                }
            }
            assert_eq!(deleted.len(), 120);

            // Stale verifier returns -ESTALE, overflow cookie returns -EINVAL.
            let mut dummy_ver = 0u64;
            let mut dummy_cnt = 0usize;
            let mut dummy_eof = 0u8;
            assert_eq!(
                layr_vfs_readdir(
                    handle,
                    bulk_attr.ino,
                    5,
                    999_999,
                    &mut dummy_ver,
                    page_buf.as_mut_ptr(),
                    page_buf.len(),
                    &mut dummy_cnt,
                    &mut dummy_eof
                ),
                -libc::ESTALE
            );
            assert_eq!(
                layr_vfs_readdir(
                    handle,
                    bulk_attr.ino,
                    u64::MAX,
                    verifier,
                    &mut dummy_ver,
                    page_buf.as_mut_ptr(),
                    page_buf.len(),
                    &mut dummy_cnt,
                    &mut dummy_eof
                ),
                -libc::EINVAL
            );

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
            let mut ver = 0u64;
            let mut cnt = 0usize;
            let mut eof = 0u8;
            assert_eq!(
                layr_vfs_readdir(
                    handle,
                    dev_root.ino,
                    0,
                    0,
                    &mut ver,
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut cnt,
                    &mut eof
                ),
                0
            );
            assert_eq!(cnt, 10);
            assert_eq!(eof, 1);

            // Simulate FSKit packer filling after 4 entries: resume at cookie=4 with same verifier!
            let mut ver2 = 0u64;
            let mut cnt2 = 0usize;
            let mut eof2 = 0u8;
            assert_eq!(
                layr_vfs_readdir(
                    handle,
                    dev_root.ino,
                    4,
                    ver,
                    &mut ver2,
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut cnt2,
                    &mut eof2
                ),
                0
            );
            assert_eq!(ver2, ver);
            assert_eq!(cnt2, 6);
            assert_eq!(eof2, 1);
            assert_eq!(entry_name(&buf[0]), "f04.txt");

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

            // 3. POST /_host/fork-line -> edit app.txt in fork -> verify GET /_host/overlaps!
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

            let (st, overlaps) =
                unix_http_request(&sock_path, "GET", "/_host/overlaps?line=main", None);
            assert_eq!(st, 200, "overlaps failed: {overlaps}");
            assert_eq!(overlaps["overlaps"]["app.txt"], serde_json::json!(["feat"]));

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
}
