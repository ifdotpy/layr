//! Exact-state file reads, first-parent diff-based blame, and O(lines) pre-edit overlap queries.
//!
//! Used identically by the CLI (`layr show <rev>:<path>`, `layr blame --rev`, `layr status <path>`)
//! and the in-process MCP server (`layr_show`, `layr_blame`, `layr_status`, `layr_why`).

use crate::git::parse_oid;
use crate::layer::{LayerRouter, MAIN_LAYER};
use crate::model::{CommitRecord, FileChangeKind, LineRecord, WriteActivity};
use crate::repo::Repo;
use crate::repo_merge::{GitTreeLeaf, WorkspaceProbe};
use FileChangeKind::*;
use GitObjKind::*;
use WhoElseSource::*;
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use layr_api::{BlameAtRev, BlameRow, FileAtRev, FileEncoding, WhoElseEntry, WhoElseReport, WhoElseSource};
use layr_objects::{
    EntryKind, GitHashAlgo, GitObjKind, GitOid, LayerKey, ObjectId, ObjectPool, Tree, find_git_tree_entry_with, fsutil::lossy,
    git_hash_with, git_tree_entries_with,
};
use rusqlite::{Connection, OptionalExtension, Statement, params};
use serde_json::from_str;
#[cfg(test)]
use serde_json::to_string;
use similar::{DiffTag, TextDiff};
use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub(crate) type GitStep = Option<(GitOid, u32)>;

fn count_bytes_needle(hay: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() || hay.len() < needle.len() {
        return 0;
    }
    count_with_finder(hay, &memchr::memmem::Finder::new(needle))
}

fn count_with_finder(hay: &[u8], finder: &memchr::memmem::Finder<'_>) -> usize {
    let nlen = finder.needle().len();
    if nlen == 0 || hay.len() < nlen {
        return 0;
    }
    let (mut n, mut i) = (0, 0);
    while let Some(pos) = finder.find(&hay[i..]) {
        n += 1;
        i += pos + nlen;
    }
    n
}

fn git_tree_name_cmp(an: &[u8], am: u32, bn: &[u8], bm: u32) -> Ordering {
    let n = an.len().min(bn.len());
    an[..n].cmp(&bn[..n]).then_with(|| {
        let ca = an.get(n).copied().or_else(|| (am == 0o040000).then_some(b'/')).unwrap_or(0);
        let cb = bn.get(n).copied().or_else(|| (bm == 0o040000).then_some(b'/')).unwrap_or(0);
        ca.cmp(&cb)
    })
}
type StepCache<'a> = HashMap<(GitOid, &'a str), GitStep>;

fn walk_git_path<'p>(
    mut dir: GitOid,
    path: &'p str,
    mut lookup: impl FnMut(GitOid, &'p str) -> Result<GitStep>,
) -> Result<GitStep> {
    let mut parts = path.split('/').filter(|s| !s.is_empty()).peekable();
    while let Some(part) = parts.next() {
        let Some((oid, mode)) = lookup(dir, part)? else {
            break;
        };
        if parts.peek().is_none() {
            return Ok(Some((oid, mode)));
        }
        if mode != 0o040000 {
            break;
        }
        dir = oid;
    }
    Ok(None)
}

/// Lazily number commits so comparisons against many line heads share parent
/// reads, while each walk keeps its own reachability marks.
#[derive(Default)]
struct CommitGraph {
    ids: HashMap<Arc<str>, usize>,
    nodes: Vec<CommitNode>,
}

struct CommitNode {
    oid: Arc<str>,
    parents: Option<Vec<usize>>,
}

impl CommitGraph {
    const PARENTS: &str = "SELECT parents_json FROM commits WHERE oid = ?1";

    fn id(&mut self, oid: &str) -> usize {
        if let Some(&id) = self.ids.get(oid) {
            return id;
        }
        let id = self.nodes.len();
        let oid: Arc<str> = oid.into();
        self.ids.insert(oid.clone(), id);
        self.nodes.push(CommitNode { oid, parents: None });
        id
    }

    fn parents(&mut self, stmt: &mut Statement, id: usize) -> Result<&[usize]> {
        if self.nodes[id].parents.is_none() {
            let raw: Option<String> = stmt.query_row([self.nodes[id].oid.as_ref()], |r| r.get(0)).optional()?;
            let parents: Vec<String> = from_str(raw.as_deref().unwrap_or("[]"))?;
            self.nodes[id].parents = Some(parents.iter().map(|p| self.id(p)).collect());
        }
        Ok(self.nodes[id].parents.as_deref().unwrap())
    }

    /// Exact O(branch) fast path when `main` has a 1-parent chain `m_0 -> ... -> m_k` (`k <= max_steps`)
    /// intercepting every ancestor path from `head` (zero timestamp assumptions).
    /// Because `m_0..m_{k-1}` each have 1 parent, `ancestors(main) = {m_0..m_{k-1}} ∪ ancestors(m_k)`, so any
    /// node `v` above the chain cannot lie in `ancestors(m_k)` (that would form a cycle `m_k ->* v ->* m_j ->* m_k`),
    /// and `{m_0..m_{min_idx-1}}` are exclusively reachable from `main`.
    fn try_linear_main_fast_path(
        &mut self,
        stmt: &mut Statement,
        head_id: usize,
        main_id: usize,
        max_steps: usize,
    ) -> Result<Option<(usize, usize, Vec<Arc<str>>)>> {
        let mut chain_idx: HashMap<usize, usize> = HashMap::from([(main_id, 0)]);
        let (mut chain_tail, mut chain_can_extend) = (main_id, true);
        let extend_once = |g: &mut Self,
                           stmt: &mut Statement,
                           idx: &mut HashMap<usize, usize>,
                           tail: &mut usize,
                           open: &mut bool|
         -> Result<Option<usize>> {
            if !*open || idx.len() > max_steps {
                return Ok(None);
            }
            let mp = g.parents(stmt, *tail)?;
            if mp.len() == 1 && idx.insert(mp[0], idx.len()).is_none() {
                *tail = mp[0];
                return Ok(Some(mp[0]));
            }
            *open = false;
            Ok(None)
        };

        // Lazy lockstep probe + exact verification against `chain_idx`.
        // `self.nodes` caches parents, so re-walking after a chain hit executes zero extra SQL.
        let mut expanded_in_probe = HashSet::from([head_id]);
        loop {
            let (mut queue, mut seen) = (VecDeque::from([head_id]), HashSet::from([head_id]));
            let (mut head_only, mut min_idx, mut unresolved, mut chain_hit_expanded) = (vec![], None::<usize>, false, false);
            while let Some(id) = queue.pop_front() {
                if let Some(&idx) = chain_idx.get(&id) {
                    min_idx = Some(min_idx.map_or(idx, |m| m.min(idx)));
                    continue;
                }
                if head_only.len() >= max_steps {
                    unresolved = true;
                    break;
                }
                head_only.push(id);
                let parents: Vec<usize> = self.parents(stmt, id)?.to_vec();
                if parents.is_empty() {
                    unresolved = true;
                    break;
                }
                for p in parents {
                    if let Some(&idx) = chain_idx.get(&p) {
                        min_idx = Some(min_idx.map_or(idx, |m| m.min(idx)));
                    } else if seen.insert(p) {
                        expanded_in_probe.insert(p);
                        queue.push_back(p);
                    }
                }
                if !queue.is_empty()
                    && let Some(next) = extend_once(self, stmt, &mut chain_idx, &mut chain_tail, &mut chain_can_extend)?
                    && expanded_in_probe.contains(&next)
                {
                    chain_hit_expanded = true;
                    break;
                }
            }
            if !unresolved
                && !chain_hit_expanded
                && let Some(behind) = min_idx
            {
                let top = head_only.iter().take(3).map(|&i| self.nodes[i].oid.clone()).collect();
                return Ok(Some((head_only.len(), behind, top)));
            }
            if chain_hit_expanded {
                continue;
            }
            if extend_once(self, stmt, &mut chain_idx, &mut chain_tail, &mut chain_can_extend)?.is_none() {
                return Ok(None);
            }
        }
    }

    fn mark_ancestors(&mut self, stmt: &mut Statement, start: usize, bit: u8, marks: &mut Vec<u8>) -> Result<Vec<usize>> {
        let mut queue = VecDeque::from([start]);
        let mut order = vec![];
        while let Some(id) = queue.pop_front() {
            if marks.len() <= id {
                marks.resize(self.nodes.len(), 0);
            }
            if marks[id] & bit != 0 {
                continue;
            }
            marks[id] |= bit;
            order.push(id);
            let parents: Vec<usize> = self.parents(stmt, id)?.to_vec();
            queue.extend(parents);
        }
        Ok(order)
    }

