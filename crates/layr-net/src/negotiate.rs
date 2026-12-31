//! Incremental metadata negotiation (`have`/`common`), canonical ETags, and sidecar sync cursors.

use crate::protocol::{ProjectMetaSnapshot, ProjectPushRequest, WireCommitRecord};
use anyhow::Result;
use layr_core::Repo;
use layr_objects::{GitOid, ObjectId};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;

/// Strong ETag of a `/meta` reply body.
pub fn meta_etag(body: &[u8]) -> String {
    format!("\"m-{}\"", &blake3::hash(body).to_hex()[..32])
}

pub(crate) fn if_none_match(headers: &http::HeaderMap, etag: &str) -> bool {
    headers
        .get_all(http::header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.split(',').any(|tag| tag.trim() == etag))
}

pub(crate) fn csv_param<'a>(q: &'a BTreeMap<String, String>, k: &str) -> impl Iterator<Item = &'a str> {
    q.get(k).into_iter().flat_map(|s| s.split(',').map(str::trim).filter(|x| !x.is_empty()))
}

/// Filter outgoing push commits to those transitively reachable from published roots (excluding
/// abandoned/amended/undone local commits while keeping `GET /meta` complete). Encrypted layers
/// stay rooted solely at same-layer refs (plus explicit `extra_roots` for remote runs);
/// non-encrypted layers also root at peeled tags, changes, and pushed cache entries.
pub(crate) fn prune_unreachable_push_commits(repo: &Repo, snap: &mut ProjectMetaSnapshot, extra_roots: &[String]) {
    let enc: HashSet<&str> = snap.layers.iter().filter(|l| l.visibility.is_encrypted()).map(|l| l.name.as_str()).collect();
    let mut roots: HashMap<&str, HashSet<String>> = HashMap::new();
    for r in &snap.refs {
        let layer_roots = roots.entry(r.layer.as_str()).or_default();
        layer_roots.insert(r.target_oid.clone());
        if !enc.contains(r.layer.as_str())
            && let Ok(go) = GitOid::from_hex(&r.target_oid)
            && let Ok(Some((_, tgt, layr_objects::GitObjKind::Commit))) = repo.pool.peel_git_tag_chain(&go, false, false)
        {
            layer_roots.insert(tgt.to_hex());
        }
    }
    let commit_layer: HashMap<&str, &str> = snap.commits.iter().map(|c| (c.oid.as_str(), c.layer.as_str())).collect();
    for oid in extra_roots {
        let layer = commit_layer.get(oid.as_str()).copied().unwrap_or(layr_core::MAIN_LAYER);
        roots.entry(layer).or_default().insert(oid.clone());
    }
    let main_roots = roots.entry(layr_core::MAIN_LAYER).or_default();
    for ch in &snap.changes {
        main_roots.extend(
            [Some(&ch.head_oid), ch.source_head_oid.as_ref(), ch.expected_target_oid.as_ref()].into_iter().flatten().cloned(),
        );
    }
    main_roots.extend(snap.cache_entries.iter().map(|ce| ce.commit_oid.clone()));
    let mut keep = HashSet::new();
    for (layer, layer_roots) in &roots {
        let map: HashMap<_, _> =
            snap.commits.iter().filter(|c| c.layer == *layer).map(|c| (c.oid.as_str(), c.parents.as_slice())).collect();
        keep.extend(
            walk_ancestry(&map, layer_roots.iter().map(String::as_str)).into_iter().map(|o| ((*layer).to_owned(), o.to_owned())),
        );
    }
    snap.commits.retain(|c| keep.contains(&(c.layer.clone(), c.oid.clone())));
}

pub const MAX_HAVE_OIDS: usize = 96;
pub const CURSOR_FULL_SYNC_SECS: i64 = 24 * 3600;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SyncCursor {
    pub etag: Option<String>,
    pub state_hash: String,
    pub full_at: i64,
    #[serde(default)]
    pub fetch_only: bool,
    #[serde(default)]
    pub synced_refs: std::collections::BTreeMap<String, String>,
}

pub fn ref_key(layer: &str, name: &str) -> String {
    format!("{layer}\0{name}")
}

fn cursor_path(repo: &Repo, remote: &str, url: &str) -> PathBuf {
    let tag = blake3::hash(format!("{remote}\0{url}").as_bytes()).to_hex();
    repo.project_dir.join("sync_cursors").join(format!("{}.json", &tag[..16]))
}

pub fn load_cursor(repo: &Repo, remote: &str, url: &str) -> Option<SyncCursor> {
    serde_json::from_slice(&std::fs::read(cursor_path(repo, remote, url)).ok()?).ok()
}

