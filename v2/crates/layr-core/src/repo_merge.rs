//! Lazy Git tree-OID operations, unified 3-way merge/commit engine, fast workspace sync,
//! and racy-safe `stat_cache` for native `status()` (avoids decompressing unchanged blobs).

use crate::conflict::{contains_conflict_markers, extract_conflict_hunks, merge_3way_for_path, merge_3way_union};
use crate::layer::LayerRouter;
use crate::model::{
    now_unix, CommitRecord, FileChangeKind, FileStatus, LayerRecord, LineRecord, MergeResult, UnionMerge,
};
use crate::repo::{parse_author_name_email, FlatFile, Repo};
use anyhow::{anyhow, bail, Context, Result};
use layr_objects::{
    decode_git_tree, encode_git_tree, git_hash, GitObjKind, GitOid, GitTreeEntry, ObjectPool,
};
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

/// Lightweight pointer to a blob/symlink/gitlink in a Git tree (no blob decompression until needed).
/// Stores the canonical Git mode (`0o100644`, `0o100755`, `0o120000`, `0o160000`) directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitTreeLeaf {
    pub mode: u32,
    pub oid: GitOid,
}

/// The same observation feeds status, path-limited commits and frozen working trees.
#[derive(Default)]
pub(crate) struct WorkspaceScan {
    pub changes: BTreeMap<String, Vec<FileStatus>>,
    pub dirty: Vec<String>,
    pub git: BTreeMap<String, BTreeMap<String, (GitTreeLeaf, Option<Vec<u8>>)>>,
    pub base: BTreeMap<String, BTreeMap<String, GitTreeLeaf>>,
    pub private: BTreeMap<String, BTreeMap<String, FlatFile>>,
}

impl GitTreeLeaf {
    /// A reusable stat-cache entry carries only a hash. Verify the bytes on a later read.
    pub(crate) fn disk_bytes<'a>(&self, root: &Path, path: &str, bytes: &'a Option<Vec<u8>>) -> Result<std::borrow::Cow<'a, [u8]>> {
        if let Some(bytes) = bytes { return Ok(bytes.as_slice().into()); }
        Repo::validate_workspace_rel_path(root, path)?;
        let disk = fs::read(root.join(path))?;
        if git_hash(GitObjKind::Blob, &disk) != self.oid { bail!("input_changed: {path}"); }
        Ok(disk.into())
    }

    #[inline]
    pub fn from_git_mode(raw_mode: u32, oid: GitOid) -> Self {
        let mode = match raw_mode {
            0o120000 => 0o120000,
            0o160000 => 0o160000,
            m if (m & 0o111) != 0 => 0o100755,
            _ => 0o100644,
        };
        Self { mode, oid }
    }
    #[inline] pub fn is_symlink(&self) -> bool { self.mode == 0o120000 }
    #[inline] pub fn is_gitlink(&self) -> bool { self.mode == 0o160000 }
    #[inline] pub fn same_as(&self, other: &Self) -> bool { self.oid == other.oid && self.mode == other.mode }
    #[inline] pub fn git_mode(&self) -> u32 { self.mode }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StatEntry {
    dev: i64, ino: i64, size: i64, mtime_sec: i64, mtime_nsec: i64,
    ctime_sec: i64, ctime_nsec: i64, mode: i64, git_oid: String,
}

impl StatEntry {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(String, Self)> {
        Ok((r.get(0)?, Self {
            dev: r.get(1)?, ino: r.get(2)?, size: r.get(3)?, mtime_sec: r.get(4)?, mtime_nsec: r.get(5)?,
            ctime_sec: r.get(6)?, ctime_nsec: r.get(7)?, mode: r.get(8)?, git_oid: r.get(9)?,
        }))
    }

    fn from_meta(meta: &fs::Metadata, git_oid: String) -> Self {
        #[cfg(unix)]
        {
            Self {
                dev: meta.dev() as i64, ino: meta.ino() as i64, size: meta.size() as i64,
                mtime_sec: meta.mtime(), mtime_nsec: meta.mtime_nsec(),
                ctime_sec: meta.ctime(), ctime_nsec: meta.ctime_nsec(),
                mode: (meta.permissions().mode() & 0o777) as i64, git_oid,
            }
        }
        #[cfg(not(unix))]
        {
            let mt = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
            Self {
                dev: 0, ino: 0, size: meta.len() as i64,
                mtime_sec: mt.map(|d| d.as_secs() as i64).unwrap_or(0),
                mtime_nsec: mt.map(|d| d.subsec_nanos() as i64).unwrap_or(0),
                ctime_sec: 0, ctime_nsec: 0, mode: 0o644, git_oid,
            }
        }
    }

    fn reusable(&self, root_dev: Option<i64>, now: i64) -> bool {
        root_dev == Some(self.dev) && self.mtime_sec > 0 && self.mtime_sec.saturating_add(1) < now
            && self.ctime_sec > 0 && self.ctime_sec.saturating_add(1) < now
    }

    fn matches(&self, cur: &Self) -> bool {
        self.dev == cur.dev && self.ino == cur.ino && self.size == cur.size
            && self.mtime_sec == cur.mtime_sec && self.mtime_nsec == cur.mtime_nsec
            && self.ctime_sec == cur.ctime_sec && self.ctime_nsec == cur.ctime_nsec
            && ((self.mode & 0o111) != 0) == ((cur.mode & 0o111) != 0)
    }
}

impl FlatFile {
    pub(crate) fn mode(meta: &fs::Metadata) -> u32 {
        if meta.is_symlink() { return 0o120000; }
        #[cfg(unix)]
        { meta.permissions().mode() & 0o777 }
        #[cfg(not(unix))]
        { 0o644 }
    }

    pub(crate) fn read(path: &Path, meta: &fs::Metadata) -> Result<Self> {
        let symlink = meta.is_symlink();
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default().as_secs() as i64;
        let bytes = if symlink { fs::read_link(path)?.into_os_string().into_encoded_bytes() } else { fs::read(path)? };
        Ok(Self { mode: Self::mode(meta), bytes, symlink, mtime })
    }
}

pub(crate) struct WorkspaceFilter {
    cache_paths: HashSet<String>,
    skip_dirs: HashSet<String>,
    tracked_main_or_dir: HashSet<String>,
    gi: Option<ignore::gitignore::Gitignore>,
}

impl WorkspaceFilter {
    pub(crate) fn load(repo: &Repo, root: &Path, skip_dirs: HashSet<String>, tracked_main_or_dir: HashSet<String>) -> Self {
        // A sibling's working copy cannot define this line's caches. Keep
        // project exclusions available while a tracked config is being repaired.
        let config = repo.load_effective_config(Some(root)).or_else(|_| repo.load_project_local_config()).unwrap_or_default();
        let cache_paths = config.caches.into_values().map(|c| c.path).collect();
        let mut gi_builder = ignore::gitignore::GitignoreBuilder::new(root);
        let gi_path = root.join(".gitignore");
        if gi_path.is_file() { let _ = gi_builder.add(&gi_path); }
        Self { cache_paths, skip_dirs, tracked_main_or_dir, gi: gi_builder.build().ok() }
    }

    fn ignored(&self, path: &Path, is_dir: bool) -> bool {
        self.gi.as_ref().is_some_and(|g| g.matched_path_or_any_parents(path, is_dir).is_ignore())
    }
}