    /// Exact Git-compatible symmetric commit count (`git rev-list --left-right --count main...head`)
    /// plus up to 3 commits exclusively reachable from `head` (strictly O(V+E), skew-proof).
    fn ahead_behind(&mut self, conn: &Connection, head: &str, main: &str) -> Result<(usize, usize, Vec<Arc<str>>)> {
        let (head_id, main_id) = (self.id(head), self.id(main));
        if head_id == main_id {
            return Ok((0, 0, vec![]));
        }
        let mut stmt = conn.prepare_cached(Self::PARENTS)?;
        if let Some(res) = self.try_linear_main_fast_path(&mut stmt, head_id, main_id, 64)? {
            return Ok(res);
        }
        let n = self.nodes.len();
        let mut marks = vec![0u8; n];
        let head_order = self.mark_ancestors(&mut stmt, head_id, 1, &mut marks)?;
        let main_order = self.mark_ancestors(&mut stmt, main_id, 2, &mut marks)?;
        marks.resize(self.nodes.len(), 0);
        let ahead = head_order.iter().filter(|&&id| marks[id] == 1).count();
        let behind = main_order.iter().filter(|&&id| marks[id] == 2).count();
        let top = head_order.into_iter().filter(|&id| marks[id] == 1).take(3).map(|id| self.nodes[id].oid.clone()).collect();
        Ok((ahead, behind, top))
    }

    fn merge_base(&mut self, conn: &Connection, a: &str, b: &str) -> Result<Option<String>> {
        let mut stmt = conn.prepare_cached(Self::PARENTS)?;
        let mut queue = VecDeque::from([(self.id(a), 1), (self.id(b), 2)]);
        let mut seen = vec![];
        let mut candidates = vec![];
        // When the walks meet, stop both the new walk and work already queued above it.
        while let Some((id, side)) = queue.pop_front() {
            seen.resize(self.nodes.len(), 0u8);
            let flags = seen[id];
            if flags & side == side {
                continue;
            }
            seen[id] |= side;
            if flags != 0 {
                if side != 3 {
                    candidates.push(id);
                }
                for &p in self.parents(&mut stmt, id)? {
                    queue.push_front((p, 3));
                }
            } else if side != 3 {
                queue.extend(self.parents(&mut stmt, id)?.iter().map(|&p| (p, side)));
            }
        }
        // A shorter path through a merge can expose an older common ancestor first.
        // Keep the first candidate that is not an ancestor of any other candidate.
        'candidate: for &id in &candidates {
            seen.fill(0);
            for &other in &candidates {
                if other == id {
                    continue;
                }
                let mut ancestors = VecDeque::from([other]);
                while let Some(next) = ancestors.pop_front() {
                    if next == id {
                        continue 'candidate;
                    }
                    seen.resize(self.nodes.len(), 0);
                    if seen[next] != 0 {
                        continue;
                    }
                    seen[next] = 1;
                    ancestors.extend(self.parents(&mut stmt, next)?);
                }
            }
            return Ok(Some(self.nodes[id].oid.to_string()));
        }
        Ok(None)
    }
}

/// One read view for a status request. All caches are scoped to this main tip.
struct LineQuery<'a> {
    repo: &'a Repo,
    conn: &'a Connection,
    git_layers: HashSet<String>,
    main: Option<String>,
    graph: CommitGraph,
    bases: HashMap<String, String>,
    trees: HashMap<String, GitOid>,
    dirs: HashMap<GitOid, HashMap<Vec<u8>, (GitOid, u32)>>,
}

impl<'a> LineQuery<'a> {
    fn new(repo: &'a Repo, conn: &'a Connection, target_ref: &str) -> Result<Self> {
        let main = conn
            .query_row("SELECT target_oid FROM refs WHERE layer='main' AND name=?1", [target_ref], |r| r.get(0))
            .optional()?;
        let git_layers = Repo::git_layers_conn(conn)?;
        Ok(Self {
            repo,
            conn,
            git_layers,
            main,
            graph: CommitGraph::default(),
            bases: HashMap::new(),
            trees: HashMap::new(),
            dirs: HashMap::new(),
        })
    }

    fn is_git_layer(&self, layer: &str) -> bool {
        layer == crate::MAIN_LAYER || self.git_layers.contains(layer)
    }

