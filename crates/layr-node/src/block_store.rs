//! Lazy-paging chunked block device + writable 64 KiB block-level CoW backend.
//!
//! Reads resolve through a 3-tier hierarchy:
//!   1. In-memory bounded LRU chunk cache (sub-microsecond hit, shared across pods)
//!   2. Local node NVMe `ObjectPool` (`/mnt/k8s-disks/0/layr/objects`, shared across pods)
//!   3. Remote `PeerClient::batch_get` (with 4-chunk sequential prefetch + single-flight dedup)
//!      with automatic S3 fallback.
//!
//! For writable `PGDATA` disks, `CowBlockDevice` overlays a per-pod sparse NVMe block file
//! at 64 KiB granularity — eliminating 500 MB `overlayfs` file copy-up on Postgres table writes.

use crate::erofs::{erofs_file_chunk_ranges, BlockImageManifest};
use anyhow::{anyhow, bail, Context, Result};
use layr_core::GlobalConfig;
use layr_net::{PeerClient, RemoteTransport, S3Store};
use layr_objects::{decode_and_verify_blob_frame, DecodedBlobFrame, ObjectId, ObjectPool};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Semaphore};

/// Abstract block device trait served by the NBD server.
pub trait BlockBackend: Send + Sync {
    fn total_bytes(&self) -> u64;
    fn read_only(&self) -> bool;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
    fn write_at(&self, _offset: u64, _data: &[u8]) -> Result<()> {
        bail!("block device is read-only")
    }
    fn flush(&self) -> Result<()> {
        Ok(())
    }
    /// Optional Tokio runtime handle so NBD can dispatch concurrent reads without starving `rayon`.
    fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchTier {
    Peer,
    S3,
}

#[derive(Clone)]
pub enum RemoteChunkFetcher {
    None,
    Peer(Arc<PeerClient>),
    S3(Arc<S3Store>),
    PeerWithS3 {
        peer: Arc<PeerClient>,
        s3: Arc<S3Store>,
    },
}

pub(crate) fn peer_client_from_cfg(
    cfg: &GlobalConfig, peer_url: &str, timeout: Option<std::time::Duration>,
) -> Result<Option<Arc<PeerClient>>> {
    let (RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url }) =
        RemoteTransport::parse(peer_url)?
    else {
        return Ok(None);
    };
    let tok = cfg.remotes.values().find(|r| r.url == peer_url).and_then(|r| r.auth_token.clone())
        .or_else(|| std::env::var("LAYR_AUTH_TOKEN").ok().filter(|s| !s.is_empty()));
    let c = match timeout {
        Some(t) => PeerClient::new_with_timeout(base_url, cfg.peer.clone(), t)?,
        None => PeerClient::new(base_url, cfg.peer.clone())?,
    };
    Ok(Some(Arc::new(c.with_bearer_token(tok))))
}

pub(crate) fn peer_client_from_url(home: &Path, peer_url: &str) -> Result<Option<Arc<PeerClient>>> {
    peer_client_from_cfg(&GlobalConfig::load_or_init(home)?, peer_url, None)
}

pub(crate) fn push_tree_closure_to_peer(
    pool: &ObjectPool,
    client: Arc<PeerClient>,
    tree_id: ObjectId,
    rt_handle: Option<&tokio::runtime::Handle>,
) -> Result<usize> {
    let mut all_ids = std::collections::HashSet::from([tree_id]);
    let tree = layr_objects::Tree::decode(&pool.get_blob(&tree_id)?)?;
    for te in tree.entries.values() {
        if let Some(oid) = te.object_id {
            pool.collect_blob_closure(&oid, &mut all_ids)?;
        }
    }
    let id_list: Vec<ObjectId> = all_ids.into_iter().collect();
    let pool = pool.clone();
    let fut = async move {
        let mut missing = Vec::new();
        for page in id_list.chunks(4096) {
            match client.has_objects(page, &[]).await {
                Ok(resp) => {
                    let have: std::collections::HashSet<&str> = resp.have_blobs.iter().map(String::as_str).collect();
                    missing.extend(page.iter().filter(|oid| !have.contains(oid.to_hex().as_str())).copied());
                }
                Err(_) => missing.extend_from_slice(page),
            }
        }
        if missing.is_empty() { return Ok::<usize, anyhow::Error>(0); }
        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        let mut set = tokio::task::JoinSet::new();
        for batch in missing.chunks(64).map(|c| c.to_vec()) {
            let (permit, c, p) = (sem.clone().acquire_owned().await?, client.clone(), pool.clone());
            set.spawn(async move {
                let _permit = permit;
                let items: Vec<_> = batch.iter()
                    .map(|oid| Ok::<_, anyhow::Error>((layr_net::protocol::BATCH_KIND_BLOB, oid.to_hex(), p.get_blob_raw_frame(oid)?)))
                    .collect::<Result<_>>()?;
                if !c.batch_put(&items).await? {
                    for (oid, (_, _, frame)) in batch.iter().zip(&items) {
                        c.put_blob(oid, frame, false).await?;
                    }
                }
                Ok::<usize, anyhow::Error>(items.len())
            });
        }
        let mut total = 0usize;
        while let Some(res) = set.join_next().await { total += res??; }
        Ok(total)
    };
    match rt_handle {
        Some(h) => h.block_on(fut),
        None => tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(fut),
    }
}

impl RemoteChunkFetcher {
    pub fn from_urls(home: &Path, peer_url: Option<&str>, s3_url: Option<&str>) -> Result<Self> {
        let peer = peer_url.map(|u| peer_client_from_url(home, u)).transpose()?.flatten();
        let s3 = match s3_url {
            Some(u) => match RemoteTransport::parse(u)? {
                t @ RemoteTransport::S3 { .. } => Some(Arc::new(S3Store::from_transport(&t, None)?)),
                _ => None,
            },
            None => None,
        };
        Ok(match (peer, s3) {
            (Some(p), Some(s)) => Self::PeerWithS3 { peer: p, s3: s },
            (Some(p), None) => Self::Peer(p),
            (None, Some(s)) => Self::S3(s),
            (None, None) => Self::None,
        })
    }

    pub fn peer_client(&self) -> Option<Arc<PeerClient>> {
        match self {
            Self::Peer(peer) | Self::PeerWithS3 { peer, .. } => Some(peer.clone()),
            Self::None | Self::S3(_) => None,
        }
    }

    pub async fn fetch_batch_with_tier_async(
        &self,
        ids: &[ObjectId],
    ) -> Result<HashMap<ObjectId, (Vec<u8>, FetchTier)>> {
        if ids.is_empty() { return Ok(HashMap::new()); }
        let hexes: Vec<String> = ids.iter().map(ObjectId::to_hex).collect();
        let tag = |m: HashMap<ObjectId, Vec<u8>>, t: FetchTier| -> HashMap<_, _> {
            m.into_iter().map(|(id, f)| (id, (f, t))).collect()
        };
        match self {
            Self::None => Ok(HashMap::new()),
            Self::Peer(peer) => Ok(tag(fetch_peer_frames_async(peer, &hexes).await?, FetchTier::Peer)),
            Self::S3(s3) => Ok(tag(fetch_s3_frames_async(s3, ids).await?, FetchTier::S3)),
            Self::PeerWithS3 { peer, s3 } => {
                let mut got = tag(fetch_peer_frames_async(peer, &hexes).await.unwrap_or_default(), FetchTier::Peer);
                let missing: Vec<ObjectId> = ids.iter().copied().filter(|id| !got.contains_key(id)).collect();
                if !missing.is_empty() && let Ok(extra) = fetch_s3_frames_async(s3, &missing).await {
                    got.extend(extra.into_iter().map(|(id, f)| (id, (f, FetchTier::S3))));
                }
                Ok(got)
            }
        }
    }

    pub fn fetch_batch_with_tier(
        &self, rt: &tokio::runtime::Handle, ids: &[ObjectId],
    ) -> Result<HashMap<ObjectId, (Vec<u8>, FetchTier)>> {
        if ids.is_empty() { return Ok(HashMap::new()); }
        rt.block_on(self.fetch_batch_with_tier_async(ids))
    }
}

async fn fetch_peer_frames_async(
    peer: &Arc<PeerClient>,
    hexes: &[String],
) -> Result<HashMap<ObjectId, Vec<u8>>> {
    let mut out = HashMap::new();
    if let Some(batch) = peer.batch_get(hexes, &[]).await? {
        for (kind, id_hex, frame) in batch {
            if kind == layr_net::protocol::BATCH_KIND_BLOB && let Ok(oid) = ObjectId::from_hex(&id_hex) {
                out.insert(oid, frame);
            }
        }
    }
    Ok(out)
}

