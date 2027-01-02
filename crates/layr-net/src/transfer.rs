//! Object transfer, unified tree-delta walking, `LID1` negotiation, `LBP1` Kind-3 batching,
//! and pack-per-batch receive (`layr-net`, v2.2).

use crate::{
    negotiate::commit_ancestry,
    protocol::{MetaFetch, PeerClient, ProjectMetaSnapshot, WireCommitRecord, block_on_net},
    remote::{RemoteTransport, S3Store},
    util::run_blocking,
    wire::*,
};
use WireObject::*;
use anyhow::{Result, anyhow, bail};
use layr_objects::{EntryKind, GitObjKind, GitOid, LayerKey, ObjectId, ObjectPool, Tree, decode_git_tree_with};
use rayon::prelude::*;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs, mem,
    sync::Arc,
};
use tokio::{sync::Semaphore, task::JoinSet};

const HAS_JSON_BATCH: usize = 4096;
const BATCH_PUT_MAX_ITEMS: usize = 256;

pub(crate) fn parse_oid(hex: &str) -> Result<GitOid> {
    GitOid::from_hex(hex)
}
pub(crate) fn parse_obj(hex: &str) -> Result<ObjectId> {
    ObjectId::from_hex(hex)
}
const BATCH_PUT_MAX_BYTES: usize = 32 << 20;
const BATCH_PUT_SINGLE_ITEM_LIMIT: usize = 16 << 20;

