//! `ProjectVfs`: single virtual volume per project exposing `lines/<name>/...` and
//! `runs/<id>/...` (ADR-0005, macOS FSKit single-mount-per-project architecture).
//!
//! - `< 1 ms` dynamic `add_line`, `remove_line`, `fork_line`, `add_run`, `remove_run`
//!   with zero OS mount/unmount stalls.
//! - All lines and runs share ONE process-wide `Arc<TreeCache>` and ONE `Arc<OverlapRegistry>`.
//! - O(1) lock-free 64-bit global inode bit-packing:
//!   `global_ino = ((mount_id as u64) << 40) | (local_ino & ((1 << 40) - 1))`.

use crate::access_log::VfsAccessTrace;
use crate::mtime::wall_clock_now;
use crate::overlap::OverlapRegistry;
use crate::readdir::{DirEntry, ReaddirCache, ReaddirPage, DEFAULT_READDIR_CACHE_CAPACITY};
use crate::tree_cache::TreeCache;
use crate::types::{
    current_uid_gid, FileAttr, FileType, SetAttr, StatFs, VfsError, VfsResult, ROOT_INO,
};
use crate::vfs::LineVfs;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, RwLock};

pub const PROJECT_ROOT_INO: u64 = 1;
pub const LINES_DIR_INO: u64 = 2;
pub const RUNS_DIR_INO: u64 = 3;

const LOCAL_INO_BITS: u32 = 40;
const LOCAL_INO_MASK: u64 = (1u64 << LOCAL_INO_BITS) - 1;
const MAX_MOUNT_ID: u32 = (1u32 << 23) - 1;

#[inline]
pub fn encode_global_ino(mount_id: u32, local_ino: u64) -> u64 {
    ((mount_id as u64) << LOCAL_INO_BITS) | (local_ino & LOCAL_INO_MASK)
}

#[inline]
pub fn decode_global_ino(global_ino: u64) -> (u32, u64) {
    ((global_ino >> LOCAL_INO_BITS) as u32, global_ino & LOCAL_INO_MASK)
}

struct MountedChild {
    mount_id: u32,
    vfs: Arc<LineVfs>,
}

struct ProjectMounts {
    lines: BTreeMap<String, MountedChild>,
    runs: BTreeMap<String, MountedChild>,
    by_mount_id: HashMap<u32, Arc<LineVfs>>,
}

/// Single virtual volume per project exposing `lines/*` and `runs/*`.
pub struct ProjectVfs {
    project_name: String,
    tree_cache: Arc<TreeCache>,
    overlap_registry: Arc<OverlapRegistry>,
    mounts: RwLock<ProjectMounts>,
    next_mount_id: AtomicU32,
    readdir_cache: ReaddirCache,
    uid: u32,
    gid: u32,
    created_at: i64,
}

impl std::fmt::Debug for ProjectVfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.mounts.read().unwrap();
        f.debug_struct("ProjectVfs")
            .field("project_name", &self.project_name)
            .field("lines", &g.lines.len())
            .field("runs", &g.runs.len())
            .finish()
    }
}

impl ProjectVfs {
    pub fn new(project_name: impl Into<String>, tree_cache: Arc<TreeCache>) -> Self {
        let (uid, gid) = current_uid_gid();
        let (created_at, _) = wall_clock_now();
        Self {
            project_name: project_name.into(),
            tree_cache,
            overlap_registry: Arc::new(OverlapRegistry::new()),
            mounts: RwLock::new(ProjectMounts {
                lines: BTreeMap::new(),
                runs: BTreeMap::new(),
                by_mount_id: HashMap::new(),
            }),
            next_mount_id: AtomicU32::new(1),
            readdir_cache: ReaddirCache::new(DEFAULT_READDIR_CACHE_CAPACITY),
            uid,
            gid,
            created_at,
        }
    }

    pub fn project_name(&self) -> &str {
        &self.project_name
    }

    pub fn tree_cache(&self) -> Arc<TreeCache> {
        self.tree_cache.clone()
    }

    pub fn overlap_registry(&self) -> Arc<OverlapRegistry> {
        self.overlap_registry.clone()
    }