async fn fetch_s3_frames_async(
    s3: &Arc<S3Store>,
    ids: &[ObjectId],
) -> Result<HashMap<ObjectId, Vec<u8>>> {
    let mut out = HashMap::new();
    for &id in ids {
        if let Ok(Some(frame)) = s3.get_blob_async(&id).await {
            out.insert(id, frame);
        }
    }
    Ok(out)
}

/// Strictly byte-bounded FIFO/LRU chunk cache shared across all mounted trees in a
/// `layr-node-daemon` instance so multi-tree nodes never multiply RAM usage by `ro_trees`.
pub struct ChunkLru {
    cap_bytes: usize,
    total_bytes: usize,
    map: HashMap<ObjectId, Arc<Vec<u8>>>,
    order: VecDeque<ObjectId>,
}

impl ChunkLru {
    pub fn with_max_bytes(cap_bytes: usize) -> Self {
        let cap_bytes = cap_bytes.max(4 * 1024 * 1024);
        let est_chunks = (cap_bytes / (256 * 1024)).clamp(16, 4096);
        Self {
            cap_bytes,
            total_bytes: 0,
            map: HashMap::with_capacity(est_chunks),
            order: VecDeque::with_capacity(est_chunks),
        }
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        self.map.contains_key(id)
    }

    fn get(&self, id: &ObjectId) -> Option<Arc<Vec<u8>>> {
        self.map.get(id).cloned()
    }

    fn insert(&mut self, id: ObjectId, data: Arc<Vec<u8>>) {
        if self.map.contains_key(&id) {
            return;
        }
        let added = data.len();
        while self.total_bytes.saturating_add(added) > self.cap_bytes && !self.map.is_empty() {
            if let Some(evicted) = self.order.pop_front() {
                if let Some(removed) = self.map.remove(&evicted) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.len());
                }
            } else {
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(added);
        self.map.insert(id, data);
        self.order.push_back(id);
    }
}

#[derive(Default)]
pub struct ChunkStats {
    pub mem_hits: AtomicU64,
    pub nvme_hits: AtomicU64,
    pub peer_hits: AtomicU64,
    pub s3_hits: AtomicU64,
    pub remote_fetches: AtomicU64,
    pub remote_rpcs: AtomicU64,
    pub bytes_fetched: AtomicU64,
    pub hotset_prefetched_chunks: AtomicU64,
}

