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

/// Filter encrypted commits in an outgoing push snapshot to those transitively reachable from
/// same-layer refs, excluding abandoned/amended rows while keeping `GET /meta` responses complete.
pub(crate) fn prune_unreachable_encrypted_commits(snap: &mut ProjectMetaSnapshot) {
    let enc: HashSet<String> = snap.layers.iter().filter(|l| l.visibility.is_encrypted()).map(|l| l.name.clone()).collect();
    if enc.is_empty() {
        return;
    }
    let mut keep = HashSet::new();
    for lay in &enc {
        let cs: Vec<_> = snap.commits.iter().filter(|c| &c.layer == lay).cloned().collect();
        let rs: HashSet<_> = snap.refs.iter().filter(|r| &r.layer == lay).map(|r| r.target_oid.as_str()).collect();
        keep.extend(commit_ancestry(&cs, &rs).into_iter().map(|o| (lay.clone(), o.to_string())));
    }
    snap.commits.retain(|c| !enc.contains(&c.layer) || keep.contains(&(c.layer.clone(), c.oid.clone())));
}

pub const MAX_HAVE_OIDS: usize = 96;
pub const CURSOR_FULL_SYNC_SECS: i64 = 24 * 3600;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SyncCursor {
    pub etag: Option<String>,
    pub state_hash: String,
    pub full_at: i64,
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
    if !caches_mode.starts_with("never:") {
        let mut caches: Vec<(String, String, String, String, String, String)> = repo.db.read(|c| {
            Ok(c.prepare("SELECT commit_oid, cache_name, os, arch, toolchain, tree_id FROM cache_entries")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
                .collect::<rusqlite::Result<_>>()?)
        })?;
        caches.sort();
        let eager = caches_mode.starts_with("eager:");
        for (co, cn, os, ar, tc, tid) in &caches {
            if eager && ObjectId::from_hex(tid).is_ok_and(|id| !repo.pool.has_blob(&id)) {
                return Ok(None);
            }
            for s in [co, cn, os, ar, tc, tid] {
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
    norm.cache_entries.sort_by(|a, b| {
        (&a.commit_oid, &a.cache_name, &a.os, &a.arch, &a.toolchain, &a.tree_id, a.created_at).cmp(&(
            &b.commit_oid,
            &b.cache_name,
            &b.os,
            &b.arch,
            &b.toolchain,
            &b.tree_id,
            b.created_at,
        ))
    });
    Ok(serde_json::to_vec(&norm)?)
}

pub fn canonical_meta_etag(snap: &ProjectMetaSnapshot) -> Result<String> {
    Ok(meta_etag(&canonical_meta_bytes(snap)?))
}

fn load_commit_graph(repo: &Repo) -> Result<(Vec<(String, String, Vec<String>, i64)>, Vec<String>)> {
    repo.db.read(|c| {
        let cs = c
            .prepare("SELECT oid, layer, parents_json, timestamp FROM commits")?
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(), r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let rs = c.prepare("SELECT target_oid FROM refs")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok((cs, rs))
    })
}

pub fn build_have_oids(repo: &Repo, allowed: &BTreeSet<String>) -> Result<Vec<String>> {
    let (all, (commits, refs)) = (allowed.contains("*"), load_commit_graph(repo)?);
    let mut by_oid = HashMap::with_capacity(commits.len());
    for (o, l, ps, ts) in &commits {
        if all || allowed.contains(l) {
            by_oid.insert(o.as_str(), (ps.first().map(String::as_str), *ts));
        }
    }
    let mut heads: Vec<_> = refs.iter().filter_map(|o| by_oid.get(o.as_str()).map(|&(_, ts)| (o.as_str(), ts))).collect();
    heads.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let (mut out, mut seen) = (Vec::with_capacity(MAX_HAVE_OIDS), HashSet::with_capacity(MAX_HAVE_OIDS));
    for (head, _) in heads {
        let (mut cur, mut d, mut next) = (Some(head), 0usize, 0usize);
        while let Some(o) = cur
            && out.len() < MAX_HAVE_OIDS
        {
            if d == next {
                if seen.insert(o) {
                    out.push(o.into());
                } else if d > 0 {
                    break;
                }
                next = (next * 2).max(1);
            }
            cur = by_oid.get(o).and_then(|&(p, _)| p);
            d += 1;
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
    let ext_parents: Vec<&str> =
        req.commits.iter().flat_map(|c| &c.parents).map(String::as_str).filter(|p| !req_oids.contains(p)).collect();
    let ext_refs: Vec<(&str, bool)> = req
        .refs
        .iter()
        .filter(|r| !req_oids.contains(r.target_oid.as_str()))
        .map(|r| (r.target_oid.as_str(), r.name.starts_with("refs/tags/")))
        .collect();
    if ext_parents.is_empty() && ext_refs.is_empty() {
        return Ok(());
    }
    let (cs, rs) = load_commit_graph(repo).map_err(|e| e.to_string())?;
    let map: HashMap<_, _> = cs.iter().map(|(o, _, p, _)| (o.as_str(), p.as_slice())).collect();
    let reach = walk_ancestry(&map, rs.iter().map(String::as_str));
    let has_obj = |o: &str| {
        if o.len() == 40 {
            GitOid::from_hex(o).is_ok_and(|g| repo.pool.has_git(&g))
        } else {
            ObjectId::from_hex(o).is_ok_and(|b| repo.pool.has_blob(&b))
        }
    };
    for p in ext_parents {
        if !reach.contains(p) || !has_obj(p) {
            return Err(format!("delta push parent commit '{p}' is not reachable on server"));
        }
    }
    for (t, is_tag) in ext_refs {
        if (!reach.contains(t) && !is_tag) || !has_obj(t) {
            return Err(format!("delta push parent commit '{t}' is not reachable on server"));
        }
    }
    Ok(())
}