    fn alloc_mount_id(&self) -> VfsResult<u32> {
        let id = self.next_mount_id.fetch_add(1, Ordering::Relaxed);
        if id == 0 || id > MAX_MOUNT_ID {
            return Err(VfsError::Other("mount_id space exhausted".into()));
        }
        Ok(id)
    }

    /// Dynamically attach a `LineVfs` under `/lines/<name>` in `< 1 ms`.
    /// Returns the global root inode number of the mounted line.
    pub fn add_line(&self, name: impl Into<String>, vfs: Arc<LineVfs>) -> VfsResult<u64> {
        let name = name.into();
        validate_mount_name(&name)?;
        let mount_id = self.alloc_mount_id()?;

        let mut g = self.mounts.write().unwrap();
        if g.lines.contains_key(&name) {
            return Err(VfsError::AlreadyExists);
        }
        vfs.set_line_name(name.clone());
        vfs.attach_overlap_registry(self.overlap_registry.clone());
        g.by_mount_id.insert(mount_id, vfs.clone());
        g.lines.insert(name, MountedChild { mount_id, vfs });
        Ok(encode_global_ino(mount_id, ROOT_INO))
    }

    /// Dynamically detach `/lines/<name>`, closing cached FDs and unregistering overlap tracking.
    pub fn remove_line(&self, name: &str) -> VfsResult<Option<Arc<LineVfs>>> {
        self.remove_line_if_unchanged(name, None)
    }

    /// Do not detach a workspace that changed during the caller's clean scan.
    pub fn remove_line_if_unchanged(&self, name: &str, token: Option<&str>) -> VfsResult<Option<Arc<LineVfs>>> {
        let removed = {
            let mut g = self.mounts.write().unwrap();
            if let Some(token) = token && let Some(child) = g.lines.get(name) {
                // The two mount maps own one reference each. Any other holder
                // may still be writing after looking up its inode.
                if Arc::strong_count(&child.vfs) != 2 || child.vfs.fsmonitor_query_v2(token).0 != token {
                    return Err(VfsError::Stale);
                }
            }
            if let Some(child) = g.lines.remove(name) {
                g.by_mount_id.remove(&child.mount_id);
                Some(child.vfs)
            } else {
                None
            }
        };
        if let Some(ref vfs) = removed {
            vfs.unmount();
        }
        Ok(removed)
    }

    /// `< 1 ms` CoW fork of live line `/lines/<src_name>` into `/lines/<dst_name>`.
    pub fn fork_line(
        &self,
        src_name: &str,
        dst_name: impl Into<String>,
        dst_state_dir: impl AsRef<Path>,
    ) -> VfsResult<Arc<LineVfs>> {
        let dst_name = dst_name.into();
        validate_mount_name(&dst_name)?;
        let src_vfs = self.line(src_name).ok_or(VfsError::NotFound)?;
        let forked = Arc::new(src_vfs.fork_state(dst_state_dir, &dst_name)?);
        self.add_line(dst_name, forked.clone())?;
        Ok(forked)
    }

    /// Dynamically attach an ephemeral run under `/runs/<id>` in `< 1 ms`.
    /// Returns the global root inode number of the mounted run.
    pub fn add_run(&self, id: impl Into<String>, vfs: Arc<LineVfs>) -> VfsResult<u64> {
        let id = id.into();
        validate_mount_name(&id)?;
        let mount_id = self.alloc_mount_id()?;

        let mut g = self.mounts.write().unwrap();
        if g.runs.contains_key(&id) {
            return Err(VfsError::AlreadyExists);
        }
        g.by_mount_id.insert(mount_id, vfs.clone());
        g.runs.insert(id, MountedChild { mount_id, vfs });
        Ok(encode_global_ino(mount_id, ROOT_INO))
    }

    /// Dynamically detach `/runs/<id>` and close its cached FDs.
    pub fn remove_run(&self, id: &str) -> VfsResult<Option<Arc<LineVfs>>> {
        let removed = {
            let mut g = self.mounts.write().unwrap();
            if let Some(child) = g.runs.remove(id) {
                g.by_mount_id.remove(&child.mount_id);
                Some(child.vfs)
            } else {
                None
            }
        };
        if let Some(ref vfs) = removed {
            vfs.unmount();
        }
        Ok(removed)
    }

