//! Exact-state file reads, first-parent diff-based blame, and O(lines) pre-edit overlap queries.
//!
//! Used identically by the CLI (`layr show <rev>:<path>`, `layr blame --rev`, `layr status <path>`)
//! and the in-process MCP server (`layr_show`, `layr_blame`, `layr_status`, `layr_why`).

use crate::layer::LayerRouter;
use crate::model::CommitRecord;
use crate::repo::Repo;
use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use layr_api::{
    BlameAtRev, BlameRow, FileAtRev, FileEncoding, WhoElseEntry, WhoElseReport, WhoElseSource,
};
use layr_objects::{decode_git_tree, EntryKind, GitObjKind, GitOid, ObjectId};
use rusqlite::{params, OptionalExtension};
use similar::{ChangeTag, TextDiff};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

/// Raw bytes and metadata for a single file read directly from a committed tree.
#[derive(Clone, Debug)]
pub struct RawFileAtRev {
    pub oid: String,
    pub layer: String,
    pub path: String,
    pub bytes: Vec<u8>,
    pub is_symlink: bool,
}

impl RawFileAtRev {
    pub fn into_dto(self) -> FileAtRev {
        let byte_len = self.bytes.len();
        let (encoding, content) = match String::from_utf8(self.bytes) {
            Ok(s) => (FileEncoding::Utf8, s),
            Err(e) => (FileEncoding::Base64, B64.encode(e.into_bytes())),
        };
        FileAtRev {
            oid: self.oid,
            layer: self.layer,
            path: self.path,
            encoding,
            content,
            byte_len,
            is_symlink: self.is_symlink,
            truncated: false,
        }
    }
}

/// Parse trailing Git-style `^`, `^N`, or `~N` parent suffixes (e.g. `HEAD~2`, `abc123^`, `main^~1`).
/// Picks the rightmost operator so chained suffixes walk recursively from right to left.
fn split_parent_suffix(rev: &str) -> Option<(&str, Vec<usize>)> {
    let tilde = rev.rfind('~');
    let caret = rev.rfind('^');
    match (tilde, caret) {
        (Some(t), c) if c.map_or(true, |ci| t > ci) => {
            let (base, rest) = rev.split_at(t);
            if base.is_empty() {
                return None;
            }
            let count_str = &rest[1..];
            let count: usize = if count_str.is_empty() {
                1
            } else {
                count_str.parse().ok()?
            };
            if count > 0 && count <= 10_000 {
                return Some((base, vec![0; count]));
            }
            None
        }
        (_, Some(c)) => {
            let (base, rest) = rev.split_at(c);
            if base.is_empty() {
                return None;
            }
            let idx_str = &rest[1..];
            let idx: usize = if idx_str.is_empty() {
                1
            } else {
                idx_str.parse().ok()?
            };
            if idx >= 1 {
                return Some((base, vec![idx - 1]));
            }
            None
        }
        _ => None,
    }
}