impl ChunkStats {
    /// Record a remote chunk hit against both the tier-specific counter (`peer` or `s3`) and
    /// `remote_fetches`.
    pub fn record_remote_hit(&self, tier: FetchTier, bytes: u64) {
        self.bytes_fetched.fetch_add(bytes, Ordering::Relaxed);
        self.remote_fetches.fetch_add(1, Ordering::Relaxed);
        match tier {
            FetchTier::Peer => {
                self.peer_hits.fetch_add(1, Ordering::Relaxed);
            }
            FetchTier::S3 => {
                self.s3_hits.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Render node chunk cache and mount metrics in Prometheus text exposition format (v0.0.4).
    pub fn render_prometheus_metrics(&self, active_mounts: usize) -> String {
        let ram = self.mem_hits.load(Ordering::Relaxed);
        let nvme = self.nvme_hits.load(Ordering::Relaxed);
        let peer = self.peer_hits.load(Ordering::Relaxed);
        let s3 = self.s3_hits.load(Ordering::Relaxed);
        let bytes = self.bytes_fetched.load(Ordering::Relaxed);
        let rpcs = self.remote_rpcs.load(Ordering::Relaxed);
        let hotset_prefetched = self.hotset_prefetched_chunks.load(Ordering::Relaxed);
        format!(
            "# HELP layr_node_chunk_hits_total Total chunk reads satisfied by cache tier.\n\
             # TYPE layr_node_chunk_hits_total counter\n\
             layr_node_chunk_hits_total{{tier=\"ram\"}} {ram}\n\
             layr_node_chunk_hits_total{{tier=\"nvme\"}} {nvme}\n\
             layr_node_chunk_hits_total{{tier=\"peer\"}} {peer}\n\
             layr_node_chunk_hits_total{{tier=\"s3\"}} {s3}\n\
             # HELP layr_node_remote_rpcs_total Total remote batch-get RPCs issued by this node.\n\
             # TYPE layr_node_remote_rpcs_total counter\n\
             layr_node_remote_rpcs_total {rpcs}\n\
             # HELP layr_node_bytes_fetched_total Total compressed chunk bytes fetched from remote tiers.\n\
             # TYPE layr_node_bytes_fetched_total counter\n\
             layr_node_bytes_fetched_total {bytes}\n\
             # HELP layr_node_mounts_active Current number of active mounts on this node.\n\
             # TYPE layr_node_mounts_active gauge\n\
             layr_node_mounts_active {active_mounts}\n\
             # HELP layr_node_hotset_prefetched_chunks_total Total learned hot-set chunks enqueued for async prefetch.\n\
             # TYPE layr_node_hotset_prefetched_chunks_total counter\n\
             layr_node_hotset_prefetched_chunks_total {hotset_prefetched}\n"
        )
    }
}

/// Maximum number of unique chunk indices recorded per mounted tree during the hot-set learning
/// window (4096 * 4 B = 16 KiB max on disk and in RAM).
pub const HOTSET_MAX_CHUNKS: usize = 4096;
/// Duration after first data chunk access during which accessed chunk indices are recorded for
/// self-learning hot-set prefetching (lazy start avoids expiring during pre-build CI setup).
pub const HOTSET_RECORD_WINDOW: Duration = Duration::from_secs(600);
const HOTSET_MAGIC: &[u8; 4] = b"LHS1";
const HOTSET_PATHS_MAGIC: &[u8; 4] = b"LHS2";
/// Maximum number of unique relative file paths recorded in cross-tree `LHS2` hot-set manifests.
pub const HOTSET_MAX_PATHS: usize = 2048;

/// Return the canonical persisted hot-set path `<data_root>/hotsets/<tree_id_hex>.bin`.
pub fn hotset_file_path(data_root: &Path, tree_id_hex: &str) -> PathBuf {
    data_root
        .join("hotsets")
        .join(format!("{tree_id_hex}.bin"))
}

/// Action-cache key used to share compact `LHS1` hot-set manifests cluster-wide via a Layr peer.
pub fn hotset_action_key(tree_id_hex: &str) -> String {
    format!("lhs:{tree_id_hex}")
}

/// Action-cache key used to share cross-tree path-based `LHS2` hot-set manifests for a named
/// cache (e.g. `target-erofs`) so the very first PR after a new `main` warm-cache still hits!
pub fn hotset_paths_action_key(cache_name: &str) -> String {
    format!("lhs-paths:{cache_name}")
}

/// Encode a path-based hot-set list into the compact `LHS2` binary format.
pub fn encode_hotset_paths(paths: &[String]) -> Vec<u8> {
    let mut kept: Vec<&[u8]> = Vec::with_capacity(paths.len().min(HOTSET_MAX_PATHS));
    let mut seen: HashSet<&str> = HashSet::new();
    let mut bytes_len = 8usize;
    for p in paths {
        if kept.len() >= HOTSET_MAX_PATHS {
            break;
        }
        let b = p.as_bytes();
        if b.is_empty() || b.len() > u16::MAX as usize {
            continue;
        }
        if seen.insert(p.as_str()) {
            kept.push(b);
            bytes_len += 2 + b.len();
        }
    }
    let mut buf = Vec::with_capacity(bytes_len);
    buf.extend_from_slice(HOTSET_PATHS_MAGIC);
    buf.extend_from_slice(&(kept.len() as u32).to_le_bytes());
    for b in kept {
        buf.extend_from_slice(&(b.len() as u16).to_le_bytes());
        buf.extend_from_slice(b);
    }
    buf
}

/// Decode a compact `LHS2` binary path-based hot-set payload.
pub fn decode_hotset_paths(bytes: &[u8]) -> Result<Vec<String>> {
    if bytes.len() < 8 || &bytes[0..4] != HOTSET_PATHS_MAGIC {
        bail!("corrupt LHS2 hotset payload: invalid magic header");
    }
    let count = (u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize).min(HOTSET_MAX_PATHS);
    let mut pos = 8usize;
    let mut out = Vec::with_capacity(count);
    let mut seen = HashSet::with_capacity(count);
    for _ in 0..count {
        if pos + 2 > bytes.len() {
            bail!("corrupt LHS2 hotset payload: truncated path length");
        }
        let len = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        pos += 2;
        if pos + len > bytes.len() {
            bail!("corrupt LHS2 hotset payload: truncated path bytes");
        }
        let s = std::str::from_utf8(&bytes[pos..pos + len])
            .context("corrupt LHS2 hotset payload: invalid UTF-8 path")?
            .to_string();
        pos += len;
        if seen.insert(s.clone()) {
            out.push(s);
        }
    }
    Ok(out)
}

/// Canonicalize Cargo hashed artifact filenames (`<dir>/<stem>-<16hex>.<ext>`) into
/// `<dir>/<stem>.*.<ext>` so cross-tree hot-set resolution still matches rebuilt workspace crates
/// whose 16-hex metadata hash changed between two `main` commits.
fn canonical_artifact_stem(rel_path: &str) -> Option<String> {
    let (dir, file) = match rel_path.rsplit_once('/') {
        Some((d, f)) => (d, f),
        None => ("", rel_path),
    };
    let (base, ext) = match file.split_once('.') {
        Some((b, e)) => (b, Some(e)),
        None => (file, None),
    };
    let (stem, hash) = base.rsplit_once('-')?;
    if stem.is_empty() || hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(match (dir.is_empty(), ext) {
        (true, Some(e)) => format!("{stem}.*.{e}"),
        (true, None) => format!("{stem}.*"),
        (false, Some(e)) => format!("{dir}/{stem}.*.{e}"),
        (false, None) => format!("{dir}/{stem}.*"),
    })
}

/// Map recorded hot chunk indices back to unique relative EROFS file paths ordered by first
/// recorded access (capped at [`HOTSET_MAX_PATHS`]).
pub fn map_chunks_to_hotset_paths(
    indices: &[u32],
    ranges: &[(String, u32, u32)],
) -> Vec<String> {
    if indices.is_empty() || ranges.is_empty() {
        return Vec::new();
    }
    let mut rank_by_chunk: HashMap<u32, usize> = HashMap::with_capacity(indices.len());
    for (pos, &idx) in indices.iter().enumerate() {
        rank_by_chunk.entry(idx).or_insert(pos);
    }
    let mut matched: Vec<(usize, &str)> = Vec::new();
    for (path, first, last) in ranges {
        let mut best: Option<usize> = None;
        for c in *first..=*last {
            if let Some(&r) = rank_by_chunk.get(&c) {
                best = Some(best.map_or(r, |cur| cur.min(r)));
            }
        }
        if let Some(rank) = best {
            matched.push((rank, path.as_str()));
        }
    }
    matched.sort_by_key(|(rank, _)| *rank);
    let mut out = Vec::with_capacity(matched.len().min(HOTSET_MAX_PATHS));
    let mut seen = HashSet::new();
    for (_, p) in matched {
        if out.len() >= HOTSET_MAX_PATHS {
            break;
        }
        if seen.insert(p) {
            out.push(p.to_string());
        }
    }
    out
}

/// Resolve cross-tree `LHS2` hot relative paths into chunk indices for a new EROFS tree (exact
/// path match first, falling back to canonical Cargo artifact stem when a crate hash changed).
pub fn resolve_hotset_paths_to_chunks(
    paths: &[String],
    ranges: &[(String, u32, u32)],
) -> Vec<u32> {
    if paths.is_empty() || ranges.is_empty() {
        return Vec::new();
    }
    let mut exact: HashMap<&str, (u32, u32)> = HashMap::with_capacity(ranges.len());
    let mut by_stem: HashMap<String, Vec<(u32, u32)>> = HashMap::new();
    for (p, first, last) in ranges {
        exact.insert(p.as_str(), (*first, *last));
        if let Some(stem) = canonical_artifact_stem(p) {
            by_stem.entry(stem).or_default().push((*first, *last));
        }
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push_range = |first: u32, last: u32| -> bool {
        for c in first..=last {
            if out.len() >= HOTSET_MAX_CHUNKS {
                return true;
            }
            if seen.insert(c) {
                out.push(c);
            }
        }
        out.len() >= HOTSET_MAX_CHUNKS
    };
    'outer: for p in paths {
        if let Some(&(first, last)) = exact.get(p.as_str()) {
            if push_range(first, last) { break 'outer; }
        } else if let Some(stem) = canonical_artifact_stem(p)
            && let Some(cands) = by_stem.get(&stem)
        {
            for &(first, last) in cands {
                if push_range(first, last) { break 'outer; }
            }
        }
    }
    out
}

/// Encode a learned hot-set chunk index list into the compact `LHS1` binary format.
pub fn encode_hotset_indices(indices: &[u32]) -> Vec<u8> {
    let count = indices.len().min(HOTSET_MAX_CHUNKS);
    let mut buf = Vec::with_capacity(8 + count * 4);
    buf.extend_from_slice(HOTSET_MAGIC);
    buf.extend_from_slice(&(count as u32).to_le_bytes());
    for &idx in &indices[..count] {
        buf.extend_from_slice(&idx.to_le_bytes());
    }
    buf
}

/// Decode a compact `LHS1` binary hot-set payload into deduplicated chunk indices.
pub fn decode_hotset_indices(bytes: &[u8]) -> Result<Vec<u32>> {
    if bytes.len() < 8 || &bytes[0..4] != HOTSET_MAGIC {
        bail!("corrupt hotset payload: invalid magic header");
    }
    let count = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let needed = 8usize
        .checked_add(count.saturating_mul(4))
        .ok_or_else(|| anyhow!("corrupt hotset payload: count overflow"))?;
    if bytes.len() < needed {
        bail!(
            "corrupt hotset payload: expected {} bytes, got {}",
            needed,
            bytes.len()
        );
    }
    let capped = count.min(HOTSET_MAX_CHUNKS);
    let mut out = Vec::with_capacity(capped);
    let mut seen = HashSet::with_capacity(capped);
    for i in 0..capped {
        let off = 8 + i * 4;
        let idx = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        if seen.insert(idx) {
            out.push(idx);
        }
    }
    Ok(out)
}

/// Atomically persist a learned hot-set chunk index list (tmp + `sync_all` + rename).
pub fn save_hotset_indices(path: &Path, indices: &[u32]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create hotset directory {}", parent.display()))?;
    }
    let buf = encode_hotset_indices(indices);

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("hotset.bin");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let write_res = (|| -> Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)
            .with_context(|| format!("create temp hotset {}", tmp_path.display()))?;
        f.write_all(&buf)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e).with_context(|| {
            format!(
                "atomic rename hotset {} -> {}",
                tmp_path.display(),
                path.display()
            )
        });
    }
    Ok(())
}

/// Load a persisted hot-set chunk index list. Returns an empty `Vec` if the file does not exist.
pub fn load_hotset_indices(path: &Path) -> Result<Vec<u32>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let bytes = std::fs::read(path)
        .with_context(|| format!("read hotset file {}", path.display()))?;
    decode_hotset_indices(&bytes)
        .with_context(|| format!("decode hotset file {}", path.display()))
}

struct HotsetRecorderState {
    started_at: Option<Instant>,
    closed: bool,
    persisted_len: usize,
    seen: HashSet<u32>,
    order: Vec<u32>,
}

#[derive(Clone)]
struct HotsetPeerSync {
    peer: Arc<PeerClient>,
    project: String,
    cache_name: Option<String>,
    file_chunks: Arc<Mutex<Option<Arc<Vec<(String, u32, u32)>>>>>,
    rt: tokio::runtime::Handle,
}

/// Per-tree self-learning hot-set recorder capturing unique accessed chunk indices (up to
/// [`HOTSET_MAX_CHUNKS`]) during the initial [`HOTSET_RECORD_WINDOW`] after first access.
pub struct HotsetRecorder {
    tree_id_hex: String,
    data_root: PathBuf,
    window: Duration,
    recording_active: AtomicBool,
    peer_sync: Option<HotsetPeerSync>,
    state: Mutex<HotsetRecorderState>,
}

impl HotsetRecorder {
    pub fn new(tree_id_hex: impl Into<String>, data_root: impl Into<PathBuf>) -> Self {
        Self::with_window(tree_id_hex, data_root, HOTSET_RECORD_WINDOW)
    }