    fn commit_tree(&mut self, oid: &str) -> Result<Option<(String, String)>> {
        self.conn
            .prepare_cached("SELECT layer, tree_id FROM commits WHERE oid = ?1")?
            .query_row([oid], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(Into::into)
    }

    fn base(&mut self, head: &str) -> Result<String> {
        let Some(main) = &self.main else { return Ok(head.to_owned()) };
        if head == main {
            return Ok(main.clone());
        }
        if !self.bases.contains_key(head) {
            let base = self.graph.merge_base(self.conn, main, head)?.unwrap_or_else(|| main.clone());
            self.bases.insert(head.to_owned(), base);
        }
        Ok(self.bases[head].clone())
    }

    fn walk_entry(&mut self, oid: &str, path: &str) -> Result<Option<(GitOid, u32)>> {
        if !self.trees.contains_key(oid) {
            let (layer, tree) = self.commit_tree(oid)?.ok_or_else(|| anyhow!("missing commit {oid}"))?;
            if !self.is_git_layer(&layer) && oid.len() != 40 {
                let commit = self.repo.get_commit(oid)?.ok_or_else(|| anyhow!("missing commit {oid}"))?;
                return Ok(self
                    .repo
                    .read_file_in_commit(&commit, path)?
                    .map(|(bytes, mode)| (git_hash_with(self.repo.git_hash_algo(), Blob, &bytes), mode)));
            }
            self.trees.insert(oid.to_owned(), parse_oid(&tree)?);
        }
        walk_git_path(self.trees[oid], path, |dir, part| {
            if let Entry::Vacant(slot) = self.dirs.entry(dir) {
                let (kind, raw) = self.repo.pool.get_git_object(&dir)?;
                if kind != Tree {
                    bail!("expected Git tree {dir}");
                }
                let mut entries = HashMap::new();
                for entry in git_tree_entries_with(dir.algo(), &raw) {
                    let (name, oid, mode) = entry?;
                    entries.insert(name.to_vec(), (oid, mode));
                }
                slot.insert(entries);
            }
            Ok(self.dirs[&dir].get(part.as_bytes()).copied())
        })
    }

    fn entry(&mut self, oid: &str, path: &str) -> Result<Option<GitTreeLeaf>> {
        Ok(self.walk_entry(oid, path)?.filter(|&(_, mode)| mode != 0o040000).map(|(oid, mode)| GitTreeLeaf { oid, mode }))
    }

    fn has_tracked_dir(&mut self, oid: &str, dir: &str) -> bool {
        let is_git = self.trees.contains_key(oid)
            || oid.len() == 40
            || self.commit_tree(oid).ok().flatten().is_some_and(|(l, _)| self.is_git_layer(&l));
        if !is_git {
            let Ok(Some(commit)) = self.repo.get_commit(oid) else { return false };
            let prefix = format!("{dir}/");
            return self
                .repo
                .read_private_tree(&commit.layer, &commit.tree_id)
                .is_ok_and(|(_, tree)| tree.entries.range(prefix.clone()..).next().is_some_and(|(k, _)| k.starts_with(&prefix)));
        }
        self.walk_entry(oid, dir).ok().flatten().is_some_and(|(_, mode)| mode == 0o040000)
    }

    fn unlanded(&mut self, head: &str) -> Result<Vec<String>> {
        let base = self.base(head)?;
        if head == base {
            return Ok(vec![]);
        }
        let mut paths = match (self.commit_tree(&base)?, self.commit_tree(head)?) {
            (Some((la, ta)), Some((lb, tb))) if la == lb && ta == tb => vec![],
            (Some((la, ta)), Some((lb, tb))) if self.is_git_layer(&la) && self.is_git_layer(&lb) => {
                let (Ok(ta), Ok(tb)) = (parse_oid(&ta), parse_oid(&tb)) else { return Ok(vec![]) };
                let mut out = vec![];
                self.repo.diff_git_tree_entries(b"", Some(ta), Some(tb), &mut |p, _, _| {
                    out.push(String::from_utf8(p)?);
                    Ok(())
                })?;
                out.sort();
                out.dedup();
                out
            }
            _ => self.repo.changed_paths_between(&base, head)?.unwrap_or_default(),
        };
        if let Some(main) = self.main.clone().filter(|m| m != &base) {
            let mut pending = vec![];
            for path in paths {
                if self.entry(head, &path)? != self.entry(&main, &path)? {
                    pending.push(path);
                }
            }
            paths = pending;
        }
        Ok(paths)
    }

    fn source(
        &mut self,
        line: &LineRecord,
        layer: &str,
        path: &str,
        live: Option<bool>,
        probe: &mut WorkspaceProbe,
        uncovered: &mut Vec<String>,
    ) -> Option<WhoElseSource> {
        // A lazy clone has no working files yet, so there is nothing to check.
        if line.mount_kind == "lazy" {
            return None;
        }
        // The live set holds touched paths, including same-byte writes and same-mode chmods, so a
        // live hit is only a candidate: compare the mounted view with the line's head. A legacy
        // FSKit volume next to a native checkout is a view this cannot read.
        // Touch the sibling's directory only when its view will be read: a stuck mount must not
        // hang a query that does not need it.
        let root = || Path::new(&line.path).is_dir();
        let (view, covered) = match (line.mount_kind.as_str(), live) {
            ("native", _) if root() => (Some(WorkingTree), live != Some(true)),
            ("fuse", Some(true)) if root() && !self.repo.vfs_offline(line) => (Some(Live), true),
            ("fuse", Some(false)) => (None, true),
            _ => (None, false),
        };
        let mut incomplete = !covered;
        let result = self.probe(line, layer, path, view.map(|source| (source, probe)), &mut incomplete);
        if (result.is_err() || incomplete) && uncovered.last() != Some(&line.name) {
            uncovered.push(line.name.clone());
        }
        result.unwrap_or_default()
    }

    fn probe(
        &mut self,
        line: &LineRecord,
        layer: &str,
        path: &str,
        view: Option<(WhoElseSource, &mut WorkspaceProbe)>,
        incomplete: &mut bool,
    ) -> Result<Option<WhoElseSource>> {
        let head = line.layer_heads.get(layer);
        let current = head.map(|h| self.entry(h, path)).transpose()?.flatten();
        if let Some((source, probe)) = view {
            let mut tracked_dirs = HashSet::new();
            for h in line.layer_heads.values() {
                for p in Path::new(path).ancestors().skip(1).filter(|p| !p.as_os_str().is_empty()) {
                    let s = p.to_string_lossy();
                    if self.has_tracked_dir(h, &s) {
                        tracked_dirs.insert(s.into_owned());
                    }
                }
            }
            match probe.dirty(self.repo, self.conn, line, layer, path, current.as_ref(), &mut |d| tracked_dirs.contains(d)) {
                Ok(true) => return Ok(Some(source)),
                Ok(false) => {}
                // An unreadable working file leaves coverage incomplete; saved work still counts.
                Err(_) => *incomplete = true,
            }
        }
        if layer == "main"
            && let Some(head) = head
        {
            let base = self.base(head)?;
            if &base != head
                && current != self.entry(&base, path)?
                && let Some(main) = self.main.clone()
                && (base == main || current != self.entry(&main, path)?)
            {
                return Ok(Some(Unlanded));
            }
        }
        Ok(None)
    }
}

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
pub fn split_parent_suffix(rev: &str) -> Option<(&str, Vec<usize>)> {
    let (pos, is_tilde) = match (rev.rfind('~'), rev.rfind('^')) {
        (Some(t), c) if c.is_none_or(|ci| t > ci) => (t, true),
        (_, Some(c)) => (c, false),
        _ => return None,
    };
    let (base, rest) = rev.split_at(pos);
    if base.is_empty() {
        return None;
    }
    let n: usize = if rest.len() == 1 { 1 } else { rest[1..].parse().ok()? };
    if is_tilde { (n > 0 && n <= 10_000).then(|| (base, vec![0; n])) } else { (n >= 1).then(|| (base, vec![n - 1])) }
}

/// Convert a workspace-relative `Path` into a forward-slash repo path, preserving literal `\` on Unix.
pub fn path_to_repo_rel(path: &Path) -> String {
    let s = path.to_string_lossy();
    if cfg!(windows) && s.contains('\\') { s.replace('\\', "/") } else { s.into_owned() }
}

/// Normalize a user-supplied repo-relative path (strips leading `./` or `/`, converts `\` on Windows, rejects `..`).
pub fn normalize_repo_path(raw: &str) -> Result<String> {
    let replaced: std::borrow::Cow<'_, str> =
        if cfg!(windows) && raw.contains('\\') { raw.replace('\\', "/").into() } else { raw.into() };
    let mut parts = vec![];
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
    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>> {
        if a == b {
            return Ok(Some(a.to_owned()));
        }
        self.db.read(|conn| CommitGraph::default().merge_base(conn, a, b))
    }

    /// Resolve a revision string to an unambiguous full commit OID in `layer`.
    /// Rejects SQL wildcard characters in prefix lookups and ambiguous hex prefixes.
    pub fn resolve_exact_rev(&self, line: Option<&str>, layer: &str, rev: &str) -> Result<String> {
        self.resolve_single_rev(line, layer, rev)?.ok_or_else(|| anyhow!("cannot resolve revision '{rev}' in layer '{layer}'"))
    }

    /// Missing names and parent steps are normal misses. Ambiguous names,
    /// malformed input and storage errors are never translated into misses.
    pub fn resolve_single_rev(&self, line: Option<&str>, layer: &str, rev: &str) -> Result<Option<String>> {
        self.resolve_rev_in(line, line.unwrap_or(MAIN_LAYER), layer, rev)
    }

    /// Like `resolve_single_rev`; a `refs/remotes/*` match must agree with that ref in `git_line`'s `.git`.
    pub fn resolve_rev_in(&self, line: Option<&str>, git_line: &str, layer: &str, rev: &str) -> Result<Option<String>> {
        let rev = rev.trim();
        if rev.is_empty() {
            bail!("revision is empty");
        }
        if let Some((base, steps)) = split_parent_suffix(rev) {
            let Some(mut oid) = self.resolve_rev_in(line, git_line, layer, base)? else { return Ok(None) };
            for step in steps {
                let Some(c) = self.get_commit(&oid)? else { return Ok(None) };
                let Some(parent) = c.parents.get(step) else { return Ok(None) };
                oid = parent.clone();
            }
            return Ok(Some(oid));
        }

        let current = matches!(rev, "@" | "HEAD" | "head");
        let name = if current { line.unwrap_or("main") } else { rev };
        let head = self.get_line(name)?.and_then(|mut l| l.layer_heads.remove(layer));
        if current || head.is_some() {
            return Ok(head);
        }

        let mut remote_ref: Option<(String, String)> = None;
        let (resolved, is_known_commit) = self.db.read(|conn| {
            let mut refs = conn.prepare("SELECT target_oid FROM refs WHERE layer=?1 AND name=?2")?;
            for candidate in [
                rev.to_owned(),
                format!("refs/heads/{rev}"),
                format!("refs/tags/{rev}"),
                format!("refs/keep/{rev}"),
                format!("refs/layers/{layer}/heads/{rev}"),
                format!("refs/remotes/{rev}"),
            ] {
                if let Some(oid) = refs.query_row([layer, &candidate], |r| r.get::<_, String>(0)).optional()? {
                    if layer == MAIN_LAYER && candidate.starts_with("refs/remotes/") {
                        remote_ref = Some((candidate, oid.clone()));
                    }
                    let in_commits: bool =
                        conn.query_row("SELECT EXISTS(SELECT 1 FROM commits WHERE oid=?1)", [&oid], |r| r.get(0))?;
                    return Ok((Some(oid), in_commits));
                }
            }
            let exact = conn
                .query_row(
                    "SELECT oid FROM commits WHERE layer=?1 AND (oid=?2 OR change_id=?2) ORDER BY timestamp DESC LIMIT 1",
                    [layer, rev],
                    |r| r.get(0),
                )
                .optional()?;
            if exact.is_some() || rev.len() < 4 || !rev.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Ok((exact, true));
            }

            let mut stmt = conn.prepare("SELECT oid FROM commits WHERE layer=?1 AND oid GLOB ?2 LIMIT 2")?;
            let mut rows = stmt.query_map(params![layer, format!("{}*", rev.to_ascii_lowercase())], |r| r.get::<_, String>(0))?;
            let first = rows.next().transpose()?;
            if let (Some(a), Some(b)) = (&first, rows.next().transpose()?) {
                bail!(
                    "revision prefix '{rev}' is ambiguous in layer '{layer}' (matches {} and {})",
                    crate::short_oid(a),
                    crate::short_oid(&b)
                );
            }
            Ok((first, true))
        })?;
        if let Some((name, oid)) = remote_ref {
            self.check_native_remote_ref(git_line, rev, &name, &oid)?;
        }
        match resolved {
            Some(oid) if !is_known_commit && self.layer_uses_git_objects(layer) => Ok(Some(self.peel_git_tag_oid(&oid, true)?)),
            other => Ok(other),
        }
    }