    pub fn line(&self, name: &str) -> Option<Arc<LineVfs>> {
        self.mounts
            .read()
            .unwrap()
            .lines
            .get(name)
            .map(|m| m.vfs.clone())
    }

    pub fn run(&self, id: &str) -> Option<Arc<LineVfs>> {
        self.mounts
            .read()
            .unwrap()
            .runs
            .get(id)
            .map(|m| m.vfs.clone())
    }

    pub fn list_lines(&self) -> Vec<String> {
        self.mounts.read().unwrap().lines.keys().cloned().collect()
    }

    pub fn list_runs(&self) -> Vec<String> {
        self.mounts.read().unwrap().runs.keys().cloned().collect()
    }

    /// `O(dirty)` overlap radar across all active lines in this project!
    pub fn overlaps_for(&self, line_name: &str) -> Vec<(String, Vec<String>)> {
        self.overlap_registry.overlaps_for(line_name)
    }

    /// `O(dirty)` native `git fsmonitor` query for a specific line.
    pub fn fsmonitor_since(&self, line_name: &str, token: u64) -> VfsResult<(u64, Vec<String>)> {
        let vfs = self.line(line_name).ok_or(VfsError::NotFound)?;
        Ok(vfs.fsmonitor_since(token))
    }

    /// Start a VFS-native access recording session on `/lines/<line>`.
    pub fn begin_line_access_recording(&self, line: &str) -> Option<u64> {
        self.line(line).map(|vfs| vfs.begin_access_recording())
    }

    /// End a VFS-native access recording session on `/lines/<line>` and return its captured trace.
    pub fn end_line_access_recording(&self, line: &str, session_id: u64) -> Option<VfsAccessTrace> {
        self.line(line)
            .and_then(|vfs| vfs.end_access_recording(session_id))
    }

    /// Unmount all lines and runs cleanly (zero FD leaks).
    pub fn unmount_all(&self) {
        let all: Vec<Arc<LineVfs>> = {
            let mut g = self.mounts.write().unwrap();
            g.lines.clear();
            g.runs.clear();
            g.by_mount_id.drain().map(|(_, v)| v).collect()
        };
        self.readdir_cache.clear();
        for vfs in all {
            vfs.unmount();
        }
    }

    // -------------------------------------------------------------------------
    // Routed 15-Method Single-Volume VFS API
    // -------------------------------------------------------------------------

    pub fn lookup(&self, parent: u64, name: &str) -> VfsResult<FileAttr> {
        let (mount_id, local_parent) = decode_global_ino(parent);
        if mount_id == 0 {
            return match (local_parent, name) {
                (PROJECT_ROOT_INO, "lines") => Ok(self.synthetic_dir_attr(LINES_DIR_INO)),
                (PROJECT_ROOT_INO, "runs") => Ok(self.synthetic_dir_attr(RUNS_DIR_INO)),
                (LINES_DIR_INO, line_name) => {
                    let g = self.mounts.read().unwrap();
                    let child = g.lines.get(line_name).ok_or(VfsError::NotFound)?;
                    let mut attr = child.vfs.getattr(ROOT_INO)?;
                    attr.ino = encode_global_ino(child.mount_id, attr.ino);
                    Ok(attr)
                }
                (RUNS_DIR_INO, run_id) => {
                    let g = self.mounts.read().unwrap();
                    let child = g.runs.get(run_id).ok_or(VfsError::NotFound)?;
                    let mut attr = child.vfs.getattr(ROOT_INO)?;
                    attr.ino = encode_global_ino(child.mount_id, attr.ino);
                    Ok(attr)
                }
                (PROJECT_ROOT_INO, _) => Err(VfsError::NotFound),
                _ => Err(VfsError::NotFound),
            };
        }

        let vfs = self.get_mount(mount_id)?;
        let mut attr = vfs.lookup(local_parent, name)?;
        attr.ino = encode_global_ino(mount_id, attr.ino);
        Ok(attr)
    }

