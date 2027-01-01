//! `ProjectVfs`: single virtual volume per project exposing `lines/<name>/...` and
//! `runs/<id>/...` (ADR-0005, macOS FSKit single-mount-per-project architecture).
//!
//! - `< 1 ms` dynamic `add_line`, `remove_line`, `fork_line`, `add_run`, `remove_run`
//!   with zero OS mount/unmount stalls.
//! - All lines and runs share ONE process-wide `Arc<TreeCache>` and ONE `Arc<OverlapRegistry>`.
//! - O(1) lock-free 64-bit global inode bit-packing:
//!   `global_ino = ((mount_id as u64) << 40) | (local_ino & ((1 << 40) - 1))`.

use crate::{
    mtime::wall_clock_now,
    overlap::OverlapRegistry,
    readdir::{DEFAULT_READDIR_CACHE_CAPACITY, DirEntry, ReaddirCache, ReaddirPage},
    tree_cache::TreeCache,
    types::{FileAttr, FileType, ROOT_INO, SetAttr, StatFs, VfsError, VfsResult, XattrPolicy, current_uid_gid},
    vfs::{LineVfs, validate_name},
};
use FileType::*;
use VfsError::*;
use std::{
    collections::btree_map::Entry,
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::atomic::{AtomicU32, Ordering},
    sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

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

type MountedChildren = BTreeMap<String, MountedChild>;

#[derive(Default)]
struct ProjectMounts {
    lines: MountedChildren,
    runs: MountedChildren,
    by_mount_id: HashMap<u32, Arc<LineVfs>>,
    /// Bumped on every add or remove; keys the cached listings of `lines/` and `runs/`.
    version: u64,
}

impl ProjectMounts {
    /// Detach `name` from the directory that `dir` selects and close its cached FDs.
    fn detach(&mut self, dir: fn(&mut Self) -> &mut MountedChildren, name: &str) -> Option<Arc<LineVfs>> {
        let child = dir(self).remove(name)?;
        self.by_mount_id.remove(&child.mount_id);
        self.version += 1;
        child.vfs.mark_closed_and_unmount();
        Some(child.vfs)
    }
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
        let g = self.mounts_r();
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
            mounts: RwLock::default(),
            next_mount_id: AtomicU32::new(1),
            readdir_cache: ReaddirCache::new(DEFAULT_READDIR_CACHE_CAPACITY),
            uid,
            gid,
            created_at,
        }
    }

    pub fn tree_cache(&self) -> Arc<TreeCache> {
        self.tree_cache.clone()
    }

    fn mounts_r(&self) -> RwLockReadGuard<'_, ProjectMounts> {
        self.mounts.read().unwrap()
    }

    fn mounts_w(&self) -> RwLockWriteGuard<'_, ProjectMounts> {
        self.mounts.write().unwrap()
    }

    fn alloc_mount_id(&self) -> VfsResult<u32> {
        let id = self.next_mount_id.fetch_add(1, Ordering::Relaxed);
        if id == 0 || id > MAX_MOUNT_ID {
            return Err(Other("mount_id space exhausted".into()));
        }
        Ok(id)
    }

    /// Attach `vfs` as `name` in the directory that `dir` selects, running `on_attach` once the
    /// name is known to be free. Returns the global root inode number of the mount.
    fn attach(
        &self,
        dir: fn(&mut ProjectMounts) -> &mut MountedChildren,
        name: String,
        vfs: Arc<LineVfs>,
        on_attach: impl FnOnce(&str),
    ) -> VfsResult<u64> {
        validate_name("mount", &name)?;
        let mount_id = self.alloc_mount_id()?;
        let mut g = self.mounts_w();
        let Entry::Vacant(slot) = dir(&mut g).entry(name) else { return Err(AlreadyExists) };
        on_attach(slot.key());
        slot.insert(MountedChild { mount_id, vfs: vfs.clone() });
        g.by_mount_id.insert(mount_id, vfs);
        g.version += 1;
        Ok(encode_global_ino(mount_id, ROOT_INO))
    }

    /// Dynamically attach a `LineVfs` under `/lines/<name>` in `< 1 ms`.
    /// Returns the global root inode number of the mounted line.
    pub fn add_line(&self, name: impl Into<String>, vfs: Arc<LineVfs>) -> VfsResult<u64> {
        let line = vfs.clone();
        self.attach(
            |m| &mut m.lines,
            name.into(),
            vfs,
            |name| {
                line.set_line_name(name.to_owned());
                line.attach_overlap_registry(self.overlap_registry.clone());
            },
        )
    }

    /// Dynamically detach `/lines/<name>`, closing its cached FDs.
    pub fn remove_line(&self, name: &str) -> VfsResult<Option<Arc<LineVfs>>> {
        self.remove_line_if_unchanged(name, None)
    }

    /// Do not detach a workspace that changed during the caller's clean scan.
    pub fn remove_line_if_unchanged(&self, name: &str, token: Option<&str>) -> VfsResult<Option<Arc<LineVfs>>> {
        let mut g = self.mounts_w();
        if let Some(token) = token
            && let Some(child) = g.lines.get(name)
        {
            // The two mount maps own one reference each. Any other holder
            // may still be writing after looking up its inode.
            if Arc::strong_count(&child.vfs) != 2 || child.vfs.fsmonitor_query_v2(token).0 != token {
                return Err(Stale);
            }
        }
        Ok(g.detach(|m| &mut m.lines, name))
    }

    /// `< 1 ms` CoW fork of live line `/lines/<src_name>` into `/lines/<dst_name>`.
    pub fn fork_line(
        &self,
        src_name: &str,
        dst_name: impl Into<String>,
        dst_state_dir: impl AsRef<Path>,
    ) -> VfsResult<Arc<LineVfs>> {
        let dst_name = dst_name.into();
        validate_name("mount", &dst_name)?;
        if self.line(&dst_name).is_some() {
            return Err(AlreadyExists);
        }
        let src_vfs = self.line(src_name).ok_or(NotFound)?;
        let forked = Arc::new(src_vfs.fork_state(dst_state_dir, &dst_name)?);
        self.add_line(dst_name, forked.clone())?;
        Ok(forked)
    }

    /// Dynamically attach an ephemeral run under `/runs/<id>` in `< 1 ms`.
    /// Returns the global root inode number of the mounted run.
    pub fn add_run(&self, id: impl Into<String>, vfs: Arc<LineVfs>) -> VfsResult<u64> {
        self.attach(|m| &mut m.runs, id.into(), vfs, |_| {})
    }

    /// Dynamically detach `/runs/<id>` and close its cached FDs.
    pub fn remove_run(&self, id: &str) -> VfsResult<Option<Arc<LineVfs>>> {
        Ok(self.mounts_w().detach(|m| &mut m.runs, id))
    }

    pub fn line(&self, name: &str) -> Option<Arc<LineVfs>> {
        self.mounts_r().lines.get(name).map(|m| m.vfs.clone())
    }

    pub fn run(&self, id: &str) -> Option<Arc<LineVfs>> {
        self.mounts_r().runs.get(id).map(|m| m.vfs.clone())
    }

    pub fn list_lines(&self) -> Vec<String> {
        self.mounts_r().lines.keys().cloned().collect()
    }

    pub fn list_runs(&self) -> Vec<String> {
        self.mounts_r().runs.keys().cloned().collect()
    }

    /// `O(dirty)` native `git fsmonitor` query for a specific line.
    pub fn fsmonitor_since(&self, line_name: &str, token: u64) -> VfsResult<(u64, Vec<String>)> {
        let vfs = self.line(line_name).ok_or(NotFound)?;
        Ok(vfs.fsmonitor_since(token))
    }

    /// Unmount all lines and runs cleanly (zero FD leaks).
    pub fn unmount_all(&self) {
        let all: Vec<Arc<LineVfs>> = {
            let mut g = self.mounts_w();
            g.lines.clear();
            g.runs.clear();
            g.version += 1;
            g.by_mount_id.drain().map(|(_, v)| v).collect()
        };
        self.readdir_cache.clear();
        for vfs in all {
            vfs.mark_closed_and_unmount();
        }
    }

    // -------------------------------------------------------------------------
    // Routed 15-Method Single-Volume VFS API
    // -------------------------------------------------------------------------

    fn route_mount(&self, global_ino: u64, root_err: VfsError) -> VfsResult<(u32, u64, Arc<LineVfs>)> {
        let (mount_id, local_ino) = decode_global_ino(global_ino);
        if mount_id == 0 {
            return Err(root_err);
        }
        Ok((mount_id, local_ino, self.get_mount(mount_id)?))
    }

    fn route_attr(
        &self,
        global_ino: u64,
        root_err: VfsError,
        op: impl FnOnce(&LineVfs, u64) -> VfsResult<FileAttr>,
    ) -> VfsResult<FileAttr> {
        let (mount_id, local_ino, vfs) = self.route_mount(global_ino, root_err)?;
        let mut attr = op(&vfs, local_ino)?;
        attr.ino = encode_global_ino(mount_id, attr.ino);
        Ok(attr)
    }

    fn route_attr_pair(
        &self,
        global_ino: u64,
        root_err: VfsError,
        op: impl FnOnce(&LineVfs, u64) -> VfsResult<(FileAttr, FileAttr)>,
    ) -> VfsResult<(FileAttr, FileAttr)> {
        let (mount_id, local_ino, vfs) = self.route_mount(global_ino, root_err)?;
        let (mut a, mut b) = op(&vfs, local_ino)?;
        a.ino = encode_global_ino(mount_id, a.ino);
        b.ino = encode_global_ino(mount_id, b.ino);
        Ok((a, b))
    }

    fn lookup_mounted_root(map: &MountedChildren, name: &str) -> VfsResult<FileAttr> {
        let child = map.get(name).ok_or(NotFound)?;
        let mut attr = child.vfs.getattr(ROOT_INO)?;
        attr.ino = encode_global_ino(child.mount_id, attr.ino);
        Ok(attr)
    }

    fn readdir_mounted_children(map: &MountedChildren) -> Vec<DirEntry> {
        map.iter()
            .map(|(name, m)| DirEntry {
                ino: encode_global_ino(m.mount_id, ROOT_INO),
                kind: Directory,
                name: name.clone(),
                cookie: 0,
            })
            .collect()
    }

    pub fn lookup(&self, parent: u64, name: &str) -> VfsResult<FileAttr> {
        let (mount_id, local_parent) = decode_global_ino(parent);
        if mount_id == 0 {
            return match (local_parent, name) {
                (PROJECT_ROOT_INO, "lines") => Ok(self.synthetic_dir_attr(LINES_DIR_INO)),
                (PROJECT_ROOT_INO, "runs") => Ok(self.synthetic_dir_attr(RUNS_DIR_INO)),
                (LINES_DIR_INO, line_name) => Self::lookup_mounted_root(&self.mounts_r().lines, line_name),
                (RUNS_DIR_INO, run_id) => Self::lookup_mounted_root(&self.mounts_r().runs, run_id),
                _ => Err(NotFound),
            };
        }
        self.route_attr(parent, NotFound, |vfs, p| vfs.lookup(p, name))
    }

    pub fn getattr(&self, ino: u64) -> VfsResult<FileAttr> {
        let (mount_id, local_ino) = decode_global_ino(ino);
        if mount_id == 0 {
            return match local_ino {
                PROJECT_ROOT_INO | LINES_DIR_INO | RUNS_DIR_INO => Ok(self.synthetic_dir_attr(local_ino)),
                _ => Err(NotFound),
            };
        }
        self.route_attr(ino, NotFound, |vfs, l| vfs.getattr(l))
    }

    pub fn setattr(&self, ino: u64, attr: SetAttr) -> VfsResult<FileAttr> {
        self.route_attr(ino, ReadOnly, |vfs, l| vfs.setattr(l, attr))
    }

    pub fn readdir(&self, dir_ino: u64, cookie: u64, max_entries: usize) -> VfsResult<ReaddirPage> {
        let (mount_id, local_dir) = decode_global_ino(dir_ino);
        if mount_id == 0 {
            // The synthetic directories change only when a line or run is added or removed.
            let version = self.mounts_r().version;
            return self.readdir_cache.page((local_dir, 0, version), cookie, max_entries, || {
                Ok(match local_dir {
                    PROJECT_ROOT_INO => vec![
                        DirEntry { ino: LINES_DIR_INO, kind: Directory, name: "lines".into(), cookie: 0 },
                        DirEntry { ino: RUNS_DIR_INO, kind: Directory, name: "runs".into(), cookie: 0 },
                    ],
                    LINES_DIR_INO => Self::readdir_mounted_children(&self.mounts_r().lines),
                    RUNS_DIR_INO => Self::readdir_mounted_children(&self.mounts_r().runs),
                    _ => return Err(NotFound),
                })
            });
        }

        let mut page = self.get_mount(mount_id)?.readdir(local_dir, cookie, max_entries)?;
        for entry in &mut page.entries {
            entry.ino = encode_global_ino(mount_id, entry.ino);
        }
        Ok(page)
    }

    pub fn readdir_with_attrs(
        &self,
        dir_ino: u64,
        cookie: u64,
        max_entries: usize,
    ) -> VfsResult<(ReaddirPage, Vec<Option<FileAttr>>)> {
        let (mount_id, local_dir) = decode_global_ino(dir_ino);
        if mount_id == 0 {
            let page = self.readdir(dir_ino, cookie, max_entries)?;
            let attrs = page.entries.iter().map(|e| self.getattr(e.ino).ok()).collect();
            return Ok((page, attrs));
        }
        let (mut page, mut attrs) = self.get_mount(mount_id)?.readdir_with_attrs(local_dir, cookie, max_entries)?;
        for entry in &mut page.entries {
            entry.ino = encode_global_ino(mount_id, entry.ino);
        }
        for attr in attrs.iter_mut().flatten() {
            attr.ino = encode_global_ino(mount_id, attr.ino);
        }
        Ok((page, attrs))
    }

    pub fn read_into(&self, ino: u64, offset: u64, dst: &mut [std::mem::MaybeUninit<u8>]) -> VfsResult<(usize, FileAttr)> {
        let (mount_id, local_ino, vfs) = self.route_mount(ino, IsDir)?;
        let (n, mut attr) = vfs.read_into(local_ino, offset, dst)?;
        attr.ino = encode_global_ino(mount_id, attr.ino);
        Ok((n, attr))
    }

    pub fn write_with_attr(&self, ino: u64, offset: u64, data: &[u8]) -> VfsResult<(usize, FileAttr)> {
        let (mount_id, local_ino, vfs) = self.route_mount(ino, ReadOnly)?;
        let (n, mut attr) = vfs.write_with_attr(local_ino, offset, data)?;
        attr.ino = encode_global_ino(mount_id, attr.ino);
        Ok((n, attr))
    }

    pub fn create_with_parent(&self, parent: u64, name: &str, mode: u32) -> VfsResult<(FileAttr, FileAttr)> {
        self.route_attr_pair(parent, ReadOnly, |vfs, p| vfs.create_with_parent(p, name, mode))
    }

    pub fn mkdir_with_parent(&self, parent: u64, name: &str, mode: u32) -> VfsResult<(FileAttr, FileAttr)> {
        self.route_attr_pair(parent, ReadOnly, |vfs, p| vfs.mkdir_with_parent(p, name, mode))
    }

    pub fn unlink_with_attrs(&self, parent: u64, name: &str) -> VfsResult<(FileAttr, FileAttr)> {
        self.route_attr_pair(parent, ReadOnly, |vfs, p| vfs.unlink_with_attrs(p, name))
    }

    pub fn rmdir_with_attrs(&self, parent: u64, name: &str) -> VfsResult<(FileAttr, FileAttr)> {
        self.route_attr_pair(parent, ReadOnly, |vfs, p| vfs.rmdir_with_attrs(p, name))
    }

    pub fn rename(&self, old_parent: u64, old_name: &str, new_parent: u64, new_name: &str) -> VfsResult<()> {
        self.rename_with_flags(old_parent, old_name, new_parent, new_name, false)
    }

    pub fn rename_with_flags(
        &self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
        noreplace: bool,
    ) -> VfsResult<()> {
        let (old_mid, old_local) = decode_global_ino(old_parent);
        let (new_mid, new_local) = decode_global_ino(new_parent);
        if old_mid == 0 || new_mid == 0 {
            return Err(ReadOnly);
        }
        if old_mid != new_mid {
            return Err(CrossDevice);
        }
        self.get_mount(old_mid)?.rename_with_flags(old_local, old_name, new_local, new_name, noreplace)
    }

    pub fn symlink(&self, parent: u64, name: &str, target: &str) -> VfsResult<FileAttr> {
        self.route_attr(parent, ReadOnly, |vfs, p| vfs.symlink(p, name, target))
    }

    pub fn symlink_with_parent(&self, parent: u64, name: &str, target: &str) -> VfsResult<(FileAttr, FileAttr)> {
        self.route_attr_pair(parent, ReadOnly, |vfs, p| vfs.symlink_with_parent(p, name, target))
    }

    pub fn readlink(&self, ino: u64) -> VfsResult<String> {
        let (_, local_ino, vfs) = self.route_mount(ino, InvalidInput("not a symlink".into()))?;
        vfs.readlink(local_ino)
    }

    /// The error for an attribute call on a synthetic directory, or `NotFound` for an inode that
    /// is not one.
    fn synthetic_dir(ino: u64, err: VfsError) -> VfsError {
        if matches!(ino, PROJECT_ROOT_INO | LINES_DIR_INO | RUNS_DIR_INO) { err } else { NotFound }
    }

    pub fn getxattr(&self, ino: u64, name: &str) -> VfsResult<Vec<u8>> {
        let (_, local_ino, vfs) = self.route_mount(ino, Self::synthetic_dir(ino, NoXattr))?;
        vfs.getxattr(local_ino, name)
    }

    /// The synthetic project directories have no attributes and accept none.
    pub fn listxattr(&self, ino: u64) -> VfsResult<Vec<String>> {
        match self.route_mount(ino, Self::synthetic_dir(ino, NoXattr)) {
            Ok((_, local_ino, vfs)) => vfs.listxattr(local_ino),
            Err(NoXattr) => Ok(vec![]),
            Err(e) => Err(e),
        }
    }

    pub fn setxattr(&self, ino: u64, name: &str, value: Option<&[u8]>, policy: XattrPolicy) -> VfsResult<()> {
        let (_, local_ino, vfs) = self.route_mount(ino, Self::synthetic_dir(ino, ReadOnly))?;
        vfs.setxattr(local_ino, name, value, policy)
    }

    /// Whether an FSKit item holds `ino` open for writing (see [`LineVfs::set_open_for_write`]).
    /// While it does, the file is in every change answer, so a write through a shared mapping
    /// that has not reached `write` yet is never missed by `status`, `snap` or Git.
    pub fn set_open_for_write(&self, ino: u64, open: bool) -> VfsResult<()> {
        let (_, local_ino, vfs) = self.route_mount(ino, Self::synthetic_dir(ino, IsDir))?;
        vfs.set_open_for_write(local_ino, open)
    }

    pub fn forget(&self, ino: u64, nlookup: u64) {
        if let Ok((_, local_ino, vfs)) = self.route_mount(ino, NotFound) {
            vfs.forget(local_ino, nlookup);
        }
    }

    pub fn statfs(&self) -> VfsResult<StatFs> {
        let first = self.mounts_r().by_mount_id.values().next().cloned();
        first.map_or_else(|| Ok(StatFs::default()), |vfs| vfs.statfs())
    }

    fn get_mount(&self, mount_id: u32) -> VfsResult<Arc<LineVfs>> {
        self.mounts_r().by_mount_id.get(&mount_id).cloned().ok_or(Stale)
    }

    fn synthetic_dir_attr(&self, ino: u64) -> FileAttr {
        FileAttr {
            ino,
            generation: 1,
            kind: Directory,
            mode: 0o755,
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            mtime: self.created_at,
            ctime: self.created_at,
            atime: self.created_at,
            ..Default::default()
        }
    }
}