    /// Peel any chain of `GitObjKind::Tag` objects to the underlying non-tag Git object OID.
    /// Propagates storage and decode errors; returns `oid` unchanged when `allow_missing` is set
    /// and the object is absent from the local pool (e.g. an unhydrated lazy clone).
    pub(crate) fn peel_git_tag_oid(&self, oid: &str, allow_missing: bool) -> Result<String> {
        let Ok(start) = parse_oid(oid) else {
            return Ok(oid.to_owned());
        };
        Ok(match self.pool.peel_git_tag_chain(&start, false, allow_missing)? {
            Some((_, target, _)) => target.to_hex(),
            None => oid.to_owned(),
        })
    }

    /// A native `git fetch` moves only the line's `refs/remotes/*`: refuse to pick a side when they disagree.
    fn check_native_remote_ref(&self, line_name: &str, rev: &str, name: &str, layr_oid: &str) -> Result<()> {
        let Some(line) = self.get_line(line_name)? else { return Ok(()) };
        let dg = self.checked_git_dir(&line, Path::new(&line.path))?;
        if !dg.try_exists()? {
            return Ok(());
        }
        let out = crate::git::clean_git_in(&dg).args(["rev-parse", "--verify", "-q", name]).output()?;
        if out.status.code() == Some(1) && out.stderr.is_empty() {
            return Ok(());
        }
        if !out.status.success() {
            bail!("cannot resolve Git ref {name}: {}", lossy(&out.stderr));
        }
        let native = std::str::from_utf8(&out.stdout)?.trim();
        parse_oid(native)?;
        if native == layr_oid {
            return Ok(());
        }
        let (l, n) = (layr_oid, native);
        let remote = self.line_git_remotes()?.into_keys().find(|r| name == format!("refs/remotes/{r}/main"));
        let fetch = remote.map_or_else(String::new, |r| format!("run `layr pull {r} --fetch-only` to import Git's tip; if Git still has {n} after that, the branch was rewritten upstream, so "));
        bail!(
            "'{rev}' is ambiguous: Layr has {name} at {l}, but Git in line '{line_name}' has it at {n}; {fetch}drop Git's copy with `git update-ref -d {name}` in that line, or pass {l} to use Layr's copy"
        );
    }

    /// Determine which layer owns `rel_path` (explicit override if provided, otherwise router).
    pub fn resolve_layer_for_path(&self, rel_path: &str, explicit_layer: Option<&str>) -> Result<String> {
        if let Some(l) = explicit_layer {
            return Ok(l.to_string());
        }
        let layers = self.list_layers()?;
        let router = LayerRouter::from_layers(&layers)?;
        Ok(router.layer_for_path(rel_path).to_string())
    }

    // History walks share unchanged subtrees without indexing every name at every revision.
    pub(crate) fn resolve_git_path_cached<'p>(&self, root: &str, path: &'p str, cache: &mut StepCache<'p>) -> Result<GitStep> {
        walk_git_path(parse_oid(root)?, path, |dir, part| {
            if let Some(&entry) = cache.get(&(dir, part)) {
                return Ok(entry);
            }
            let (kind, body) = self.pool.get_git_object(&dir)?;
            if kind != Tree {
                bail!("expected Git tree {dir}");
            }
            let entry = find_git_tree_entry_with(dir.algo(), &body, part)?;
            cache.insert((dir, part), entry);
            Ok(entry)
        })
    }

    pub fn resolve_git_path_oid(&self, root: &str, path: &str) -> Result<GitStep> {
        self.resolve_git_path_cached(root, path, &mut HashMap::new())
    }
}

pub(crate) struct ShardedBlobCounts {
    shards: [Mutex<HashMap<GitOid, usize>>; 16],
}

impl Default for ShardedBlobCounts {
    fn default() -> Self {
        Self { shards: std::array::from_fn(|_| Mutex::new(HashMap::new())) }
    }
}

impl ShardedBlobCounts {
    fn get(&self, oid: &GitOid) -> Option<usize> {
        self.shards[(oid.as_bytes()[0] & 0x0f) as usize].lock().unwrap().get(oid).copied()
    }
    fn insert(&self, oid: GitOid, count: usize) {
        self.shards[(oid.as_bytes()[0] & 0x0f) as usize].lock().unwrap().insert(oid, count);
    }
}

impl Repo {
    pub(crate) fn filter_git_pickaxe_batch(
        &self,
        batch: Vec<(CommitRecord, Vec<String>)>,
        nb: &[u8],
        norm_paths: &[String],
        shared_blobs: &ShardedBlobCounts,
    ) -> Vec<Result<Option<CommitRecord>>> {
        use rayon::prelude::*;
        batch
            .into_par_iter()
            .map_init(
                || (HashMap::new(), HashMap::new()),
                |(sc, bc), (c, ptrees)| {
                    if self.git_commit_matches_pickaxe_shared(&c.tree_id, &ptrees, nb, norm_paths, sc, bc, Some(shared_blobs))? {
                        Ok(Some(c))
                    } else {
                        Ok(None)
                    }
                },
            )
            .collect()
    }

