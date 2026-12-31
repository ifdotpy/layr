//! Lazy Git tree-OID operations, unified 3-way merge/commit engine, fast workspace sync,
//! and racy-safe `stat_cache` for native `status()` (avoids decompressing unchanged blobs).

use crate::conflict::{contains_conflict_markers, extract_conflict_hunks, merge_3way_for_path, merge_3way_union};
use crate::git_index;
use crate::layer::{LayerRouter, MAIN_LAYER};
use crate::model::{CommitRecord, FileChangeKind, FileStatus, LayerRecord, LineRecord, MergeResult, UnionMerge};
use crate::repo::{FlatFile, Repo, parse_author_name_email, push_unique};
use crate::stat_cache::{StatEntry, StatFence, trusted_device};
use crate::workspace_walk::{
    WorkspaceFilter, ensure_listing_complete, is_apple_double, walk_workspace_dir, walk_workspace_paths,
};
use anyhow::{Context, Result, anyhow, bail};
use layr_objects::{
    GitObjKind, GitOid, GitTreeEntry, ObjectPool, encode_git_tree,
    fsutil::{lstat_opt, opt_io},
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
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

pub(crate) type GitTreeEntries = BTreeMap<String, GitTreeLeaf>;

/// The same observation feeds status, path-limited commits and frozen working trees.
#[derive(Default)]
pub(crate) struct WorkspaceScan {
    pub changes: BTreeMap<String, Vec<FileStatus>>,
    pub dirty: Vec<String>,
    pub git: BTreeMap<String, BTreeMap<String, (GitTreeLeaf, Option<Vec<u8>>)>>,
    pub base: BTreeMap<String, GitTreeEntries>,
    pub private: BTreeMap<String, BTreeMap<String, FlatFile>>,
    pub stat_fence_trusted: bool,
    pub stat_stale: Vec<String>,
    pub stat_updates: Vec<(String, StatEntry)>,
}

impl GitTreeLeaf {
    /// A reusable stat-cache entry carries only a hash. Verify the bytes on a later read.
    pub(crate) fn disk_bytes<'a>(
        &self,
        root: &Path,
        path: &str,
        bytes: &'a Option<Vec<u8>>,
    ) -> Result<std::borrow::Cow<'a, [u8]>> {
        if let Some(bytes) = bytes {
            return Ok(bytes.as_slice().into());
        }
        Repo::validate_workspace_rel_path(root, path)?;
        let disk = if self.is_symlink() {
            fs::read_link(root.join(path))?.into_os_string().into_encoded_bytes()
        } else {
            fs::read(root.join(path))?
        };
        if layr_objects::git_hash_with(self.oid.algo(), GitObjKind::Blob, &disk) != self.oid {
            bail!("input_changed: {path}");
        }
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
    #[inline]
    pub fn is_symlink(&self) -> bool {
        self.mode == 0o120000
    }
    #[inline]
    pub fn is_gitlink(&self) -> bool {
        self.mode == 0o160000
    }
    #[inline]
    pub fn same_as(&self, other: &Self) -> bool {
        self.oid == other.oid && self.mode == other.mode
    }
    #[inline]
    pub fn git_mode(&self) -> u32 {
        self.mode
    }
}

impl FlatFile {
    pub(crate) fn mode(meta: &fs::Metadata) -> u32 {
        if meta.is_symlink() {
            return 0o120000;
        }
        #[cfg(unix)]
        {
            meta.permissions().mode() & 0o777
        }
        #[cfg(not(unix))]
        {
            0o644
        }
    }

    pub(crate) fn read(path: &Path, meta: &fs::Metadata) -> Result<Self> {
        let symlink = meta.is_symlink();
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default().as_secs() as i64;
        let bytes = if symlink { fs::read_link(path)?.into_os_string().into_encoded_bytes() } else { fs::read(path)? };
        Ok(Self { mode: Self::mode(meta), bytes, symlink, mtime })
    }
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

/// Per-sibling inputs reused across all paths in a single overlap query.
#[derive(Default)]
pub(crate) struct WorkspaceProbe {
    device: std::cell::OnceCell<Option<i64>>,
    filter: std::cell::OnceCell<WorkspaceFilter>,
    gitlinks: Option<BTreeMap<String, GitOid>>,
    pub(crate) latest_dirty_mtime: i64,
    pub(crate) uncertain_dirty: bool,
}

impl WorkspaceProbe {
    pub(crate) fn note_meta(&mut self, root: &Path, meta: &fs::Metadata) {
        if let Ok(d) = meta.modified().and_then(|t| t.duration_since(UNIX_EPOCH).map_err(std::io::Error::other)) {
            self.latest_dirty_mtime = self.latest_dirty_mtime.max(d.as_secs() as i64);
        }
        #[cfg(unix)] // A ctime counts only on the trusted root's own device, not on a nested mount.
        if self.device.get_or_init(|| trusted_device(root)).is_some_and(|dev| dev == meta.dev() as i64) {
            self.latest_dirty_mtime = self.latest_dirty_mtime.max(meta.ctime());
        } else {
            self.uncertain_dirty = true;
        }
        #[cfg(not(unix))]
        {
            let _ = root;
            self.uncertain_dirty = true;
        }
    }

    pub(crate) fn note_closest_ancestor(&mut self, root: &Path, path: &Path) {
        let mut cur = path.parent();
        while let Some(dir) = cur {
            if !dir.starts_with(root) {
                break;
            }
            match dir.symlink_metadata() {
                Ok(meta) => return self.note_meta(root, &meta),
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => cur = dir.parent(),
                Err(_) => break,
            }
        }
        self.uncertain_dirty = true;
    }