impl Drop for ProjectVfs {
    fn drop(&mut self) {
        self.unmount_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{LayerSource, LayerSpec};
    use crate::vfs::LineConfig;
    use layr_objects::{ObjectPool, Tree};

    #[test]
    fn fork_line_rejects_duplicate_dst_name_without_overwriting_dst_state_dir() {
        let base = std::env::temp_dir().join(format!("layr-pvfs-fork-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let pool = ObjectPool::open(base.join("objects")).unwrap();
        let root_oid = pool.put_blob(&Tree::default().encode().unwrap()).unwrap();
        let tc = Arc::new(TreeCache::new());
        let pvfs = ProjectVfs::new("demo", tc.clone());
        let mk_vfs = |name: &str, state: &str| {
            let cfg = LineConfig::new(
                name,
                base.join(state),
                pool.clone(),
                tc.clone(),
                vec![LayerSpec { name: "main".into(), source: LayerSource::LayrTree { root_tree: root_oid } }],
                1_700_000_000,
            );
            Arc::new(LineVfs::open(cfg).unwrap())
        };
        pvfs.add_line("main", mk_vfs("main", "state-main")).unwrap();
        pvfs.add_line("feat", mk_vfs("feat", "state-feat")).unwrap();
        let sentinel = base.join("state-feat/keep.txt");
        std::fs::write(&sentinel, b"important").unwrap();

        let err = pvfs.fork_line("main", "feat", base.join("state-feat")).unwrap_err();
        assert!(matches!(err, VfsError::AlreadyExists), "expected AlreadyExists, got {err:?}");
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"important", "existing dst_state_dir must not be clobbered");
        let _ = std::fs::remove_dir_all(&base);
    }
}