    pub fn with_window(
        tree_id_hex: impl Into<String>,
        data_root: impl Into<PathBuf>,
        window: Duration,
    ) -> Self {
        Self {
            tree_id_hex: tree_id_hex.into(),
            data_root: data_root.into(),
            window,
            recording_active: AtomicBool::new(true),
            peer_sync: None,
            state: Mutex::new(HotsetRecorderState {
                started_at: None,
                closed: false,
                persisted_len: 0,
                seen: HashSet::new(),
                order: Vec::new(),
            }),
        }
    }

    pub fn path(&self) -> PathBuf { hotset_file_path(&self.data_root, &self.tree_id_hex) }
    pub fn window(&self) -> Duration { self.window }
    #[cfg(test)]
    pub fn is_recording(&self) -> bool { self.recording_active.load(Ordering::Relaxed) }
    #[cfg(test)]
    pub fn recorded_indices(&self) -> Vec<u32> { self.state.lock().unwrap().order.clone() }

    fn spawn_peer_upload(&self, snapshot: Vec<u32>) {
        let Some(ref sync) = self.peer_sync else {
            return;
        };
        if snapshot.is_empty() {
            return;
        }
        let peer = sync.peer.clone();
        let project = sync.project.clone();
        let key = hotset_action_key(&self.tree_id_hex);
        let cache_name = sync.cache_name.clone();
        let file_chunks = sync.file_chunks.lock().unwrap().clone();
        sync.rt.spawn_blocking(move || {
            let bytes = encode_hotset_indices(&snapshot);
            let oid = ObjectId::hash_tagged(b"RAW1", &bytes);
            if let Err(err) = peer.put_action_blocking(&project, &key, &oid, &bytes) {
                eprintln!("layr-node: failed to upload LHS1 hotset {key} to peer: {err}");
            }
            if let (Some(cname), Some(ranges)) = (cache_name, file_chunks) {
                let paths = map_chunks_to_hotset_paths(&snapshot, &ranges);
                if !paths.is_empty() {
                    let pkey = hotset_paths_action_key(&cname);
                    let pbytes = encode_hotset_paths(&paths);
                    let poid = ObjectId::hash_tagged(b"RAW1", &pbytes);
                    if let Err(err) = peer.put_action_blocking(&project, &pkey, &poid, &pbytes) {
                        eprintln!("layr-node: failed to upload LHS2 hotset {pkey} to peer: {err}");
                    }
                }
            }
        });
    }