pub fn save_cursor(repo: &Repo, remote: &str, url: &str, cursor: &SyncCursor) {
    if let Ok(b) = serde_json::to_vec(cursor) {
        let _ = layr_objects::fsutil::write_file_atomic(&cursor_path(repo, remote, url), &b, "cursor", None, false);
    }
}

pub fn clear_cursor(repo: &Repo, remote: &str, url: &str) {
    let _ = std::fs::remove_file(cursor_path(repo, remote, url));
}

pub fn is_lazy_repo(repo: &Repo) -> bool {
    repo.db
        .read(|c| Ok(c.query_row("SELECT mount_kind = 'lazy' FROM lines WHERE name = 'main'", [], |r| r.get(0)).optional()?))
        .ok()
        .flatten()
        .unwrap_or(false)
}

/// Cryptographic digest of all local sync-scope state (`None` for lazy repos so they never skip full sync).
pub fn cursor_state_hash(repo: &Repo, url: &str, allowed: &BTreeSet<String>, caches_mode: &str) -> Result<Option<String>> {
    if is_lazy_repo(repo) {
        return Ok(None);
    }
    let mut h = blake3::Hasher::new();
    let mut feed = |sep: u8, s: &str| {
        h.update(s.as_bytes());
        h.update(&[sep]);
    };
    feed(0, url);
    feed(0, caches_mode);
    for l in allowed {
        feed(1, l);
    }
    let mut keys: Vec<_> =
        repo.layer_keys().unwrap_or_default().into_iter().map(|(l, k)| format!("{l}:{}", k.key_id())).collect();
    keys.sort();
    for k in &keys {
        feed(2, k);
    }
    let mut refs = repo.list_refs(None, None)?;
    refs.sort_by(|a, b| (&a.layer, &a.name).cmp(&(&b.layer, &b.name)));
    for r in &refs {
        feed(3, &r.layer);
        feed(3, &r.name);
        feed(3, &r.target_oid);
    }
    if caches_mode != "never" {
        let mut caches: Vec<[String; 6]> = repo.db.read(|c| {
            Ok(c.prepare("SELECT commit_oid, cache_name, os, arch, toolchain, tree_id FROM cache_entries")?
                .query_map([], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?]))?
                .collect::<rusqlite::Result<_>>()?)
        })?;
        caches.sort();
        for row in &caches {
            if caches_mode == "eager" && ObjectId::from_hex(&row[5]).is_ok_and(|id| !repo.pool.has_blob(&id)) {
                return Ok(None);
            }
            for s in row {
                feed(4, s);
            }
        }
    }
    Ok(Some(h.finalize().to_hex()[..32].into()))
}

pub fn canonical_meta_bytes(snap: &ProjectMetaSnapshot) -> Result<Vec<u8>> {
    let mut norm = snap.clone();
    norm.common.clear();
    norm.cache_entries.iter_mut().for_each(|ce| ce.last_used_at = 0);
    fn key(c: &crate::protocol::CacheEntryRecord) -> (&str, &str, &str, &str, &str, &ObjectId, i64) {
        (&c.commit_oid, &c.cache_name, &c.os, &c.arch, &c.toolchain, &c.tree_id, c.created_at)
    }
    norm.cache_entries.sort_by(|a, b| key(a).cmp(&key(b)));
    Ok(serde_json::to_vec(&norm)?)
}

pub fn canonical_meta_etag(snap: &ProjectMetaSnapshot) -> Result<String> {
    Ok(meta_etag(&canonical_meta_bytes(snap)?))
}

fn load_commit_graph(repo: &Repo) -> Result<(Vec<(String, String, Vec<String>, i64)>, Vec<(String, String)>)> {
    repo.db.read(|c| {
        let cs = c
            .prepare("SELECT oid, layer, parents_json, timestamp FROM commits")?
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(), r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let rs = c
            .prepare("SELECT name, target_oid FROM refs")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok((cs, rs))
    })
}