    pub fn dirty(
        &mut self,
        repo: &Repo,
        conn: &Connection,
        line: &LineRecord,
        layer: &str,
        rel: &str,
        leaf: Option<&GitTreeLeaf>,
        tracked_dir: &mut dyn FnMut(&str) -> bool,
    ) -> Result<bool> {
        let root = Path::new(&line.path);
        let path = root.join(rel);
        if Repo::ensure_no_symlink_ancestors(root, rel).is_err() {
            if leaf.is_some() {
                self.note_closest_ancestor(root, &path);
                self.uncertain_dirty = true;
            }
            return Ok(leaf.is_some());
        }
        let meta = match path.symlink_metadata() {
            Ok(m) => m,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                if leaf.is_some() {
                    self.note_closest_ancestor(root, &path);
                }
                return Ok(leaf.is_some());
            }
            Err(e) => return Err(e.into()),
        };
        if meta.is_dir() {
            if layer != "main" || leaf.is_some_and(|l| !l.is_gitlink()) {
                if leaf.is_some() {
                    self.note_meta(root, &meta);
                }
                return Ok(leaf.is_some());
            }
            if self.gitlinks.is_none() {
                self.gitlinks = Some(
                    repo.read_synced_staged_gitlinks(line, line.layer_heads.get(layer).map(String::as_str))?.unwrap_or_default(),
                );
            }
            let dirty = self.gitlinks.as_ref().and_then(|m| m.get(rel)).is_some_and(|id| Some(id) != leaf.map(|l| &l.oid));
            if dirty {
                self.note_meta(root, &meta);
            }
            return Ok(dirty);
        }
        let Some(leaf) = leaf else {
            let filter = self.filter.get_or_init(|| WorkspaceFilter::load(repo, root, HashSet::new(), HashSet::new()));
            let excluded = Path::new(rel).ancestors().skip(1).filter(|p| !p.as_os_str().is_empty()).any(|p| {
                let s = p.to_string_lossy();
                filter.cache_paths.contains(s.as_ref())
                    || p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(".git") || n == ".layr-cache")
                    || (root.join(p).join(".git").symlink_metadata().is_ok() && !tracked_dir(s.as_ref()))
            });
            let dirty = (meta.is_file() || meta.is_symlink())
                && !excluded
                && !filter.cache_paths.contains(rel)
                && (layer != "main" || !filter.ignored(&path, false))
                && !is_apple_double(&path, &meta);
            if dirty {
                self.note_meta(root, &meta);
            }
            return Ok(dirty);
        };
        if meta.is_file() {
            let stat = StatEntry::from_meta(&meta, String::new());
            // No clock reading here: probing a sibling never writes into its workspace.
            if self.device.get_or_init(|| trusted_device(root)).is_some_and(|dev| stat.settled(&StatFence::coarse(dev)))
                && let Some((_, entry)) = conn
                    .prepare_cached(
                        "SELECT path, dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, mode, git_oid
                     FROM stat_cache WHERE line_name = ?1 AND path = ?2",
                    )?
                    .query_row(params![line.name, rel], StatEntry::from_row)
                    .optional()?
                && entry.matches(&stat)
            {
                let dirty = entry.git_oid != leaf.oid.to_hex() || GitTreeLeaf::from_git_mode(stat.mode(), leaf.oid) != *leaf;
                if dirty {
                    self.note_meta(root, &meta);
                }
                return Ok(dirty);
            }
        }
        let dirty = !Repo::entry_matches_leaf(&path, &meta, leaf)?;
        if dirty {
            self.note_meta(root, &meta);
        }
        Ok(dirty)
    }
}

impl Repo {
    /// Read a canonical Git tree recursively into lightweight `(mode, oid, symlink)` entries
    /// WITHOUT decompressing any blob objects.
    pub(crate) fn read_git_tree_entries(&self, tree_oid: &GitOid) -> Result<GitTreeEntries> {
        crate::flat_tree::cached(&self.project_dir, tree_oid, || Self::read_git_tree_entries_from_pool(&self.pool, tree_oid))
    }

    pub(crate) fn read_git_tree_entries_from_pool(pool: &ObjectPool, tree_oid: &GitOid) -> Result<GitTreeEntries> {
        fn walk(pool: &ObjectPool, oid: &GitOid, prefix: &mut String, out: &mut GitTreeEntries) -> Result<()> {
            let (kind, raw) = pool.get_git_object(oid)?;
            if kind != GitObjKind::Tree {
                bail!("expected git tree at {oid}, got {kind:?}");
            }
            let base_len = prefix.len();
            for entry in layr_objects::git_tree_entries_with(oid.algo(), &raw) {
                let (name, oid, mode) = entry?;
                let name = std::str::from_utf8(name).context("non-UTF-8 Git tree entry name")?;
                if base_len != 0 {
                    prefix.push('/');
                }
                prefix.push_str(name);
                if mode == 0o040000 {
                    walk(pool, &oid, prefix, out)?;
                } else {
                    out.insert(prefix.clone(), GitTreeLeaf::from_git_mode(mode, oid));
                }
                prefix.truncate(base_len);
            }
            Ok(())
        }
        let _pin = pool.pin_git_packs(false)?;
        let mut out = BTreeMap::new();
        walk(pool, tree_oid, &mut String::new(), &mut out)?;
        Ok(out)
    }

    pub(crate) fn read_commit_git_entries(&self, commit_oid: &str) -> Result<GitTreeEntries> {
        self.read_git_tree_entries(&GitOid::from_hex(&self.require_commit(commit_oid)?.tree_id)?)
    }