    /// Record a chunk index access if still within the recording window and under the 4096-chunk cap.
    /// Returns `true` on the very first recorded access (when the lazy window timer should start).
    pub fn record(&self, chunk_idx: usize) -> bool {
        if !self.recording_active.load(Ordering::Relaxed) {
            return false;
        }
        let Ok(idx_u32) = u32::try_from(chunk_idx) else {
            return false;
        };

        let mut start_timer = false;
        let to_persist: Option<Vec<u32>> = {
            let mut st = self.state.lock().unwrap();
            if st.closed {
                self.recording_active.store(false, Ordering::Relaxed);
                return false;
            }
            let started_at = match st.started_at {
                Some(t) => t,
                None => {
                    let now = Instant::now();
                    st.started_at = Some(now);
                    start_timer = true;
                    now
                }
            };
            if started_at.elapsed() >= self.window {
                st.closed = true;
                self.recording_active.store(false, Ordering::Relaxed);
                if !st.order.is_empty() && st.order.len() != st.persisted_len {
                    let snap = st.order.clone();
                    st.persisted_len = snap.len();
                    Some(snap)
                } else {
                    None
                }
            } else {
                if st.order.len() < HOTSET_MAX_CHUNKS && st.seen.insert(idx_u32) {
                    st.order.push(idx_u32);
                    if st.order.len() >= HOTSET_MAX_CHUNKS {
                        st.closed = true;
                        self.recording_active.store(false, Ordering::Relaxed);
                        let snap = st.order.clone();
                        st.persisted_len = snap.len();
                        Some(snap)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        };

        if let Some(snapshot) = to_persist {
            let _ = save_hotset_indices(&self.path(), &snapshot);
            self.spawn_peer_upload(snapshot);
        }
        start_timer
    }

    fn persist_inner(&self, close_window: bool) -> Result<usize> {
        let snapshot = {
            let mut st = self.state.lock().unwrap();
            if close_window {
                st.closed = true;
                self.recording_active.store(false, Ordering::Relaxed);
            }
            if st.order.is_empty() {
                return Ok(0);
            }
            if st.order.len() == st.persisted_len {
                return Ok(st.order.len());
            }
            st.order.clone()
        };

        save_hotset_indices(&self.path(), &snapshot)?;
        self.spawn_peer_upload(snapshot.clone());
        let mut st = self.state.lock().unwrap();
        st.persisted_len = st.persisted_len.max(snapshot.len());
        Ok(snapshot.len())
    }

    /// Persist currently recorded chunk indices without closing the recording window (e.g. on freeze).
    pub fn persist_snapshot(&self) -> Result<usize> {
        self.persist_inner(false)
    }

    /// Close the recording window and atomically persist all recorded chunk indices to disk.
    pub fn flush(&self) -> Result<usize> {
        self.persist_inner(true)
    }
}

struct FetchReq {
    id: ObjectId,
    chunk_idx: usize,
    reply: oneshot::Sender<Result<Arc<Vec<u8>>>>,
}

type InflightMap = Arc<Mutex<HashMap<ObjectId, Vec<oneshot::Sender<Result<Arc<Vec<u8>>>>>>>>;

const COALESCE_WINDOW: Duration = Duration::from_micros(1200);
const MAX_COALESCE_BATCH: usize = 64;
const MAX_INFLIGHT_RPCS: usize = 8;
const RANDOM_PREFETCH_NEIGHBORS: usize = 2;
const MAX_SEQ_READAHEAD: usize = 48;

/// Shared lazy-paging read-only block device backed by a Layr `ChunkManifest` + 3-tier cache:
/// - Tier 1: Shared RAM LRU
/// - Tier 2: Shared local NVMe `ObjectPool` (persisted asynchronously off the NBD critical path!)
/// - Tier 3: Async coalescing HTTP/2 `batch-get` actor (1.2 ms micro-batching up to 32 chunks,
///   full single-flight dedup across both demand & prefetch chunks, parallel `rayon` zstd decode).
pub struct ChunkedBlockDevice {
    pub manifest: BlockImageManifest,
    pub chunks: Arc<Vec<ObjectId>>,
    pool: ObjectPool,
    fetcher: RemoteChunkFetcher,
    rt: tokio::runtime::Handle,
    lru: Arc<Mutex<ChunkLru>>,
    inflight: InflightMap,
    fetch_tx: mpsc::UnboundedSender<FetchReq>,
    nvme_tx: mpsc::Sender<(ObjectId, Vec<u8>)>,
    hotset: Option<Arc<HotsetRecorder>>,
    pub stats: Arc<ChunkStats>,
}

impl ChunkedBlockDevice {
    pub fn new(
        manifest: BlockImageManifest,
        chunks: Vec<ObjectId>,
        pool: ObjectPool,
        fetcher: RemoteChunkFetcher,
        rt: tokio::runtime::Handle,
        mem_cache_mb: usize,
        stats: Arc<ChunkStats>,
    ) -> Self {
        let lru = Arc::new(Mutex::new(ChunkLru::with_max_bytes(
            mem_cache_mb.saturating_mul(1024 * 1024),
        )));
        Self::new_with_shared_lru(manifest, chunks, pool, fetcher, rt, lru, stats)
    }

    pub fn new_with_shared_lru(
        manifest: BlockImageManifest,
        chunks: Vec<ObjectId>,
        pool: ObjectPool,
        fetcher: RemoteChunkFetcher,
        rt: tokio::runtime::Handle,
        lru: Arc<Mutex<ChunkLru>>,
        stats: Arc<ChunkStats>,
    ) -> Self {
        let chunks = Arc::new(chunks);
        let inflight: InflightMap = Arc::new(Mutex::new(HashMap::new()));

        // Background NVMe persistence worker (off the NBD page-fault hot path!).
        // Bounded to 128 frames (~16 MiB compressed) so bursty cold-node streaming
        // never balloons RSS into a container cgroup OOMKill.
        let (nvme_tx, mut nvme_rx) = mpsc::channel::<(ObjectId, Vec<u8>)>(128);
        {
            let pool_bg = pool.clone();
            rt.spawn(async move {
                let mut batch: Vec<(ObjectId, Vec<u8>)> = Vec::with_capacity(64);
                while let Some(item) = nvme_rx.recv().await {
                    batch.push(item);
                    while batch.len() < 64 {
                        match nvme_rx.try_recv() {
                            Ok(next) => batch.push(next),
                            Err(_) => break,
                        }
                    }
                    let items = std::mem::take(&mut batch);
                    let p = pool_bg.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        items.into_par_iter().for_each(|(oid, frame)| {
                            let _ = p.put_blob_raw_frame(&oid, &frame, false);
                        });
                    })
                    .await;
                }
            });
        }

        // Async coalescing HTTP/2 batch-get actor
        let (fetch_tx, fetch_rx) = mpsc::unbounded_channel::<FetchReq>();
        {
            let actor_chunks = chunks.clone();
            let actor_pool = pool.clone();
            let actor_fetcher = fetcher.clone();
            let actor_lru = lru.clone();
            let actor_inflight = inflight.clone();
            let actor_stats = stats.clone();
            let actor_nvme = nvme_tx.clone();
            let actor_rt = rt.clone();
            rt.spawn(async move {
                run_coalescing_fetcher(
                    fetch_rx,
                    actor_chunks,
                    actor_pool,
                    actor_fetcher,
                    actor_lru,
                    actor_inflight,
                    actor_stats,
                    actor_nvme,
                    actor_rt,
                )
                .await;
            });
        }

        Self {
            manifest,
            chunks,
            pool,
            fetcher,
            rt,
            lru,
            inflight,
            fetch_tx,
            nvme_tx,
            hotset: None,
            stats,
        }
    }

    /// Attach a self-learning hot-set recorder (`<data_root>/hotsets/<tree_id_hex>.bin`) with an
    /// optional named cache (`cache_name`, e.g. `"target-erofs"`) enabling cross-tree `LHS2`
    /// path-based hot-set fallback so the very first PR pod after a new warm-cache push on `main`
    /// still gets peer-shared hot-set prefetching.
    pub fn with_hotset_peer_and_cache(
        self,
        tree_id_hex: impl Into<String>,
        data_root: impl Into<PathBuf>,
        project: Option<&str>,
        cache_name: Option<&str>,
    ) -> Self {
        self.with_hotset_window_and_peer(
            tree_id_hex,
            data_root,
            HOTSET_RECORD_WINDOW,
            project,
            cache_name,
        )
    }

    #[cfg(test)]
    pub fn with_hotset(
        self,
        tree_id_hex: impl Into<String>,
        data_root: impl Into<PathBuf>,
    ) -> Self {
        self.with_hotset_window_and_peer(tree_id_hex, data_root, HOTSET_RECORD_WINDOW, None, None)
    }

    #[cfg(test)]
    pub fn with_hotset_window(
        self,
        tree_id_hex: impl Into<String>,
        data_root: impl Into<PathBuf>,
        window: Duration,
    ) -> Self {
        self.with_hotset_window_and_peer(tree_id_hex, data_root, window, None, None)
    }

    fn with_hotset_window_and_peer(
        mut self,
        tree_id_hex: impl Into<String>,
        data_root: impl Into<PathBuf>,
        window: Duration,
        project: Option<&str>,
        cache_name: Option<&str>,
    ) -> Self {
        let mut recorder = HotsetRecorder::with_window(tree_id_hex, data_root, window);
        if let (Some(peer), Some(proj)) = (
            self.fetcher.peer_client(),
            project.map(str::trim).filter(|s| !s.is_empty()),
        ) {
            let cname = cache_name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            recorder.peer_sync = Some(HotsetPeerSync {
                peer,
                project: proj.to_string(),
                cache_name: cname,
                file_chunks: Arc::new(Mutex::new(None)),
                rt: self.rt.clone(),
            });
        }
        self.hotset = Some(Arc::new(recorder));
        self
    }

    /// Parse the already-prefetched EROFS metadata prefix (`0..metadata_chunks`) in RAM and attach
    /// the `(rel_path, first_chunk, last_chunk)` index for cross-tree `LHS2` hot-set translation.
    pub fn attach_erofs_metadata_index(&self) {
        let Some(ref rec) = self.hotset else {
            return;
        };
        let Some(ref sync) = rec.peer_sync else {
            return;
        };
        if sync.cache_name.is_none() || self.manifest.metadata_chunks == 0 {
            return;
        }
        let count = self.manifest.metadata_chunks.min(self.chunks.len());
        let mut meta_bytes = Vec::with_capacity(count * self.manifest.chunk_size);
        let lru_g = self.lru.lock().unwrap();
        for idx in 0..count {
            let oid = self.chunks[idx];
            if let Some(buf) = lru_g.get(&oid) {
                meta_bytes.extend_from_slice(&buf);
            } else if let Ok(buf) = self.pool.get_blob(&oid) {
                meta_bytes.extend_from_slice(&buf);
            } else {
                return;
            }
        }
        drop(lru_g);
        if let Ok(ranges) = erofs_file_chunk_ranges(&meta_bytes, self.manifest.chunk_size) && !ranges.is_empty() {
            *sync.file_chunks.lock().unwrap() = Some(Arc::new(ranges));
        }
    }

    /// Record a chunk index access in the attached hot-set recorder (if within the learning window).
    pub fn record_chunk_access(&self, chunk_idx: usize) {
        if let Some(ref rec) = self.hotset && rec.record(chunk_idx) {
            let (weak, win) = (Arc::downgrade(rec), rec.window());
            self.rt.spawn(async move {
                tokio::time::sleep(win).await;
                if let Some(r) = weak.upgrade() {
                    let _ = tokio::task::spawn_blocking(move || r.flush()).await;
                }
            });
        }
    }

    /// Persist the currently learned hot-set chunk indices atomically and close the recording window.
    pub fn flush_hotset(&self) -> Result<usize> { self.hotset.as_ref().map_or(Ok(0), |r| r.flush()) }
    /// Atomically persist the currently learned hot-set snapshot without closing the window.
    pub fn persist_hotset_snapshot(&self) -> Result<usize> { self.hotset.as_ref().map_or(Ok(0), |r| r.persist_snapshot()) }

    #[cfg(test)]
    pub fn load_learned_hotset(&self) -> Result<Vec<usize>> {
        let Some(ref rec) = self.hotset else {
            return Ok(Vec::new());
        };
        let raw = load_hotset_indices(&rec.path())?;
        Ok(raw
            .into_iter()
            .map(|i| i as usize)
            .filter(|&i| i < self.chunks.len())
            .collect())
    }

    #[cfg(test)]
    pub fn is_chunk_in_ram(&self, chunk_idx: usize) -> bool {
        let Some(&oid) = self.chunks.get(chunk_idx) else {
            return false;
        };
        self.lru.lock().unwrap().get(&oid).is_some()
    }

    /// Eagerly prefetch the leading metadata chunks (EROFS superblock + inodes + dirents) in a
    /// pipelined `batch-get` RPC with parallel `rayon` zstd decompression.
    pub fn prefetch_metadata(&self) -> Result<usize> {
        let count = self.manifest.metadata_chunks.min(self.chunks.len());
        if count == 0 {
            return Ok(0);
        }
        self.prefetch_range_sync(0, count)
    }

    /// Load `<data_root>/hotsets/<tree_id_hex>.bin` first and enqueue those learned hot chunk IDs
    /// for immediate async prefetch (incrementing `stats.hotset_prefetched_chunks`), falling back
    /// to / complementing static hot-tier heuristics (`metadata_chunks..hot_data_chunks`).
    ///
    /// Returns the ordered list of learned hot-set chunk indices enqueued for prefetch.
    pub fn prefetch_hot_chunks(&self) -> Vec<usize> {
        let mut seen = HashSet::new();
        let mut learned_indices: Vec<usize> = Vec::new();

        if let Some(ref rec) = self.hotset && let Ok(saved) = load_hotset_indices(&rec.path()) {
            let lru_g = self.lru.lock().unwrap();
            for raw_idx in saved {
                let idx = raw_idx as usize;
                if idx < self.chunks.len() && seen.insert(idx) && lru_g.get(&self.chunks[idx]).is_none() {
                    learned_indices.push(idx);
                }
            }
        }

        if !learned_indices.is_empty() {
            self.stats.hotset_prefetched_chunks.fetch_add(learned_indices.len() as u64, Ordering::Relaxed);
        }
        let ordered_ids: Vec<ObjectId> = learned_indices.iter().map(|&idx| self.chunks[idx]).collect();

        // Complement / fall back to existing static Tier-0 + Tier-1 hot-data heuristics.
        let start = self.manifest.metadata_chunks.min(self.chunks.len());
        let end = self.manifest.hot_data_chunks.min(self.chunks.len());
        let heuristic_ids: Vec<ObjectId> = (start..end).filter(|&i| seen.insert(i)).map(|i| self.chunks[i]).collect();

        let remote_hotset_fetch = learned_indices.is_empty().then(|| {
            self.hotset.as_ref().and_then(|rec| {
                rec.peer_sync.as_ref().map(|sync| (
                    sync.peer.clone(), sync.project.clone(), hotset_action_key(&rec.tree_id_hex),
                    sync.cache_name.clone(), sync.file_chunks.lock().unwrap().clone(),
                    rec.path(), self.chunks.clone(),
                ))
            })
        }).flatten();

        if ordered_ids.is_empty() && heuristic_ids.is_empty() && remote_hotset_fetch.is_none() {
            return learned_indices;
        }

        let (learned_count, pool, fetcher, lru, inflight, stats, nvme_tx) = (
            learned_indices.len(), self.pool.clone(), self.fetcher.clone(),
            self.lru.clone(), self.inflight.clone(), self.stats.clone(), self.nvme_tx.clone(),
        );
        self.rt.spawn(async move {
            let mut effective_learned = learned_count;
            let mut all_ids = ordered_ids;
            if let Some((peer, project, key, cache_name, file_chunks, local_path, all_chunks)) = remote_hotset_fetch {
                let fetched = tokio::task::spawn_blocking(move || {
                    if let Ok(Some((_, bytes))) = peer.get_action_blocking(&project, &key)
                        && let Ok(indices) = decode_hotset_indices(&bytes)
                    {
                        let _ = save_hotset_indices(&local_path, &indices);
                        return Some(indices);
                    }
                    // Cross-tree LHS2 fallback: resolve previously learned hot file paths against
                    // the newly mounted EROFS tree so the first PR after a `main` push still hits!
                    if let (Some(cname), Some(ranges)) = (cache_name, file_chunks)
                        && let Ok(Some((_, bytes))) = peer.get_action_blocking(&project, &hotset_paths_action_key(&cname))
                        && let Ok(paths) = decode_hotset_paths(&bytes)
                    {
                        let indices = resolve_hotset_paths_to_chunks(&paths, &ranges);
                        if !indices.is_empty() {
                            let _ = save_hotset_indices(&local_path, &indices);
                            return Some(indices);
                        }
                    }
                    None
                }).await.ok().flatten();
                if let Some(remote_indices) = fetched {
                    let mut remote_seen = HashSet::new();
                    let remote_oids: Vec<ObjectId> = {
                        let lru_g = lru.lock().unwrap();
                        remote_indices.into_iter().map(|i| i as usize)
                            .filter(|&i| i < all_chunks.len() && remote_seen.insert(i))
                            .map(|i| all_chunks[i]).filter(|o| lru_g.get(o).is_none()).collect()
                    };
                    if !remote_oids.is_empty() {
                        stats.hotset_prefetched_chunks.fetch_add(remote_oids.len() as u64, Ordering::Relaxed);
                        effective_learned = remote_oids.len();
                        let remote_set: HashSet<ObjectId> = remote_oids.iter().copied().collect();
                        all_ids = remote_oids;
                        all_ids.extend(heuristic_ids.into_iter().filter(|oid| !remote_set.contains(oid)));
                    } else { all_ids.extend(heuristic_ids); }
                } else { all_ids.extend(heuristic_ids); }
            } else { all_ids.extend(heuristic_ids); }

            if all_ids.is_empty() {
                return;
            }

            // 1. Warm learned hot-set chunks that already reside in local NVMe into RAM LRU.
            if effective_learned > 0 {
                let local_warm: Vec<ObjectId> = {
                    let lru_g = lru.lock().unwrap();
                    all_ids[..effective_learned]
                        .iter()
                        .copied()
                        .filter(|oid| lru_g.get(oid).is_none() && pool.has_blob(oid))
                        .collect()
                };
                if !local_warm.is_empty() {
                    let p = pool.clone();
                    let l = lru.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        for oid in local_warm {
                            if let Ok(data) = p.get_blob(&oid) {
                                l.lock().unwrap().insert(oid, Arc::new(data));
                            }
                        }
                    })
                    .await;
                }
            }

            // 2. Fetch any remaining missing chunks (learned hot-set first, then heuristic tier)
            //    from remote peer / S3 in pipelined batches of 32.
            let sem = Arc::new(Semaphore::new(6));
            for batch in all_ids.chunks(32) {
                let mut to_fetch = Vec::with_capacity(batch.len());
                {
                    let lru_g = lru.lock().unwrap();
                    let mut inf_g = inflight.lock().unwrap();
                    for &oid in batch {
                        if lru_g.get(&oid).is_some()
                            || pool.has_blob(&oid)
                            || inf_g.contains_key(&oid)
                        {
                            continue;
                        }
                        inf_g.insert(oid, Vec::new());
                        to_fetch.push(oid);
                    }
                }
                if to_fetch.is_empty() {
                    continue;
                }
                let Ok(permit) = sem.clone().acquire_owned().await else {
                    break;
                };
                spawn_remote_batch(
                    &tokio::runtime::Handle::current(),
                    permit,
                    to_fetch,
                    &fetcher,
                    &lru,
                    &inflight,
                    &stats,
                    &nvme_tx,
                );
            }
        });