    pub fn getattr(&self, ino: u64) -> VfsResult<FileAttr> {
        let (mount_id, local_ino) = decode_global_ino(ino);
        if mount_id == 0 {
            return match local_ino {
                PROJECT_ROOT_INO | LINES_DIR_INO | RUNS_DIR_INO => {
                    Ok(self.synthetic_dir_attr(local_ino))
                }
                _ => Err(VfsError::NotFound),
            };
        }
        let vfs = self.get_mount(mount_id)?;
        let mut attr = vfs.getattr(local_ino)?;
        attr.ino = encode_global_ino(mount_id, attr.ino);
        Ok(attr)
    }

    pub fn setattr(&self, ino: u64, attr: SetAttr) -> VfsResult<FileAttr> {
        let (mount_id, local_ino) = decode_global_ino(ino);
        if mount_id == 0 {
            return Err(VfsError::ReadOnly);
        }
        let vfs = self.get_mount(mount_id)?;
        let mut res = vfs.setattr(local_ino, attr)?;
        res.ino = encode_global_ino(mount_id, res.ino);
        Ok(res)
    }

    pub fn readdir(
        &self,
        dir_ino: u64,
        cookie: u64,
        verifier: u64,
        max_entries: usize,
    ) -> VfsResult<ReaddirPage> {
        let (mount_id, local_dir) = decode_global_ino(dir_ino);
        if mount_id == 0 {
            if cookie > 0 {
                return self
                    .readdir_cache
                    .continue_read(local_dir, cookie, verifier, max_entries);
            }
            let entries = match local_dir {
                PROJECT_ROOT_INO => vec![
                    DirEntry {
                        ino: LINES_DIR_INO,
                        kind: FileType::Directory,
                        name: "lines".to_string(),
                        cookie: 0,
                    },
                    DirEntry {
                        ino: RUNS_DIR_INO,
                        kind: FileType::Directory,
                        name: "runs".to_string(),
                        cookie: 0,
                    },
                ],
                LINES_DIR_INO => {
                    let g = self.mounts.read().unwrap();
                    g.lines
                        .iter()
                        .map(|(name, m)| DirEntry {
                            ino: encode_global_ino(m.mount_id, ROOT_INO),
                            kind: FileType::Directory,
                            name: name.clone(),
                            cookie: 0,
                        })
                        .collect()
                }
                RUNS_DIR_INO => {
                    let g = self.mounts.read().unwrap();
                    g.runs
                        .iter()
                        .map(|(name, m)| DirEntry {
                            ino: encode_global_ino(m.mount_id, ROOT_INO),
                            kind: FileType::Directory,
                            name: name.clone(),
                            cookie: 0,
                        })
                        .collect()
                }
                _ => return Err(VfsError::NotFound),
            };
            return self.readdir_cache.start(local_dir, entries, max_entries);
        }

        let vfs = self.get_mount(mount_id)?;
        let mut page = vfs.readdir(local_dir, cookie, verifier, max_entries)?;
        for entry in &mut page.entries {
            entry.ino = encode_global_ino(mount_id, entry.ino);
        }
        Ok(page)
    }

    pub fn read(&self, ino: u64, offset: u64, size: u32) -> VfsResult<Vec<u8>> {
        let (mount_id, local_ino) = decode_global_ino(ino);
        if mount_id == 0 {
            return Err(VfsError::IsDir);
        }
        self.get_mount(mount_id)?.read(local_ino, offset, size)
    }

    pub fn write(&self, ino: u64, offset: u64, data: &[u8]) -> VfsResult<usize> {
        let (mount_id, local_ino) = decode_global_ino(ino);
        if mount_id == 0 {
            return Err(VfsError::ReadOnly);
        }
        self.get_mount(mount_id)?.write(local_ino, offset, data)
    }

    pub fn create(&self, parent: u64, name: &str, mode: u32) -> VfsResult<FileAttr> {
        let (mount_id, local_parent) = decode_global_ino(parent);
        if mount_id == 0 {
            return Err(VfsError::ReadOnly);
        }
        let mut attr = self.get_mount(mount_id)?.create(local_parent, name, mode)?;
        attr.ino = encode_global_ino(mount_id, attr.ino);
        Ok(attr)
    }