pub fn build_have_oids(repo: &Repo, allowed: &BTreeSet<String>) -> Result<Vec<String>> {
    if is_lazy_repo(repo) {
        return Ok(Vec::new());
    }
    let unlocked = repo.layer_keys().unwrap_or_default();
    let locked_layers: HashSet<String> = repo
        .list_layers()
        .unwrap_or_default()
        .into_iter()
        .filter(|l| l.visibility.is_encrypted() && !unlocked.contains_key(&l.name))
        .map(|l| l.name)
        .collect();
    let (all, (commits, refs)) = (allowed.contains("*"), load_commit_graph(repo)?);
    let mut by_oid = HashMap::with_capacity(commits.len());
    for (oid, layer, parents, ts) in &commits {
        if (all || allowed.contains(layer)) && !locked_layers.contains(layer) {
            by_oid.insert(oid.as_str(), (parents.first().map(String::as_str), *ts));
        }
    }
    let mut heads: Vec<_> = refs
        .iter()
        .filter_map(|(name, oid)| {
            let &(_, ts) = by_oid.get(oid.as_str())?;
            let prio = u8::from(name != "refs/heads/main") + u8::from(name.starts_with("refs/remotes/"));
            Some((prio, std::cmp::Reverse(ts), oid.as_str()))
        })
        .collect();
    heads.sort_unstable();
    let (mut out, mut seen) = (Vec::with_capacity(MAX_HAVE_OIDS), HashSet::with_capacity(MAX_HAVE_OIDS));
    for &(_, _, head) in &heads {
        if out.len() < MAX_HAVE_OIDS && seen.insert(head) {
            out.push(head.into());
        }
    }
    for &(_, _, head) in &heads {
        let (mut cur, mut depth, mut next) = (by_oid.get(head).and_then(|&(p, _)| p), 1usize, 1usize);
        while let Some(oid) = cur.filter(|o| by_oid.contains_key(o))
            && out.len() < MAX_HAVE_OIDS
        {
            if depth == next {
                if !seen.insert(oid) {
                    break;
                }
                out.push(oid.into());
                next *= 2;
            }
            cur = by_oid.get(oid).and_then(|&(p, _)| p);
            depth += 1;
        }
    }
    Ok(out)
}

fn walk_ancestry<'a>(map: &HashMap<&'a str, &'a [String]>, roots: impl IntoIterator<Item = &'a str>) -> HashSet<&'a str> {
    let (mut vis, mut q) = (HashSet::new(), roots.into_iter().filter(|r| map.contains_key(r)).collect::<VecDeque<_>>());
    while let Some(o) = q.pop_front() {
        if vis.insert(o)
            && let Some(ps) = map.get(o)
        {
            for p in *ps {
                if let Some((&k, _)) = map.get_key_value(p.as_str()) {
                    q.push_back(k);
                }
            }
        }
    }
    vis
}

pub fn commit_ancestry<'a>(commits: &'a [WireCommitRecord], roots: &HashSet<&str>) -> HashSet<&'a str> {
    let map: HashMap<_, _> = commits.iter().map(|c| (c.oid.as_str(), c.parents.as_slice())).collect();
    walk_ancestry(&map, map.keys().copied().filter(|k| roots.contains(k)))
}

pub fn filter_snapshot_for_have(repo: &Repo, snap: &mut ProjectMetaSnapshot, have: &[String]) {
    if have.is_empty() || is_lazy_repo(repo) {
        return;
    }
    let map: HashMap<_, _> = snap.commits.iter().map(|c| (c.oid.as_str(), c.parents.as_slice())).collect();
    let reach = walk_ancestry(&map, snap.refs.iter().map(|r| r.target_oid.as_str()));
    let mut seen = HashSet::new();
    let com: Vec<&str> = have.iter().map(String::as_str).filter(|o| reach.contains(o) && seen.insert(*o)).collect();
    if com.is_empty() {
        return;
    }
    let omit: HashSet<String> = walk_ancestry(&map, com.iter().copied()).into_iter().map(str::to_owned).collect();
    snap.common = com.into_iter().map(str::to_owned).collect();
    snap.commits.retain(|c| !omit.contains(&c.oid));
}

pub fn check_push_parents_reachable(repo: &Repo, req: &ProjectPushRequest) -> Result<(), String> {
    let req_oids: HashSet<_> = req.commits.iter().map(|c| c.oid.as_str()).collect();
    let checks: Vec<(&str, bool)> = req
        .commits
        .iter()
        .flat_map(|c| &c.parents)
        .map(|p| (p.as_str(), true))
        .chain(req.refs.iter().map(|r| (r.target_oid.as_str(), !r.name.starts_with("refs/tags/"))))
        .filter(|(o, _)| !req_oids.contains(o))
        .collect();
    if checks.is_empty() {
        return Ok(());
    }
    let (cs, rs) = load_commit_graph(repo).map_err(|e| e.to_string())?;
    let map: HashMap<_, _> = cs.iter().map(|(o, _, p, _)| (o.as_str(), p.as_slice())).collect();
    let reach = walk_ancestry(&map, rs.iter().map(|(_, o)| o.as_str()));
    let has_obj = |o: &str| {
        if o.len() == 40 {
            GitOid::from_hex(o).is_ok_and(|g| repo.pool.has_git(&g))
        } else {
            GitOid::from_hex(o).is_ok_and(|g| repo.pool.has_git(&g))
                || ObjectId::from_hex(o).is_ok_and(|b| repo.pool.has_blob(&b))
        }
    };
    for (o, need_reach) in checks {
        if (need_reach && !reach.contains(o)) || !has_obj(o) {
            return Err(format!("delta push parent commit '{o}' is not reachable on server"));
        }
    }
    Ok(())
}