        learned_indices
    }

    fn prefetch_range_sync(&self, start: usize, end: usize) -> Result<usize> {
        let missing: Vec<ObjectId> = self.chunks[start..end]
            .iter()
            .copied()
            .filter(|id| !self.pool.has_blob(id) && self.lru.lock().unwrap().get(id).is_none())
            .collect();
        if missing.is_empty() {
            return Ok(0);
        }
        let mut fetched = 0usize;
        for batch in missing.chunks(64) {
            let frames = self.fetcher.fetch_batch_with_tier(&self.rt, batch)?;
            let decoded: Vec<Result<(ObjectId, Arc<Vec<u8>>, Vec<u8>, FetchTier)>> = frames
                .into_iter()
                .collect::<Vec<_>>()
                .into_par_iter()
                .map(|(oid, (frame, tier))| match decode_and_verify_blob_frame(&oid, &frame)? {
                    DecodedBlobFrame::Raw(payload) => Ok((oid, Arc::new(payload), frame, tier)),
                    _ => bail!("expected raw chunk frame for {oid}"),
                })
                .collect();
            for item in decoded {
                let (oid, payload, frame, tier) = item?;
                self.stats.record_remote_hit(tier, frame.len() as u64);
                self.lru.lock().unwrap().insert(oid, payload);
                let _ = self.nvme_tx.try_send((oid, frame));
                fetched += 1;
            }
        }
        Ok(fetched)
    }