pub(crate) fn sync_concurrency() -> usize {
    std::env::var("LAYR_SYNC_CONCURRENCY").ok().and_then(|s| s.parse().ok()).map_or(24, |n: usize| n.clamp(1, 128))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WireObject {
    Blob(ObjectId, bool),
    Git(GitOid),
}

impl WireObject {
    pub(crate) fn is_blob(self) -> bool {
        matches!(self, Self::Blob(..))
    }
    pub(crate) fn hex(self) -> String {
        match self {
            Self::Blob(id, _) => id.to_hex(),
            Self::Git(o) => o.to_hex(),
        }
    }
    pub(crate) fn s3_key(self) -> String {
        match self {
            Self::Blob(id, _) => format!("objects/blobs/{}/{}", id.bucket(), id.to_hex()),
            Self::Git(o) => format!("objects/git/{}/{}", o.bucket(), o.to_hex()),
        }
    }
    pub(crate) fn is_git(self) -> bool {
        matches!(self, Self::Git(..))
    }
    fn load(self, pool: &ObjectPool, git_raw: bool) -> Result<Option<(u8, Vec<u8>)>> {
        match self {
            Self::Blob(id, _) => pool.has_blob(&id).then(|| Ok((BATCH_KIND_BLOB, pool.get_blob_raw_frame(&id)?))).transpose(),
            Self::Git(o) if git_raw => pool.get_git_object(&o).map(|(k, b)| Some((BATCH_KIND_GIT_RAW, encode_git_raw(k, &b)))),
            Self::Git(o) => pool.get_git_raw(&o).map(|r| Some((BATCH_KIND_GIT, r))),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TransferCount {
    pub blobs: usize,
    pub git: usize,
    pub skipped: usize,
    pub missing: usize,
}
impl TransferCount {
    fn from_wire(ws: &[WireObject], skipped: usize) -> Self {
        let blobs = ws.iter().filter(|o| o.is_blob()).count();
        Self { blobs, git: ws.len() - blobs, skipped, missing: 0 }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ObjectBackend {
    Peer(Arc<PeerClient>),
    S3(Arc<S3Store>),
}
impl ObjectBackend {
    pub(crate) fn connect(t: &RemoteTransport, peer: layr_core::LocalPeerConfig, tok: Option<String>) -> Result<Self> {
        match t {
            RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
                Ok(Self::Peer(Arc::new(PeerClient::new(base_url.clone(), peer)?.with_bearer_token(tok))))
            }
            RemoteTransport::S3 { .. } => Ok(Self::S3(Arc::new(S3Store::from_transport(t, tok)?))),
            RemoteTransport::Git { .. } => bail!("git:// remotes do not support Layr object transport"),
        }
    }
    pub(crate) fn get_meta_if_changed(
        &self,
        project: &str,
        remote: &str,
        layers: Option<&[String]>,
        caches: bool,
        etag: Option<&str>,
        have: &[String],
    ) -> Result<MetaFetch> {
        match self {
            Self::Peer(c) => {
                let (c, p, l, e, h) =
                    (c.clone(), project.to_owned(), layers.map(<[String]>::to_vec), etag.map(str::to_owned), have.to_vec());
                block_on_net(async move { c.get_project_meta_with_have(&p, l.as_deref(), caches, e.as_deref(), &h).await })
            }
            Self::S3(s) => Ok(MetaFetch::Changed {
                snapshot: Box::new(
                    s.get_project_meta(project)?.ok_or_else(|| anyhow!("project '{project}' not found in '{remote}'"))?,
                ),
                etag: None,
            }),
        }
    }
    pub(crate) async fn get(&self, obj: WireObject) -> Result<Option<Vec<u8>>> {
        match (self, obj) {
            (Self::Peer(c), Blob(id, _)) => c.get_blob(&id).await,
            (Self::Peer(c), Git(o)) => c.get_git(&o).await,
            (Self::S3(s), _) => s.get_bytes_async(&obj.s3_key()).await,
        }
    }
}

pub(crate) async fn run_concurrent<T: Send + 'static, R: Send + 'static, F, Fut>(
    items: Vec<T>,
    conc: usize,
    f: F,
) -> Result<Vec<R>>
where
    F: Fn(T) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<R>> + Send + 'static,
{
    let (sem, f, mut set) = (Arc::new(Semaphore::new(conc)), Arc::new(f), JoinSet::new());
    for item in items {
        let (p, f) = (sem.clone().acquire_owned().await?, f.clone());
        set.spawn(async move {
            let _p = p;
            f(item).await
        });
    }
    let mut out = Vec::with_capacity(set.len());
    while let Some(res) = set.join_next().await {
        out.push(res??);
    }
    Ok(out)
}

pub(crate) fn check_has_objects(
    pool: &ObjectPool,
    gc: &crate::gc_coord::GcCoordinator,
    blobs: Vec<ObjectId>,
    git: Vec<GitOid>,
) -> Result<(Vec<ObjectId>, Vec<GitOid>, Vec<bool>, Vec<bool>)> {
    let bh: Vec<_> = blobs.par_iter().map(|id| pool.touch_blob_if_present(id)).collect();
    let miss_g = pool.missing_git_for_transfer(&git)?;
    let gh: Vec<_> = git.iter().map(|o| !miss_g.contains(o)).collect();
    let pb: Vec<_> = blobs.iter().zip(&bh).filter_map(|(&id, &h)| h.then_some(id)).collect();
    let pg: Vec<_> = git.iter().zip(&gh).filter_map(|(&o, &h)| h.then_some(o)).collect();
    gc.pin_objects(&pb, &pg);
    Ok((blobs, git, bh, gh))
}

pub(crate) fn store_batch_frames(pool: &ObjectPool, frames: Vec<BatchFrame>) -> Result<(Vec<ObjectId>, Vec<GitOid>)> {
    let (mut bs, mut gs, mut gr) = (vec![], vec![], vec![]);
    for (k, id, d) in &frames {
        match *k {
            BATCH_KIND_BLOB => {
                validate_raw_blob_frame(d)?;
                bs.push((parse_obj(id)?, d.as_slice()));
            }
            BATCH_KIND_GIT => gs.push((parse_oid(id)?, d.as_slice())),
            BATCH_KIND_GIT_RAW => {
                let (gk, b) = decode_git_raw(d)?;
                gr.push((parse_oid(id)?, gk, b));
            }
            _ => bail!("unknown LBP1 kind {k}"),
        }
    }
    bs.par_iter().try_for_each(|(o, d)| pool.put_blob_raw_frame(o, d, false))?;
    gs.par_iter().try_for_each(|(o, d)| pool.put_git_raw(o, d))?;
    if !gr.is_empty() {
        pool.put_git_objects_batch(&gr)?;
    }
    Ok((
        bs.into_iter().map(|(o, _)| o).collect(),
        gs.into_iter().map(|(o, _)| o).chain(gr.into_iter().map(|(o, ..)| o)).collect(),
    ))
}

pub(crate) fn read_batch_get_frames(pool: &ObjectPool, req_b: &[ObjectId], req_g: &[GitOid], lid1: bool) -> (Vec<u8>, bool) {
    let (mut items, mut has_raw) = (Vec::with_capacity(req_b.len() + req_g.len()), false);
    let mut fill = |loaded: Vec<(String, u8, Option<(u8, Vec<u8>)>)>, cap: usize, bytes: &mut usize| {
        for (h, mk, opt) in loaded {
            match opt {
                // Skip oversized single items so they fall back cleanly to single GET without capping smaller siblings.
                Some((_, ref d)) if d.len() > cap => {}
                Some((_, ref d)) if !items.is_empty() && *bytes + d.len() > cap => return true,
                Some((k, d)) => {
                    *bytes += d.len();
                    has_raw |= k == BATCH_KIND_GIT_RAW;
                    items.push((k, h, d));
                }
                None if lid1 => items.push((mk, h, vec![])),
                None => {}
            }
        }
        false
    };
    let (mut bb, mut gb, mut capped) = (0, 0, false);
    for ch in req_b.chunks(16) {
        if fill(
            ch.par_iter()
                .map(|&id| (id.to_hex(), BATCH_KIND_BLOB, pool.get_blob_raw_frame(&id).ok().map(|f| (BATCH_KIND_BLOB, f))))
                .collect(),
            MAX_BATCH_GET_BYTES,
            &mut bb,
        ) {
            capped = true;
            break;
        }
    }
    let gcap = if lid1 { MAX_BATCH_GET_GIT_RAW_BYTES } else { MAX_BATCH_GET_BYTES };
    for ch in if capped { &[][..] } else { req_g }.chunks(16) {
        let v = ch
            .par_iter()
            .map(|&o| {
                (
                    o.to_hex(),
                    BATCH_KIND_GIT_RAW,
                    if lid1 {
                        pool.get_git_object(&o).ok().map(|(k, b)| (BATCH_KIND_GIT_RAW, encode_git_raw(k, &b)))
                    } else {
                        pool.get_git_raw(&o).ok().map(|r| (BATCH_KIND_GIT, r))
                    },
                )
            })
            .collect();
        if fill(v, gcap, &mut gb) {
            break;
        }
    }
    (encode_batch_frames(&items), has_raw)
}

async fn fetch_batched<R, F, Fut>(
    backend: &ObjectBackend,
    mut rem: Vec<WireObject>,
    mut csz: usize,
    conc: usize,
    handle: F,
) -> Result<Vec<R>>
where
    R: Send + 'static,
    F: Fn(Vec<BatchFrame>) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<(R, HashSet<String>)>> + Send + 'static,
{
    let mut out = vec![];
    if let ObjectBackend::Peer(client) = backend {
        csz = csz.max(2);
        while rem.len() >= 2 {
            let (c, h, before) = (client.clone(), handle.clone(), rem.len());
            let (mut next, mut ok_all) = (vec![], true);
            for (res, left, ok) in
                run_concurrent(rem.chunks(csz).map(<[WireObject]>::to_vec).collect(), (conc / 4).clamp(4, 16), move |ch| {
                    let (c, h) = (c.clone(), h.clone());
                    async move {
                        let (mut bs, mut gs) = (vec![], vec![]);
                        for &w in &ch {
                            match w {
                                Blob(b, _) => bs.push(b),
                                Git(g) => gs.push(g),
                            }
                        }
                        let Some((frames, absent)) = c.batch_get(&bs, &gs).await? else { return Ok((None, ch, false)) };
                        let (r, got) = h(frames).await?;
                        Ok((
                            Some(r),
                            ch.into_iter()
                                .filter(|w| {
                                    let x = w.hex();
                                    !got.contains(&x) && !absent.contains(&x)
                                })
                                .collect(),
                            true,
                        ))
                    }
                })
                .await?
            {
                ok_all &= ok;
                if let Some(r) = res {
                    out.push(r);
                }
                next.extend(left);
            }
            // Size the next wave by what one reply actually carried; below 2 a batch is worse than single GETs.
            let per_reply = (before - next.len()) / before.div_ceil(csz);
            rem = next;
            if !ok_all || per_reply < 2 {
                break;
            }
            csz = per_reply.min(csz);
        }
    }
    if !rem.is_empty() {
        let (b, h) = (backend.clone(), handle);
        out.extend(
            run_concurrent(rem, conc, move |w| {
                let (b, h) = (b.clone(), h.clone());
                async move {
                    let Some(d) = b.get(w).await? else { return Ok(None) };
                    let kind = if w.is_blob() { BATCH_KIND_BLOB } else { BATCH_KIND_GIT };
                    Ok(Some(h(vec![(kind, w.hex(), d)]).await?.0))
                }
            })
            .await?
            .into_iter()
            .flatten(),
        );
    }
    Ok(out)
}

/// Download and validate raw blob frames from a peer using adaptive batching with single-GET fallback.
pub async fn fetch_peer_blob_frames(peer: Arc<PeerClient>, ids: Vec<ObjectId>) -> Result<HashMap<ObjectId, Vec<u8>>> {
    fetch_raw_blob_frames(&ObjectBackend::Peer(peer), ids, 16).await
}

pub(crate) async fn fetch_raw_blob_frames(
    backend: &ObjectBackend,
    ids: Vec<ObjectId>,
    conc: usize,
) -> Result<HashMap<ObjectId, Vec<u8>>> {
    let mut seen = HashSet::with_capacity(ids.len());
    let rem: Vec<_> = ids.into_iter().filter(|id| seen.insert(*id)).map(|id| Blob(id, false)).collect();
    let parts = fetch_batched(backend, rem, 512, conc, |frames| async move {
        let (mut got, mut set) = (Vec::with_capacity(frames.len()), HashSet::with_capacity(frames.len()));
        for (k, h, d) in frames {
            if k == BATCH_KIND_BLOB
                && let Ok(id) = parse_obj(&h)
            {
                set.insert(h);
                got.push((id, d));
            }
        }
        Ok((got, set))
    })
    .await?;
    let out: HashMap<_, _> = parts.into_iter().flatten().collect();
    out.values().try_for_each(|f| validate_raw_blob_frame(f))?;
    Ok(out)
}

fn is_git_commit(c: &WireCommitRecord, gl: &HashSet<String>) -> bool {
    gl.contains(&c.layer) || c.oid.len() == 40
}
fn git_backed_layers<'a>(ls: impl IntoIterator<Item = &'a layr_core::LayerRecord>) -> HashSet<String> {
    ls.into_iter()
        .filter(|l| l.visibility.is_git_backed())
        .map(|l| l.name.clone())
        .chain([layr_core::MAIN_LAYER.into()])
        .collect()
}
fn private_tree_blobs(pool: &ObjectPool, keys: &BTreeMap<String, Vec<LayerKey>>, layer: &str, tree: &ObjectId) -> Vec<ObjectId> {
    keys.get(layer)
        .into_iter()
        .flatten()
        .find_map(|k| pool.get_private_object(k, layer, "tree", tree).ok())
        .and_then(|raw| Tree::decode(&raw).ok())
        .map(|t| t.entries.values().filter_map(|e| e.object_id).collect())
        .unwrap_or_default()
}

fn diff_tree_entries(
    pool: &ObjectPool,
    tid: GitOid,
    bases: &[GitOid],
) -> Option<(Vec<(GitOid, Vec<GitOid>, String)>, Vec<(GitOid, String)>, usize)> {
    let (GitObjKind::Tree, raw) = pool.get_git_object(&tid).ok()? else { return None };
    let bmaps: Vec<HashMap<String, (bool, GitOid)>> = bases
        .iter()
        .filter_map(|bt| {
            let (GitObjKind::Tree, r) = pool.get_git_object(bt).ok()? else { return None };
            Some(decode_git_tree_with(bt.algo(), &r).ok()?.into_iter().map(|e| (e.name.clone(), (e.is_dir(), e.oid))).collect())
        })
        .collect();
    let (mut dirs, mut blobs, mut skipped) = (vec![], vec![], 0);
    for e in decode_git_tree_with(tid.algo(), &raw).unwrap_or_default() {
        if e.mode == 0o160000 {
            continue;
        }
        let d = e.is_dir();
        if bmaps.iter().any(|m| m.get(&e.name) == Some(&(d, e.oid))) {
            skipped += 1;
            continue;
        }
        if d {
            dirs.push((
                e.oid,
                bmaps.iter().filter_map(|m| m.get(&e.name).and_then(|&(isd, o)| isd.then_some(o))).collect(),
                e.name,
            ));
        } else {
            blobs.push((e.oid, e.name));
        }
    }
    Some((dirs, blobs, skipped))
}

fn diff_git_tree_local(
    pool: &ObjectPool,
    tree: GitOid,
    bases: &[GitOid],
    seen: &mut HashSet<GitOid>,
    out: &mut BTreeSet<GitOid>,
    skipped: &mut usize,
) {
    if bases.contains(&tree) {
        *skipped += 1;
        return;
    }
    if !seen.insert(tree) {
        return;
    }
    out.insert(tree);
    if let Some((dirs, blobs, sk)) = diff_tree_entries(pool, tree, bases) {
        *skipped += sk;
        for (o, _) in blobs {
            out.insert(o);
        }
        for (o, cb, _) in dirs {
            diff_git_tree_local(pool, o, &cb, seen, out, skipped);
        }
    }
}

fn expand_blob(pool: &ObjectPool, id: &ObjectId, priv_: bool, strict: bool, out: &mut BTreeMap<ObjectId, bool>) -> Result<()> {
    if strict {
        let (mut pending, mut seen) = (vec![*id], HashSet::from([*id]));
        while !pending.is_empty() {
            let missing: Vec<_> = pending.iter().copied().filter(|x| !pool.has_blob(x)).collect();
            if !missing.is_empty() {
                let _ = pool.ensure_blobs_private(&missing, priv_);
            }
            let mut next = vec![];
            for cur in pending {
                if let Ok(Some(chunks)) = pool.chunk_manifest_ids(&cur) {
                    next.extend(chunks.into_iter().filter(|c| seen.insert(*c)));
                }
            }
            pending = next;
        }
    } else if !pool.has_blob(id) {
        return Ok(());
    }
    let mut cl = HashSet::new();
    let res = pool.collect_blob_closure(id, &mut cl);
    if strict {
        res?;
    } else if res.is_err() {
        return Ok(());
    }
    for c in cl {
        *out.entry(c).or_default() |= priv_;
    }
    Ok(())
}

fn collect_cache_tree_closure(pool: &ObjectPool, id: &ObjectId, out: &mut BTreeMap<ObjectId, bool>, strict: bool) -> Result<()> {
    if out.contains_key(id) {
        return Ok(());
    }
    expand_blob(pool, id, false, strict, out)?;
    if let Ok(raw) = pool.get_blob(id)
        && let Ok(tree) = Tree::decode(&raw)
    {
        for e in tree.entries.values() {
            if let Some(s) = e.object_id {
                if e.kind == EntryKind::Dir {
                    collect_cache_tree_closure(pool, &s, out, strict)?;
                } else {
                    expand_blob(pool, &s, false, strict, out)?;
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn collect_push_objects(
    repo: &layr_core::Repo,
    snap: &ProjectMetaSnapshot,
    caches: bool,
    common: &[String],
    remote_refs: &HashSet<(&str, &str)>,
) -> Result<(BTreeMap<ObjectId, bool>, BTreeSet<GitOid>, Vec<WireCommitRecord>, usize)> {
    let (pool, mut blobs, mut git) = (&repo.pool, BTreeMap::new(), BTreeSet::new());
    let keys = repo.all_layer_keys().unwrap_or_default();
    let gl = git_backed_layers(snap.layers.iter().chain(&repo.list_layers().unwrap_or_default()));
    let c_roots: HashSet<_> = common.iter().map(String::as_str).collect();
    let c_anc = if c_roots.is_empty() { HashSet::new() } else { commit_ancestry(&snap.commits, &c_roots) };
    let mut skipped = c_anc.len() * 2;
    let trees: HashMap<_, _> = snap
        .commits
        .iter()
        .filter(|c| is_git_commit(c, &gl))
        .filter_map(|c| Some((c.oid.as_str(), parse_oid(&c.tree_id).ok()?)))
        .collect();
    let delta: Vec<_> = snap.commits.iter().filter(|c| !c_anc.contains(c.oid.as_str())).cloned().collect();
    // Visit commits parents-before-children so same-second commits deterministically hit parent
    // trees in `seen_t` instead of depending on random SHA-1 primary-key tie-breaking.
    let by_oid: HashMap<&str, usize> = delta.iter().enumerate().map(|(i, c)| (c.oid.as_str(), i)).collect();
    let (mut order, mut visited, mut stack) = (Vec::with_capacity(delta.len()), vec![false; delta.len()], Vec::new());
    for start in 0..delta.len() {
        if visited[start] {
            continue;
        }
        stack.push((start, false));
        while let Some((idx, done)) = stack.pop() {
            if done {
                order.push(idx);
                continue;
            }
            if visited[idx] {
                continue;
            }
            visited[idx] = true;
            stack.push((idx, true));
            for p in delta[idx].parents.iter().rev() {
                if let Some(&pi) = by_oid.get(p.as_str())
                    && !visited[pi]
                {
                    stack.push((pi, false));
                }
            }
        }
    }
    let (mut coids, mut seen_t) = (HashSet::new(), HashSet::new());
    for idx in order {
        let c = &delta[idx];
        if is_git_commit(c, &gl) {
            if let Ok(o) = parse_oid(&c.oid) {
                coids.insert(o);
                git.insert(o);
            }
            if let Ok(gt) = parse_oid(&c.tree_id) {
                let bases: Vec<_> = c
                    .parents
                    .iter()
                    .filter(|p| c_anc.contains(p.as_str()) || trees.get(p.as_str()).is_some_and(|t| seen_t.contains(t)))
                    .filter_map(|p| trees.get(p.as_str()).copied())
                    .collect();
                diff_git_tree_local(pool, gt, &bases, &mut seen_t, &mut git, &mut skipped);
            }
        } else {
            if let Ok(o) = parse_obj(&c.oid) {
                expand_blob(pool, &o, true, true, &mut blobs)?;
            }
            if let Ok(t) = parse_obj(&c.tree_id) {
                expand_blob(pool, &t, true, true, &mut blobs)?;
                for id in private_tree_blobs(pool, &keys, &c.layer, &t) {
                    expand_blob(pool, &id, true, true, &mut blobs)?;
                }
            }
        }
    }
    for r in &snap.refs {
        if gl.contains(&r.layer) && remote_refs.contains(&(r.layer.as_str(), r.target_oid.as_str())) {
            skipped += 1;
            continue;
        }
        if gl.contains(&r.layer)
            && !c_anc.contains(r.target_oid.as_str())
            && let Ok(go) = parse_oid(&r.target_oid)
            && !coids.contains(&go)
        {
            let (tags, tgt, kind) =
                pool.peel_git_tag_chain(&go, false, false)?.ok_or_else(|| anyhow!("missing Git {go} for {}", r.name))?;
            git.extend(tags);
            if c_anc.contains(tgt.to_hex().as_str()) {
                continue;
            }
            match kind {
                GitObjKind::Tree => diff_git_tree_local(pool, tgt, &[], &mut seen_t, &mut git, &mut skipped),
                GitObjKind::Commit => {
                    git.insert(tgt);
                    let parsed = layr_objects::decode_git_commit(&pool.get_git_object(&tgt)?.1)?;
                    let bases: Vec<_> = parsed
                        .parents
                        .iter()
                        .filter_map(|p| {
                            let h = p.to_hex();
                            (c_anc.contains(h.as_str()) || trees.get(h.as_str()).is_some_and(|t| seen_t.contains(t)))
                                .then(|| trees.get(h.as_str()).copied())
                                .flatten()
                        })
                        .collect();
                    diff_git_tree_local(pool, parsed.tree, &bases, &mut seen_t, &mut git, &mut skipped);
                }
                GitObjKind::Blob => {
                    git.insert(tgt);
                }
                GitObjKind::Tag => {}
            }
        }
    }
    let mut pubs: Vec<&String> = snap.attachments.iter().flat_map(|a| &a.blobs).collect();
    if caches {
        for ce in &snap.cache_entries {
            collect_cache_tree_closure(pool, &ce.tree_id, &mut blobs, false)?;
        }
        pubs.extend(snap.action_cache.iter().map(|ac| &ac.object_id));
    }
    for id in pubs.into_iter().filter_map(|h| parse_obj(h).ok()) {
        expand_blob(pool, &id, false, false, &mut blobs)?;
    }
    Ok((blobs, git, delta, skipped))
}

fn wire_list(b: BTreeMap<ObjectId, bool>, g: BTreeSet<GitOid>) -> Vec<WireObject> {
    b.into_iter().map(|(id, p)| Blob(id, p)).chain(g.into_iter().map(Git)).collect()
}

async fn load_single(obj: WireObject, pool: ObjectPool) -> Result<Option<(u8, Vec<u8>)>> {
    run_blocking("load_obj", move || obj.load(&pool, false)).await
}

pub(crate) async fn push_objects_s3(
    pool: ObjectPool,
    store: Arc<S3Store>,
    b: BTreeMap<ObjectId, bool>,
    g: BTreeSet<GitOid>,
) -> Result<TransferCount> {
    let res: Vec<_> = run_concurrent(wire_list(b, g), sync_concurrency(), move |obj| {
        let (s, p) = (store.clone(), pool.clone());
        async move {
            let key = obj.s3_key();
            if s.has_key_async(&key).await? {
                return Ok(Some((obj, false)));
            }
            let Some((_, f)) = load_single(obj, p).await? else { return Ok(None) };
            s.put_bytes_async(&key, f).await?;
            Ok(Some((obj, true)))
        }
    })
    .await?
    .into_iter()
    .flatten()
    .collect();
    let up: Vec<_> = res.iter().filter(|(_, u)| *u).map(|(o, _)| *o).collect();
    Ok(TransferCount::from_wire(&up, res.len() - up.len()))
}

async fn missing_on_peer(c: &PeerClient, b: &BTreeMap<ObjectId, bool>, g: &BTreeSet<GitOid>) -> Result<(Vec<WireObject>, usize)> {
    let (bs, gs, step): (Vec<_>, Vec<_>, _) =
        (b.keys().copied().collect(), g.iter().copied().collect(), if c.is_v22() { MAX_HAS_IDS / 2 } else { HAS_JSON_BATCH });
    let (mut mb, mut mg, mut held) = (BTreeMap::new(), BTreeSet::new(), 0);
    for s in (0..bs.len().max(gs.len())).step_by(step) {
        let (rb, rg, h) = c
            .has_objects_missing(&bs[s.min(bs.len())..(s + step).min(bs.len())], &gs[s.min(gs.len())..(s + step).min(gs.len())])
            .await?;
        held += h;
        for id in rb {
            if let Some(&p) = b.get(&id) {
                mb.insert(id, p);
            }
        }
        for o in rg {
            if g.contains(&o) {
                mg.insert(o);
            }
        }
    }
    Ok((wire_list(mb, mg), held))
}

async fn load_put_wave(
    pool: ObjectPool,
    wave: Vec<WireObject>,
    git_raw: bool,
) -> Result<Vec<(WireObject, Option<(u8, Vec<u8>)>)>> {
    run_blocking("load_put_wave", move || {
        wave.par_iter()
            .filter_map(|&obj| {
                obj.load(&pool, git_raw)
                    .map(|opt| opt.map(|(k, f)| (obj, (f.len() <= BATCH_PUT_SINGLE_ITEM_LIMIT).then_some((k, f)))))
                    .transpose()
            })
            .collect()
    })
    .await
}

async fn flush_put_batch(
    c: &PeerClient,
    sup: &mut Option<bool>,
    objs: &mut Vec<WireObject>,
    frames: &mut Vec<BatchFrame>,
    pushed: &mut Vec<WireObject>,
    singles: &mut Vec<WireObject>,
) -> Result<()> {
    if objs.is_empty() {
        return Ok(());
    }
    let (batch_objs, batch_frames) = (mem::take(objs), mem::take(frames));
    let ok = *sup != Some(false) && c.batch_put(&batch_frames).await?;
    *sup = Some(ok);
    if ok {
        pushed.extend(batch_objs);
    } else {
        singles.extend(batch_objs);
    }
    Ok(())
}

async fn push_chunk(
    c: Arc<PeerClient>,
    p: ObjectPool,
    ch: Vec<WireObject>,
    git_raw: bool,
) -> Result<(Option<bool>, Vec<WireObject>, Vec<WireObject>)> {
    let (mut sup, mut pushed, mut singles) = (None, vec![], vec![]);
    let (mut objs, mut frames, mut bytes) = (vec![], vec![], 0usize);
    // Stream 16-item waves and flush every batch as soon as it fills so RAM stays <= ~BATCH_PUT_MAX_BYTES.
    for wave in ch.chunks(16) {
        if sup == Some(false) {
            singles.extend_from_slice(wave);
            continue;
        }
        for (obj, item) in load_put_wave(p.clone(), wave.to_vec(), git_raw).await? {
            let Some((k, f)) = item else {
                singles.push(obj);
                continue;
            };
            let sz = 70 + f.len();
            if !objs.is_empty() && (objs.len() >= BATCH_PUT_MAX_ITEMS || bytes + sz > BATCH_PUT_MAX_BYTES) {
                flush_put_batch(&c, &mut sup, &mut objs, &mut frames, &mut pushed, &mut singles).await?;
                bytes = 0;
            }
            bytes += sz;
            objs.push(obj);
            frames.push((k, obj.hex(), f));
        }
    }
    flush_put_batch(&c, &mut sup, &mut objs, &mut frames, &mut pushed, &mut singles).await?;
    Ok((sup, pushed, singles))
}

pub(crate) async fn push_objects_peer(
    pool: ObjectPool,
    c: Arc<PeerClient>,
    b: BTreeMap<ObjectId, bool>,
    g: BTreeSet<GitOid>,
    skip_small: bool,
) -> Result<TransferCount> {
    let (conc, n) = (sync_concurrency(), b.len() + g.len());
    let skip = skip_small
        && n > 0
        && n <= 64
        && b.keys()
            .map(|id| {
                fs::metadata(pool.blob_path(id))
                    .ok()
                    .map(|m| m.len())
                    .or_else(|| pool.get_blob_raw_frame(id).ok().map(|f| f.len() as u64))
                    .unwrap_or(u64::MAX)
            })
            .chain(g.iter().map(|o| {
                fs::metadata(pool.git_path(o)).ok().map(|m| m.len()).or_else(|| pool.git_object_size(o).ok()).unwrap_or(u64::MAX)
            }))
            .fold(0u64, u64::saturating_add)
            <= 1 << 20;
    let (missing, held) = if skip { (wire_list(b, g), 0) } else { missing_on_peer(&c, &b, &g).await? };
    let (mut singles, batchable): (Vec<_>, Vec<_>) = missing.into_iter().partition(|o| matches!(o, Blob(_, true)));
    let (git_raw, mut pushed) = (c.is_v22(), vec![]);
    // Partition Kind-1 pre-compressed blobs from Kind-3 raw Git objects so Kind-1 blobs are
    // never double-compressed inside a zstd-compressed Kind-3 batch.
    let (batch_blobs, batch_git): (Vec<_>, Vec<_>) = batchable.into_iter().partition(|o| !o.is_git());
    let mut chunk_groups = vec![];
    for group in [batch_blobs, batch_git] {
        if group.len() < 2 {
            singles.extend(group);
        } else {
            chunk_groups.extend(group.chunks(BATCH_PUT_MAX_ITEMS).map(<[WireObject]>::to_vec));
        }
    }
    if !chunk_groups.is_empty() {
        let mut chunks = chunk_groups.into_iter();
        let (mut done, mut sup) = (vec![], None);
        while sup.is_none()
            && let Some(ch) = chunks.next()
        {
            let p = push_chunk(c.clone(), pool.clone(), ch, git_raw).await?;
            sup = p.0;
            done.push(p);
        }
        if sup == Some(true) {
            let (cc, pp) = (c.clone(), pool.clone());
            done.extend(
                run_concurrent(chunks.collect(), (conc / 4).clamp(4, 16), move |ch| {
                    push_chunk(cc.clone(), pp.clone(), ch, git_raw)
                })
                .await?,
            );
        } else {
            singles.extend(chunks.flatten());
        }
        for (_, ps, sg) in done {
            pushed.extend(ps);
            singles.extend(sg);
        }
    }
    pushed.extend(
        run_concurrent(singles, conc, move |obj| {
            let (c, p) = (c.clone(), pool.clone());
            async move {
                let Some((_, f)) = load_single(obj, p).await? else { return Ok(None) };
                match obj {
                    Blob(id, pr) => c.put_blob(&id, &f, pr).await?,
                    Git(o) => c.put_git(&o, &f).await?,
                }
                Ok(Some(obj))
            }
        })
        .await?
        .into_iter()
        .flatten(),
    );
    Ok(TransferCount::from_wire(&pushed, held))
}

pub fn push_tree_closure_to_peer(
    pool: &ObjectPool,
    client: Arc<PeerClient>,
    tree_id: ObjectId,
    rt: Option<&tokio::runtime::Handle>,
) -> Result<usize> {
    let mut blobs = BTreeMap::new();
    collect_cache_tree_closure(pool, &tree_id, &mut blobs, true)?;
    let pool = pool.clone();
    let fut = async move { push_objects_peer(pool, client, blobs, BTreeSet::new(), false).await.map(|c| c.blobs) };
    match rt {
        Some(h) => h.block_on(fut),
        None => block_on_net(fut),
    }
}

struct ObjectPull {
    pool: ObjectPool,
    backend: ObjectBackend,
    conc: usize,
    seen_blobs: HashSet<ObjectId>,
    count: TransferCount,
}

impl ObjectPull {
    async fn ensure_git(&mut self, oids: Vec<GitOid>) -> Result<Vec<GitOid>> {
        let p = self.pool.clone();
        let (miss, mut pres): (Vec<_>, Vec<_>) = run_blocking("check git", move || {
            p.missing_git_for_transfer(&oids).map(|m| oids.into_iter().partition(|o| m.contains(o)))
        })
        .await?;
        self.count.skipped += pres.len();
        let want = miss.len();
        let p = self.pool.clone();
        let parts = fetch_batched(
            &self.backend,
            miss.into_iter().map(Git).collect(),
            MAX_BATCH_GET_IDS.min(1024),
            self.conc,
            move |frames| {
                let p = p.clone();
                async move {
                    let g = run_blocking("store git batch", move || store_batch_frames(&p, frames).map(|(_, g)| g)).await?;
                    Ok((g.clone(), g.iter().map(GitOid::to_hex).collect()))
                }
            },
        )
        .await?;
        let got: Vec<_> = parts.into_iter().flatten().collect();
        self.count.git += got.len();
        self.count.missing += want.saturating_sub(got.len());
        pres.extend(got);
        Ok(pres)
    }

    async fn pull_blobs(&mut self, roots: Vec<(ObjectId, bool)>) -> Result<()> {
        let mut wave: Vec<_> = roots.into_iter().filter(|(id, _)| self.seen_blobs.insert(*id)).collect();
        while !wave.is_empty() {
            let (mut ready, miss): (Vec<_>, Vec<_>) = wave.drain(..).partition(|(id, _)| self.pool.touch_blob_if_present(id));
            self.count.skipped += ready.len();
            if !miss.is_empty() {
                let want = miss.len();
                let pmap = Arc::new(miss.iter().copied().collect::<HashMap<_, _>>());
                let p = self.pool.clone();
                let parts = fetch_batched(
                    &self.backend,
                    miss.into_iter().map(|(id, pr)| Blob(id, pr)).collect(),
                    512,
                    self.conc,
                    move |frames| {
                        let (p, pm) = (p.clone(), pmap.clone());
                        async move {
                            run_blocking("store pulled blobs", move || {
                                let mut parsed = Vec::with_capacity(frames.len());
                                for (k, h, d) in frames {
                                    if k == BATCH_KIND_BLOB
                                        && let Ok(id) = parse_obj(&h)
                                    {
                                        validate_raw_blob_frame(&d)?;
                                        parsed.push((id, h, pm.get(&id).copied().unwrap_or(false), d));
                                    }
                                }
                                parsed.par_iter().try_for_each(|(id, _, pr, d)| p.put_blob_raw_frame(id, d, *pr))?;
                                let got = parsed.iter().map(|(_, h, ..)| h.clone()).collect();
                                Ok((parsed.into_iter().map(|(id, _, pr, _)| (id, pr)).collect::<Vec<_>>(), got))
                            })
                            .await
                        }
                    },
                )
                .await?;
                let stored: Vec<_> = parts.into_iter().flatten().collect();
                self.count.blobs += stored.len();
                self.count.missing += want.saturating_sub(stored.len());
                ready.extend(stored);
            }
            for (id, pr) in ready {
                for c in self.pool.chunk_manifest_ids(&id)?.into_iter().flatten() {
                    if self.seen_blobs.insert(c) {
                        wave.push((c, pr));
                    }
                }
            }
        }
        Ok(())
    }

    async fn pull_git(
        &mut self,
        cs: &[&WireCommitRecord],
        extra: Vec<GitOid>,
        mut req: HashSet<GitOid>,
        ptrees: &HashMap<String, GitOid>,
    ) -> Result<()> {
        let (mut seen_r, mut twave) = (HashSet::new(), vec![]);
        let mut tags: Vec<_> =
            cs.iter().filter_map(|c| parse_oid(&c.oid).ok()).chain(extra).filter(|o| seen_r.insert(*o)).collect();
        while !tags.is_empty() {
            for o in self.ensure_git(mem::take(&mut tags)).await? {
                match self.pool.get_git_object(&o) {
                    Ok((GitObjKind::Tag, r)) => {
                        let (t, _) = layr_objects::decode_git_tag(&r)?;
                        req.insert(t);
                        if seen_r.insert(t) {
                            tags.push(t);
                        }
                    }
                    Ok((GitObjKind::Tree, _)) => twave.push((o, vec![], String::new(), usize::MAX)),
                    Err(e) if req.contains(&o) => return Err(e),
                    _ => {}
                }
            }
        }
        let mut seen_t = HashSet::new();
        for (i, c) in cs.iter().enumerate() {
            if let Ok(gt) = parse_oid(&c.tree_id) {
                let bases: Vec<_> = c.parents.iter().filter_map(|p| ptrees.get(p).copied()).collect();
                if !bases.contains(&gt) && seen_t.insert(gt) {
                    twave.push((gt, bases, String::new(), i));
                }
            }
        }
        let mut blobs = HashMap::new();
        while !twave.is_empty() {
            self.ensure_git(twave.iter().map(|(o, ..)| *o).collect()).await?;
            for (tid, bases, pfx, hi) in mem::take(&mut twave) {
                let Some((dirs, bs, _)) = diff_tree_entries(&self.pool, tid, &bases) else {
                    if req.contains(&tid) {
                        bail!("missing required Git tree {tid}");
                    }
                    continue;
                };
                let join = |n: &str| if pfx.is_empty() { n.to_owned() } else { format!("{pfx}/{n}") };
                for (o, cb, n) in dirs {
                    if seen_t.insert(o) {
                        twave.push((o, cb, join(&n), hi));
                    }
                }
                for (o, n) in bs {
                    blobs.entry(o).or_insert((join(&n), hi));
                }
            }
        }
        if !blobs.is_empty() {
            let mut sorted: Vec<_> = blobs.into_iter().collect();
            sorted.sort_by(|(_, (pa, ha)), (_, (pb, hb))| {
                (pa.rsplit('/').next().unwrap_or(pa), pa, ha).cmp(&(pb.rsplit('/').next().unwrap_or(pb), pb, hb))
            });
            self.ensure_git(sorted.into_iter().map(|(o, _)| o).collect()).await?;
        }
        if let Some(lost) = req.iter().find(|o| !self.pool.has_git(o)) {
            bail!("remote did not provide required Git object {lost}");
        }
        Ok(())
    }
}

pub(crate) fn pull_missing_objects_parallel(
    repo: &layr_core::Repo,
    snap: &ProjectMetaSnapshot,
    eager: bool,
    backend: ObjectBackend,
    hydrated: bool,
    newly_unlocked_layers: &HashSet<String>,
) -> Result<TransferCount> {
    let keys = repo.all_layer_keys().unwrap_or_default();
    let unlocked_local_commits: Vec<(String, String, String)> = if newly_unlocked_layers.is_empty() {
        vec![]
    } else {
        repo.db
            .read(|c| {
                Ok(c.prepare("SELECT oid, layer, tree_id FROM commits WHERE length(oid) = 64")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, layer, _)| newly_unlocked_layers.contains(layer))
            .collect()
    };
    let ptrees: HashMap<_, _> = if hydrated {
        repo.db
            .read(|c| {
                Ok(c.prepare(
                    "SELECT c.oid, c.tree_id FROM commits c
                     LEFT JOIN layers l ON l.name = c.layer
                     WHERE c.layer = 'main' OR l.visibility IN ('public', 'git') OR length(c.oid) = 40",
                )?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(String, String)>>>()?
                .into_iter()
                .filter_map(|(o, t)| Some((o, parse_oid(&t).ok()?)))
                .collect())
            })
            .unwrap_or_default()
    } else {
        HashMap::new()
    };
    let (snap, mut pull) = (
        snap.clone(),
        ObjectPull {
            pool: repo.pool.clone(),
            backend,
            conc: sync_concurrency(),
            seen_blobs: HashSet::new(),
            count: TransferCount::default(),
        },
    );
    block_on_net(async move {
        let gl = git_backed_layers(&snap.layers);
        let (git_cs, priv_cs): (Vec<_>, Vec<_>) = snap.commits.iter().partition(|c| is_git_commit(c, &gl));
        let cset: HashSet<_> = git_cs.iter().filter_map(|c| parse_oid(&c.oid).ok()).collect();
        let (mut extra, mut req) = (vec![], HashSet::new());
        for r in snap.refs.iter().filter(|r| gl.contains(&r.layer)) {
            if let Ok(go) = parse_oid(&r.target_oid)
                && !cset.contains(&go)
                && !(hydrated && ptrees.contains_key(&r.target_oid))
            {
                extra.push(go);
                req.insert(go);
            }
        }
        pull.pull_git(&git_cs, extra, req, &ptrees).await?;
        pull.pull_blobs(
            priv_cs
                .iter()
                .flat_map(|c| [&c.oid, &c.tree_id])
                .chain(unlocked_local_commits.iter().flat_map(|(o, _, t)| [o, t]))
                .filter_map(|h| parse_obj(h).ok())
                .map(|id| (id, true))
                .collect(),
        )
        .await?;
        pull.pull_blobs(
            priv_cs
                .iter()
                .map(|c| (c.layer.as_str(), c.tree_id.as_str()))
                .chain(unlocked_local_commits.iter().map(|(_, l, t)| (l.as_str(), t.as_str())))
                .filter_map(|(l, t)| Some((l, parse_obj(t).ok()?)))
                .flat_map(|(l, t)| private_tree_blobs(&pull.pool, &keys, l, &t))
                .map(|id| (id, true))
                .collect(),
        )
        .await?;
        let pub_id = |h: &String| parse_obj(h).ok().map(|id| (id, false));
        pull.pull_blobs(snap.attachments.iter().flat_map(|a| &a.blobs).filter_map(pub_id).collect()).await?;
        if eager {
            let (mut seen, mut fblobs) = (HashSet::new(), vec![]);
            let mut tw: Vec<_> =
                snap.cache_entries.iter().map(|ce| (ce.tree_id, false)).filter(|(t, _)| seen.insert(*t)).collect();
            while !tw.is_empty() {
                pull.pull_blobs(tw.clone()).await?;
                for (tid, _) in mem::take(&mut tw) {
                    if let Ok(r) = pull.pool.get_blob(&tid)
                        && let Ok(t) = Tree::decode(&r)
                    {
                        for e in t.entries.values() {
                            if let Some(s) = e.object_id {
                                if e.kind != EntryKind::Dir {
                                    fblobs.push((s, false));
                                } else if seen.insert(s) {
                                    tw.push((s, false));
                                }
                            }
                        }
                    }
                }
            }
            fblobs.extend(snap.action_cache.iter().filter_map(|ac| pub_id(&ac.object_id)));
            pull.pull_blobs(fblobs).await?;
        }
        Ok(pull.count)
    })
}

#[cfg(test)]
mod transfer_tests {
    use super::*;
    use crate::remote::mock_peer;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn scratch_pool(tag: &str) -> (PathBuf, ObjectPool) {
        let dir = std::env::temp_dir().join(format!("layr-transfer-{tag}-{}", rand::random::<u64>()));
        let pool = ObjectPool::open(&dir).unwrap();
        (dir, pool)
    }
    fn absent(n: u16) -> ObjectId {
        let mut id = [0u8; 32];
        id[30..].copy_from_slice(&n.to_be_bytes());
        ObjectId(id)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_oversized_blob_is_kept_as_an_id_and_does_not_probe_the_peer() {
        let (dir, pool) = scratch_pool("oversized");
        let mut payload = vec![0u8; BATCH_PUT_SINGLE_ITEM_LIMIT + 1];
        blake3::Hasher::new().finalize_xof().fill(&mut payload);
        let big = pool.put_raw_chunk(&payload).unwrap();
        let small = pool.put_blob(b"small").unwrap();
        let w = |id| WireObject::Blob(id, false);
        let loaded = load_put_wave(pool.clone(), vec![w(absent(1)), w(big), w(small)], false).await.unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].0, w(big));
        assert!(loaded[0].1.is_none());
        assert_eq!(loaded[1].0, w(small));
        assert!(loaded[1].1.is_some());
        let peer = mock_peer(|req, _| panic!("unexpected {req}"));
        let push = push_chunk(peer, pool, vec![w(absent(1)), w(big)], false).await.unwrap();
        assert_eq!(push, (None, vec![], vec![w(big)]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_chunk_without_batches_does_not_hide_that_the_peer_lacks_batch_put() {
        let (dir, pool) = scratch_pool("legacy");
        let held: Vec<ObjectId> = (0..600).map(|n| pool.put_blob(format!("blob-{n}").as_bytes()).unwrap()).collect();
        let blobs: BTreeMap<ObjectId, bool> =
            (0..BATCH_PUT_MAX_ITEMS as u16).map(absent).chain(held).map(|id| (id, false)).collect();
        let (bp, puts) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (b, p) = (bp.clone(), puts.clone());
        let peer = mock_peer(move |req, body| match req {
            "POST /v2/objects/has" => {
                let asked: serde_json::Value = serde_json::from_slice(body).unwrap();
                (
                    200,
                    serde_json::json!({ "have_blobs": [], "missing_blobs": asked["blobs"], "have_git": [], "missing_git": [] })
                        .to_string()
                        .into_bytes(),
                )
            }
            "POST /v2/objects/batch-put" => {
                b.fetch_add(1, Ordering::Relaxed);
                (404, Vec::new())
            }
            _ => {
                p.fetch_add(1, Ordering::Relaxed);
                (200, b"{}".to_vec())
            }
        });
        let count = push_objects_peer(pool, peer, blobs, BTreeSet::new(), false).await.unwrap();
        assert_eq!((count.blobs, puts.load(Ordering::Relaxed), bp.load(Ordering::Relaxed)), (600, 600, 1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ids_that_a_peer_repeats_across_pages_are_uploaded_once() {
        let blobs: BTreeMap<ObjectId, bool> = (0..HAS_JSON_BATCH as u16 + 4).map(|n| (absent(n), n == 0)).collect();
        let git = BTreeSet::from([GitOid::Sha1([7; 20])]);
        let mut echoed: Vec<String> = blobs.keys().map(ObjectId::to_hex).collect();
        echoed.extend([absent(1).to_hex().to_uppercase(), ObjectId([9; 32]).to_hex()]);
        let oid = GitOid::Sha1([7; 20]).to_hex();
        let reply = serde_json::json!({ "have_blobs": [], "missing_blobs": echoed, "have_git": [], "missing_git": [oid, oid] })
            .to_string();
        let peer = mock_peer(move |_, _| (200, reply.clone().into_bytes()));
        let (missing, _) = missing_on_peer(&peer, &blobs, &git).await.unwrap();
        assert_eq!(missing, wire_list(blobs, git));
    }
}