fn walk_workspace_dir<F>(
    root: &Path,
    dir: &Path,
    filter: &WorkspaceFilter,
    router: &LayerRouter,
    visit: &mut F,
) -> Result<()>
where
    F: FnMut(String, String, &Path, &fs::Metadata) -> Result<()>,
{
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let fname = entry.file_name();
        if fname.to_string_lossy().eq_ignore_ascii_case(".git") || fname == ".layr-cache" {
            continue;
        }
        let rel = path.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
        let meta = fs::symlink_metadata(&path)?;
        let is_dir = meta.is_dir() && !meta.file_type().is_symlink();
        if filter.cache_paths.contains(&rel) || (is_dir && filter.skip_dirs.contains(&rel)) {
            continue;
        }
        if is_dir && !filter.tracked_main_or_dir.contains(&rel) && path.join(".git").symlink_metadata().is_ok() {
            continue;
        }
        let owner = router.layer_for_path(&rel).to_string();
        // Match Git semantics: `.gitignore` ignores only UNTRACKED main-layer paths, never tracked
        // files (in any layer) or directories that could contain files routed to an upper layer!
        let upper_dir = is_dir && router.could_match_dir(&rel);
        if owner == crate::layer::MAIN_LAYER && !upper_dir && !filter.tracked_main_or_dir.contains(&rel)
            && filter.ignored(&path, is_dir)
        { continue; }
        if is_dir {
            walk_workspace_dir(root, &path, filter, router, visit)?;
        } else if meta.file_type().is_symlink() || meta.is_file() {
            visit(rel, owner, &path, &meta)?;
        }
    }
    Ok(())
}

fn classify_layer_changes<B, C>(
    layer_name: &str,
    base: &BTreeMap<String, B>,
    cur: &BTreeMap<String, C>,
    head_has_conflicts: bool,
    same_fn: impl Fn(&B, &C) -> bool,
    has_cm_fn: impl Fn(&str, &C) -> bool,
    changes_by_layer: &mut BTreeMap<String, Vec<FileStatus>>,
    all_dirty: &mut Vec<String>,
) {
    let mut layer_changes = Vec::new();
    let mut push = |p: &str, kind: FileChangeKind| {
        layer_changes.push(FileStatus { path: p.to_string(), layer: layer_name.to_string(), kind });
        all_dirty.push(p.to_string());
    };
    for p in cur.keys().chain(base.keys()).collect::<BTreeSet<_>>() {
        match (base.get(p), cur.get(p)) {
            (None, Some(c)) => {
                push(p, if has_cm_fn(p, c) { FileChangeKind::Conflicted } else { FileChangeKind::Added });
            }
            (Some(_), None) => push(p, FileChangeKind::Deleted),
            (Some(b), Some(c)) if !same_fn(b, c) => {
                push(p, if has_cm_fn(p, c) { FileChangeKind::Conflicted } else { FileChangeKind::Modified });
            }
            (Some(_), Some(c)) if head_has_conflicts && has_cm_fn(p, c) => {
                push(p, FileChangeKind::Conflicted);
            }
            _ => {}
        }
    }
    if !layer_changes.is_empty() {
        changes_by_layer.insert(layer_name.to_string(), layer_changes);
    }
}

#[cfg(target_os = "linux")]
fn root_has_trusted_ctime(root: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    const EXT_SUPER_MAGIC: i64 = 0xEF53;
    const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
    const XFS_SUPER_MAGIC: i64 = 0x5846_5342;
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const ZFS_SUPER_MAGIC: i64 = 0x2FC1_2FC1;
    let Ok(cpath) = CString::new(root.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(cpath.as_ptr(), &mut st) };
    if rc != 0 {
        return false;
    }
    let ftype = st.f_type as i64;
    matches!(
        ftype,
        EXT_SUPER_MAGIC | BTRFS_SUPER_MAGIC | XFS_SUPER_MAGIC | TMPFS_MAGIC | ZFS_SUPER_MAGIC
    )
}