    pub fn load_chunk(&self, chunk_idx: usize) -> Result<Arc<Vec<u8>>> {
        let id = *self
            .chunks
            .get(chunk_idx)
            .ok_or_else(|| anyhow!("chunk index {chunk_idx} out of bounds ({})", self.chunks.len()))?;

        // Record access during the initial hot-set learning window (relaxed atomic no-op once closed).
        self.record_chunk_access(chunk_idx);

        // Tier 1: RAM LRU (fast path, zero actor hop)
        if let Some(hit) = self.lru.lock().unwrap().get(&id) {
            self.stats.mem_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(hit);
        }

        // Tier 2: Local NVMe ObjectPool
        if self.pool.has_blob(&id) {
            let data = Arc::new(self.pool.get_blob(&id)?);
            self.stats.nvme_hits.fetch_add(1, Ordering::Relaxed);
            self.lru.lock().unwrap().insert(id, data.clone());
            return Ok(data);
        }

        // Tier 3: Coalescing async batcher (dedup + micro-batch + parallel zstd + async NVMe)
        let (tx, rx) = oneshot::channel();
        self.fetch_tx
            .send(FetchReq {
                id,
                chunk_idx,
                reply: tx,
            })
            .map_err(|_| anyhow!("chunk fetcher actor shut down"))?;
        rx.blocking_recv()
            .map_err(|_| anyhow!("chunk fetcher dropped reply for {id}"))?
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_coalescing_fetcher(
    mut rx: mpsc::UnboundedReceiver<FetchReq>,
    chunks: Arc<Vec<ObjectId>>,
    pool: ObjectPool,
    fetcher: RemoteChunkFetcher,
    lru: Arc<Mutex<ChunkLru>>,
    inflight: InflightMap,
    stats: Arc<ChunkStats>,
    nvme_tx: mpsc::Sender<(ObjectId, Vec<u8>)>,
    rt: tokio::runtime::Handle,
) {
    let sem = Arc::new(Semaphore::new(MAX_INFLIGHT_RPCS));
    let mut prev_tail_idx: Option<usize> = None;
    let mut seq_window: usize = RANDOM_PREFETCH_NEIGHBORS;

    while let Some(first) = rx.recv().await {
        let mut batch_ids: Vec<ObjectId> = Vec::with_capacity(MAX_COALESCE_BATCH);
        let mut batch_seen: HashSet<ObjectId> = HashSet::with_capacity(MAX_COALESCE_BATCH);
        let mut min_idx = first.chunk_idx;
        let mut last_idx = first.chunk_idx;

        let try_enqueue = |req: FetchReq,
                           batch_ids: &mut Vec<ObjectId>,
                           batch_seen: &mut HashSet<ObjectId>,
                           min_idx: &mut usize,
                           last_idx: &mut usize| {
            // Re-check RAM LRU first (a previous batch might have just resolved this chunk)
            if let Some(hit) = lru.lock().unwrap().get(&req.id) {
                stats.mem_hits.fetch_add(1, Ordering::Relaxed);
                let _ = req.reply.send(Ok(hit));
                return;
            }
            let mut inf = inflight.lock().unwrap();
            if let Some(waiters) = inf.get_mut(&req.id) {
                // Already in flight (either demand or prefetched neighbor) -> zero duplicate fetch!
                waiters.push(req.reply);
                return;
            }
            inf.insert(req.id, vec![req.reply]);
            if batch_seen.insert(req.id) {
                batch_ids.push(req.id);
                *min_idx = (*min_idx).min(req.chunk_idx);
                *last_idx = (*last_idx).max(req.chunk_idx);
            }
        };

        try_enqueue(first, &mut batch_ids, &mut batch_seen, &mut min_idx, &mut last_idx);

        // Drain any immediately pending requests without sleeping
        while batch_ids.len() < MAX_COALESCE_BATCH {
            match rx.try_recv() {
                Ok(req) => try_enqueue(req, &mut batch_ids, &mut batch_seen, &mut min_idx, &mut last_idx),
                Err(_) => break,
            }
        }

        // Brief 1.2 ms coalescing window to bundle bursty rustc/ld faults into one HTTP/2 batch-get
        if !batch_ids.is_empty() && batch_ids.len() < MAX_COALESCE_BATCH {
            let deadline = tokio::time::Instant::now() + COALESCE_WINDOW;
            while batch_ids.len() < MAX_COALESCE_BATCH {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    break;
                }
                match tokio::time::timeout(rem, rx.recv()).await {
                    Ok(Some(req)) => {
                        try_enqueue(req, &mut batch_ids, &mut batch_seen, &mut min_idx, &mut last_idx);
                    }
                    _ => break,
                }
            }
        }

        if batch_ids.is_empty() {
            continue;
        }

        // Adaptive sequential read-ahead: ramp 4 -> 8 -> 16 -> 32 -> 48 chunks on sequential
        // reads (e.g. rustc .rlib / linker scans), drop to 2 chunks on random faults.
        let is_sequential = prev_tail_idx.is_some_and(|p| {
            min_idx > p && min_idx <= p.saturating_add(seq_window.max(8) + 4)
        }) || (batch_ids.len() >= 2 && last_idx.saturating_sub(min_idx) <= batch_ids.len() + 2);
        seq_window = if is_sequential {
            (seq_window.max(2) * 2).min(MAX_SEQ_READAHEAD)
        } else {
            RANDOM_PREFETCH_NEIGHBORS
        };
        prev_tail_idx = Some(last_idx);

        if batch_ids.len() < MAX_COALESCE_BATCH {
            let end_idx = (last_idx + 1 + seq_window).min(chunks.len());
            let lru_g = lru.lock().unwrap();
            let mut inf_g = inflight.lock().unwrap();
            for &nid in &chunks[last_idx + 1..end_idx] {
                if batch_ids.len() >= MAX_COALESCE_BATCH {
                    break;
                }
                if !batch_seen.contains(&nid)
                    && !inf_g.contains_key(&nid)
                    && lru_g.get(&nid).is_none()
                    && !pool.has_blob(&nid)
                {
                    inf_g.insert(nid, Vec::new());
                    batch_seen.insert(nid);
                    batch_ids.push(nid);
                }
            }
        }

        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        spawn_remote_batch(&rt, permit, batch_ids, &fetcher, &lru, &inflight, &stats, &nvme_tx);
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_remote_batch(
    rt: &tokio::runtime::Handle,
    permit: tokio::sync::OwnedSemaphorePermit,
    batch_ids: Vec<ObjectId>,
    fetcher: &RemoteChunkFetcher,
    lru: &Arc<Mutex<ChunkLru>>,
    inflight: &InflightMap,
    stats: &Arc<ChunkStats>,
    nvme_tx: &mpsc::Sender<(ObjectId, Vec<u8>)>,
) {
    let (f, l, inf, st, nv) = (
        fetcher.clone(),
        lru.clone(),
        inflight.clone(),
        stats.clone(),
        nvme_tx.clone(),
    );
    rt.spawn(async move {
        let _permit = permit;
        execute_remote_batch(batch_ids, f, l, inf, st, nv).await;
    });
}

async fn execute_remote_batch(
    batch_ids: Vec<ObjectId>,
    fetcher: RemoteChunkFetcher,
    lru: Arc<Mutex<ChunkLru>>,
    inflight: InflightMap,
    stats: Arc<ChunkStats>,
    nvme_tx: mpsc::Sender<(ObjectId, Vec<u8>)>,
) {
    stats.remote_rpcs.fetch_add(1, Ordering::Relaxed);
    let fetch_res = fetcher.fetch_batch_with_tier_async(&batch_ids).await;
    let decoded_map: Result<HashMap<ObjectId, (Arc<Vec<u8>>, Vec<u8>, FetchTier)>> = match fetch_res {
        Ok(frames) => {
            let frame_vec: Vec<(ObjectId, Vec<u8>, FetchTier)> = frames
                .into_iter()
                .map(|(oid, (frame, tier))| (oid, frame, tier))
                .collect();
            tokio::task::spawn_blocking(move || {
                let decoded: Vec<Option<(ObjectId, Arc<Vec<u8>>, Vec<u8>, FetchTier)>> = frame_vec
                    .into_par_iter()
                    .map(|(oid, frame, tier)| {
                        if let Ok(DecodedBlobFrame::Raw(payload)) =
                            decode_and_verify_blob_frame(&oid, &frame)
                        {
                            Some((oid, Arc::new(payload), frame, tier))
                        } else {
                            None
                        }
                    })
                    .collect();
                let mut map = HashMap::with_capacity(decoded.len());
                for item in decoded.into_iter().flatten() {
                    map.insert(item.0, (item.1, item.2, item.3));
                }
                Ok(map)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow!("decode worker panicked: {e}")))
        }
        Err(e) => Err(e),
    };

    match decoded_map {
        Ok(mut map) => {
            // 1. Insert all decoded chunks into RAM LRU and notify all waiters IMMEDIATELY!
            {
                let mut lru_g = lru.lock().unwrap();
                for (&oid, (arc, frame, tier)) in &map {
                    stats.record_remote_hit(*tier, frame.len() as u64);
                    lru_g.insert(oid, arc.clone());
                }
            }

            let mut to_persist: Vec<(ObjectId, Vec<u8>)> = Vec::with_capacity(map.len());
            for id in batch_ids {
                let waiters = inflight.lock().unwrap().remove(&id).unwrap_or_default();
                if let Some((arc, frame, _tier)) = map.remove(&id) {
                    for tx in waiters {
                        let _ = tx.send(Ok(arc.clone()));
                    }
                    to_persist.push((id, frame));
                } else {
                    for tx in waiters {
                        let _ = tx.send(Err(anyhow!("chunk {id} missing on all remotes")));
                    }
                }
            }

            // 2. Persist raw frames to NVMe asynchronously (never blocks NBD replies!)
            for item in to_persist {
                let _ = nvme_tx.try_send(item);
            }
        }
        Err(e) => {
            let msg = format!("{e:#}");
            for id in batch_ids {
                let waiters = inflight.lock().unwrap().remove(&id).unwrap_or_default();
                for tx in waiters {
                    let _ = tx.send(Err(anyhow!("remote chunk fetch failed for {id}: {msg}")));
                }
            }
        }
    }
}

impl BlockBackend for ChunkedBlockDevice {
    fn total_bytes(&self) -> u64 {
        self.manifest.total_bytes
    }

    fn read_only(&self) -> bool {
        true
    }

    fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        Some(self.rt.clone())
    }

    fn read_at(&self, offset: u64, mut buf: &mut [u8]) -> Result<()> {
        let cs = self.manifest.chunk_size as u64;
        let mut pos = offset;
        while !buf.is_empty() {
            if pos >= self.manifest.total_bytes {
                buf.fill(0);
                break;
            }
            let chunk_idx = (pos / cs) as usize;
            let in_chunk = (pos % cs) as usize;
            let chunk = self.load_chunk(chunk_idx)?;
            let avail = chunk.len().saturating_sub(in_chunk);
            let take = buf.len().min(avail);
            if take == 0 {
                buf.fill(0);
                break;
            }
            buf[..take].copy_from_slice(&chunk[in_chunk..in_chunk + take]);
            buf = &mut buf[take..];
            pos += take as u64;
        }
        Ok(())
    }
}

/// Writable 64 KiB block-level Copy-on-Write device layered over an immutable `ChunkedBlockDevice`.
/// Ideal for live Postgres `PGDATA` forks: 0 file-level copy-up, instant `<100ms` mount, and
/// sub-second `freeze_dirty_blocks` for crash snapshots or artifact handoff.
pub struct CowBlockDevice {
    base: Arc<ChunkedBlockDevice>,
    block_size: usize,
    cow_path: PathBuf,
    state: Mutex<CowState>,
}

struct CowState {
    file: File,
    /// Maps base block index -> slot index inside `cow_path`.
    map: HashMap<u64, u64>,
    next_slot: u64,
}

impl CowBlockDevice {
    pub fn create(base: Arc<ChunkedBlockDevice>, cow_path: PathBuf) -> Result<Self> {
        if let Some(parent) = cow_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&cow_path)
            .with_context(|| format!("create CoW block store {}", cow_path.display()))?;
        let block_size = base.manifest.chunk_size;
        Ok(Self {
            base,
            block_size,
            cow_path,
            state: Mutex::new(CowState {
                file,
                map: HashMap::new(),
                next_slot: 0,
            }),
        })
    }

    pub fn dirty_block_count(&self) -> usize {
        self.state.lock().unwrap().map.len()
    }

    pub fn cow_path(&self) -> &Path {
        &self.cow_path
    }
}

impl BlockBackend for CowBlockDevice {
    fn total_bytes(&self) -> u64 {
        self.base.total_bytes()
    }