    pub fn mkdir(&self, parent: u64, name: &str, mode: u32) -> VfsResult<FileAttr> {
        let (mount_id, local_parent) = decode_global_ino(parent);
        if mount_id == 0 {
            return Err(VfsError::ReadOnly);
        }
        let mut attr = self.get_mount(mount_id)?.mkdir(local_parent, name, mode)?;
        attr.ino = encode_global_ino(mount_id, attr.ino);
        Ok(attr)
    }

    pub fn unlink(&self, parent: u64, name: &str) -> VfsResult<()> {
        let (mount_id, local_parent) = decode_global_ino(parent);
        if mount_id == 0 {
            return Err(VfsError::ReadOnly);
        }
        self.get_mount(mount_id)?.unlink(local_parent, name)
    }

    pub fn rmdir(&self, parent: u64, name: &str) -> VfsResult<()> {
        let (mount_id, local_parent) = decode_global_ino(parent);
        if mount_id == 0 {
            return Err(VfsError::ReadOnly);
        }
        self.get_mount(mount_id)?.rmdir(local_parent, name)
    }

    pub fn rename(
        &self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
    ) -> VfsResult<()> {
        let (old_mid, old_local) = decode_global_ino(old_parent);
        let (new_mid, new_local) = decode_global_ino(new_parent);
        if old_mid == 0 || new_mid == 0 {
            return Err(VfsError::ReadOnly);
        }
        if old_mid != new_mid {
            return Err(VfsError::CrossDevice);
        }
        self.get_mount(old_mid)?
            .rename(old_local, old_name, new_local, new_name)
    }

    pub fn symlink(&self, parent: u64, name: &str, target: &str) -> VfsResult<FileAttr> {
        let (mount_id, local_parent) = decode_global_ino(parent);
        if mount_id == 0 {
            return Err(VfsError::ReadOnly);
        }
        let mut attr = self.get_mount(mount_id)?.symlink(local_parent, name, target)?;
        attr.ino = encode_global_ino(mount_id, attr.ino);
        Ok(attr)
    }

    pub fn readlink(&self, ino: u64) -> VfsResult<String> {
        let (mount_id, local_ino) = decode_global_ino(ino);
        if mount_id == 0 {
            return Err(VfsError::InvalidInput("not a symlink".into()));
        }
        self.get_mount(mount_id)?.readlink(local_ino)
    }

    pub fn forget(&self, ino: u64, nlookup: u64) {
        let (mount_id, local_ino) = decode_global_ino(ino);
        if mount_id == 0 {
            return;
        }
        if let Ok(vfs) = self.get_mount(mount_id) {
            vfs.forget(local_ino, nlookup);
        }
    }

    pub fn statfs(&self) -> VfsResult<StatFs> {
        let first = {
            let g = self.mounts.read().unwrap();
            g.by_mount_id.values().next().cloned()
        };
        if let Some(vfs) = first {
            vfs.statfs()
        } else {
            Ok(StatFs::default())
        }
    }

    fn get_mount(&self, mount_id: u32) -> VfsResult<Arc<LineVfs>> {
        self.mounts
            .read()
            .unwrap()
            .by_mount_id
            .get(&mount_id)
            .cloned()
            .ok_or(VfsError::Stale)
    }

    fn synthetic_dir_attr(&self, ino: u64) -> FileAttr {
        FileAttr {
            ino,
            generation: 1,
            kind: FileType::Directory,
            mode: 0o755,
            size: 0,
            blocks: 0,
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            mtime: self.created_at,
            mtime_nsec: 0,
            ctime: self.created_at,
            atime: self.created_at,
        }
    }
}

impl Drop for ProjectVfs {
    fn drop(&mut self) {
        self.unmount_all();
    }
}

fn validate_mount_name(name: &str) -> VfsResult<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(VfsError::InvalidInput(format!("invalid mount name '{name}'")));
    }
    Ok(())
}