#[cfg(target_os = "macos")]
fn root_has_trusted_ctime(root: &Path) -> bool {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = CString::new(root.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(cpath.as_ptr(), &mut st) };
    if rc != 0 {
        return false;
    }
    let fs_name = unsafe { CStr::from_ptr(st.f_fstypename.as_ptr()) }
        .to_string_lossy()
        .to_ascii_lowercase();
    matches!(fs_name.as_str(), "apfs" | "hfs")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn root_has_trusted_ctime(_root: &Path) -> bool {
    false
}

fn trusted_device(root: &Path) -> Option<i64> {
    #[cfg(unix)]
    if root_has_trusted_ctime(root) { return Some(root.metadata().ok()?.dev() as i64); }
    None
}

/// Per-sibling inputs reused across all paths in a single overlap query.
#[derive(Default)]
pub(crate) struct WorkspaceProbe {
    device: std::cell::OnceCell<Option<i64>>,
    filter: std::cell::OnceCell<WorkspaceFilter>,
    gitlinks: Option<BTreeMap<String, GitOid>>,
}

impl WorkspaceProbe {
    pub fn dirty(&mut self, repo: &Repo, conn: &rusqlite::Connection, line: &LineRecord,
                 layer: &str, rel: &str, leaf: Option<&GitTreeLeaf>) -> Result<bool> {
        let root = Path::new(&line.path);
        if Repo::ensure_no_symlink_ancestors(root, rel).is_err() { return Ok(leaf.is_some()); }
        let path = root.join(rel);
        let meta = match path.symlink_metadata() {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(leaf.is_some()),
            Err(e) => return Err(e.into()),
        };
        if meta.is_dir() {
            if layer != "main" || leaf.is_some_and(|l| !l.is_gitlink()) { return Ok(leaf.is_some()); }
            if self.gitlinks.is_none() {
                self.gitlinks = Some(repo.read_synced_staged_gitlinks(root, line.layer_heads.get(layer).map(String::as_str))?.unwrap_or_default());
            }
            return Ok(self.gitlinks.as_ref().and_then(|m| m.get(rel)).is_some_and(|id| Some(id) != leaf.map(|l| &l.oid)));
        }
        let Some(leaf) = leaf else {
            let filter = self.filter.get_or_init(|| WorkspaceFilter::load(repo, root, HashSet::new(), HashSet::new()));
            return Ok((meta.is_file() || meta.is_symlink()) && !Path::new(rel).ancestors().any(|p| filter.cache_paths.contains(p.to_string_lossy().as_ref()))
                && (layer != "main" || !filter.ignored(&path, false)));
        };
        if meta.is_file() {
            use rusqlite::OptionalExtension;
            let stat = StatEntry::from_meta(&meta, String::new());
            if stat.reusable(*self.device.get_or_init(|| trusted_device(root)), now_unix())
                && let Some((_, entry)) = conn.prepare_cached(
                    "SELECT path, dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, mode, git_oid
                     FROM stat_cache WHERE line_name = ?1 AND path = ?2"
                )?.query_row(params![line.name, rel], StatEntry::from_row).optional()?
                && entry.matches(&stat)
            {
                return Ok(entry.git_oid != leaf.oid.to_hex() || GitTreeLeaf::from_git_mode(stat.mode as u32, leaf.oid) != *leaf);
            }
        }
        Ok(!Repo::disk_matches_tree_leaf(&path, leaf))
    }
}

impl Repo {
    /// Read a canonical Git tree recursively into lightweight `(mode, oid, symlink)` entries
    /// WITHOUT decompressing any blob objects.
    pub(crate) fn read_git_tree_entries(&self, tree_oid: &GitOid) -> Result<BTreeMap<String, GitTreeLeaf>> {
        fn walk(
            pool: &ObjectPool,
            oid: &GitOid,
            prefix: &str,
            out: &mut BTreeMap<String, GitTreeLeaf>,
        ) -> Result<()> {
            let (kind, raw) = pool.get_git_object(oid)?;
            if kind != GitObjKind::Tree {
                bail!("expected git tree at {oid}, got {kind:?}");
            }
            for e in decode_git_tree(&raw)? {
                let path = if prefix.is_empty() {
                    e.name.clone()
                } else {
                    format!("{prefix}/{}", e.name)
                };
                if e.is_dir() {
                    walk(pool, &e.oid, &path, out)?;
                } else {
                    out.insert(path, GitTreeLeaf::from_git_mode(e.mode, e.oid));
                }
            }
            Ok(())
        }
        let mut out = BTreeMap::new();
        walk(&self.pool, tree_oid, "", &mut out)?;
        Ok(out)
    }

    pub(crate) fn read_commit_git_entries(&self, commit_oid: &str) -> Result<BTreeMap<String, GitTreeLeaf>> {
        let c = self
            .get_commit(commit_oid)?
            .ok_or_else(|| anyhow!("commit '{commit_oid}' not found"))?;
        let tid = GitOid::from_hex(&c.tree_id)?;
        self.read_git_tree_entries(&tid)
    }

    /// Build a canonical Git tree hierarchy directly from `GitTreeLeaf` entries without touching
    /// unchanged blobs.
    pub(crate) fn write_git_tree_from_entries<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a String, &'a GitTreeLeaf)>,
    ) -> Result<GitOid> {
        #[derive(Default)]
        struct DirNode<'a> {
            files: BTreeMap<&'a str, &'a GitTreeLeaf>,
            dirs: BTreeMap<&'a str, DirNode<'a>>,
        }
        fn flush(pool: &ObjectPool, node: &DirNode<'_>, prefix: &str) -> Result<GitOid> {
            let mut list = Vec::with_capacity(node.files.len() + node.dirs.len());
            for (&name, leaf) in &node.files {
                list.push(GitTreeEntry { mode: leaf.git_mode(), name: name.into(), oid: leaf.oid });
            }
            for (&name, sub) in &node.dirs {
                if node.files.contains_key(name) { bail!("file/directory path conflict at '{prefix}{name}'"); }
                let oid = flush(pool, sub, &format!("{prefix}{name}/"))?;
                list.push(GitTreeEntry { mode: 0o040000, name: name.into(), oid });
            }
            pool.put_git_object(GitObjKind::Tree, &encode_git_tree(&list))
        }
        let mut root = DirNode::default();
        for (path, leaf) in entries {
            let mut parts = path.split('/').filter(|s| !s.is_empty());
            let Some(name) = parts.next_back() else { continue; };
            let mut node = &mut root;
            for dir in parts {
                node = node.dirs.entry(dir).or_default();
            }
            node.files.insert(name, leaf);
        }
        flush(&self.pool, &root, "")
    }

    pub(crate) fn read_blob_bytes(&self, oid: &GitOid) -> Result<Vec<u8>> {
        Ok(self.pool.get_git_object(oid)?.1)
    }

    pub(crate) fn leaf_to_flat_file(&self, leaf: &GitTreeLeaf) -> Result<FlatFile> {
        let bytes = self.read_blob_bytes(&leaf.oid)?;
        Ok(FlatFile {
            mode: leaf.mode & 0o777,
            bytes,
            symlink: leaf.is_symlink(),
            mtime: 0,
        })
    }

    /// Lazy 3-way merge on Git tree OIDs: decompresses blobs ONLY for paths modified on both sides.
    pub(crate) fn merge_git_tree_entries(
        &self,
        base: &BTreeMap<String, GitTreeLeaf>,
        ours: &BTreeMap<String, GitTreeLeaf>,
        theirs: &BTreeMap<String, GitTreeLeaf>,
    ) -> Result<(
        BTreeMap<String, GitTreeLeaf>,
        Vec<String>,
        Vec<layr_api::ConflictHunk>,
        Vec<String>,
        Vec<UnionMerge>,
    )> {
        let mut out = BTreeMap::new();
        let mut conflicted = Vec::new();
        let mut hunks = Vec::new();
        let mut auto_resolved = Vec::new();
        let mut union_merged = Vec::new();
        // Read `.gitattributes` from ours only when a text conflict needs it.
        let mut union_attrs: Option<UnionAttrs> = None;
        let mut try_union = |p: &str, bb: &[u8], ob: &[u8], tb: &[u8]| -> Result<Option<Vec<u8>>> {
            if union_attrs.is_none() {
                union_attrs = Some(UnionAttrs::load(self, ours)?);
            }
            if !union_attrs.as_ref().is_some_and(|a| a.is_union(p)) {
                return Ok(None);
            }
            Ok(merge_3way_union(bb, ob, tb).map(|(content, regions)| {
                union_merged.push(UnionMerge { path: p.to_string(), regions });
                content
            }))
        };
        let paths: BTreeSet<&String> = base.keys().chain(ours.keys()).chain(theirs.keys()).collect();

        for p in paths {
            match (base.get(p), ours.get(p), theirs.get(p)) {
                // Unchanged on ours -> take theirs verbatim (zero blob reads!)
                (Some(b), Some(o), Some(t)) if b.same_as(o) => {
                    out.insert(p.clone(), t.clone());
                }
                // Unchanged on theirs -> take ours verbatim (zero blob reads!)
                (Some(b), Some(o), Some(t)) if b.same_as(t) => {
                    out.insert(p.clone(), o.clone());
                }
                // Identical edit on both sides -> take ours (zero blob reads!)
                (_, Some(o), Some(t)) if o.same_as(t) => {
                    out.insert(p.clone(), o.clone());
                }
                // Divergent modification on both sides -> decompress only these 3 blobs
                (Some(b), Some(o), Some(t)) => {
                    if o.is_symlink() != t.is_symlink() || o.is_gitlink() || t.is_gitlink() || b.is_gitlink() {
                        conflicted.push(p.clone());
                        out.insert(p.clone(), o.clone());
                    } else if o.oid == t.oid {
                        let mode = if (o.mode & 0o111) == (b.mode & 0o111) {
                            t.mode
                        } else {
                            o.mode
                        };
                        out.insert(p.clone(), GitTreeLeaf { mode, oid: o.oid });
                    } else {
                        let bb = self.read_blob_bytes(&b.oid)?;
                        let ob = self.read_blob_bytes(&o.oid)?;
                        let tb = self.read_blob_bytes(&t.oid)?;
                        let mut res = merge_3way_for_path(Some(p), &bb, &ob, &tb);
                        if res.has_conflicts && let Some(content) = try_union(p, &bb, &ob, &tb)? {
                            res = crate::conflict::MergeOutcome { content, has_conflicts: false, auto_resolved: false };
                        }
                        if res.has_conflicts {
                            conflicted.push(p.clone());
                            hunks.extend(extract_conflict_hunks(p, &res.content));
                        } else if res.auto_resolved {
                            auto_resolved.push(p.clone());
                        }
                        let new_oid = self.pool.put_git_object(GitObjKind::Blob, &res.content)?;
                        let mode = if (o.mode & 0o111) == (b.mode & 0o111) {
                            t.mode
                        } else {
                            o.mode
                        };
                        out.insert(p.clone(), GitTreeLeaf { mode, oid: new_oid });
                    }
                }
                // Both sides added the same path with different contents
                (None, Some(o), Some(t)) => {
                    if o.is_symlink() != t.is_symlink() || o.is_gitlink() || t.is_gitlink() {
                        conflicted.push(p.clone());
                        out.insert(p.clone(), o.clone());
                    } else {
                        let ob = self.read_blob_bytes(&o.oid)?;
                        let tb = self.read_blob_bytes(&t.oid)?;
                        let mut res = merge_3way_for_path(Some(p), &[], &ob, &tb);
                        if res.has_conflicts && let Some(content) = try_union(p, &[], &ob, &tb)? {
                            res = crate::conflict::MergeOutcome { content, has_conflicts: false, auto_resolved: false };
                        }
                        if res.has_conflicts {
                            conflicted.push(p.clone());
                            hunks.extend(extract_conflict_hunks(p, &res.content));
                        } else if res.auto_resolved {
                            auto_resolved.push(p.clone());
                        }
                        let new_oid = self.pool.put_git_object(GitObjKind::Blob, &res.content)?;
                        out.insert(p.clone(), GitTreeLeaf { mode: o.mode, oid: new_oid });
                    }
                }
                (None, Some(o), None) => {
                    out.insert(p.clone(), o.clone());
                }
                (None, None, Some(t)) => {
                    out.insert(p.clone(), t.clone());
                }
                // Deleted on theirs: conflict if modified on ours, else delete
                (Some(b), Some(o), None) => {
                    if !o.same_as(b) {
                        conflicted.push(p.clone());
                        if o.is_gitlink() || b.is_gitlink() {
                            out.insert(p.clone(), o.clone());
                        } else {
                            let bb = self.read_blob_bytes(&b.oid)?;
                            let ob = self.read_blob_bytes(&o.oid)?;
                            let res = merge_3way_for_path(Some(p), &bb, &ob, &[]);
                            hunks.extend(extract_conflict_hunks(p, &res.content));
                            let new_oid = self.pool.put_git_object(GitObjKind::Blob, &res.content)?;
                            out.insert(p.clone(), GitTreeLeaf { mode: o.mode, oid: new_oid });
                        }
                    }
                }
                // Deleted on ours: conflict if modified on theirs, else delete
                (Some(b), None, Some(t)) => {
                    if !t.same_as(b) {
                        conflicted.push(p.clone());
                        if t.is_gitlink() || b.is_gitlink() {
                            out.insert(p.clone(), t.clone());
                        } else {
                            let bb = self.read_blob_bytes(&b.oid)?;
                            let tb = self.read_blob_bytes(&t.oid)?;
                            let res = merge_3way_for_path(Some(p), &bb, &[], &tb);
                            hunks.extend(extract_conflict_hunks(p, &res.content));
                            let new_oid = self.pool.put_git_object(GitObjKind::Blob, &res.content)?;
                            out.insert(p.clone(), GitTreeLeaf { mode: t.mode, oid: new_oid });
                        }
                    }
                }
                (Some(_), None, None) | (None, None, None) => {}
            }
        }
        // Detect file/directory prefix conflicts in O(N * depth) via ancestor lookups on `out`.
        let mut to_remove: Vec<String> = Vec::new();
        for child in out.keys() {
            let mut cur = child.as_str();
            while let Some(slash) = cur.rfind('/') {
                let anc = &cur[..slash];
                if out.contains_key(anc) {
                    if !conflicted.iter().any(|x| x == anc) {
                        conflicted.push(anc.to_string());
                    }
                    if !conflicted.iter().any(|x| x == child) {
                        conflicted.push(child.clone());
                    }
                    if ours.contains_key(anc) {
                        to_remove.push(child.clone());
                    } else {
                        to_remove.push(anc.to_string());
                    }
                }
                cur = anc;
            }
        }
        for drop_path in to_remove {
            out.remove(&drop_path);
        }
        drop(try_union);
        Ok((out, conflicted, hunks, auto_resolved, union_merged))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_git_layer_commit_from_entries(
        &self, layer_name: &str, entries: &BTreeMap<String, GitTreeLeaf>, parents: Vec<GitOid>,
        on_base: Option<GitOid>, message: &str, author_name: &str, author_email: &str,
        change_id: Option<String>, timestamp: Option<i64>, has_conflicts: bool,
    ) -> Result<CommitRecord> {
        let tree_oid = self.write_git_tree_from_entries(entries)?;
        self.create_git_commit_record(layer_name, tree_oid, parents, on_base, message, author_name, author_email, change_id, timestamp, has_conflicts)
    }

    /// Create a canonical Git commit on `main` directly from `GitTreeLeaf` entries (zero blob decompression).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_main_commit_from_entries(
        &self, entries: &BTreeMap<String, GitTreeLeaf>, parents: Vec<GitOid>, message: &str,
        author_name: &str, author_email: &str, change_id: Option<String>, timestamp: Option<i64>, has_conflicts: bool,
    ) -> Result<CommitRecord> {
        self.create_git_layer_commit_from_entries("main", entries, parents, None, message, author_name, author_email, change_id, timestamp, has_conflicts)
    }

    pub(crate) fn set_commit_conflict_paths(&self, commit_oid: &str, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let json = serde_json::to_string(paths)?;
        self.db.write(|tx| {
            tx.execute(
                "UPDATE commits SET conflict_paths_json = ?1 WHERE oid = ?2",
                params![json, commit_oid],
            )?;
            Ok(())
        })
    }

    pub(crate) fn get_commit_conflict_paths(&self, commit_oid: &str) -> Result<Vec<String>> {
        let raw: Option<String> = self.db.query_opt(
            "SELECT conflict_paths_json FROM commits WHERE oid = ?1",
            params![commit_oid],
            |r| r.get(0),
        )?;
        Ok(raw
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .unwrap_or_default())
    }

    /// Sentinel entry stored in `conflict_paths_json` to preserve an unscoped legacy (v8)
    /// conflict alongside named conflict paths across merges and scoped snaps.
    pub(crate) const LEGACY_UNSCOPED_CONFLICT: &'static str = "";

    pub(crate) fn inherit_parent_conflict_paths(&self, parents: &[(&str, bool)], conflicted: &mut Vec<String>) -> Result<()> {
        for &(oid, has_c) in parents {
            if !has_c { continue; }
            let paths = self.get_commit_conflict_paths(oid)?;
            if paths.is_empty() {
                if !conflicted.iter().any(|p| p == Self::LEGACY_UNSCOPED_CONFLICT) {
                    conflicted.push(Self::LEGACY_UNSCOPED_CONFLICT.to_string());
                }
            } else {
                for cp in paths {
                    if !conflicted.contains(&cp) { conflicted.push(cp); }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn tree_entries_carry_conflict_markers(
        &self,
        entries: &BTreeMap<String, GitTreeLeaf>,
        check_paths: impl Iterator<Item = impl AsRef<str>>,
    ) -> Result<bool> {
        for p in check_paths {
            if let Some(leaf) = entries.get(p.as_ref()) {
                if !leaf.is_symlink() && !leaf.is_gitlink() {
                    let bytes = self.read_blob_bytes(&leaf.oid)?;
                    if contains_conflict_markers(&bytes) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    /// Unified 3-way commit engine shared by `cherry_pick` and `revert` (zero unchanged-blob decompression).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_three_way_main_op(
        &self,
        line_name: &str,
        op_verb: &str,
        op_kind: &str,
        op_summary: &str,
        base_entries: &BTreeMap<String, GitTreeLeaf>,
        theirs_entries: &BTreeMap<String, GitTreeLeaf>,
        theirs_conflict: Option<(&str, bool)>,
        commit_message: &str,
        author_raw: Option<&str>,
        stop_at: Option<&str>,
    ) -> Result<MergeResult> {
        let mut line = self
            .get_line(line_name)?
            .ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        self.ensure_line_clean_for_tree_op(line_name, op_verb)?;
        let head_oid = line
            .layer_heads
            .get("main")
            .cloned()
            .ok_or_else(|| anyhow!("line '{line_name}' has no commits"))?;
        let head_c = self
            .get_commit(&head_oid)?
            .ok_or_else(|| anyhow!("commit '{head_oid}' not found"))?;
        let old_heads = line.layer_heads.clone();
        let head_entries = self.read_git_tree_entries(&GitOid::from_hex(&head_c.tree_id)?)?;
        let (merged, mut conflicted, conflict_hunks, auto_resolved_paths, union_merged) =
            self.merge_git_tree_entries(base_entries, &head_entries, theirs_entries)?;
        // Like rebase: only conflicts this merge creates stop it, not inherited ones.
        if let Some(at) = stop_at && !conflicted.is_empty() {
            let subject = commit_message.lines().next().unwrap_or_default();
            return Err(crate::ConflictStop::new(op_kind, line_name, &crate::repo::short_oid(at), subject, conflicted).into());
        }
        let mut sources = vec![(head_oid.as_str(), head_c.has_conflicts)];
        if let Some(tc) = theirs_conflict {
            sources.push(tc);
        }
        self.inherit_parent_conflict_paths(&sources, &mut conflicted)?;
        let mut carried_markers = false;
        if conflicted.is_empty() {
            if head_c.has_conflicts {
                carried_markers = self.tree_entries_carry_conflict_markers(&merged, merged.keys())?;
            } else {
                // Even when HEAD had no conflict markers, a clean cherry-pick or revert can bring
                // in a blob from `theirs_entries` that carries conflict markers.
                let changed_from_head: Vec<&String> = merged
                    .iter()
                    .filter(|(k, v)| head_entries.get(*k).is_none_or(|hv| !hv.same_as(v)))
                    .map(|(k, _)| k)
                    .collect();
                if !changed_from_head.is_empty() {
                    carried_markers = self
                        .tree_entries_carry_conflict_markers(&merged, changed_from_head.into_iter())?;
                }
            }
        }
        let (fallback_name, fallback_email) = self.global_cfg.commit_identity();
        let (author_name, author_email) = match author_raw {
            Some(a) => parse_author_name_email(a, &fallback_name, &fallback_email),
            None => (fallback_name, fallback_email),
        };
        let has_conflicts = !conflicted.is_empty() || carried_markers;
        let rec = self.create_main_commit_from_entries(
            &merged,
            vec![GitOid::from_hex(&head_oid)?],
            commit_message,
            &author_name,
            &author_email,
            None,
            None,
            has_conflicts,
        )?;
        self.set_commit_conflict_paths(&rec.oid, &conflicted)?;
        if let Some(ref_name) = &line.attached_ref {
            self.ensure_ref_admits_commit(ref_name, &rec.oid)?;
        }
        line.layer_heads.insert("main".to_string(), rec.oid.clone());
        self.apply_line_main_head_with_op(&line, &old_heads, &rec.oid, op_kind, op_summary)?;
        Ok(MergeResult {
            commit_oid: rec.oid,
            base_oid: Some(head_oid),
            has_conflicts,
            conflicted_paths: conflicted,
            conflict_hunks,
            auto_resolved_paths,
            union_merged,
            dropped_commits: Vec::new(),
        })
    }

    /// Compare a path on disk directly against a `GitTreeLeaf` without decompressing any pool blob.
    pub(crate) fn disk_matches_tree_leaf(dst: &Path, expected: &GitTreeLeaf) -> bool {
        if expected.is_gitlink() {
            return match fs::symlink_metadata(dst) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {
                    fs::read_dir(dst).ok().is_some_and(|mut rd| rd.next().is_none())
                }
                _ => false,
            };
        }
        let Ok(meta) = fs::symlink_metadata(dst) else {
            return false;
        };
        if expected.is_symlink() {
            if !meta.file_type().is_symlink() {
                return false;
            }
            let Ok(target) = fs::read_link(dst) else {
                return false;
            };
            return git_hash(GitObjKind::Blob, target.as_os_str().as_encoded_bytes()) == expected.oid;
        }
        if !meta.is_file() || meta.file_type().is_symlink() {
            return false;
        }
        #[cfg(unix)]
        if ((meta.permissions().mode() & 0o111) != 0) != ((expected.mode & 0o111) != 0) {
            return false;
        }
        let Ok(bytes) = fs::read(dst) else {
            return false;
        };
        git_hash(GitObjKind::Blob, &bytes) == expected.oid
    }

    /// True if `dst` on a case-insensitive filesystem aliases a path scheduled for deletion
    /// whose on-disk contents still match `old_entries`.
    pub(crate) fn is_case_only_rename_alias(
        root: &Path,
        rel: &str,
        dst: &Path,
        deleted_paths: &BTreeSet<&str>,
        old_entries: &BTreeMap<String, GitTreeLeaf>,
    ) -> bool {
        deleted_paths.iter().any(|old_rel| {
            if !old_rel.eq_ignore_ascii_case(rel) || *old_rel == rel {
                return false;
            }
            #[cfg(unix)]
            {
                let (Ok(m1), Ok(m2)) = (fs::symlink_metadata(dst), fs::symlink_metadata(root.join(old_rel))) else {
                    return false;
                };
                if m1.dev() != m2.dev() || m1.ino() != m2.ino() {
                    return false;
                }
            }
            #[cfg(not(unix))]
            let _ = root;
            old_entries
                .get(*old_rel)
                .is_some_and(|of| Self::disk_matches_tree_leaf(dst, of))
        })
    }

    /// Fast `only_main_changed` collision preflight using lightweight `GitTreeLeaf` maps
    /// (zero blob reads for unchanged paths).
    pub(crate) fn check_main_entries_transition_safe(
        &self,
        line: &LineRecord,
        old_oid: Option<&str>,
        new_oid: Option<&str>,
    ) -> Result<()> {
        let old_entries = match old_oid {
            Some(o) => self.read_commit_git_entries(o)?,
            None => BTreeMap::new(),
        };
        let new_entries = match new_oid {
            Some(o) => self.read_commit_git_entries(o)?,
            None => BTreeMap::new(),
        };
        let router = self
            .list_layers()
            .ok()
            .and_then(|ls| LayerRouter::from_layers(&ls).ok());
        let root = Path::new(&line.path);
        if old_oid != new_oid {
            self.check_no_staged_git_index_edits(line, old_oid, false, true)?;
        }
        let deleted_paths: BTreeSet<&str> = old_entries
            .iter()
            .filter(|(rel, of)| {
                let removed_or_gitlink = match new_entries.get(*rel) {
                    None => true,
                    Some(nf) => !of.is_gitlink() && nf.is_gitlink(),
                };
                removed_or_gitlink && !router.as_ref().is_some_and(|r| r.layer_for_path(rel) != "main")
            })
            .map(|(rel, _)| rel.as_str())
            .collect();

        // 0. Pre-flight ancestor safety check (symlinks + non-directory obstructions) for BOTH
        // deletions and writes before reading disk or advancing any ref.
        for rel in &deleted_paths {
            Self::ensure_ancestors_traversable(root, rel, &deleted_paths)?;
        }
        for (rel, nf) in &new_entries {
            if router.as_ref().is_some_and(|r| r.layer_for_path(rel) != crate::layer::MAIN_LAYER) {
                continue;
            }
            if old_entries.get(rel).is_some_and(|of| of.same_as(nf)) {
                continue;
            }
            Self::ensure_ancestors_traversable(root, rel, &deleted_paths)?;
            if !nf.is_gitlink() {
                let _ = self.pool.get_git_object(&nf.oid)?;
            }
        }

        // 1. Untracked collisions for paths newly introduced by `new_entries`.
        for (rel, nf) in &new_entries {
            if old_entries.contains_key(rel) {
                continue;
            }
            if router.as_ref().is_some_and(|r| r.layer_for_path(rel) != "main") {
                continue;
            }
            let dst = root.join(rel);
            let Ok(md) = dst.symlink_metadata() else {
                continue;
            };
            if self.is_managed_cache_symlink(&dst) || Self::disk_matches_tree_leaf(&dst, nf) {
                continue;
            }
            // Allow clean directory -> file swap when every descendant inside `dst` is tracked
            // in `old_entries` and scheduled for deletion in Phase 1.
            if md.is_dir() && !md.file_type().is_symlink() && Self::dir_entries_all_in(root, &dst, &deleted_paths)? {
                continue;
            }
            // Allow case-only rename on case-insensitive filesystems (e.g. APFS).
            if Self::is_case_only_rename_alias(root, rel, &dst, &deleted_paths, &old_entries) {
                continue;
            }
            bail!(
                "untracked file '{rel}' in line '{}' would be overwritten; move or commit it first",
                line.name
            );
        }

        // 2. Dirty tracked collisions ONLY for paths that actually changed between `old_entries` and `new_entries`.
        for (rel, of) in &old_entries {
            if new_entries.get(rel).is_some_and(|nf| of.same_as(nf)) {
                continue;
            }
            if router.as_ref().is_some_and(|r| r.layer_for_path(rel) != "main") {
                continue;
            }
            let dst = root.join(rel);
            if self.is_managed_cache_symlink(&dst) {
                continue;
            }
            let md = dst.symlink_metadata().ok();
            let gl_bump_safe = of.is_gitlink()
                && new_entries.get(rel).is_some_and(GitTreeLeaf::is_gitlink)
                && md.as_ref().is_none_or(|m| m.is_dir() && !m.file_type().is_symlink());
            if gl_bump_safe
                || (md.is_none() && !new_entries.contains_key(rel))
                || Self::disk_matches_tree_leaf(&dst, of)
                || new_entries
                    .get(rel)
                    .is_some_and(|nf| Self::disk_matches_tree_leaf(&dst, nf))
            {
                continue;
            }
            bail!(
                "local uncommitted changes to '{rel}' in line '{}' would be overwritten; commit or stash them first",
                line.name
            );
        }
        Ok(())
    }

    /// Fast `only_main_changed` workspace sync using lightweight `GitTreeLeaf` maps.
    /// Reads/writes ONLY files that actually changed between `old_oid` and `new_oid`!
    pub(crate) fn sync_main_entries_fast(&self, line: &LineRecord, old_oid: Option<&str>, new_oid: Option<&str>) -> Result<()> {
        let root = Path::new(&line.path);
        fs::create_dir_all(root)?;
        let old_entries = old_oid.map(|o| self.read_commit_git_entries(o)).transpose()?.unwrap_or_default();
        let new_entries = new_oid.map(|o| self.read_commit_git_entries(o)).transpose()?.unwrap_or_default();
        let router = self.list_layers().ok().and_then(|ls| LayerRouter::from_layers(&ls).ok());
        // Pre-flight collision & symlink-ancestor checks (covers both deletions and writes)
        self.check_main_entries_transition_safe(line, old_oid, new_oid)?;
        self.apply_git_entries(line, &old_entries, &new_entries, router)
    }

    pub(crate) fn apply_git_entries(
        &self, line: &LineRecord, old_entries: &BTreeMap<String, GitTreeLeaf>,
        new_entries: &BTreeMap<String, GitTreeLeaf>, router: Option<LayerRouter>,
    ) -> Result<()> {
        let root = Path::new(&line.path);
        // Phase 1: remove deleted paths (and regular files/symlinks replaced by a gitlink)
        for (rel, of) in old_entries {
            if new_entries.get(rel).is_some_and(|nf| of.is_gitlink() || !nf.is_gitlink())
                || router.as_ref().is_some_and(|r| r.layer_for_path(rel) != crate::layer::MAIN_LAYER)
            { continue; }
            Self::validate_workspace_rel_path(root, rel)?;
            let p = root.join(rel);
            if let Ok(md) = p.symlink_metadata() && !self.is_managed_cache_symlink(&p) {
                let rm = if of.is_gitlink() && md.is_dir() && !md.file_type().is_symlink() { fs::remove_dir(&p) } else { fs::remove_file(&p) };
                if let Err(e) = rm && e.kind() != std::io::ErrorKind::NotFound {
                    return Err(e).with_context(|| format!("remove deleted tracked file {}", p.display()));
                }
                Self::prune_empty_parents(root, &p);
            }
        }
        // Phase 2: write ONLY added or changed blobs (zero decompression for unchanged files!)
        for (rel, nf) in new_entries {
            if router.as_ref().is_some_and(|r| r.layer_for_path(rel) != crate::layer::MAIN_LAYER)
                || old_entries.get(rel).is_some_and(|of| of.same_as(nf))
            { continue; }
            Self::validate_workspace_rel_path(root, rel)?;
            if nf.is_gitlink() { fs::create_dir_all(root.join(rel))?; continue; }
            let flat = self.leaf_to_flat_file(nf)?;
            Self::write_flat_file(line, rel, &flat)?;
        }
        Ok(())
    }

    pub(crate) fn main_gitlink_dirs(&self, line: &LineRecord) -> Result<HashSet<String>> {
        let mut out = HashSet::new();
        for (lname, oid) in &line.layer_heads {
            if (lname == "main" || self.layer_uses_git_objects(lname))
                && let Some(c) = self.get_commit(oid)?
            {
                for (p, leaf) in self.read_git_tree_entries(&GitOid::from_hex(&c.tree_id)?)? {
                    if leaf.is_gitlink() { out.insert(p); }
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn walk_workspace<F>(&self, line: &LineRecord, layers: &[LayerRecord], isolated: &[String], mut visit: F) -> Result<BTreeMap<String, GitOid>>
    where
        F: FnMut(String, String, &Path, &fs::Metadata) -> Result<()>,
    {
        let root = Path::new(&line.path);
        if !root.is_absolute() {
            bail!("line '{}' has an ambiguous relative workspace path '{}'; recreate or re-attach with an absolute path", line.name, line.path);
        }
        if !root.is_dir() { return Ok(BTreeMap::new()); }
        let router = LayerRouter::from_layers(layers)?;
        // The same index read supplies the gitlink OIDs and the directories
        // to skip. Files inside a populated submodule belong to that repository.
        let mut links = self.read_synced_staged_gitlinks(root, line.layer_heads.get("main").map(String::as_str))?.unwrap_or_default();
        links.retain(|p, _| root.join(p).symlink_metadata().is_ok_and(|m| m.is_dir()));
        let mut skip_dirs: HashSet<_> = links.keys().cloned().collect();
        let mut tracked_main_or_dir = HashSet::new();
        let mut mark_tracked = |p: String| {
            let mut cur = p.as_str();
            while let Some((dir, _)) = cur.rsplit_once('/') {
                if !tracked_main_or_dir.insert(dir.to_string()) { break; }
                cur = dir;
            }
            tracked_main_or_dir.insert(p);
        };
        for (lname, oid) in &line.layer_heads {
            let Some(c) = self.get_commit(oid)? else { continue; };
            if lname == "main" || self.layer_uses_git_objects(lname) {
                for (p, leaf) in self.read_git_tree_entries(&GitOid::from_hex(&c.tree_id)?)? {
                    if leaf.is_gitlink() { skip_dirs.insert(p.clone()); }
                    mark_tracked(p);
                }
            } else if let Ok(files) = self.read_commit_files(&c) {
                for p in files.into_keys() { mark_tracked(p); }
            }
        }
        let mut filter = WorkspaceFilter::load(self, root, skip_dirs, tracked_main_or_dir);
        filter.cache_paths.extend(isolated.iter().cloned());
        walk_workspace_dir(root, root, &filter, &router, &mut visit)?;
        Ok(links)
    }

    /// Fast `status` for native lines using racy-safe SQLite `stat_cache` + Git tree OIDs.
    /// Avoids reading unchanged files from disk and avoids decompressing HEAD blobs from `ObjectPool`!
    pub(crate) fn status_fast_native(
        &self,
        line: &LineRecord,
    ) -> Result<(BTreeMap<String, Vec<FileStatus>>, Vec<String>)> {
        let layers = self.effective_layers_for_line(Path::new(&line.path))?;
        self.status_fast_native_with_layers(line, &layers)
    }

    pub(crate) fn status_fast_native_with_layers(
        &self,
        line: &LineRecord,
        layers: &[LayerRecord],
    ) -> Result<(BTreeMap<String, Vec<FileStatus>>, Vec<String>)> {
        let scan = self.scan_layers(line, layers)?;
        Ok((scan.changes, scan.dirty))
    }

    pub(crate) fn scan_layers(&self, line: &LineRecord, layers: &[LayerRecord]) -> Result<WorkspaceScan> {
        self.scan_layers_against(line, layers, None)
    }

    pub(crate) fn scan_layers_against(&self, line: &LineRecord, layers: &[LayerRecord], base: Option<&CommitRecord>) -> Result<WorkspaceScan> {
        if line.mount_kind == "lazy" { return Ok(WorkspaceScan::default()); }
        let root = Path::new(&line.path);
        if !root.is_absolute() {
            bail!("line '{}' has an ambiguous relative workspace path '{}'; recreate or re-attach with an absolute path", line.name, line.path);
        }
        if !root.is_dir() {
            bail!("workspace directory '{}' for line '{}' does not exist", root.display(), line.name);
        }
        if self.vfs_offline(line) {
            bail!("line '{}' is an offline LayrFS line; start `layr host` first", line.name);
        }
        self.sync_git_alternates_if_stale(&root.join(".git"));

        // Load existing stat_cache for this line in one fast SQLite read.
        let root_dev = trusted_device(root);
        let trusted_ctime = root_dev.is_some();
        let stat_map: HashMap<String, StatEntry> = if trusted_ctime {
            self.db
                .query_vec(
                    "SELECT path, dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, mode, git_oid
                     FROM stat_cache WHERE line_name = ?1",
                    params![line.name],
                    StatEntry::from_row,
                )
                .unwrap_or_default()
                .into_iter()
                .collect()
        } else {
            HashMap::new()
        };

        let now_sec = now_unix();
        let mut scan = WorkspaceScan::default();
        for l in layers {
            if l.name == "main" || l.visibility.is_git_backed() {
                scan.git.insert(l.name.clone(), BTreeMap::new());
            } else {
                scan.private.insert(l.name.clone(), BTreeMap::new());
            }
        }

        let mut stat_updates = Vec::new();
        let mut seen_git_paths = HashSet::new();
        let links = self.walk_workspace(line, layers, &[], |rel, owner, path, meta| {
            layr_objects::cost::inc(layr_objects::cost::Cost::FilesStat);
            let Some(files) = scan.git.get_mut(&owner) else {
                scan.private.entry(owner).or_default().insert(rel, FlatFile::read(path, meta)?);
                return Ok(());
            };
            seen_git_paths.insert(rel.clone());
            // Only reuse regular files on the root device outside the racy timestamp window.
            let stat = StatEntry::from_meta(meta, String::new());
            let reusable = meta.is_file() && stat.reusable(root_dev, now_sec);
            if reusable && let Some(entry) = stat_map.get(&rel).filter(|e| e.matches(&stat))
                && let Ok(oid) = GitOid::from_hex(&entry.git_oid)
            {
                layr_objects::cost::inc(layr_objects::cost::Cost::StatCacheHits);
                files.insert(rel, (GitTreeLeaf::from_git_mode(stat.mode as u32, oid), None));
            } else {
                let file = FlatFile::read(path, meta)?;
                layr_objects::cost::inc(layr_objects::cost::Cost::FilesHashed);
                layr_objects::cost::add(layr_objects::cost::Cost::BytesHashed, file.bytes.len() as u64);
                let oid = git_hash(GitObjKind::Blob, &file.bytes);
                if reusable {
                    stat_updates.push((rel.clone(), StatEntry { git_oid: oid.to_hex(), ..stat }));
                }
                files.insert(rel, (GitTreeLeaf::from_git_mode(file.mode, oid), Some(file.bytes)));
            }
            Ok(())
        })?;

        if let Some(main) = scan.git.get_mut(crate::layer::MAIN_LAYER) {
            for (p, oid) in links {
                main.insert(p, (GitTreeLeaf::from_git_mode(0o160000, oid), None));
            }
        }

        // Persist stat_cache updates/pruning in one fast transaction.
        let stale_paths: Vec<String> = stat_map
            .keys()
            .filter(|k| !seen_git_paths.contains(*k))
            .cloned()
            .collect();
        if trusted_ctime && (!stat_updates.is_empty() || !stale_paths.is_empty()) {
            let _ = self.db.write(|tx| {
                for p in &stale_paths {
                    tx.execute("DELETE FROM stat_cache WHERE line_name = ?1 AND path = ?2", params![line.name, p])?;
                }
                for (p, e) in &stat_updates {
                    tx.execute(
                        "INSERT OR REPLACE INTO stat_cache(line_name, path, dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, mode, git_oid)
                         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                        params![line.name, p, e.dev, e.ino, e.size, e.mtime_sec, e.mtime_nsec, e.ctime_sec, e.ctime_nsec, e.mode, e.git_oid],
                    )?;
                }
                Ok(())
            });
        }

        // 1. Diff Git-backed layers by OID (zero pool blob decompression for unchanged files!).
        for (layer_name, cur_with_gl) in &mut scan.git {
            let head = line.layer_heads.get(layer_name);
            let head_commit = match head {
                Some(o) => self.get_commit(o)?,
                None => None,
            };
            let (base_entries, head_has_conflicts) = match head_commit {
                Some(c) => {
                    let tid = GitOid::from_hex(&c.tree_id)?;
                    (self.read_git_tree_entries(&tid)?, c.has_conflicts)
                }
                None => (BTreeMap::new(), false),
            };
            let has_head_gl = base_entries.values().any(GitTreeLeaf::is_gitlink);
            // Submodule gitlinks (mode 160000) are materialized as empty dirs on both native and FUSE;
            // report as Deleted when removed/renamed away, or Modified/Added when replaced by a file or staged in `.git/index`.
            if has_head_gl {
                for (p, leaf) in &base_entries {
                    if leaf.is_gitlink() && root.join(p).is_dir() {
                        cur_with_gl.entry(p.clone()).or_insert_with(|| (leaf.clone(), None));
                    }
                }
            }
            // The checkout's actual HEAD determines ignored files and staged gitlinks.
            // A diff base only changes which tree we compare the observed files to.
            let (base_entries, head_has_conflicts) = match base.filter(|c| &c.layer == layer_name && head != Some(&c.oid)) {
                Some(c) => (self.read_git_tree_entries(&GitOid::from_hex(&c.tree_id)?)?, c.has_conflicts),
                None => (base_entries, head_has_conflicts),
            };
            classify_layer_changes(
                layer_name,
                &base_entries,
                cur_with_gl,
                head_has_conflicts,
                |bl, (cl, _)| bl.same_as(cl),
                |p, (cl, b)| {
                    !cl.is_symlink()
                        && match b {
                            Some(bytes) => contains_conflict_markers(bytes),
                            None => fs::read(root.join(p)).map(|bytes| contains_conflict_markers(&bytes)).unwrap_or(false),
                        }
                },
                &mut scan.changes,
                &mut scan.dirty,
            );
            scan.base.insert(layer_name.clone(), base_entries);
        }

        // 2. Diff private layers (small set of encrypted files).
        for (layer_name, cur_files) in &scan.private {
            let (base_files, head_has_conflicts) = if let Some(c) = base.filter(|c| &c.layer == layer_name) {
                (self.read_commit_files(c)?, c.has_conflicts)
            } else if let Some(o) = line.layer_heads.get(layer_name) && let Some(c) = self.get_commit(o)? {
                (self.read_commit_files(&c).unwrap_or_default(), c.has_conflicts)
            } else { (BTreeMap::new(), false) };
            classify_layer_changes(
                layer_name,
                &base_files,
                cur_files,
                head_has_conflicts,
                Self::flat_file_same_content,
                |_, cf| !cf.symlink && contains_conflict_markers(&cf.bytes),
                &mut scan.changes,
                &mut scan.dirty,
            );
        }

        Ok(scan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CommitOptions;
    use std::time::Instant;

    #[test]
    fn large_tree_2000_files_lazy_merge_rebase_sync_and_stat_cache_status() {
        let home = std::env::temp_dir().join(format!(
            "layr2-large-lazy-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        ));
        let _ = fs::remove_dir_all(&home);
        let repo = Repo::init(&home, "big").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

        // Seed 2,000 files across 20 subdirectories.
        for d in 0..20 {
            let sub = main_dir.join(format!("pkg_{d:02}"));
            fs::create_dir_all(&sub).unwrap();
            for f in 0..100 {
                fs::write(sub.join(format!("mod_{f:03}.rs")), format!("pub const V_{d}_{f}: usize = {f};\n")).unwrap();
            }
        }
        repo.commit("main", CommitOptions { message: "seed 2000 files".into(), ..Default::default() })
            .unwrap();

        // Warm status + second cached status must be fast and clean.
        let _ = repo.status("main").unwrap();
        let t0 = Instant::now();
        let st = repo.status("main").unwrap();
        let status_ms = t0.elapsed().as_millis();
        assert!(st.changes_by_layer.is_empty());

        // Fork two feature lines, modify 1 file each, merge A -> main, rebase B onto main, merge B -> main!
        let f1 = repo.line_new("feat-a", Some("main"), None).unwrap();
        let f2 = repo.line_new("feat-b", Some("main"), None).unwrap();
        fs::write(Path::new(&f1.path).join("pkg_03/mod_042.rs"), "pub const V_3_42: usize = 999;\n").unwrap();
        repo.commit("feat-a", CommitOptions { message: "edit a".into(), ..Default::default() }).unwrap();

        fs::write(Path::new(&f2.path).join("pkg_17/mod_088.rs"), "pub const V_17_88: usize = 888;\n").unwrap();
        repo.commit("feat-b", CommitOptions { message: "edit b".into(), ..Default::default() }).unwrap();

        let t_m1 = Instant::now();
        let m1 = repo.merge("main", "feat-a").unwrap();
        let m1_ms = t_m1.elapsed().as_millis();
        assert!(!m1.has_conflicts);

        let t_rb = Instant::now();
        let rb = repo.rebase("feat-b", "main").unwrap();
        let rb_ms = t_rb.elapsed().as_millis();
        assert!(!rb.has_conflicts);

        let t_m2 = Instant::now();
        let m2 = repo.merge("main", "feat-b").unwrap();
        let m2_ms = t_m2.elapsed().as_millis();
        assert!(!m2.has_conflicts);

        assert_eq!(fs::read_to_string(main_dir.join("pkg_03/mod_042.rs")).unwrap(), "pub const V_3_42: usize = 999;\n");
        assert_eq!(fs::read_to_string(main_dir.join("pkg_17/mod_088.rs")).unwrap(), "pub const V_17_88: usize = 888;\n");
        assert_eq!(fs::read_to_string(main_dir.join("pkg_00/mod_000.rs")).unwrap(), "pub const V_0_0: usize = 0;\n");
        assert!(repo.status("main").unwrap().changes_by_layer.is_empty());

        eprintln!(
            "2000-file benchmark: status={status_ms}ms, ff-merge={m1_ms}ms, rebase={rb_ms}ms, merge={m2_ms}ms"
        );
        let _ = fs::remove_dir_all(&home);
    }
}

/// The `merge` attribute of `.gitattributes` files in one tree, as far as it selects
/// `merge=union`. Deeper files win over shallower ones, and later lines over earlier ones.
pub(crate) struct UnionAttrs {
    rules: Vec<(String, ignore::gitignore::Gitignore, bool)>,
}

impl UnionAttrs {
    pub(crate) fn load(repo: &Repo, tree: &BTreeMap<String, GitTreeLeaf>) -> Result<Self> {
        let mut files: Vec<(&String, &GitTreeLeaf)> = tree
            .iter()
            .filter(|(p, leaf)| (p.as_str() == ".gitattributes" || p.ends_with("/.gitattributes")) && !leaf.is_gitlink() && !leaf.is_symlink())
            .collect();
        files.sort_by_key(|(p, _)| (p.matches('/').count(), p.to_string()));
        let mut rules = Vec::new();
        for (path, leaf) in files {
            let dir = path.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default();
            let bytes = repo.read_blob_bytes(&leaf.oid)?;
            for line in String::from_utf8_lossy(&bytes).lines() {
                let mut words = line.split_whitespace();
                let Some(pattern) = words.next().filter(|w| !w.starts_with('#') && !w.starts_with('"')) else { continue };
                let mut union = None;
                for attr in words {
                    match attr {
                        "merge=union" => union = Some(true),
                        "merge" | "-merge" | "!merge" | "binary" => union = Some(false),
                        a if a.starts_with("merge=") => union = Some(false),
                        _ => {}
                    }
                }
                let Some(union) = union else { continue };
                let mut builder = ignore::gitignore::GitignoreBuilder::new(Path::new("/").join(&dir));
                if builder.add_line(None, pattern).is_ok() && let Ok(matcher) = builder.build() {
                    rules.push((dir.clone(), matcher, union));
                }
            }
        }
        Ok(Self { rules })
    }

    pub(crate) fn is_union(&self, path: &str) -> bool {
        let abs = Path::new("/").join(path);
        let mut union = false;
        for (dir, matcher, value) in &self.rules {
            let inside = dir.is_empty() || path.strip_prefix(dir.as_str()).is_some_and(|rest| rest.starts_with('/'));
            if inside && matcher.matched(&abs, false).is_ignore() {
                union = *value;
            }
        }
        union
    }
}