    fn read_only(&self) -> bool {
        false
    }

    fn read_at(&self, offset: u64, mut buf: &mut [u8]) -> Result<()> {
        let bs = self.block_size as u64;
        let mut pos = offset;
        while !buf.is_empty() {
            let blk_idx = pos / bs;
            let in_blk = (pos % bs) as usize;
            let take = buf.len().min(self.block_size - in_blk);
            let slot_opt = self.state.lock().unwrap().map.get(&blk_idx).copied();
            if let Some(slot) = slot_opt {
                let mut st = self.state.lock().unwrap();
                st.file.seek(SeekFrom::Start(slot * bs + in_blk as u64))?;
                st.file.read_exact(&mut buf[..take])?;
            } else {
                self.base.read_at(pos, &mut buf[..take])?;
            }
            buf = &mut buf[take..];
            pos += take as u64;
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, mut data: &[u8]) -> Result<()> {
        let bs = self.block_size as u64;
        let mut pos = offset;
        while !data.is_empty() {
            let blk_idx = pos / bs;
            let in_blk = (pos % bs) as usize;
            let take = data.len().min(self.block_size - in_blk);

            let mut st = self.state.lock().unwrap();
            let slot = if let Some(&existing) = st.map.get(&blk_idx) {
                existing
            } else {
                // Copy-on-write ONLY this single 64 KiB block!
                let mut full_blk = vec![0u8; self.block_size];
                if take < self.block_size {
                    drop(st);
                    self.base.read_at(blk_idx * bs, &mut full_blk)?;
                    st = self.state.lock().unwrap();
                }
                let s = st.next_slot;
                st.next_slot += 1;
                st.file.seek(SeekFrom::Start(s * bs))?;
                st.file.write_all(&full_blk)?;
                st.map.insert(blk_idx, s);
                s
            };
            st.file.seek(SeekFrom::Start(slot * bs + in_blk as u64))?;
            st.file.write_all(&data[..take])?;

            data = &data[take..];
            pos += take as u64;
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        self.state.lock().unwrap().file.sync_data()?;
        Ok(())
    }

    fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        self.base.runtime_handle()
    }
}

#[cfg(test)]
mod push_closure_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn push_tree_closure_handles_incomplete_has_404_batch_and_missing_local_frame() {
        let tmp = std::env::temp_dir().join(format!("layr-push-closure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let cfg = GlobalConfig::load_or_init(&tmp).unwrap();
        let pool = ObjectPool::open(tmp.join("objects")).unwrap();
        let b1 = pool.put_blob(b"hello-world").unwrap();
        let mut tree = layr_objects::Tree::default();
        tree.entries.insert("a.txt".into(), layr_objects::TreeEntry {
            name: "a.txt".into(), kind: layr_objects::EntryKind::File, mode: 0o644, size: 11,
            mtime: 1, mtime_nsec: 0, epoch_mtime: false, git_oid: None, object_id: Some(b1), symlink_target: None,
        });
        let tree_id = pool.put_blob(&tree.encode().unwrap()).unwrap();

        let spawn_peer = |has_body: &'static str, batch_status: u16| -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let (batch_hits, put_hits) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (bh, ph) = (batch_hits.clone(), put_hits.clone());
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                for stream in listener.incoming().flatten() {
                    let (mut s, bh, ph) = (stream, bh.clone(), ph.clone());
                    std::thread::spawn(move || {
                        let mut buf = [0u8; 8192];
                        let n = s.read(&mut buf).unwrap_or(0);
                        let line = String::from_utf8_lossy(&buf[..n]);
                        let (st, body) = if line.starts_with("POST /v2/objects/has ") { (200, has_body) }
                            else if line.starts_with("POST /v2/objects/batch-put ") { bh.fetch_add(1, Ordering::Relaxed); (batch_status, "{}") }
                            else if line.starts_with("PUT /v2/objects/blob/") { ph.fetch_add(1, Ordering::Relaxed); (200, "{}") }
                            else { (404, "{}") };
                        let _ = write!(s, "HTTP/1.1 {st} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    });
                }
            });
            (format!("http://{addr}"), batch_hits, put_hits)
        };
        let mk_client = |url: String| Arc::new(PeerClient::new(url, cfg.peer.clone()).unwrap());

        // 1. Incomplete `has` reply (`have_blobs: []`, absent `missing_blobs`) still uploads all objects.
        let (u1, bh1, ph1) = spawn_peer(r#"{"have_blobs":[]}"#, 200);
        assert_eq!(push_tree_closure_to_peer(&pool, mk_client(u1), tree_id, None).unwrap(), 2);
        assert_eq!((bh1.load(Ordering::Relaxed), ph1.load(Ordering::Relaxed)), (1, 0));

        // 2. Unsupported `batch-put` (404) falls back to individual PUTs.
        let (u2, bh2, ph2) = spawn_peer(r#"{"have_blobs":[]}"#, 404);
        assert_eq!(push_tree_closure_to_peer(&pool, mk_client(u2), tree_id, None).unwrap(), 2);
        assert_eq!((bh2.load(Ordering::Relaxed), ph2.load(Ordering::Relaxed)), (1, 2));

        // 3. Fully present `have_blobs` skips upload cleanly.
        let both = Box::leak(format!(r#"{{"have_blobs":["{}","{}"]}}"#, tree_id.to_hex(), b1.to_hex()).into_boxed_str());
        let (u3, bh3, ph3) = spawn_peer(both, 200);
        assert_eq!(push_tree_closure_to_peer(&pool, mk_client(u3), tree_id, None).unwrap(), 0);
        assert_eq!((bh3.load(Ordering::Relaxed), ph3.load(Ordering::Relaxed)), (0, 0));

        // 4. Missing local blob frame returns Err instead of silently skipping.
        std::fs::remove_file(pool.blob_path(&b1)).unwrap();
        let (u4, _, _) = spawn_peer(r#"{"have_blobs":[]}"#, 200);
        assert!(push_tree_closure_to_peer(&pool, mk_client(u4), tree_id, None).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