    pub(crate) fn git_commit_matches_pickaxe<'p>(
        &self,
        tree_id: &str,
        parent_trees: &[String],
        nb: &[u8],
        norm_paths: &'p [String],
        step_cache: &mut StepCache<'p>,
        blob_cache: &mut HashMap<GitOid, usize>,
    ) -> Result<bool> {
        self.git_commit_matches_pickaxe_shared(tree_id, parent_trees, nb, norm_paths, step_cache, blob_cache, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn git_commit_matches_pickaxe_shared<'p>(
        &self,
        tree_id: &str,
        parent_trees: &[String],
        nb: &[u8],
        norm_paths: &'p [String],
        step_cache: &mut StepCache<'p>,
        blob_cache: &mut HashMap<GitOid, usize>,
        shared_blobs: Option<&ShardedBlobCounts>,
    ) -> Result<bool> {
        if parent_trees.iter().any(|pt| pt == tree_id) {
            return Ok(false);
        }
        let finder = memchr::memmem::Finder::new(nb);
        let mut differs = |pt: Option<&str>| -> Result<bool> {
            if !norm_paths.is_empty() {
                for p in norm_paths {
                    let ce = self.resolve_git_path_cached(tree_id, p, step_cache)?;
                    let oe = match pt {
                        Some(t) => self.resolve_git_path_cached(t, p, step_cache)?,
                        None => None,
                    };
                    if self.git_entry_pickaxe_diff(ce, oe, &finder, blob_cache, shared_blobs)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            } else {
                let ce = Some((parse_oid(tree_id)?, 0o040000));
                let oe = pt.map(GitOid::from_hex).transpose()?.map(|id| (id, 0o040000));
                self.git_entry_pickaxe_diff(ce, oe, &finder, blob_cache, shared_blobs)
            }
        };
        if parent_trees.is_empty() {
            return differs(None);
        }
        for pt in parent_trees {
            if !differs(Some(pt))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn git_entry_pickaxe_diff(
        &self,
        cur: GitStep,
        old: GitStep,
        finder: &memchr::memmem::Finder<'_>,
        cache: &mut HashMap<GitOid, usize>,
        shared: Option<&ShardedBlobCounts>,
    ) -> Result<bool> {
        if cur == old {
            return Ok(false);
        }
        let mut count_blob = |oid: GitOid| -> Result<usize> {
            if let Some(&n) = cache.get(&oid) {
                return Ok(n);
            }
            if let Some(s) = shared
                && let Some(n) = s.get(&oid)
            {
                cache.insert(oid, n);
                return Ok(n);
            }
            let (kind, bytes) = self.pool.get_git_object(&oid)?;
            if kind != Blob {
                bail!("expected Git blob {oid}, got {kind:?}");
            }
            let n = count_with_finder(&bytes, finder);
            cache.insert(oid, n);
            if let Some(s) = shared {
                s.insert(oid, n);
            }
            Ok(n)
        };
        let is_dir = |e: GitStep| matches!(e, Some((_, 0o040000)));
        if !is_dir(cur) && !is_dir(old) {
            let mut count_opt = |e: GitStep| match e.filter(|&(_, m)| m != 0o160000) {
                Some((id, _)) => count_blob(id),
                None => Ok(0),
            };
            return Ok(count_opt(cur)? != count_opt(old)?);
        }
        for e in [cur, old] {
            if let Some((id, _)) = e.filter(|&(_, m)| m != 0o040000 && m != 0o160000)
                && count_blob(id)? > 0
            {
                return Ok(true);
            }
        }
        let load_raw = |e: GitStep| -> Result<Option<(GitHashAlgo, Vec<u8>)>> {
            let Some((id, _)) = e.filter(|&(_, m)| m == 0o040000) else {
                return Ok(None);
            };
            let (kind, raw) = self.pool.get_git_object(&id)?;
            if kind != Tree {
                bail!("expected Git tree {id}, got {kind:?}");
            }
            Ok(Some((id.algo(), raw)))
        };
        fn parse_entries(raw: Option<(GitHashAlgo, &[u8])>) -> Result<Vec<(&[u8], GitOid, u32)>> {
            let Some((algo, raw)) = raw else { return Ok(vec![]) };
            let mut out = vec![];
            let mut sorted = true;
            for entry in git_tree_entries_with(algo, raw) {
                let (name, oid, mode) = entry?;
                if sorted
                    && let Some(&(pn, _, pm)) = out.last()
                    && git_tree_name_cmp(pn, pm, name, mode).is_gt()
                {
                    sorted = false;
                }
                out.push((name, oid, mode));
            }
            if !sorted {
                out.sort_by(|a, b| git_tree_name_cmp(a.0, a.2, b.0, b.2));
            }
            Ok(out)
        }
        let (craw, oraw) = (load_raw(cur)?, load_raw(old)?);
        let (cm, om) = (
            parse_entries(craw.as_ref().map(|(a, r)| (*a, r.as_slice())))?,
            parse_entries(oraw.as_ref().map(|(a, r)| (*a, r.as_slice())))?,
        );
        let (mut i, mut j) = (0, 0);
        while i < cm.len() || j < om.len() {
            let ord = match (cm.get(i), om.get(j)) {
                (Some(c), Some(o)) => git_tree_name_cmp(c.0, c.2, o.0, o.2),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => break,
            };
            let c_arg = (!ord.is_gt()).then(|| {
                let x = cm[i];
                i += 1;
                (x.1, x.2)
            });
            let o_arg = (!ord.is_lt()).then(|| {
                let x = om[j];
                j += 1;
                (x.1, x.2)
            });
            if self.git_entry_pickaxe_diff(c_arg, o_arg, finder, cache, shared)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn commit_matches_pickaxe(&self, commit: &CommitRecord, needle: &str, norm_paths: &[String]) -> Result<bool> {
        if needle.is_empty() {
            return Ok(true);
        }
        let nb = needle.as_bytes();
        let mut parents = Vec::with_capacity(commit.parents.len());
        for p in &commit.parents {
            parents.push(self.get_commit(p)?.ok_or_else(|| anyhow!("missing parent commit '{p}'"))?);
        }
        if commit.tree_id.len() == 40 || self.layer_uses_git_objects(&commit.layer) {
            let ptrees: Vec<String> = parents.iter().map(|p| p.tree_id.clone()).collect();
            return self.git_commit_matches_pickaxe(
                &commit.tree_id,
                &ptrees,
                nb,
                norm_paths,
                &mut HashMap::new(),
                &mut HashMap::new(),
            );
        }
        if parents.iter().any(|p| p.tree_id == commit.tree_id) {
            return Ok(false);
        }
        let cur = self.read_commit_files(commit)?;
        let matches_path =
            |p: &str| norm_paths.is_empty() || norm_paths.iter().any(|np| p == np || p.starts_with(&format!("{np}/")));
        let differs = |old: &BTreeMap<String, crate::FlatFile>| {
            cur.iter().any(|(p, f)| {
                matches_path(p)
                    && old.get(p).map(|o| &o.bytes) != Some(&f.bytes)
                    && count_bytes_needle(&f.bytes, nb) != old.get(p).map_or(0, |o| count_bytes_needle(&o.bytes, nb))
            }) || old.iter().any(|(p, o)| matches_path(p) && !cur.contains_key(p) && count_bytes_needle(&o.bytes, nb) > 0)
        };
        if parents.is_empty() {
            return Ok(differs(&BTreeMap::new()));
        }
        for p in &parents {
            if !differs(&self.read_commit_files(p)?) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn read_file_in_commit(&self, commit: &CommitRecord, rel_path: &str) -> Result<Option<(Vec<u8>, u32)>> {
        let norm = normalize_repo_path(rel_path)?;
        if commit.tree_id.len() == 40 || self.layer_uses_git_objects(&commit.layer) {
            let Some((blob_oid, mode)) = self.resolve_git_path_oid(&commit.tree_id, &norm)? else {
                return Ok(None);
            };
            if mode == 0o040000 {
                bail!("path '{norm}' at commit {} is a directory", commit.oid);
            }
            let (bkind, bytes) = self.pool.get_git_object(&blob_oid)?;
            if bkind != Blob {
                bail!("expected Git blob for '{norm}', got {:?}", bkind);
            }
            Ok(Some((bytes, mode)))
        } else {
            self.read_private_file(&commit.layer, &commit.tree_id, &norm)
        }
    }

    fn read_private_tree(&self, layer: &str, tree_id: &str) -> Result<(Option<LayerKey>, Tree)> {
        let key = self.layer_keys()?.remove(layer);
        let plain = self.get_private_object_any_key(layer, "tree", &ObjectId::from_hex(tree_id)?, key.as_ref())?;
        Ok((key, serde_json::from_slice(&plain)?))
    }

    fn read_private_file(&self, layer: &str, tree_id: &str, norm: &str) -> Result<Option<(Vec<u8>, u32)>> {
        let (key, tree) = self.read_private_tree(layer, tree_id)?;
        let Some(entry) = tree.entries.get(norm) else {
            return Ok(None);
        };
        if entry.kind == EntryKind::Symlink {
            let target = entry.symlink_target.clone().unwrap_or_default();
            return Ok(Some((target.into_bytes(), 0o120000)));
        }
        let obj_id = entry.object_id.ok_or_else(|| anyhow!("encrypted tree entry '{norm}' has no object_id"))?;
        let bytes = self.get_private_object_any_key(layer, "blob", &obj_id, key.as_ref())?;
        let mode = if entry.kind == EntryKind::Executable || (entry.mode & 0o111) != 0 { 0o100755 } else { 0o100644 };
        Ok(Some((bytes, mode)))
    }

    /// Read exact file bytes at a resolved commit OID.
    pub fn read_file_at(&self, oid: &str, rel_path: &str) -> Result<RawFileAtRev> {
        let norm = normalize_repo_path(rel_path)?;
        let commit = self.require_commit(oid)?;
        let (bytes, mode) = self
            .read_file_in_commit(&commit, &norm)?
            .ok_or_else(|| anyhow!("path '{norm}' not found at commit {}", commit.oid))?;
        Ok(RawFileAtRev { oid: commit.oid, layer: commit.layer, path: norm, bytes, is_symlink: mode == 0o120000 })
    }

    /// First-parent, same-path diff-based blame on an exact commit OID.
    ///
    /// Tracks requested lines backward across parent/child `TextDiff` equal hunks so duplicate
    /// inserted lines get accurate attribution. Stops early as soon as every requested line is
    /// attributed, the file first appears, or history reaches a root commit.
    ///
    /// `range` is an optional 1-based inclusive `(start_line, end_line)` filter.
    pub fn blame_at(&self, oid: &str, rel_path: &str, range: Option<(usize, usize)>) -> Result<BlameAtRev> {
        self.blame_at_until(oid, rel_path, range, None)
    }

    /// Bound optional history enrichment without attributing lines from a timed-out diff.
    pub fn blame_at_until(
        &self,
        oid: &str,
        rel_path: &str,
        range: Option<(usize, usize)>,
        deadline: Option<Instant>,
    ) -> Result<BlameAtRev> {
        let check_deadline = || -> Result<()> {
            if deadline.is_some_and(|end| Instant::now() >= end) {
                bail!("history lookup timed out");
            }
            Ok(())
        };
        check_deadline()?;
        let _pin = self.pool.pin_git_packs(false)?;
        let norm = normalize_repo_path(rel_path)?;
        // Stream the first-parent chain in one recursive CTE over a single SQLite snapshot.
        // Blame never needs to load or decrypt commit messages.
        struct Step {
            oid: String,
            layer: String,
            parent: Option<String>,
            tree_id: String,
            author: String,
        }
        self.db.read_snapshot(|conn| {
            let git_layers = Repo::git_layers_conn(conn)?;
            let is_git_layer = |l: &str| l == MAIN_LAYER || git_layers.contains(l);
            let mut chain_stmt = conn.prepare(
                "WITH RECURSIVE chain(oid, layer, parent, tree_id, author, bad) AS (
                    SELECT oid, layer, json_extract(parents_json, '$[0]'), tree_id, author,
                           (json_type(parents_json)!='array' OR (json_type(parents_json,'$[0]') IS NOT NULL AND json_type(parents_json,'$[0]')!='text'))
                    FROM commits WHERE oid = ?1
                    UNION ALL
                    SELECT c.oid, c.layer, json_extract(c.parents_json, '$[0]'), c.tree_id, c.author,
                           (json_type(c.parents_json)!='array' OR (json_type(c.parents_json,'$[0]') IS NOT NULL AND json_type(c.parents_json,'$[0]')!='text'))
                    FROM chain ch JOIN commits c ON c.oid = ch.parent AND ch.bad = 0
                 ) SELECT oid, layer, parent, tree_id, author, bad FROM chain"
            )?;
            let mut point_stmt = conn.prepare("SELECT layer, parents_json, tree_id, author FROM commits WHERE oid = ?1")?;
            let mut chain_rows = chain_stmt.query([oid])?;
            let mut chain_live = true;
            let mut next_step = |expected_oid: &str, parent_layer: Option<&str>| -> Result<Step> {
                if chain_live {
                    if let Some(r) = chain_rows.next()? {
                        if r.get::<_, i64>(5)? != 0 {
                            bail!("malformed parents_json on commit {expected_oid}");
                        }
                        return Ok(Step {
                            oid: r.get(0)?,
                            layer: r.get(1)?,
                            parent: r.get(2)?,
                            tree_id: r.get(3)?,
                            author: r.get(4)?,
                        });
                    }
                    chain_live = false;
                } else if let Some((l, pj, tid, au)) = point_stmt
                    .query_row([expected_oid], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
                    })
                    .optional()?
                {
                    let ps: Vec<String> =
                        from_str(&pj).with_context(|| format!("malformed parents_json on commit {expected_oid}"))?;
                    return Ok(Step { oid: expected_oid.into(), layer: l, parent: ps.into_iter().next(), tree_id: tid, author: au });
                }
                // Only follow a parent of the selected history. A caller-supplied start
                // must belong to this project, even when the shared pool contains its OID.
                let Some(layer) = parent_layer.filter(|l| is_git_layer(l)) else {
                    bail!("commit {expected_oid} is not in the local index");
                };
                let c = self.pool.get_git_commit(&parse_oid(expected_oid)?)?;
                Ok(Step {
                    oid: expected_oid.into(),
                    layer: layer.into(),
                    tree_id: c.tree.to_hex(),
                    parent: c.parents.first().map(GitOid::to_hex),
                    author: format!("{} <{}>", c.author_name, c.author_email),
                })
            };
            let mut current = next_step(oid, None)?;
            let layer = current.layer.clone();
            let mut tree_cache = HashMap::new();
            let mut last_blob = None;
            enum File {
                Same,
                Missing,
                Bytes(Vec<u8>),
            }
            let mut read = |commit: &Step| -> Result<File> {
                if !is_git_layer(&commit.layer) && commit.oid.len() != 40 {
                    last_blob = None;
                    return Ok(match self.read_private_file(&commit.layer, &commit.tree_id, &norm)? {
                        Some((bytes, _)) => File::Bytes(bytes),
                        None => File::Missing,
                    });
                }
                let entry = self.resolve_git_path_cached(&commit.tree_id, &norm, &mut tree_cache).context("tree unavailable")?;
                if let Some((_, 0o040000)) = entry {
                    bail!("path '{norm}' at commit {} is a directory", commit.oid);
                }
                let Some((blob, _)) = entry else {
                    return Ok(File::Missing);
                };
                if last_blob.replace(blob) == Some(blob) {
                    return Ok(File::Same);
                }
                let (kind, bytes) = self.pool.get_git_object(&blob).context("blob unavailable")?;
                if kind != Blob {
                    bail!("expected Git blob for '{norm}', got {kind:?}");
                }
                Ok(File::Bytes(bytes))
            };
            let File::Bytes(head) = read(&current)? else {
                bail!("path '{norm}' not found at commit {oid}");
            };
            let decode = |bytes| String::from_utf8(bytes).unwrap_or_else(|e| lossy(e.as_bytes()).into_owned());
            let mut text = decode(head);
            let lines: Vec<_> = text.lines().collect();
            let selected = match range {
                None => 0..lines.len(),
                Some((s, e)) if s == 0 || e == 0 => bail!("line range must be 1-based (got {s}..={e})"),
                Some((s, e)) if s > e => bail!("reversed line range {s}..={e}"),
                Some((s, e)) if e > lines.len() => {
                    bail!("line range {s}..={e} is out of bounds for '{norm}' ({} lines)", lines.len())
                }
                Some((s, e)) => s - 1..e,
            };
            let mut rows: Vec<_> = selected
                .clone()
                .map(|idx| BlameRow {
                    line: idx + 1,
                    text: lines[idx].to_owned(),
                    oid: String::new(),
                    author: String::new(),
                    unresolved: false,
                })
                .collect();
            let mut pending: Vec<_> = selected.enumerate().collect();
            let mut seen = HashSet::from([oid.to_owned()]);
            let mut truncated_reason = None;
            while !pending.is_empty() {
                check_deadline()?;
                let Some(parent_oid) = &current.parent else {
                    break;
                };
                if !seen.insert(parent_oid.clone()) {
                    truncated_reason = Some(format!("cycle detected at commit {parent_oid}"));
                    break;
                }
                let parent = match next_step(parent_oid, Some(&current.layer)) {
                    Ok(c) => c,
                    Err(e) => {
                        truncated_reason = Some(format!("parent commit {parent_oid}: {e:#}"));
                        break;
                    }
                };
                if parent.layer == current.layer && parent.tree_id == current.tree_id {
                    current = parent;
                    continue;
                }
                let bytes = match read(&parent) {
                    Ok(File::Missing) => break,
                    Ok(File::Same) => {
                        current = parent;
                        continue;
                    }
                    Ok(File::Bytes(bytes)) => bytes,
                    Err(e) => {
                        truncated_reason = Some(format!("parent commit {parent_oid} {e:#}"));
                        break;
                    }
                };
                if deadline.is_some()
                    && (bytes.len() > 2 * 1024 * 1024 || bytes.split(|&b| b == b'\n').take(32_770).count() > 32_769)
                {
                    bail!("history lookup exceeds text budget");
                }
                let parent_text = decode(bytes);
                let before: Vec<_> = parent_text.lines().collect();
                let after: Vec<_> = text.lines().collect();
                if before != after {
                    // Both pending positions and equal hunks are sorted. Walk the two together,
                    // without building a hash table for every unchanged line in the file.
                    let mut config = TextDiff::configure();
                    if let Some(end) = deadline {
                        config.deadline(end);
                    }
                    let diff = config.diff_slices(&before, &after);
                    check_deadline()?;
                    let mut equal = diff.ops().iter().filter(|op| op.tag() == DiffTag::Equal).peekable();
                    pending.retain_mut(|(slot, pos)| {
                        while equal.peek().is_some_and(|op| op.new_range().end <= *pos) {
                            equal.next();
                        }
                        if let Some(op) = equal.peek().filter(|op| op.new_range().start <= *pos) {
                            *pos = op.old_range().start + (*pos - op.new_range().start);
                            true
                        } else {
                            rows[*slot].oid = current.oid.clone();
                            rows[*slot].author = current.author.clone();
                            false
                        }
                    });
                }
                current = parent;
                text = parent_text;
            }
            // A root or a missing file in the parent proves authorship. Missing history does not.
            for (slot, _) in pending {
                let row = &mut rows[slot];
                row.unresolved = truncated_reason.is_some();
                row.oid = if row.unresolved { "unknown".into() } else { current.oid.clone() };
                row.author = if row.unresolved { "unknown".into() } else { current.author.clone() };
            }
            Ok(BlameAtRev { oid: oid.to_owned(), layer, path: norm, rows, truncated_reason })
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
        let active_head = lines.iter().find(|l| l.name == active_line).and_then(|l| l.layer_heads.get("main")).cloned();
        let (mut by_line, mut uncovered_lines, mut covered_heads) = (BTreeMap::new(), vec![], HashSet::new());

        self.db.read(|conn| {
            let mut query = LineQuery::new(self, conn, "refs/heads/main")?;
            for line in lines.iter().filter(|l| l.name != active_line) {
                let live = live_covered.and_then(|m| m.get(&line.name)).copied();
                if let Some(source) =
                    query.source(line, &layer, &norm, live, &mut WorkspaceProbe::default(), &mut uncovered_lines)
                {
                    by_line.insert(line.name.clone(), source);
                    if let Some(head) = line.layer_heads.get("main") {
                        covered_heads.insert(head.clone());
                    }
                }
            }
            // Also check open/queued changes touching `norm` (main layer) so already-closed or remote
            // queued work is still visible before editing.
            if layer == "main" {
                let mut stmt = query.conn.prepare(
                    "SELECT id, head_oid FROM changes WHERE status IN ('open', 'queued')
                     AND EXISTS (SELECT 1 FROM json_each(paths_json) WHERE value = ?1)",
                )?;
                for hit in stmt.query_map([&norm], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                    let (id, head) = hit?;
                    if active_head.as_ref() != Some(&head) && !covered_heads.contains(&head) {
                        by_line.insert(format!("change:{id}"), Queued);
                    }
                }
            }
            Ok(())
        })?;
        let matches = by_line.into_iter().map(|(line, source)| WhoElseEntry { line, source }).collect();
        Ok(WhoElseReport { path: norm, active_line: active_line.to_string(), matches, uncovered_lines, notes: vec![] })
    }

    /// Compute line summaries only for consumers that need committed path lists.
    pub fn line_summaries(&self) -> Result<Vec<LineRecord>> {
        let mut lines = self.list_lines()?;
        self.db.read(|conn| {
            let mut query = LineQuery::new(self, conn, "refs/heads/main")?;
            let mut paths = HashMap::new();
            for line in &mut lines {
                if line.mount_kind != "lazy"
                    && let Some(head) = line.layer_heads.get("main")
                {
                    if !paths.contains_key(head) {
                        paths.insert(head.clone(), query.unlanded(head)?);
                    }
                    line.unlanded_paths = paths[head].clone();
                }
            }
            Ok(())
        })?;
        Ok(lines)
    }

    pub(crate) fn fill_line_status(
        &self,
        st: &mut layr_api::StatusReport,
        all_overlaps: bool,
        live: impl Fn(&str) -> Option<HashSet<String>>,
    ) -> Result<()> {
        self.db.read(|conn| {
            let mut query = LineQuery::new(self, conn, "refs/heads/main")?;
            if let Some(head) = st.layer_heads.get("main") {
                st.head_has_conflicts = query
                    .conn
                    .query_row("SELECT has_conflicts FROM commits WHERE oid = ?1", [head], |r| r.get(0))
                    .optional()?
                    .unwrap_or(false);
                st.unlanded_paths = query.unlanded(head)?;
                if let Some(main) = query.main.clone()
                    && main != *head
                {
                    let (ahead, behind, top_oids) = query.graph.ahead_behind(query.conn, head, &main)?;
                    st.base_ahead = ahead;
                    st.base_behind = behind;
                    let mut msg_stmt = query.conn.prepare_cached("SELECT message_blob FROM commits WHERE oid = ?1")?;
                    for oid in top_oids {
                        let msg: Vec<u8> = msg_stmt.query_row([oid.as_ref()], |r| r.get(0)).optional()?.unwrap_or_default();
                        st.ahead_commits.push(layr_api::CompactCommit {
                            oid: crate::short_oid(&oid),
                            subject: lossy(&msg).lines().next().unwrap_or("").trim().to_owned(),
                        });
                    }
                }
            }
            if st.changes_by_layer.is_empty() {
                return Ok(());
            }
            let stale_before = crate::model::now_unix() - crate::model::STALE_OVERLAP_SECS;
            for line in self.list_lines_conn(conn)?.iter().filter(|l| l.name != st.line) {
                let dirty = if line.mount_kind == "fuse" { live(&line.name) } else { None };
                let root = Path::new(&line.path);
                let mut probe = WorkspaceProbe::default();
                let mut hits: Vec<(&str, WhoElseSource)> = vec![];
                for (layer, files) in &st.changes_by_layer {
                    for file in files {
                        let path = file.path.as_str();
                        // Check `path` and every non-empty ancestor directory so renamed directories match.
                        let live_hit = dirty.as_ref().map(|paths| {
                            std::iter::successors(Some(path), |p| p.rfind('/').map(|i| &p[..i])).any(|p| paths.contains(p))
                        });
                        if let Some(source) = query.source(line, layer, path, live_hit, &mut probe, &mut st.uncovered_lines) {
                            hits.push((path, source));
                        }
                    }
                }
                if hits.is_empty() {
                    continue;
                }
                let mut unrecorded = false;
                let mut activity = line.created_at.max(probe.latest_dirty_mtime);
                let is_stale = |p: &WorkspaceProbe, act| !all_overlaps && !p.uncertain_dirty && act < stale_before;
                if is_stale(&probe, activity) {
                    let mut ts_stmt = query.conn.prepare_cached("SELECT timestamp FROM commits WHERE oid = ?1")?;
                    for oid in line.layer_heads.values() {
                        if let Some(ts) = ts_stmt.query_row([oid], |r| r.get(0)).optional()? {
                            activity = activity.max(ts);
                        }
                    }
                }
                if is_stale(&probe, activity) {
                    // Check non-overlapping dirty files before declaring the whole sibling inactive >7d.
                    // A native line's own scans record them (`write_activity_at`), so this costs no sibling
                    // workspace walk. A line with no trusted record stays visible.
                    if let Some(live_paths) = &dirty {
                        if !live_paths.is_empty() {
                            probe.uncertain_dirty = true;
                        }
                    } else if line.mount_kind == "native" && root.is_dir() {
                        match line.write_activity {
                            WriteActivity::Untrusted => probe.uncertain_dirty = true,
                            WriteActivity::Recorded(at) => probe.latest_dirty_mtime = probe.latest_dirty_mtime.max(at),
                            WriteActivity::Unrecorded => (probe.uncertain_dirty, unrecorded) = (true, true),
                        }
                    }
                    activity = activity.max(probe.latest_dirty_mtime);
                }
                if is_stale(&probe, activity) {
                    st.stale_overlap_lines.push(line.name.clone());
                } else {
                    if unrecorded && activity < stale_before {
                        st.unrecorded_overlap_lines.push(line.name.clone());
                    }
                    for (path, source) in hits {
                        st.overlaps.entry(path.to_owned()).or_default().push(line.name.clone());
                        if source == Unlanded {
                            st.unlanded_overlaps.entry(path.to_owned()).or_default().push(line.name.clone());
                        }
                    }
                }
            }
            Ok(())
        })
    }

    /// Return repo-relative paths that differ between two commits (fast OID-only Git tree diff
    /// when both use Git objects; full map comparison for encrypted/private layers).
    pub fn changed_paths_between(&self, oid_a: &str, oid_b: &str) -> Result<Option<Vec<String>>> {
        if oid_a == oid_b {
            return Ok(Some(vec![]));
        }
        let (Some(ca), Some(cb)) = (self.get_commit(oid_a)?, self.get_commit(oid_b)?) else {
            return Ok(None);
        };
        if ca.layer == cb.layer && ca.tree_id == cb.tree_id {
            return Ok(Some(vec![]));
        }
        Ok(self.diff_commit_pair_changes(Some(&ca), &cb)?.map(|v| v.into_iter().map(|(_, p)| p).collect()))
    }

    /// Return `(kind, path)` changes introduced by `commit` relative to `base_oid` (or empty tree).
    pub fn commit_file_changes_from(
        &self,
        commit: &CommitRecord,
        base_oid: Option<&str>,
    ) -> Result<Option<Vec<(FileChangeKind, String)>>> {
        let base = match base_oid {
            Some(oid) => match self.get_commit(oid)? {
                Some(pc) => Some(pc),
                None => return Ok(None),
            },
            None => None,
        };
        self.diff_commit_pair_changes(base.as_ref(), commit)
    }

    /// Return repo-relative paths introduced by `commit` relative to its first parent.
    pub fn commit_changed_paths(&self, commit: &CommitRecord) -> Result<Option<Vec<String>>> {
        Ok(self
            .commit_file_changes_from(commit, commit.parents.first().map(String::as_str))?
            .map(|v| v.into_iter().map(|(_, p)| p).collect()))
    }

    fn diff_commit_pair_changes(
        &self,
        ca: Option<&CommitRecord>,
        cb: &CommitRecord,
    ) -> Result<Option<Vec<(FileChangeKind, String)>>> {
        let mut changed = vec![];
        let both_git = self.layer_uses_git_objects(&cb.layer) && ca.is_none_or(|c| self.layer_uses_git_objects(&c.layer));
        if both_git {
            let ta = match ca {
                Some(c) => match parse_oid(&c.tree_id) {
                    Ok(t) => Some(t),
                    Err(_) => return Ok(None),
                },
                None => None,
            };
            let Ok(tb) = parse_oid(&cb.tree_id) else {
                return Ok(None);
            };
            self.diff_git_tree_entries(b"", ta, Some(tb), &mut |path, a, b| {
                let kind = match (a, b) {
                    (None, Some(_)) => Added,
                    (Some(_), None) => Deleted,
                    _ => Modified,
                };
                changed.push((kind, String::from_utf8(path)?));
                Ok(())
            })?;
        } else {
            let fa = match ca {
                Some(c) => self.read_commit_files(c)?,
                None => BTreeMap::new(),
            };
            let fb = self.read_commit_files(cb)?;
            for (p, b) in &fb {
                match fa.get(p) {
                    None => changed.push((Added, p.clone())),
                    Some(a) if a.bytes != b.bytes || a.mode != b.mode || a.symlink != b.symlink => {
                        changed.push((Modified, p.clone()))
                    }
                    _ => {}
                }
            }
            for p in fa.keys() {
                if !fb.contains_key(p) {
                    changed.push((Deleted, p.clone()));
                }
            }
        }
        changed.sort_by(|a, b| a.1.cmp(&b.1));
        changed.dedup_by(|a, b| a.1 == b.1);
        Ok(Some(changed))
    }

    /// Compute committed main-layer paths ahead of `merge_base(target_ref, head_oid)`.
    pub fn unlanded_paths_against_ref(&self, target_ref: &str, head_oid: &str) -> Vec<String> {
        self.db.read(|conn| LineQuery::new(self, conn, target_ref)?.unlanded(head_oid)).unwrap_or_default()
    }

    pub fn committed_changed_paths(
        &self,
        prev_heads: &BTreeMap<String, String>,
        new_heads: &BTreeMap<String, String>,
        commits: &[CommitRecord],
    ) -> Vec<String> {
        let mut pairs: HashSet<_> = new_heads.iter().map(|(l, h)| (prev_heads.get(l), h)).collect();
        for c in commits {
            pairs.extend([(prev_heads.get(&c.layer), &c.oid), (c.parents.first(), &c.oid)]);
        }
        let mut out = vec![];
        for (prev, head) in pairs {
            if prev == Some(head) {
                continue;
            }
            let old = prev.and_then(|oid| self.get_commit(oid).ok().flatten());
            if let Ok(Some(commit)) = self.get_commit(head)
                && let Ok(Some(changes)) = self.diff_commit_pair_changes(old.as_ref(), &commit)
            {
                out.extend(changes.into_iter().map(|(_, p)| p));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Visit each changed leaf with both sides, including file/directory transitions.
    pub(crate) fn diff_git_tree_entries(
        &self,
        prefix: &[u8],
        tree_a: Option<GitOid>,
        tree_b: Option<GitOid>,
        visit: &mut impl FnMut(Vec<u8>, GitStep, GitStep) -> Result<()>,
    ) -> Result<()> {
        Self::diff_git_tree_entries_from_pool(&self.pool, prefix, tree_a, tree_b, visit)
    }

    pub(crate) fn diff_git_tree_entries_from_pool(
        pool: &ObjectPool,
        prefix: &[u8],
        tree_a: Option<GitOid>,
        tree_b: Option<GitOid>,
        visit: &mut impl FnMut(Vec<u8>, GitStep, GitStep) -> Result<()>,
    ) -> Result<()> {
        fn rec(
            pool: &ObjectPool,
            prefix: &[u8],
            tree_a: Option<GitOid>,
            tree_b: Option<GitOid>,
            visit: &mut impl FnMut(Vec<u8>, GitStep, GitStep) -> Result<()>,
        ) -> Result<()> {
            if tree_a == tree_b {
                return Ok(());
            }
            let mut entries = BTreeMap::new();
            for (side, tree) in [tree_a, tree_b].into_iter().enumerate() {
                let Some(oid) = tree else { continue };
                let (kind, raw) = pool.get_git_object(&oid)?;
                if kind != Tree {
                    bail!("expected Git tree object {oid}, got {kind:?}");
                }
                for entry in git_tree_entries_with(oid.algo(), &raw) {
                    let (name, oid, mode) = entry?;
                    entries.entry(name.to_vec()).or_insert([None, None])[side] = Some((oid, mode));
                }
            }
            for (name, [a, b]) in entries {
                if a == b {
                    continue;
                }
                let full = if prefix.is_empty() { name } else { [prefix, b"/", &name].concat() };
                match (a, b) {
                    (Some((old, 0o040000)), Some((new, 0o040000))) => rec(pool, &full, Some(old), Some(new), visit)?,
                    (Some((old, 0o040000)), new) => {
                        rec(pool, &full, Some(old), None, visit)?;
                        if new.is_some() {
                            visit(full, None, new)?;
                        }
                    }
                    (old, Some((new, 0o040000))) => {
                        if old.is_some() {
                            visit(full.clone(), old, None)?;
                        }
                        rec(pool, &full, None, Some(new), visit)?;
                    }
                    (old, new) => visit(full, old, new)?,
                }
            }
            Ok(())
        }
        let _pin = pool.pin_git_packs(false)?;
        rec(pool, prefix, tree_a, tree_b, visit)
    }
}

#[test]
fn bulk_status_reuses_one_index_per_git_directory() -> Result<()> {
    let home = std::env::temp_dir().join(format!("layr-paths-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "bulk")?;
    let root = Path::new(&repo.get_line("main")?.unwrap().path).join("src");
    std::fs::create_dir(&root)?;
    for i in 0..1024 {
        std::fs::write(root.join(i.to_string()), "x")?;
    }
    let head = &repo.commit("main", crate::CommitOptions { message: "bulk".into(), ..Default::default() })?[0].oid;
    repo.db.read(|conn| {
        let mut query = LineQuery::new(&repo, conn, "refs/heads/main")?;
        for i in 0..1024 {
            assert!(query.entry(head, &format!("src/{i}"))?.is_some());
        }
        assert_eq!(query.dirs.len(), 2);
        Ok(())
    })?;
    std::fs::remove_dir_all(home)?;
    Ok(())
}

#[test]
fn sibling_merge_bases_read_each_commit_once() -> Result<()> {
    let conn = rusqlite::Connection::open_in_memory()?;
    conn.execute_batch("CREATE TABLE commits(oid TEXT PRIMARY KEY, parents_json TEXT)")?;
    let add = |oid: &str, parents: &[&str]| -> Result<()> {
        conn.execute("INSERT INTO commits VALUES (?1,?2)", params![oid, to_string(parents)?])?;
        Ok(())
    };
    // A shortcut through the old root must not beat the newer common parent.
    add("root", &[])?;
    add("fork", &["root"])?;
    add("main", &["root", "fork"])?;
    let mut graph = CommitGraph::default();
    for i in 0..128 {
        let line = format!("line-{i}");
        add(&line, &["root", "fork"])?;
        assert_eq!(graph.merge_base(&conn, "main", &line)?.as_deref(), Some("fork"));
    }
    let reads = conn.prepare_cached(CommitGraph::PARENTS)?.get_status(rusqlite::StatementStatus::Run);
    assert_eq!(reads, 128 + 3);
    add("other", &["missing"])?;
    assert_eq!(graph.merge_base(&conn, "main", "other")?, None);
    Ok(())
}

#[test]
fn unlanded_returns_sorted_paths_and_rejects_non_utf8_tree_entries() -> Result<()> {
    let home = std::env::temp_dir().join(format!("layr-unlanded-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "demo")?;
    let main_dir = std::path::PathBuf::from(repo.get_line("main")?.unwrap().path);
    std::fs::write(main_dir.join("base.txt"), "base\n")?;
    let base = repo.commit("main", crate::CommitOptions { message: "base".into(), ..Default::default() })?[0].oid.clone();

    let feat = repo.line_new("feat", Some(&base), None)?;
    let feat_dir = std::path::PathBuf::from(&feat.path);
    std::fs::write(feat_dir.join("z.txt"), "z\n")?;
    std::fs::write(feat_dir.join("a.txt"), "a\n")?;
    std::fs::write(feat_dir.join("m.txt"), "m\n")?;
    let feat_head = repo.commit("feat", crate::CommitOptions { message: "feat".into(), ..Default::default() })?[0].oid.clone();
    std::fs::write(main_dir.join("a.txt"), "main-a\n")?;
    repo.commit("main", crate::CommitOptions { message: "main-div".into(), ..Default::default() })?;

    let unlanded = repo.db.read(|conn| LineQuery::new(&repo, conn, "refs/heads/main")?.unlanded(&feat_head))?;
    assert_eq!(unlanded, vec!["a.txt", "m.txt", "z.txt"], "unlanded must be deterministically sorted");

    // Non-UTF-8 raw Git tree entry must fail strictly instead of silently corrupting via lossy UTF-8.
    let blob = repo.pool.put_git_object(Blob, b"x")?;
    let mut raw_tree = b"100644 bad\xffname\0".to_vec();
    raw_tree.extend_from_slice(blob.as_bytes());
    let bad_tree = repo.pool.put_git_object(Tree, &raw_tree)?;
    let bad_oid = "1111111111111111111111111111111111111111";
    repo.db.write(|tx| {
        tx.execute(
            "INSERT INTO commits(oid, layer, change_id, parents_json, tree_id, author, message_blob, timestamp)
             VALUES (?1, 'main', 'chg-bad', ?2, ?3, 'test', X'', 1)",
            params![bad_oid, to_string(&[&base])?, bad_tree.to_hex()],
        )?;
        Ok(())
    })?;
    let err = repo.db.read(|conn| LineQuery::new(&repo, conn, "refs/heads/main")?.unlanded(bad_oid)).unwrap_err();
    assert!(err.to_string().contains("utf-8") || err.to_string().contains("UTF-8"), "expected UTF-8 error: {err:#}");

    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}