/// Normalize a user-supplied repo-relative path (strips leading `./` or `/`, converts `\`, rejects `..`).
pub fn normalize_repo_path(raw: &str) -> Result<String> {
    let replaced = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in replaced.split('/') {
        match seg {
            "" | "." => continue,
            ".." => bail!("path '{raw}' must not contain '..'"),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        bail!("path '{raw}' is empty");
    }
    Ok(parts.join("/"))
}

impl Repo {
    /// Resolve a revision string to an unambiguous full commit OID in `layer`.
    /// Rejects SQL wildcard characters in prefix lookups and ambiguous hex prefixes.
    pub fn resolve_exact_rev(
        &self,
        line_name: Option<&str>,
        layer: &str,
        rev: &str,
    ) -> Result<String> {
        let trimmed = rev.trim();
        if trimmed.is_empty() {
            bail!("revision is empty");
        }
        // Support common Git parent-walk suffixes (`<rev>^`, `<rev>^2`, `<rev>~1`, `<rev>~3`).
        if let Some((base, steps)) = split_parent_suffix(trimmed) {
            let mut cur = self.resolve_exact_rev(line_name, layer, base)?;
            for step in steps {
                let c = self
                    .get_commit(&cur)?
                    .ok_or_else(|| anyhow!("commit '{cur}' not found while walking '{trimmed}'"))?;
                let parent = c.parents.get(step).cloned().ok_or_else(|| {
                    anyhow!(
                        "commit {} has no parent #{} (while resolving '{trimmed}')",
                        &cur[..cur.len().min(10)],
                        step + 1
                    )
                })?;
                cur = parent;
            }
            return Ok(cur);
        }
        if matches!(trimmed, "@" | "HEAD" | "head") {
            let ln = line_name.unwrap_or("main");
            let line = self
                .get_line(ln)?
                .ok_or_else(|| anyhow!("line '{ln}' not found"))?;
            return line
                .layer_heads
                .get(layer)
                .cloned()
                .ok_or_else(|| anyhow!("line '{ln}' has no head commit in layer '{layer}'"));
        }

        // Exact line name (e.g. `main`, `feature-x`) -> that line's head in `layer`
        if let Some(line) = self.get_line(trimmed)? {
            if let Some(oid) = line.layer_heads.get(layer) {
                return Ok(oid.clone());
            }
        }

        // Exact ref or standard branch/tag/keep/layer ref
        for candidate in [
            trimmed.to_string(),
            format!("refs/heads/{trimmed}"),
            format!("refs/tags/{trimmed}"),
            format!("refs/keep/{trimmed}"),
            format!("refs/layers/{layer}/heads/{trimmed}"),
        ] {
            if let Some(r) = self.get_ref(layer, &candidate)? {
                return Ok(r.target_oid);
            }
        }

        // Exact OID or exact `change_id` match
        if let Some(oid) = self.db.read(|conn| -> Result<Option<String>> {
            let mut stmt = conn.prepare(
                "SELECT oid FROM commits WHERE layer = ?1 AND (oid = ?2 OR change_id = ?2) ORDER BY timestamp DESC LIMIT 1",
            )?;
            let mut rows = stmt.query(params![layer, trimmed])?;
            if let Some(r) = rows.next()? {
                return Ok(Some(r.get(0)?));
            }
            Ok(None)
        })? {
            return Ok(oid);
        }

        // Unambiguous hex OID prefix lookup (rejects `%`/`_` wildcard injection)
        if trimmed.len() >= 4 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
            let lower = trimmed.to_ascii_lowercase();
            let pref = format!("{lower}%");
            let matches: Vec<String> = self.db.read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT oid FROM commits WHERE layer = ?1 AND oid LIKE ?2 LIMIT 2",
                )?;
                let rows = stmt.query_map(params![layer, pref], |r| r.get(0))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r?);
                }
                Ok(out)
            })?;
            return match matches.as_slice() {
                [only] => Ok(only.clone()),
                [a, b, ..] => bail!(
                    "revision prefix '{trimmed}' is ambiguous in layer '{layer}' (matches {} and {})",
                    &a[..a.len().min(10)],
                    &b[..b.len().min(10)]
                ),
                [] => bail!("cannot resolve revision '{trimmed}' in layer '{layer}'"),
            };
        }

        bail!("cannot resolve revision '{trimmed}' in layer '{layer}'")
    }

    /// Determine which layer owns `rel_path` (explicit override if provided, otherwise router).
    pub fn resolve_layer_for_path(
        &self,
        rel_path: &str,
        explicit_layer: Option<&str>,
    ) -> Result<String> {
        if let Some(l) = explicit_layer {
            return Ok(l.to_string());
        }
        let layers = self.list_layers()?;
        let router = LayerRouter::from_layers(&layers)?;
        Ok(router.layer_for_path(rel_path).to_string())
    }

    /// Resolve a Git layer path directly to its `(blob_oid, mode)` by walking tree entries only,
    /// without reading or decompressing the blob itself. Uses an optional per-walk subtree cache
    /// keyed by `(tree_oid, seg_idx)` so unchanged subtrees across commits cost zero disk I/O.
    fn resolve_git_entry_in_tree_cached(
        &self,
        root_tree_hex: &str,
        commit_oid: &str,
        segments: &[&str],
        norm: &str,
        tree_cache: &mut HashMap<(GitOid, usize), Option<(GitOid, u32)>>,
    ) -> Result<Option<(GitOid, u32)>> {
        let mut cur_tree = GitOid::from_hex(root_tree_hex)?;
        for (idx, seg) in segments.iter().enumerate() {
            let entry_opt = if let Some(&cached) = tree_cache.get(&(cur_tree, idx)) {
                cached
            } else {
                let (kind, body) = self.pool.get_git_object(&cur_tree)?;
                if kind != GitObjKind::Tree {
                    bail!("expected Git tree object {}, got {:?}", cur_tree, kind);
                }
                let entries = decode_git_tree(&body)?;
                let found = entries
                    .into_iter()
                    .find(|e| e.name == *seg)
                    .map(|e| (e.oid, e.mode));
                tree_cache.insert((cur_tree, idx), found);
                found
            };
            let Some((entry_oid, entry_mode)) = entry_opt else {
                return Ok(None);
            };
            let is_last = idx + 1 == segments.len();
            if is_last {
                if entry_mode == 0o040000 {
                    bail!("path '{norm}' at commit {commit_oid} is a directory");
                }
                return Ok(Some((entry_oid, entry_mode)));
            } else {
                if entry_mode != 0o040000 {
                    return Ok(None);
                }
                cur_tree = entry_oid;
            }
        }
        Ok(None)
    }

    pub(crate) fn resolve_git_entry_in_commit(
        &self,
        commit: &CommitRecord,
        norm: &str,
    ) -> Result<Option<(GitOid, u32)>> {
        let segments: Vec<&str> = norm.split('/').collect();
        let mut cache = HashMap::new();
        self.resolve_git_entry_in_tree_cached(&commit.tree_id, &commit.oid, &segments, norm, &mut cache)
    }

    /// Read a single file's exact bytes and file mode from a committed tree (walking Git tree
    /// components directly without materializing the entire tree, or looking up the decrypted
    /// entry in a private tree). Returns `Ok(None)` if the path does not exist in `commit`;
    /// missing objects or missing decryption keys propagate as `Err`.
    pub fn read_file_in_commit(
        &self,
        commit: &CommitRecord,
        rel_path: &str,
    ) -> Result<Option<(Vec<u8>, u32)>> {
        let norm = normalize_repo_path(rel_path)?;
        if self.layer_uses_git_objects(&commit.layer) {
            let Some((blob_oid, mode)) = self.resolve_git_entry_in_commit(commit, &norm)? else {
                return Ok(None);
            };
            let (bkind, bytes) = self.pool.get_git_object(&blob_oid)?;
            if bkind != GitObjKind::Blob {
                bail!("expected Git blob for '{norm}', got {:?}", bkind);
            }
            Ok(Some((bytes, mode)))
        } else {
            let keys = self.layer_keys()?;
            let key = keys.get(&commit.layer);
            let tree_id = ObjectId::from_hex(&commit.tree_id)?;
            let plain = self.get_private_object_any_key(&commit.layer, "tree", &tree_id, key)?;
            let tree: layr_objects::Tree = serde_json::from_slice(&plain)?;
            let Some(entry) = tree.entries.get(&norm) else {
                return Ok(None);
            };
            if entry.kind == EntryKind::Symlink {
                let target = entry.symlink_target.clone().unwrap_or_default();
                return Ok(Some((target.into_bytes(), 0o120000)));
            }
            let obj_id = entry
                .object_id
                .ok_or_else(|| anyhow!("encrypted tree entry '{norm}' has no object_id"))?;
            let bytes = self.get_private_object_any_key(&commit.layer, "blob", &obj_id, key)?;
            let mode = if entry.kind == EntryKind::Executable || (entry.mode & 0o111) != 0 {
                0o100755
            } else {
                0o100644
            };
            Ok(Some((bytes, mode)))
        }
    }

    /// Read exact file bytes at a resolved commit OID.
    pub fn read_file_at(&self, oid: &str, rel_path: &str) -> Result<RawFileAtRev> {
        let norm = normalize_repo_path(rel_path)?;
        let commit = self
            .get_commit(oid)?
            .ok_or_else(|| anyhow!("commit '{oid}' not found"))?;
        let (bytes, mode) = self
            .read_file_in_commit(&commit, &norm)?
            .ok_or_else(|| anyhow!("path '{norm}' not found at commit {}", commit.oid))?;
        Ok(RawFileAtRev {
            oid: commit.oid,
            layer: commit.layer,
            path: norm,
            bytes,
            is_symlink: mode == 0o120000,
        })
    }

    /// First-parent, same-path diff-based blame on an exact commit OID.
    ///
    /// Tracks requested lines backward across parent/child `TextDiff` equal hunks so duplicate
    /// inserted lines get accurate attribution. Stops early as soon as every requested line is
    /// attributed, the file first appears, or history reaches a root commit.
    ///
    /// `range` is an optional 1-based inclusive `(start_line, end_line)` filter.
    pub fn blame_at(
        &self,
        oid: &str,
        rel_path: &str,
        range: Option<(usize, usize)>,
    ) -> Result<BlameAtRev> {
        let norm = normalize_repo_path(rel_path)?;
        let start_commit = self
            .get_commit(oid)?
            .ok_or_else(|| anyhow!("commit '{oid}' not found"))?;
        let (head_bytes, _is_symlink) = self
            .read_file_in_commit(&start_commit, &norm)?
            .ok_or_else(|| anyhow!("path '{norm}' not found at commit {}", start_commit.oid))?;

        let text = String::from_utf8_lossy(&head_bytes);
        let head_lines: Vec<String> = text.lines().map(ToOwned::to_owned).collect();
        let total_lines = head_lines.len();

        let (start_idx, end_idx) = match range {
            None => {
                if total_lines == 0 {
                    return Ok(BlameAtRev {
                        oid: start_commit.oid,
                        layer: start_commit.layer,
                        path: norm,
                        rows: Vec::new(),
                        truncated_reason: None,
                    });
                }
                (0usize, total_lines - 1)
            }
            Some((s, e)) => {
                if s == 0 || e == 0 {
                    bail!("line range must be 1-based (got {s}..={e})");
                }
                if s > e {
                    bail!("reversed line range {s}..={e}");
                }
                if total_lines == 0 || e > total_lines {
                    bail!("line range {s}..={e} is out of bounds for '{norm}' ({total_lines} lines)");
                }
                (s - 1, e - 1)
            }
        };

        // For each requested target line (index into `head_lines`), store resolved `(oid, author)`.
        let req_count = end_idx - start_idx + 1;
        let mut resolved: Vec<Option<(String, String)>> = vec![None; req_count];
        // Active line positions in the current commit being inspected: `(current_0based_idx, req_slot)`.
        let mut pending: Vec<(usize, usize)> = (start_idx..=end_idx)
            .enumerate()
            .map(|(slot, line_idx)| (line_idx, slot))
            .collect();

        let segments: Vec<&str> = norm.split('/').collect();
        let mut tree_cache: HashMap<(GitOid, usize), Option<(GitOid, u32)>> = HashMap::new();

        let mut cur_commit = start_commit.clone();
        let mut cur_git_blob: Option<GitOid> = if self.layer_uses_git_objects(&start_commit.layer) {
            self.resolve_git_entry_in_tree_cached(
                &start_commit.tree_id,
                &start_commit.oid,
                &segments,
                &norm,
                &mut tree_cache,
            )?
            .map(|(oid, _)| oid)
        } else {
            None
        };
        let mut cur_lines: Vec<String> = head_lines.clone();
        let mut seen = HashSet::new();
        seen.insert(cur_commit.oid.clone());
        let mut truncated_reason: Option<String> = None;

        // Reuse ONE read-only SQLite connection + prepared statement across the entire history walk
        // instead of reopening SQLite + running PRAGMAs per commit.
        let conn = self.db.connect()?;
        let mut commit_stmt = conn.prepare(
            "SELECT oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, timestamp FROM commits WHERE oid = ?1",
        )?;

        while !pending.is_empty() {
            let Some(parent_oid) = cur_commit.parents.first().cloned() else {
                // Root commit: every remaining pending line originated here.
                for (_, slot) in pending.drain(..) {
                    resolved[slot] = Some((cur_commit.oid.clone(), cur_commit.author.clone()));
                }
                break;
            };

            if !seen.insert(parent_oid.clone()) {
                truncated_reason = Some(format!("cycle detected at commit {parent_oid}"));
                break;
            }

            let parent_commit_opt: Option<CommitRecord> = commit_stmt
                .query_row(params![&parent_oid], |r| {
                    let parents_json: String = r.get(3)?;
                    let parents: Vec<String> = serde_json::from_str(&parents_json).unwrap_or_default();
                    let on_base_s: Option<String> = r.get(5)?;
                    let on_base = on_base_s.and_then(|s| GitOid::from_hex(&s).ok());
                    let msg_bytes: Vec<u8> = r.get(7)?;
                    Ok(CommitRecord {
                        oid: r.get(0)?,
                        layer: r.get(1)?,
                        change_id: r.get(2)?,
                        parents,
                        tree_id: r.get(4)?,
                        on_base,
                        author: r.get(6)?,
                        message: String::from_utf8_lossy(&msg_bytes).into_owned(),
                        has_conflicts: r.get::<_, i64>(8)? != 0,
                        timestamp: r.get(9)?,
                    })
                })
                .optional()?;

            let Some(parent_commit) = parent_commit_opt else {
                truncated_reason = Some(format!("parent commit {parent_oid} is not in local store"));
                break;
            };

            // Fast path 1: identical root tree OID on same layer -> file cannot have changed.
            if parent_commit.layer == cur_commit.layer && parent_commit.tree_id == cur_commit.tree_id {
                cur_commit = parent_commit;
                continue;
            }

            // Fast path 2 (Git layers): compare target file's blob OID in tree before reading
            // or decompressing the blob. Subtree cache skips untouched directory trees too!
            let parent_bytes = if self.layer_uses_git_objects(&parent_commit.layer) {
                match self.resolve_git_entry_in_tree_cached(
                    &parent_commit.tree_id,
                    &parent_commit.oid,
                    &segments,
                    &norm,
                    &mut tree_cache,
                ) {
                    Ok(None) => {
                        for (_, slot) in pending.drain(..) {
                            resolved[slot] = Some((cur_commit.oid.clone(), cur_commit.author.clone()));
                        }
                        break;
                    }
                    Ok(Some((parent_blob, _))) => {
                        if cur_git_blob == Some(parent_blob) {
                            cur_commit = parent_commit;
                            continue;
                        }
                        match self.pool.get_git_object(&parent_blob) {
                            Ok((GitObjKind::Blob, bytes)) => {
                                cur_git_blob = Some(parent_blob);
                                bytes
                            }
                            Ok((other, _)) => {
                                truncated_reason = Some(format!(
                                    "parent commit {} expected Git blob for '{norm}', got {other:?}",
                                    parent_commit.oid
                                ));
                                break;
                            }
                            Err(e) => {
                                truncated_reason = Some(format!(
                                    "parent commit {} blob unavailable: {e}",
                                    parent_commit.oid
                                ));
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        truncated_reason = Some(format!(
                            "parent commit {} tree unavailable: {e}",
                            parent_commit.oid
                        ));
                        break;
                    }
                }
            } else {
                cur_git_blob = None;
                let parent_file = match self.read_file_in_commit(&parent_commit, &norm) {
                    Ok(f) => f,
                    Err(e) => {
                        truncated_reason = Some(format!(
                            "parent commit {} tree unavailable: {e}",
                            parent_commit.oid
                        ));
                        break;
                    }
                };
                let Some((bytes, _)) = parent_file else {
                    for (_, slot) in pending.drain(..) {
                        resolved[slot] = Some((cur_commit.oid.clone(), cur_commit.author.clone()));
                    }
                    break;
                };
                bytes
            };

            let parent_text = String::from_utf8_lossy(&parent_bytes);
            let parent_lines: Vec<String> = parent_text.lines().map(ToOwned::to_owned).collect();

            // Fast path: identical line sequence -> carry all pending indices unchanged.
            if parent_lines == cur_lines {
                cur_commit = parent_commit;
                continue;
            }

            // Diff slices split identically via `str::lines()` so bare `\r` never desyncs indices.
            let p_refs: Vec<&str> = parent_lines.iter().map(String::as_str).collect();
            let c_refs: Vec<&str> = cur_lines.iter().map(String::as_str).collect();
            let diff = TextDiff::from_slices(&p_refs, &c_refs);
            let mut child_to_parent: HashMap<usize, usize> = HashMap::new();
            for change in diff.iter_all_changes() {
                if change.tag() == ChangeTag::Equal {
                    if let (Some(old_i), Some(new_i)) = (change.old_index(), change.new_index()) {
                        child_to_parent.insert(new_i, old_i);
                    }
                }
            }

            let mut next_pending = Vec::with_capacity(pending.len());
            for (cur_idx, slot) in pending {
                if let Some(&parent_idx) = child_to_parent.get(&cur_idx) {
                    next_pending.push((parent_idx, slot));
                } else {
                    // Line was inserted/modified in `cur_commit`.
                    resolved[slot] = Some((cur_commit.oid.clone(), cur_commit.author.clone()));
                }
            }
            pending = next_pending;
            cur_commit = parent_commit;
            cur_lines = parent_lines;
        }

        let mut rows = Vec::with_capacity(req_count);
        for (slot, line_idx) in (start_idx..=end_idx).enumerate() {
            let (origin_oid, origin_author, unresolved) = match &resolved[slot] {
                Some((oid, author)) => (oid.clone(), author.clone(), false),
                None => ("unknown".to_string(), "unknown".to_string(), true),
            };
            rows.push(BlameRow {
                oid: origin_oid,
                author: origin_author,
                line: line_idx + 1,
                text: head_lines[line_idx].clone(),
                unresolved,
            });
        }

        Ok(BlameAtRev {
            oid: start_commit.oid,
            layer: start_commit.layer,
            path: norm,
            rows,
            truncated_reason,
        })
    }

    /// Pre-edit overlap awareness: find sibling lines (dirty or committed-but-unlanded)
    /// and open/queued changes currently touching `rel_path`.
    pub fn who_else(
        &self,
        active_line: &str,
        rel_path: &str,
        live_covered: Option<&HashMap<String, bool>>,
    ) -> Result<WhoElseReport> {
        let norm = normalize_repo_path(rel_path)?;
        let layer = self.resolve_layer_for_path(&norm, None)?;
        let lines = self.list_lines()?;
        let active_head = lines
            .iter()
            .find(|l| l.name == active_line)
            .and_then(|l| l.layer_heads.get("main"))
            .cloned();
        let mut by_line: BTreeMap<String, WhoElseSource> = BTreeMap::new();
        let mut uncovered_lines: Vec<String> = Vec::new();
        let mut covered_heads: HashSet<String> = HashSet::new();

        for line in lines {
            if line.name == active_line {
                continue;
            }
            let has_unlanded = layer == "main" && line.unlanded_paths.iter().any(|p| p == &norm);
            let mut matched_live_or_wt = false;

            if let Some(live) = live_covered {
                if let Some(&is_dirty) = live.get(&line.name) {
                    if is_dirty {
                        by_line.insert(line.name.clone(), WhoElseSource::Live);
                        matched_live_or_wt = true;
                    } else if has_unlanded {
                        by_line.insert(line.name.clone(), WhoElseSource::Unlanded);
                    }
                    if let Some(h) = line.layer_heads.get("main") {
                        if matched_live_or_wt || has_unlanded {
                            covered_heads.insert(h.clone());
                        }
                    }
                    continue;
                }
            }

            // Only inspect the working directory directly for `native` lines; unmounted FUSE/FSKit
            // mountpoints are empty directories on disk and would look like mass deletions.
            let line_dir = Path::new(&line.path);
            if line.mount_kind == "native" && line_dir.is_dir() {
                if self.single_path_is_dirty_in_line(&line, &layer, &norm)? {
                    by_line.insert(line.name.clone(), WhoElseSource::WorkingTree);
                    matched_live_or_wt = true;
                } else if has_unlanded {
                    by_line.insert(line.name.clone(), WhoElseSource::Unlanded);
                }
                if let Some(h) = line.layer_heads.get("main") {
                    if matched_live_or_wt || has_unlanded {
                        covered_heads.insert(h.clone());
                    }
                }
                continue;
            }

            // Offline / unmounted sibling line: report incomplete live coverage explicitly.
            uncovered_lines.push(line.name.clone());
            if line.dirty_paths.iter().any(|p| p == &norm) {
                by_line.insert(line.name.clone(), WhoElseSource::LastStatus);
            } else if has_unlanded {
                by_line.insert(line.name.clone(), WhoElseSource::Unlanded);
            }
            if let Some(h) = line.layer_heads.get("main") {
                if by_line.contains_key(&line.name) {
                    covered_heads.insert(h.clone());
                }
            }
        }

        // Also check open/queued changes touching `norm` (main layer) so already-closed or remote
        // queued work is still visible before editing.
        if layer == "main" {
            let queued_hits: Vec<(String, String)> = self.db.read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, head_oid, paths_json FROM changes WHERE status IN ('open', 'queued')",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?;
                let mut out = Vec::new();
                for r in rows {
                    let (id, head_oid, paths_s) = r?;
                    let paths: Vec<String> = serde_json::from_str(&paths_s).unwrap_or_default();
                    if paths.iter().any(|p| p == &norm) {
                        out.push((id, head_oid));
                    }
                }
                Ok(out)
            })?;
            for (ch_id, ch_head) in queued_hits {
                if active_head.as_deref() == Some(ch_head.as_str()) || covered_heads.contains(&ch_head) {
                    continue;
                }
                by_line.insert(format!("change:{ch_id}"), WhoElseSource::Queued);
            }
        }

        let matches = by_line
            .into_iter()
            .map(|(line, source)| WhoElseEntry { line, source })
            .collect();

        Ok(WhoElseReport {
            path: norm,
            active_line: active_line.to_string(),
            matches,
            uncovered_lines,
            notes: Vec::new(),
        })
    }

    fn single_path_is_dirty_in_line(
        &self,
        line: &crate::model::LineRecord,
        layer: &str,
        norm_path: &str,
    ) -> Result<bool> {
        let fs_path = Path::new(&line.path).join(norm_path);
        let head_entry = match line.layer_heads.get(layer) {
            Some(head_oid) => match self.get_commit(head_oid)? {
                Some(c) => self.read_file_in_commit(&c, norm_path).ok().flatten(),
                None => None,
            },
            None => None,
        };

        let meta = match fs::symlink_metadata(&fs_path) {
            Ok(m) => Some(m),
            Err(_) => None,
        };

        match (head_entry, meta) {
            (None, None) => Ok(false),
            (None, Some(m)) => Ok(m.is_file() || m.file_type().is_symlink()),
            (Some(_), None) => Ok(true), // deleted in sibling working tree
            (Some((head_bytes, head_mode)), Some(m)) => {
                let head_is_symlink = head_mode == 0o120000;
                if m.file_type().is_symlink() {
                    if !head_is_symlink {
                        return Ok(true);
                    }
                    let target = fs::read_link(&fs_path)
                        .map(|p| p.to_string_lossy().into_owned().into_bytes())
                        .unwrap_or_default();
                    return Ok(target != head_bytes);
                }
                if head_is_symlink || !m.is_file() {
                    return Ok(true);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let disk_exec = (m.permissions().mode() & 0o111) != 0;
                    let head_exec = (head_mode & 0o111) != 0;
                    if disk_exec != head_exec {
                        return Ok(true);
                    }
                }
                if m.len() as usize != head_bytes.len() {
                    return Ok(true);
                }
                let disk_bytes = fs::read(&fs_path)?;
                Ok(disk_bytes != head_bytes)
            }
        }
    }

    /// Return repo-relative paths that differ between two commits (fast OID-only Git tree diff
    /// when both use Git objects; full map comparison for encrypted/private layers).
    /// Returns `Ok(None)` if either commit is missing or has a malformed Git tree ID.
    pub fn changed_paths_between(&self, oid_a: &str, oid_b: &str) -> Result<Option<Vec<String>>> {
        if oid_a == oid_b {
            return Ok(Some(Vec::new()));
        }
        let (Some(ca), Some(cb)) = (self.get_commit(oid_a)?, self.get_commit(oid_b)?) else {
            return Ok(None);
        };
        if ca.layer == cb.layer && ca.tree_id == cb.tree_id {
            return Ok(Some(Vec::new()));
        }
        self.diff_commit_pair_paths(Some(&ca), &cb)
    }

    /// Return repo-relative paths introduced by `commit` relative to its first parent
    /// (or all paths in a root commit).
    pub fn commit_changed_paths(&self, commit: &CommitRecord) -> Result<Option<Vec<String>>> {
        let parent = match commit.parents.first() {
            Some(p_oid) => match self.get_commit(p_oid)? {
                Some(pc) => Some(pc),
                None => return Ok(None),
            },
            None => None,
        };
        self.diff_commit_pair_paths(parent.as_ref(), commit)
    }

    fn diff_commit_pair_paths(
        &self,
        ca: Option<&CommitRecord>,
        cb: &CommitRecord,
    ) -> Result<Option<Vec<String>>> {
        let mut changed = Vec::new();
        let both_git = self.layer_uses_git_objects(&cb.layer)
            && ca.map_or(true, |c| self.layer_uses_git_objects(&c.layer));
        if both_git {
            let ta = match ca {
                Some(c) => match GitOid::from_hex(&c.tree_id) {
                    Ok(t) => Some(t),
                    Err(_) => return Ok(None),
                },
                None => None,
            };
            let Ok(tb) = GitOid::from_hex(&cb.tree_id) else {
                return Ok(None);
            };
            self.diff_git_tree_paths("", ta, Some(tb), &mut changed)?;
        } else {
            let fa = match ca {
                Some(c) => self.read_commit_files(c)?,
                None => BTreeMap::new(),
            };
            let fb = self.read_commit_files(cb)?;
            for (p, b) in &fb {
                if !matches!(fa.get(p), Some(a) if a.bytes == b.bytes && a.mode == b.mode) {
                    changed.push(p.clone());
                }
            }
            for p in fa.keys() {
                if !fb.contains_key(p) {
                    changed.push(p.clone());
                }
            }
        }
        changed.sort();
        changed.dedup();
        Ok(Some(changed))
    }

    /// Compute committed main-layer paths ahead of `merge_base(target_ref, head_oid)`.
    pub fn unlanded_paths_against_ref(&self, target_ref: &str, head_oid: &str) -> Vec<String> {
        let Some(target_oid) = self
            .get_ref("main", target_ref)
            .ok()
            .flatten()
            .map(|r| r.target_oid)
        else {
            return Vec::new();
        };
        if target_oid == head_oid {
            return Vec::new();
        }
        let base = self
            .merge_base(&target_oid, head_oid)
            .ok()
            .flatten()
            .unwrap_or(target_oid);
        self.changed_paths_between(&base, head_oid)
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    pub fn committed_changed_paths(
        &self, prev_heads: &BTreeMap<String, String>, new_heads: &BTreeMap<String, String>, commits: &[CommitRecord],
    ) -> Vec<String> {
        let mut out = Vec::new();
        let mut pairs: Vec<(&str, Option<&str>, &str)> = commits.iter().flat_map(|c| [
            (c.layer.as_str(), prev_heads.get(&c.layer).map(String::as_str), c.oid.as_str()),
            (c.layer.as_str(), c.parents.first().map(String::as_str), c.oid.as_str()),
        ]).collect();
        pairs.extend(new_heads.iter().filter_map(|(l, n)| {
            let o = prev_heads.get(l).map(String::as_str);
            (o != Some(n.as_str())).then_some((l.as_str(), o, n.as_str()))
        }));
        for (layer, old_oid, new_oid) in pairs {
            if old_oid == Some(new_oid) { continue; }
            let old_c = old_oid.and_then(|o| self.get_commit(o).ok().flatten());
            let Some(new_c) = self.get_commit(new_oid).ok().flatten() else { continue; };
            if layer == "main" || self.layer_uses_git_objects(layer) {
                let _ = self.diff_git_tree_paths("", old_c.as_ref().and_then(|p| GitOid::from_hex(&p.tree_id).ok()), GitOid::from_hex(&new_c.tree_id).ok(), &mut out);
            } else {
                let (old_f, new_f) = (old_c.as_ref().and_then(|p| self.read_commit_files(p).ok()).unwrap_or_default(), self.read_commit_files(&new_c).unwrap_or_default());
                for p in old_f.keys().chain(new_f.keys()) {
                    if !matches!((old_f.get(p), new_f.get(p)), (Some(a), Some(b)) if a.mode == b.mode && a.symlink == b.symlink && a.bytes == b.bytes) {
                        out.push(p.clone());
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    pub(crate) fn diff_git_tree_paths(
        &self,
        prefix: &str,
        tree_a: Option<GitOid>,
        tree_b: Option<GitOid>,
        out: &mut Vec<String>,
    ) -> Result<()> {
        if tree_a == tree_b {
            return Ok(());
        }
        let read_entries = |tree: Option<GitOid>| -> Result<BTreeMap<String, (u32, GitOid)>> {
            let Some(oid) = tree else { return Ok(BTreeMap::new()) };
            let (kind, raw) = self.pool.get_git_object(&oid)?;
            if kind != GitObjKind::Tree {
                bail!("expected Git tree object {oid}, got {kind:?}");
            }
            Ok(decode_git_tree(&raw)?.into_iter().map(|e| (e.name, (e.mode, e.oid))).collect())
        };

        let a_map = read_entries(tree_a)?;
        let b_map = read_entries(tree_b)?;
        let mut names: Vec<&String> = a_map.keys().chain(b_map.keys()).collect();
        names.sort();
        names.dedup();

        for name in names {
            let full = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            match (a_map.get(name), b_map.get(name)) {
                (Some(&(ma, oa)), Some(&(mb, ob))) if ma == mb && oa == ob => {}
                (Some(&(0o040000, oa)), Some(&(0o040000, ob))) => {
                    self.diff_git_tree_paths(&full, Some(oa), Some(ob), out)?;
                }
                (Some(&(0o040000, oa)), None) => self.diff_git_tree_paths(&full, Some(oa), None, out)?,
                (None, Some(&(0o040000, ob))) => self.diff_git_tree_paths(&full, None, Some(ob), out)?,
                (Some(&(0o040000, oa)), Some(_)) => {
                    self.diff_git_tree_paths(&full, Some(oa), None, out)?;
                    out.push(full);
                }
                (Some(_), Some(&(0o040000, ob))) => {
                    out.push(full.clone());
                    self.diff_git_tree_paths(&full, None, Some(ob), out)?;
                }
                _ => out.push(full),
            }
        }
        Ok(())
    }
}