    /// Splice path-level changes (`Some(leaf)` = add/update, `None` = delete) onto an optional
    /// existing Git tree, reading and writing ONLY ancestor trees along changed paths.
    pub(crate) fn splice_git_tree<'a>(
        &self,
        base_tree: Option<GitOid>,
        changes: impl IntoIterator<Item = (&'a str, Option<&'a GitTreeLeaf>)>,
    ) -> Result<GitOid> {
        #[derive(Default)]
        struct Patch<'a> {
            files: BTreeMap<&'a str, Option<&'a GitTreeLeaf>>,
            dirs: BTreeMap<&'a str, Patch<'a>>,
        }
        fn apply(
            pool: &ObjectPool,
            algo: layr_objects::GitHashAlgo,
            base: Option<GitOid>,
            patch: &Patch<'_>,
            prefix: &str,
            is_root: bool,
        ) -> Result<Option<GitOid>> {
            let mut entries: BTreeMap<String, (u32, GitOid)> = BTreeMap::new();
            if let Some(oid) = base {
                let (kind, raw) = pool.get_git_object(&oid)?;
                if kind != GitObjKind::Tree {
                    bail!("expected git tree at {oid}, got {kind:?}");
                }
                for e in layr_objects::git_tree_entries_with(oid.algo(), &raw) {
                    let (name, id, mode) = e?;
                    let norm = if (mode & 0o170000) == 0o040000 { 0o040000 } else { GitTreeLeaf::from_git_mode(mode, id).mode };
                    entries.insert(std::str::from_utf8(name)?.to_owned(), (norm, id));
                }
            }
            for (&name, &leaf_opt) in &patch.files {
                if leaf_opt.is_none() && entries.get(name).is_some_and(|&(m, _)| m != 0o040000) {
                    entries.remove(name);
                }
            }
            for (&name, sub) in &patch.dirs {
                let sub_base = match entries.get(name).copied() {
                    Some((0o040000, id)) => Some(id),
                    Some(_) => bail!("file/directory path conflict at '{prefix}{name}'"),
                    None => None,
                };
                match apply(pool, algo, sub_base, sub, &format!("{prefix}{name}/"), false)? {
                    Some(sub_oid) => {
                        entries.insert(name.to_owned(), (0o040000, sub_oid));
                    }
                    None if entries.get(name).is_some_and(|&(m, _)| m == 0o040000) => {
                        entries.remove(name);
                    }
                    None => {}
                }
            }
            for (&name, &leaf_opt) in &patch.files {
                if let Some(leaf) = leaf_opt {
                    if let Some(&(0o040000, sub_oid)) = entries.get(name)
                        && !pool.get_git_object(&sub_oid)?.1.is_empty()
                    {
                        bail!("file/directory path conflict at '{prefix}{name}'");
                    }
                    entries.insert(name.to_owned(), (leaf.git_mode(), leaf.oid));
                }
            }
            if entries.is_empty() && !is_root {
                return Ok(None);
            }
            let list: Vec<GitTreeEntry> =
                entries.into_iter().map(|(name, (mode, oid))| GitTreeEntry { mode, name, oid }).collect();
            Ok(Some(pool.put_git_object_with(algo, GitObjKind::Tree, &encode_git_tree(&list))?))
        }
        let algo = base_tree.map_or_else(|| self.git_hash_algo(), |id| id.algo());
        let (mut root, mut any) = (Patch::default(), false);
        for (path, leaf) in changes {
            let mut parts = path.split('/').filter(|s| !s.is_empty());
            let Some(name) = parts.next_back() else {
                continue;
            };
            any = true;
            let mut node = &mut root;
            for dir in parts {
                node = node.dirs.entry(dir).or_default();
            }
            node.files.insert(name, leaf);
        }
        if !any && let Some(base) = base_tree {
            return Ok(base);
        }
        Ok(apply(&self.pool, algo, base_tree, &root, "", true)?.expect("root tree always created"))
    }

    pub(crate) fn write_git_tree_from_entries<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a String, &'a GitTreeLeaf)>,
    ) -> Result<GitOid> {
        self.splice_git_tree(None, entries.into_iter().map(|(p, l)| (p.as_str(), Some(l))))
    }

    pub(crate) fn splice_git_tree_diff(
        &self,
        base_tree: GitOid,
        base_entries: &GitTreeEntries,
        new_entries: &GitTreeEntries,
    ) -> Result<GitOid> {
        let delta = new_entries
            .iter()
            .filter(|(p, nl)| base_entries.get(*p).is_none_or(|bl| !bl.same_as(nl)))
            .map(|(p, nl)| (p.as_str(), Some(nl)))
            .chain(base_entries.keys().filter(|p| !new_entries.contains_key(*p)).map(|p| (p.as_str(), None)));
        self.splice_git_tree(Some(base_tree), delta)
    }

    pub(crate) fn read_blob_bytes(&self, oid: &GitOid) -> Result<Vec<u8>> {
        Ok(self.pool.get_git_object(oid)?.1)
    }

    pub(crate) fn leaf_to_flat_file(&self, leaf: &GitTreeLeaf) -> Result<FlatFile> {
        Ok(FlatFile { mode: leaf.mode & 0o777, bytes: self.read_blob_bytes(&leaf.oid)?, symlink: leaf.is_symlink(), mtime: 0 })
    }

    /// Lazy 3-way merge on Git tree OIDs: decompresses blobs ONLY for paths modified on both sides.
    #[allow(clippy::type_complexity)]
    pub(crate) fn merge_git_tree_entries(
        &self,
        base: &GitTreeEntries,
        ours: &GitTreeEntries,
        theirs: &GitTreeEntries,
    ) -> Result<(GitTreeEntries, Vec<String>, Vec<layr_api::ConflictHunk>, Vec<String>, Vec<UnionMerge>)> {
        let (mut out, mut conflicted, mut hunks, mut auto_resolved, mut union_merged) =
            (BTreeMap::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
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
        for p in base.keys().chain(ours.keys()).chain(theirs.keys()).collect::<BTreeSet<_>>() {
            match (base.get(p), ours.get(p), theirs.get(p)) {
                (Some(b), Some(o), Some(t)) if b.same_as(o) => {
                    out.insert(p.clone(), t.clone());
                }
                (Some(b), Some(o), Some(t)) if b.same_as(t) => {
                    out.insert(p.clone(), o.clone());
                }
                (_, Some(o), Some(t)) if o.same_as(t) => {
                    out.insert(p.clone(), o.clone());
                }
                (base_opt, Some(o), Some(t)) => {
                    if o.is_symlink()
                        || t.is_symlink()
                        || base_opt.is_some_and(GitTreeLeaf::is_symlink)
                        || o.is_gitlink()
                        || t.is_gitlink()
                        || base_opt.is_some_and(GitTreeLeaf::is_gitlink)
                    {
                        conflicted.push(p.clone());
                        out.insert(p.clone(), o.clone());
                    } else {
                        let mode = if base_opt.is_some_and(|b| (o.mode & 0o111) == (b.mode & 0o111)) { t.mode } else { o.mode };
                        let new_oid = if o.oid == t.oid {
                            o.oid
                        } else {
                            let bb = base_opt.map(|b| self.read_blob_bytes(&b.oid)).transpose()?.unwrap_or_default();
                            let (ob, tb) = (self.read_blob_bytes(&o.oid)?, self.read_blob_bytes(&t.oid)?);
                            let mut res = merge_3way_for_path(Some(p), &bb, &ob, &tb);
                            if res.has_conflicts
                                && let Some(content) = try_union(p, &bb, &ob, &tb)?
                            {
                                res = crate::conflict::MergeOutcome { content, has_conflicts: false, auto_resolved: false };
                            }
                            if res.has_conflicts {
                                conflicted.push(p.clone());
                                hunks.extend(extract_conflict_hunks(p, &res.content));
                            } else if res.auto_resolved {
                                auto_resolved.push(p.clone());
                            }
                            self.pool.put_git_object_with(self.git_hash_algo(), GitObjKind::Blob, &res.content)?
                        };
                        out.insert(p.clone(), GitTreeLeaf { mode, oid: new_oid });
                    }
                }
                (None, Some(o), None) => {
                    out.insert(p.clone(), o.clone());
                }
                (None, None, Some(t)) => {
                    out.insert(p.clone(), t.clone());
                }
                (Some(b), Some(keep), None) | (Some(b), None, Some(keep)) if !keep.same_as(b) => {
                    conflicted.push(p.clone());
                    if keep.is_gitlink() || b.is_gitlink() || keep.is_symlink() || b.is_symlink() || keep.oid == b.oid {
                        out.insert(p.clone(), keep.clone());
                    } else {
                        let (bb, kb) = (self.read_blob_bytes(&b.oid)?, self.read_blob_bytes(&keep.oid)?);
                        let (ours_b, theirs_b) =
                            if ours.contains_key(p) { (kb.as_slice(), &[][..]) } else { (&[][..], kb.as_slice()) };
                        let res = merge_3way_for_path(Some(p), &bb, ours_b, theirs_b);
                        let content = if res.has_conflicts {
                            res.content
                        } else {
                            let mut c = Vec::with_capacity(kb.len() + 64);
                            for (hdr, body) in [(&b"<<<<<<< ours\n"[..], ours_b), (&b"=======\n"[..], theirs_b)] {
                                c.extend_from_slice(hdr);
                                c.extend_from_slice(body);
                                if !body.is_empty() && !body.ends_with(b"\n") {
                                    c.push(b'\n');
                                }
                            }
                            c.extend_from_slice(b">>>>>>> theirs\n");
                            c
                        };
                        hunks.extend(extract_conflict_hunks(p, &content));
                        out.insert(
                            p.clone(),
                            GitTreeLeaf {
                                mode: keep.mode,
                                oid: self.pool.put_git_object_with(self.git_hash_algo(), GitObjKind::Blob, &content)?,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
        // Detect file/directory prefix conflicts in O(N * depth) via ancestor lookups on `out`.
        let mut to_remove = Vec::new();
        for child in out.keys() {
            let mut cur = child.as_str();
            while let Some((anc, _)) = cur.rsplit_once('/') {
                if out.contains_key(anc) {
                    push_unique(&mut conflicted, [anc.to_string(), child.clone()]);
                    to_remove.push(if ours.contains_key(anc) { child.clone() } else { anc.to_string() });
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

    pub(crate) fn set_commit_conflict_paths(&self, commit_oid: &str, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        self.db.write(|tx| Self::set_commit_conflict_paths_tx(tx, commit_oid, paths))
    }

    pub(crate) fn set_commit_conflict_paths_tx(tx: &Transaction<'_>, commit_oid: &str, paths: &[String]) -> Result<()> {
        if !paths.is_empty() {
            tx.execute(
                "UPDATE commits SET conflict_paths_json = ?1 WHERE oid = ?2",
                params![serde_json::to_string(paths)?, commit_oid],
            )?;
        }
        Ok(())
    }

    pub(crate) fn get_commit_conflict_paths(&self, commit_oid: &str) -> Result<Vec<String>> {
        let raw: Option<String> =
            self.db.query_opt("SELECT conflict_paths_json FROM commits WHERE oid = ?1", params![commit_oid], |r| r.get(0))?;
        Ok(raw.and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok()).unwrap_or_default())
    }

    /// Sentinel entry stored in `conflict_paths_json` to preserve an unscoped legacy (v8)
    /// conflict alongside named conflict paths across merges and scoped snaps.
    pub(crate) const LEGACY_UNSCOPED_CONFLICT: &'static str = "";

    pub(crate) fn inherit_parent_conflict_paths(&self, parents: &[(&str, bool)], conflicted: &mut Vec<String>) -> Result<()> {
        for &(oid, has_c) in parents {
            if !has_c {
                continue;
            }
            let paths = self.get_commit_conflict_paths(oid)?;
            if paths.is_empty() {
                push_unique(conflicted, [Self::LEGACY_UNSCOPED_CONFLICT.to_string()]);
            } else {
                push_unique(conflicted, paths);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_main_commit_from_entries(
        &self,
        entries: &GitTreeEntries,
        parents: Vec<GitOid>,
        message: &str,
        author_name: &str,
        author_email: &str,
        change_id: Option<String>,
        timestamp: Option<i64>,
        has_conflicts: bool,
    ) -> Result<CommitRecord> {
        let tree_oid = self.write_git_tree_from_entries(entries)?;
        self.create_git_commit_record(
            "main",
            tree_oid,
            parents,
            None,
            message,
            author_name,
            author_email,
            change_id,
            timestamp,
            has_conflicts,
        )
    }

    pub fn tree_has_conflict_markers(&self, tree: &GitOid) -> Result<bool> {
        let entries = self.read_git_tree_entries(tree)?;
        self.tree_entries_carry_conflict_markers(&entries, entries.keys())
    }

    pub(crate) fn tree_entries_carry_conflict_markers(
        &self,
        entries: &GitTreeEntries,
        check_paths: impl Iterator<Item = impl AsRef<str>>,
    ) -> Result<bool> {
        for p in check_paths {
            if let Some(leaf) = entries.get(p.as_ref())
                && !leaf.is_symlink()
                && !leaf.is_gitlink()
                && contains_conflict_markers(&self.read_blob_bytes(&leaf.oid)?)
            {
                return Ok(true);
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
        base_entries: &GitTreeEntries,
        theirs_entries: &GitTreeEntries,
        theirs_conflict: Option<(&str, bool)>,
        commit_message: &str,
        author_raw: Option<&str>,
        stop_at: Option<&str>,
    ) -> Result<MergeResult> {
        let ws_lock = self.lock_line_workspace(line_name)?;
        self.repair_pending_workspace_unlocked(line_name)?;
        let mut line = self.require_line(line_name)?;
        self.ensure_line_clean_unlocked(&line, op_verb)?;
        let head_oid = line.layer_heads.get("main").cloned().ok_or_else(|| anyhow!("line '{line_name}' has no commits"))?;
        let head_c = self.require_commit(&head_oid)?;
        let old_heads = line.layer_heads.clone();
        let head_entries = self.read_git_tree_entries(&GitOid::from_hex(&head_c.tree_id)?)?;
        let (merged, mut conflicted, conflict_hunks, auto_resolved_paths, union_merged) =
            self.merge_git_tree_entries(base_entries, &head_entries, theirs_entries)?;
        // Like rebase: only conflicts this merge creates stop it, not inherited ones.
        if let Some(at) = stop_at
            && !conflicted.is_empty()
        {
            let subject = commit_message.lines().next().unwrap_or_default();
            return Err(crate::ConflictStop::new(op_kind, line_name, &crate::repo::short_oid(at), subject, conflicted).into());
        }
        let mut sources = vec![(head_oid.as_str(), head_c.has_conflicts)];
        if let Some(tc) = theirs_conflict {
            sources.push(tc);
        }
        self.inherit_parent_conflict_paths(&sources, &mut conflicted)?;
        let carried_markers = if !conflicted.is_empty() {
            false
        } else if head_c.has_conflicts {
            self.tree_entries_carry_conflict_markers(&merged, merged.keys())?
        } else {
            let changed: Vec<&String> =
                merged.iter().filter(|(k, v)| head_entries.get(*k).is_none_or(|hv| !hv.same_as(v))).map(|(k, _)| k).collect();
            !changed.is_empty() && self.tree_entries_carry_conflict_markers(&merged, changed.into_iter())?
        };
        let (fallback_name, fallback_email) = self.global_cfg.commit_identity();
        let (author_name, author_email) = author_raw.map_or((fallback_name.clone(), fallback_email.clone()), |a| {
            parse_author_name_email(a, &fallback_name, &fallback_email)
        });
        let has_conflicts = !conflicted.is_empty() || carried_markers;
        let tree_oid = self.splice_git_tree_diff(GitOid::from_hex(&head_c.tree_id)?, &head_entries, &merged)?;
        let rec = self.create_git_commit_record(
            "main",
            tree_oid,
            vec![GitOid::from_hex(&head_oid)?],
            None,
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
        self.apply_line_main_head_with_op(&line, &old_heads, &rec.oid, op_kind, op_summary, ws_lock)?;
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
            return match lstat_opt(dst) {
                Ok(None) => true,
                Ok(Some(m)) if m.is_dir() => fs::read_dir(dst).ok().is_some_and(|mut rd| rd.next().is_none()),
                _ => false,
            };
        }
        dst.symlink_metadata()
            .map_err(anyhow::Error::from)
            .and_then(|meta| Self::entry_matches_leaf(dst, &meta, expected))
            .unwrap_or(false)
    }

    /// Compare the entry `meta` describes with `expected`. A read error is an error, not a change.
    fn entry_matches_leaf(dst: &Path, meta: &fs::Metadata, expected: &GitTreeLeaf) -> Result<bool> {
        if expected.is_symlink() {
            return Ok(meta.is_symlink()
                && layr_objects::git_hash_with(
                    expected.oid.algo(),
                    GitObjKind::Blob,
                    fs::read_link(dst)?.as_os_str().as_encoded_bytes(),
                ) == expected.oid);
        }
        if expected.is_gitlink() || !meta.is_file() {
            return Ok(false);
        }
        #[cfg(unix)]
        if ((meta.permissions().mode() & 0o111) != 0) != ((expected.mode & 0o111) != 0) {
            return Ok(false);
        }
        Ok(layr_objects::hash_git_blob_file_with(expected.oid.algo(), dst, meta.len())?.0 == expected.oid)
    }

    /// True if `dst` on a case-insensitive filesystem aliases a path scheduled for deletion
    /// whose on-disk contents still match `old_entries`.
    pub(crate) fn is_case_only_rename_alias(
        root: &Path,
        rel: &str,
        dst: &Path,
        deleted_paths: &BTreeSet<&str>,
        old_entries: &GitTreeEntries,
    ) -> bool {
        deleted_paths.iter().any(|old_rel| {
            if !old_rel.eq_ignore_ascii_case(rel) || *old_rel == rel {
                return false;
            }
            #[cfg(unix)]
            if let (Ok(m1), Ok(m2)) = (dst.symlink_metadata(), root.join(old_rel).symlink_metadata()) {
                if m1.dev() != m2.dev() || m1.ino() != m2.ino() {
                    return false;
                }
            } else {
                return false;
            }
            #[cfg(not(unix))]
            let _ = root;
            old_entries.get(*old_rel).is_some_and(|of| Self::disk_matches_tree_leaf(dst, of))
        })
    }

    fn diff_and_check_main_transition(
        &self,
        line: &LineRecord,
        old_oid: Option<&str>,
        new_oid: Option<&str>,
        router_override: Option<&LayerRouter>,
    ) -> Result<Vec<(String, Option<GitTreeLeaf>, Option<GitTreeLeaf>)>> {
        let tree_of = |oid: Option<&str>| oid.map(|o| GitOid::from_hex(&self.require_commit(o)?.tree_id)).transpose();
        let (old_tree, new_tree) = (tree_of(old_oid)?, tree_of(new_oid)?);
        let owned_router = router_override
            .is_none()
            .then(|| self.list_layers().ok().and_then(|ls| LayerRouter::from_layers(&ls).ok()))
            .flatten();
        let router = router_override.or(owned_router.as_ref());
        let root = Path::new(&line.path);
        if old_oid != new_oid {
            let pending = self.read_pending_workspace_json(&line.name)?.and(new_oid);
            self.check_no_staged_git_index_edits(line, old_oid, true, pending)?;
        }
        let mut diff = Vec::new();
        let mut idx_diff = BTreeMap::new();
        self.diff_git_tree_entries(b"", old_tree, new_tree, &mut |path, a, b| {
            let (ol, nl) = (a.map(|(o, m)| GitTreeLeaf::from_git_mode(m, o)), b.map(|(o, m)| GitTreeLeaf::from_git_mode(m, o)));
            if old_tree.is_some() && new_tree.is_some() {
                idx_diff.insert(path.clone(), nl.clone());
            }
            let rel = String::from_utf8(path)?;
            if router.as_ref().is_some_and(|r| r.layer_for_path(&rel) != MAIN_LAYER) {
                return Ok(());
            }
            if ol.as_ref().zip(nl.as_ref()).is_none_or(|(o, n)| !o.same_as(n)) {
                diff.push((rel, ol, nl));
            }
            Ok(())
        })?;
        if let (Some(ot), Some(nt)) = (old_tree, new_tree) {
            git_index::note_tree_diff(ot, nt, idx_diff);
        }
        let deleted_map: GitTreeEntries = diff
            .iter()
            .filter_map(|(rel, ol, nl)| {
                let of = ol.as_ref()?;
                nl.as_ref().is_none_or(|nf| !of.is_gitlink() && nf.is_gitlink()).then(|| (rel.clone(), of.clone()))
            })
            .collect();
        let deleted_paths: BTreeSet<&str> =
            deleted_map.keys().filter(|k| !self.is_managed_cache_symlink(&root.join(k))).map(String::as_str).collect();
        for rel in &deleted_paths {
            Self::ensure_ancestors_traversable(root, rel, &deleted_paths)?;
        }
        for (rel, ol, nl) in &diff {
            let dst = root.join(rel);
            if let Some(nf) = nl {
                Self::ensure_ancestors_traversable(root, rel, &deleted_paths)?;
                if !nf.is_gitlink() {
                    let _ = self.pool.get_git_object(&nf.oid)?;
                }
            }
            if self.is_managed_cache_symlink(&dst) {
                continue;
            }
            match (ol, nl) {
                (None, Some(nf)) => {
                    if Self::has_deleted_ancestor(rel, &deleted_paths) {
                        continue;
                    }
                    let Ok(md) = dst.symlink_metadata() else { continue };
                    if Self::disk_matches_tree_leaf(&dst, nf)
                        || (md.is_dir() && Self::dir_entries_all_in(root, &dst, &deleted_paths)?)
                        || Self::is_case_only_rename_alias(root, rel, &dst, &deleted_paths, &deleted_map)
                    {
                        continue;
                    }
                    bail!("untracked file '{rel}' in line '{}' would be overwritten; move or commit it first", line.name);
                }
                (Some(of), nl) => {
                    let md = dst.symlink_metadata().ok();
                    let gl_bump = of.is_gitlink()
                        && nl.as_ref().is_some_and(GitTreeLeaf::is_gitlink)
                        && md.as_ref().is_none_or(fs::Metadata::is_dir);
                    if gl_bump
                        || (md.is_none() && nl.is_none())
                        || Self::disk_matches_tree_leaf(&dst, of)
                        || nl.as_ref().is_some_and(|nf| Self::disk_matches_tree_leaf(&dst, nf))
                    {
                        continue;
                    }
                    bail!(
                        "local uncommitted changes to '{rel}' in line '{}' would be overwritten; commit or stash them first",
                        line.name
                    );
                }
                (None, None) => {}
            }
        }
        Ok(diff)
    }

    pub(crate) fn check_main_entries_transition_safe(
        &self,
        line: &LineRecord,
        old_oid: Option<&str>,
        new_oid: Option<&str>,
    ) -> Result<()> {
        self.diff_and_check_main_transition(line, old_oid, new_oid, None).map(|_| ())
    }

    pub(crate) fn check_main_entries_transition_safe_with_router(
        &self,
        line: &LineRecord,
        old_oid: Option<&str>,
        new_oid: Option<&str>,
        router: Option<&LayerRouter>,
    ) -> Result<()> {
        self.diff_and_check_main_transition(line, old_oid, new_oid, router).map(|_| ())
    }

    /// Apply a pre-validated list of `(rel, old, new)` Git leaf transitions: deletions first, then writes.
    fn apply_git_diff(&self, line: &LineRecord, diff: &[(&str, Option<&GitTreeLeaf>, Option<&GitTreeLeaf>)]) -> Result<()> {
        let root = Path::new(&line.path);
        for &(rel, ol, nl) in diff {
            let Some(of) = ol else {
                continue;
            };
            if nl.is_some_and(|nf| of.is_gitlink() || !nf.is_gitlink()) {
                continue;
            }
            Self::validate_workspace_rel_path(root, rel)?;
            let p = root.join(rel);
            if let Ok(md) = p.symlink_metadata()
                && !self.is_managed_cache_symlink(&p)
            {
                let rm = if of.is_gitlink() && md.is_dir() { fs::remove_dir(&p) } else { fs::remove_file(&p) };
                opt_io(rm).with_context(|| format!("remove deleted tracked file {}", p.display()))?;
                Self::prune_empty_parents(root, &p);
            }
        }
        for &(rel, _, nl) in diff {
            let Some(nf) = nl else {
                continue;
            };
            Self::validate_workspace_rel_path(root, rel)?;
            if self.is_managed_cache_symlink(&root.join(rel)) {
                continue;
            }
            if nf.is_gitlink() {
                fs::create_dir_all(root.join(rel))?;
                continue;
            }
            self.write_flat_file(line, rel, &self.leaf_to_flat_file(nf)?)?;
        }
        Ok(())
    }

    pub(crate) fn sync_main_entries_fast(&self, line: &LineRecord, old_oid: Option<&str>, new_oid: Option<&str>) -> Result<()> {
        fs::create_dir_all(&line.path)?;
        let owned = self.diff_and_check_main_transition(line, old_oid, new_oid, None)?;
        let refs: Vec<_> = owned.iter().map(|(r, o, n)| (r.as_str(), o.as_ref(), n.as_ref())).collect();
        self.apply_git_diff(line, &refs)
    }

    pub(crate) fn apply_git_entries(
        &self,
        line: &LineRecord,
        old_entries: &GitTreeEntries,
        new_entries: &GitTreeEntries,
        router: Option<LayerRouter>,
    ) -> Result<()> {
        let keep = |rel: &str| router.as_ref().is_none_or(|r| r.layer_for_path(rel) == MAIN_LAYER);
        let diff: Vec<_> = old_entries
            .keys()
            .chain(new_entries.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|r| keep(r))
            .filter_map(|r| {
                let (o, n) = (old_entries.get(r), new_entries.get(r));
                o.zip(n).is_none_or(|(a, b)| !a.same_as(b)).then_some((r.as_str(), o, n))
            })
            .collect();
        self.apply_git_diff(line, &diff)
    }

    pub(crate) fn main_gitlink_dirs(&self, line: &LineRecord) -> Result<HashSet<String>> {
        let mut out = HashSet::new();
        for (lname, oid) in &line.layer_heads {
            if (lname == "main" || self.layer_uses_git_objects(lname))
                && let Some(c) = self.get_commit(oid)?
            {
                out.extend(
                    self.read_git_tree_entries(&GitOid::from_hex(&c.tree_id)?)?
                        .into_iter()
                        .filter(|(_, l)| l.is_gitlink())
                        .map(|(p, _)| p),
                );
            }
        }
        Ok(out)
    }

    fn ensure_absolute_line_root(line: &LineRecord) -> Result<&Path> {
        let root = Path::new(&line.path);
        if !root.is_absolute() {
            bail!(
                "line '{}' has an ambiguous relative workspace path '{}'; recreate or re-attach with an absolute path",
                line.name,
                line.path
            );
        }
        Ok(root)
    }

    /// Visit every workspace file and link, or with `only` just those at or below its paths when
    /// no tracked path lies in a cache. Returns the populated gitlinks, and whether only `only` was walked.
    pub(crate) fn walk_workspace<F>(
        &self,
        line: &LineRecord,
        layers: &[LayerRecord],
        isolated: &[String],
        only: Option<&HashSet<String>>,
        preloaded: Option<&BTreeMap<String, (GitTreeEntries, bool)>>,
        mut visit: F,
    ) -> Result<(BTreeMap<String, GitOid>, bool)>
    where
        F: FnMut(String, String, &Path, &fs::Metadata) -> Result<()>,
    {
        let root = Self::ensure_absolute_line_root(line)?;
        if !root.is_dir() {
            return Ok((BTreeMap::new(), false));
        }
        let router = LayerRouter::from_layers(layers)?;
        // The same index read supplies the gitlink OIDs and the directories
        // to skip. Files inside a populated submodule belong to that repository.
        let mut links =
            self.read_synced_staged_gitlinks(line, line.layer_heads.get("main").map(String::as_str))?.unwrap_or_default();
        links.retain(|p, _| root.join(p).symlink_metadata().is_ok_and(|m| m.is_dir()));
        let mut skip_dirs: HashSet<_> = links.keys().cloned().collect();
        let mut tracked_main_or_dir = HashSet::new();
        let mut tracked_files = HashSet::new();
        let mut mark_tracked = |p: String| {
            let mut cur = p.as_str();
            while let Some((dir, _)) = cur.rsplit_once('/') {
                if !tracked_main_or_dir.insert(dir.to_string()) {
                    break;
                }
                cur = dir;
            }
            tracked_files.insert(p.clone());
            tracked_main_or_dir.insert(p);
        };
        for (lname, oid) in &line.layer_heads {
            let owned_entries;
            let git_entries = if let Some((entries, _)) = preloaded.and_then(|m| m.get(lname)) {
                Some(entries)
            } else if let Some(c) = self.get_commit(oid)? {
                if lname == "main" || self.layer_uses_git_objects(lname) {
                    owned_entries = self.read_git_tree_entries(&GitOid::from_hex(&c.tree_id)?)?;
                    Some(&owned_entries)
                } else {
                    for p in self.read_commit_files(&c).unwrap_or_default().into_keys() {
                        mark_tracked(p);
                    }
                    None
                }
            } else {
                None
            };
            if let Some(entries) = git_entries {
                for (p, leaf) in entries {
                    if leaf.is_gitlink() {
                        skip_dirs.insert(p.clone());
                    }
                    mark_tracked(p.clone());
                }
            }
        }
        let mut filter = WorkspaceFilter::load(self, root, skip_dirs, tracked_main_or_dir);
        filter.cache_paths.extend(isolated.iter().cloned());
        let only = only.filter(|_| !filter.cache_paths.iter().any(|c| filter.tracked_main_or_dir.contains(c)));
        // Every listed name, tracked or not: a tracked `Foo.txt` listed as `foo.txt` after a
        // case-only rename is the same file, not a gap in the listing.
        let mut visited = HashSet::new();
        let mut record = |rel: String, owner: String, path: &Path, meta: &fs::Metadata| {
            visited.insert(rel.clone());
            visit(rel, owner, path, meta)
        };
        if let Some(paths) = only {
            walk_workspace_paths(root, paths, &filter, &router, &mut record)?
        } else {
            walk_workspace_dir(root, root, &filter, &router, &mut record)?
        }
        fn above(p: &str) -> impl Iterator<Item = &str> {
            std::iter::successors(p.rsplit_once('/').map(|(d, _)| d), |d| d.rsplit_once('/').map(|(d, _)| d))
        }
        let unseen: HashSet<String> = tracked_files
            .iter()
            .filter(|p| !visited.contains(*p) && !filter.skip_dirs.contains(*p))
            .filter(|p| only.is_none_or(|o| o.contains(*p) || above(p).any(|d| o.contains(d))))
            .cloned()
            .collect();
        ensure_listing_complete(root, &unseen, &visited, &filter, &router)?;
        Ok((links, only.is_some()))
    }

    /// Fast `status` for native lines using racy-safe SQLite `stat_cache` + Git tree OIDs.
    pub(crate) fn status_fast_native(&self, line: &LineRecord) -> Result<(BTreeMap<String, Vec<FileStatus>>, Vec<String>)> {
        let layers = self.effective_layers_for_line(Path::new(&line.path))?;
        let scan = self.scan_layers(line, &layers)?;
        Ok((scan.changes, scan.dirty))
    }

    /// Compare all visible files, including private edits, without storing private data in Git.
    pub(crate) fn fork_files(&self, line: &LineRecord, isolated: &[String]) -> Result<BTreeMap<String, (u32, GitOid)>> {
        Ok(self.fork_files_with_seeds(line, isolated, false)?.0)
    }

    /// [`Self::fork_files`], plus the settled stats of files in Git-backed layers, which can seed
    /// the line's stat cache. Private layer files are never cached. With `fresh` (a new copy being
    /// verified), every file is read, and the clock first moves past the copy's last write.
    pub(crate) fn fork_files_with_seeds(
        &self,
        line: &LineRecord,
        isolated: &[String],
        fresh: bool,
    ) -> Result<(BTreeMap<String, (u32, GitOid)>, Vec<(String, StatEntry)>)> {
        use rayon::prelude::*;
        let root = Path::new(&line.path);
        let layers = self.effective_layers_for_record(line)?;
        let git_backed: HashSet<&str> =
            layers.iter().filter(|l| l.name == MAIN_LAYER || l.visibility.is_git_backed()).map(|l| l.name.as_str()).collect();
        let fence = StatFence::read(root, fresh);
        let stat_map = if fresh { HashMap::new() } else { self.load_stat_cache(&line.name, fence) };
        let mut pending = Vec::new();
        let (links, _) = self.walk_workspace(line, &layers, isolated, None, None, |rel, owner, path, meta| {
            pending.push((rel, git_backed.contains(owner.as_str()), path.to_path_buf(), meta.clone()));
            Ok(())
        })?;
        let hashed: Vec<(String, (u32, GitOid), Option<StatEntry>)> = pending
            .par_iter()
            .map(|(rel, cacheable, path, meta)| {
                let (mode, oid, _, update) =
                    Self::stat_hash_file_with(self.git_hash_algo(), path, meta, rel, &stat_map, fence, false)?;
                Ok((rel.clone(), (mode, oid), update.filter(|_| *cacheable)))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut seeds = Vec::new();
        let mut files = BTreeMap::new();
        for (rel, file, update) in hashed {
            if let Some(u) = update {
                seeds.push((rel.clone(), u));
            }
            files.insert(rel, file);
        }
        for (p, oid) in links {
            files.insert(p, (0o160000, oid));
        }
        Ok((files, seeds))
    }

    pub(crate) fn scan_layers(&self, line: &LineRecord, layers: &[LayerRecord]) -> Result<WorkspaceScan> {
        self.scan_workspace(line, layers, None, None, true, false)
    }

    /// `live_dirty`: every path a live LayrFS host has written. A file not on or below one is its head entry, unread.
    pub(crate) fn scan_layers_against(
        &self,
        line: &LineRecord,
        layers: &[LayerRecord],
        base: Option<&CommitRecord>,
        live_dirty: Option<&HashSet<String>>,
    ) -> Result<WorkspaceScan> {
        self.scan_workspace(line, layers, base, live_dirty, true, false)
    }

    pub(crate) fn scan_workspace(
        &self,
        line: &LineRecord,
        layers: &[LayerRecord],
        base: Option<&CommitRecord>,
        live_dirty: Option<&HashSet<String>>,
        persist: bool,
        keep_bytes: bool,
    ) -> Result<WorkspaceScan> {
        self.scan_workspace_inner(line, layers, base, live_dirty, persist, keep_bytes, false)
    }

    /// Archive plans and deletes need a fresh scan without updating the line's activity or stat cache;
    /// `commit_unlocked` sets `keep_bytes = true` so newly hashed dirty files aren't re-read from disk.
    pub(crate) fn scan_workspace_inner(
        &self,
        line: &LineRecord,
        layers: &[LayerRecord],
        base: Option<&CommitRecord>,
        live_dirty: Option<&HashSet<String>>,
        persist: bool,
        keep_bytes: bool,
        update_dirty_hint: bool,
    ) -> Result<WorkspaceScan> {
        if line.mount_kind == "lazy" {
            return Ok(WorkspaceScan::default());
        }
        let root = Self::ensure_absolute_line_root(line)?;
        if !root.is_dir() {
            bail!("workspace directory '{}' for line '{}' does not exist", root.display(), line.name);
        }
        if self.vfs_offline(line) {
            bail!("line '{}' is an offline LayrFS line; start `layr host` first", line.name);
        }
        self.sync_git_alternates_if_stale();

        let fence = StatFence::read(root, false);
        if persist && fence.is_none() {
            self.drop_untrusted_stat_cache(&line.name);
        }
        let stat_map = self.load_stat_cache(&line.name, fence);
        let records = base.is_none() && line.mount_kind == "native" && !line.pending_workspace_op;
        let mut scan = WorkspaceScan::default();
        for l in layers {
            if l.name == "main" || l.visibility.is_git_backed() {
                scan.git.insert(l.name.clone(), BTreeMap::new());
            } else {
                scan.private.insert(l.name.clone(), BTreeMap::new());
            }
        }
        let mut heads: BTreeMap<String, _> = scan
            .git
            .keys()
            .map(|l| {
                Ok((
                    l.clone(),
                    match line.layer_heads.get(l).map(|o| self.get_commit(o)).transpose()?.flatten() {
                        Some(c) => (self.read_git_tree_entries(&GitOid::from_hex(&c.tree_id)?)?, c.has_conflicts),
                        None => Default::default(),
                    },
                ))
            })
            .collect::<Result<_>>()?;
        let mut stat_updates = Vec::new();
        let mut seen_git_paths = HashSet::new();
        let under = |dirty: &HashSet<String>, rel: &str| {
            std::iter::successors(Some(rel), |p| p.rsplit_once('/').map(|(d, _)| d)).any(|p| dirty.contains(p))
        };
        // Every entry that differs from the heads, an untracked one included, is on or below a path the
        // host saw written. When the main layer routes every path and the ignore and cache rules are
        // the heads', only those paths are walked: the others are their head entries, not even stat.
        let only = live_dirty
            .filter(|d| layers.iter().all(|l| l.name == MAIN_LAYER) && !d.contains(".gitignore") && !d.contains("layr.toml"));
        let (links, sparse) = self.walk_workspace(line, layers, &[], only, Some(&heads), |rel, owner, path, meta| {
            layr_objects::cost::inc(layr_objects::cost::Cost::FilesStat);
            let Some(files) = scan.git.get_mut(&owner) else {
                scan.private.entry(owner).or_default().insert(rel, FlatFile::read(path, meta)?);
                return Ok(());
            };
            seen_git_paths.insert(rel.clone());
            if let Some(dirty) = live_dirty
                && !under(dirty, &rel)
                && let Some(leaf) = heads.get(&owner).and_then(|(entries, _)| entries.get(&rel))
            {
                files.insert(rel, (leaf.clone(), None));
                return Ok(());
            }
            let (mode, oid, bytes, update) =
                Self::stat_hash_file_with(self.git_hash_algo(), path, meta, &rel, &stat_map, fence, keep_bytes)?;
            if let Some(u) = update {
                stat_updates.push((rel.clone(), u));
            }
            files.insert(rel, (GitTreeLeaf::from_git_mode(mode, oid), bytes));
            Ok(())
        })?;

        if let Some(main) = scan.git.get_mut(MAIN_LAYER) {
            // A sparse walk left every other path at its head entry.
            let clean =
                heads.get(MAIN_LAYER).zip(only.filter(|_| sparse)).into_iter().flat_map(|((entries, _), dirty)| {
                    entries.iter().filter(move |(p, leaf)| !leaf.is_gitlink() && !under(dirty, p))
                });
            for (p, leaf) in clean {
                seen_git_paths.insert(p.clone());
                main.insert(p.clone(), (leaf.clone(), None));
            }
            for (p, oid) in links {
                main.insert(p, (GitTreeLeaf::from_git_mode(0o160000, oid), None));
            }
        }

        let stale_paths: Vec<String> = stat_map.keys().filter(|k| !seen_git_paths.contains(*k)).cloned().collect();
        for (layer_name, cur_with_gl) in &mut scan.git {
            let head = line.layer_heads.get(layer_name);
            let (base_entries, head_has_conflicts) = heads.remove(layer_name).unwrap_or_default();
            for (p, leaf) in base_entries.iter().filter(|(p, leaf)| leaf.is_gitlink() && root.join(p).is_dir()) {
                cur_with_gl.entry(p.clone()).or_insert_with(|| (leaf.clone(), None));
            }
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
                        && b.as_deref().map_or_else(
                            || fs::read(root.join(p)).is_ok_and(|bytes| contains_conflict_markers(&bytes)),
                            contains_conflict_markers,
                        )
                },
                &mut scan.changes,
                &mut scan.dirty,
            );
            scan.base.insert(layer_name.clone(), base_entries);
        }
        for (layer_name, cur_files) in &scan.private {
            let (base_files, head_has_conflicts) = if let Some(c) = base.filter(|c| &c.layer == layer_name) {
                (self.read_commit_files(c)?, c.has_conflicts)
            } else if let Some(o) = line.layer_heads.get(layer_name)
                && let Some(c) = self.get_commit(o)?
            {
                (self.read_commit_files(&c).unwrap_or_default(), c.has_conflicts)
            } else {
                (BTreeMap::new(), false)
            };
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
        if persist {
            let activity = records.then(|| Self::dirty_write_activity(root, &scan.dirty)).filter(|at| *at != line.write_activity);
            let dirty_hint = (update_dirty_hint && line.dirty_paths != scan.dirty).then_some(scan.dirty.as_slice());
            self.write_scan_state(line, fence.is_some(), &stale_paths, &stat_updates, activity, dirty_hint)?;
        } else {
            scan.stat_fence_trusted = fence.is_some();
            scan.stat_stale = stale_paths;
            scan.stat_updates = stat_updates;
        }
        Ok(scan)
    }
}

/// The `merge` attribute of `.gitattributes` files in one tree, as far as it selects
/// `merge=union`. Deeper files win over shallower ones, and later lines over earlier ones.
pub(crate) struct UnionAttrs {
    rules: Vec<(String, ignore::gitignore::Gitignore, bool)>,
}

impl UnionAttrs {
    pub(crate) fn load(repo: &Repo, tree: &GitTreeEntries) -> Result<Self> {
        let mut files: Vec<(&String, &GitTreeLeaf)> = tree
            .iter()
            .filter(|(p, leaf)| {
                (p.as_str() == ".gitattributes" || p.ends_with("/.gitattributes")) && !leaf.is_gitlink() && !leaf.is_symlink()
            })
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
                if builder.add_line(None, pattern).is_ok()
                    && let Ok(matcher) = builder.build()
                {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CommitOptions;
    use std::time::Instant;

    #[test]
    fn large_tree_2000_files_lazy_merge_rebase_sync_and_stat_cache_status() {
        let home =
            std::env::temp_dir().join(format!("layr2-large-lazy-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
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
        repo.commit("main", CommitOptions { message: "seed 2000 files".into(), ..Default::default() }).unwrap();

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

        eprintln!("2000-file benchmark: status={status_ms}ms, ff-merge={m1_ms}ms, rebase={rb_ms}ms, merge={m2_ms}ms");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn splice_git_tree_preserves_noncanonical_modes_and_replaces_empty_dir() {
        let home =
            std::env::temp_dir().join(format!("layr2-splice-modes-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        let _ = fs::remove_dir_all(&home);
        let repo = Repo::init(&home, "demo").unwrap();
        let blob_a = repo.pool.put_git_object(GitObjKind::Blob, b"exec\n").unwrap();
        let blob_b = repo.pool.put_git_object(GitObjKind::Blob, b"new\n").unwrap();
        let sub_tree = repo
            .pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "f".into(), oid: blob_b }]))
            .unwrap();
        let empty_tree = repo.pool.put_git_object(GitObjKind::Tree, b"").unwrap();
        // Raw tree with noncanonical 040755 dir, 100775 exec, and explicit empty dir `empty`.
        let mut raw = Vec::new();
        for (hdr, oid) in
            [(&b"40755 dir\0"[..], sub_tree), (&b"40000 empty\0"[..], empty_tree), (&b"100775 run.sh\0"[..], blob_a)]
        {
            raw.extend_from_slice(hdr);
            raw.extend_from_slice(oid.as_bytes());
        }
        let base_tree = repo.pool.put_git_object(GitObjKind::Tree, &raw).unwrap();
        let leaf = GitTreeLeaf::from_git_mode(0o100644, blob_b);
        let spliced = repo.splice_git_tree(Some(base_tree), [("sibling.txt", Some(&leaf)), ("empty", Some(&leaf))]).unwrap();
        let entries = repo.read_git_tree_entries(&spliced).unwrap();
        assert_eq!(entries["dir/f"].oid, blob_b, "040755 dir must remain a directory");
        assert_eq!(entries["run.sh"].mode, 0o100755, "100775 exec bit must survive sibling splice");
        assert_eq!(entries["empty"].oid, blob_b, "file may replace an empty subtree");
        assert_eq!(entries["sibling.txt"].oid, blob_b);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn shallow_conflict_range_and_malformed_ancestry_json() {
        let home =
            std::env::temp_dir().join(format!("layr2-shallow-anc-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        let _ = fs::remove_dir_all(&home);
        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("a.txt"), "0\n").unwrap();
        let c0 = repo.commit("main", CommitOptions { message: "c0".into(), ..Default::default() }).unwrap()[0].oid.clone();
        // Simulate shallow boundary: c0 points to an absent parent not in `commits`.
        let ghost = "1111111111111111111111111111111111111111";
        repo.db
            .write(|tx| {
                tx.execute("UPDATE commits SET parents_json = ?1 WHERE oid = ?2", params![format!("[\"{ghost}\"]"), c0])?;
                Ok(())
            })
            .unwrap();
        let feat = repo.line_new("feat", Some("main"), None).unwrap();
        let mut tip = c0.clone();
        for i in 1..=4 {
            fs::write(Path::new(&feat.path).join("a.txt"), format!("{i}\n")).unwrap();
            tip = repo.commit("feat", CommitOptions { message: format!("f{i}"), ..Default::default() }).unwrap()[0].oid.clone();
        }
        assert_eq!(repo.first_conflicted_in_range(&[c0.as_str()], &tip).unwrap(), None);
        // Malformed parents_json must fail closed in is_ancestor_conn and ancestors_of_conn.
        for bad in [format!("\"{c0}\""), format!("{{\"k\":\"{c0}\"}}"), format!("[\"{c0}\", 15]")] {
            repo.db
                .write(|tx| {
                    tx.execute("UPDATE commits SET parents_json = ?1 WHERE oid = ?2", params![bad, tip])?;
                    Ok(())
                })
                .unwrap();
            assert!(repo.is_ancestor(&c0, &tip).is_err(), "malformed parents_json {bad} must fail");
            assert!(repo.ancestors_of(&tip).is_err(), "malformed parents_json {bad} must fail");
        }
        let _ = fs::remove_dir_all(&home);
    }
}
