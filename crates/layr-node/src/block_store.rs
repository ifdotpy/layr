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

use crate::erofs::{BlockImageManifest, erofs_file_chunk_ranges};
use anyhow::{Context, Result, anyhow, bail};
use layr_core::GlobalConfig;
use layr_net::{PeerClient, RemoteTransport, S3Store};
use layr_objects::{
    DecodedBlobFrame, ObjectId, ObjectPool,
    cost::{self, Cost},
    decode_and_verify_blob_frame,
};
use rayon::prelude::*;
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::atomic::Ordering::Relaxed,
    sync::atomic::{AtomicBool, AtomicU64},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::spawn_blocking,
};

pub(crate) fn validate_block_image_manifest(
    manifest: &BlockImageManifest,
    chunk_count: usize,
    max_extract_bytes: Option<u64>,
) -> Result<()> {
    if manifest.chunk_size == 0 || manifest.chunk_size > (64 << 20) {
        bail!("invalid block image chunk_size {}", manifest.chunk_size);
    }
    let cap = (chunk_count as u64).saturating_mul(manifest.chunk_size as u64);
    if manifest.total_bytes > cap {
        bail!("block image total_bytes {} exceeds chunk capacity {cap}", manifest.total_bytes);
    }
    if let Some(limit) = max_extract_bytes
        && manifest.total_bytes > limit
    {
        bail!("block image total_bytes {} exceeds extraction limit {limit}", manifest.total_bytes);
    }
    Ok(())
}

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
    fn runtime_handle(&self) -> Option<Handle> {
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
    PeerWithS3 { peer: Arc<PeerClient>, s3: Arc<S3Store> },
}

pub(crate) fn peer_client_from_cfg(
    cfg: &GlobalConfig,
    peer_url: &str,
    timeout: Option<Duration>,
) -> Result<Option<Arc<PeerClient>>> {
    let (RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url }) = RemoteTransport::parse(peer_url)? else {
        return Ok(None);
    };
    let matched = cfg.remotes.values().find(|r| r.url == peer_url);
    let c = match timeout {
        Some(t) => PeerClient::new_with_timeout(base_url, cfg.peer.clone(), t)?,
        None => PeerClient::new(base_url, cfg.peer.clone())?,
    };
    let c = match matched {
        Some(r) => {
            let tok = r.auth_token.clone().or_else(|| std::env::var("LAYR_AUTH_TOKEN").ok().filter(|s| !s.is_empty()));
            c.with_bearer_token(tok)
        }
        None => c.without_bearer_token(),
    };
    Ok(Some(Arc::new(c)))
}

pub(crate) fn peer_client_from_url(home: &Path, peer_url: &str) -> Result<Option<Arc<PeerClient>>> {
    peer_client_from_cfg(&GlobalConfig::load_or_init(home)?, peer_url, None)
}

pub(crate) use layr_net::push_tree_closure_to_peer;

impl RemoteChunkFetcher {
    pub fn from_urls(home: &Path, peer_url: Option<&str>, s3_url: Option<&str>) -> Result<Self> {
        let peer = peer_url.map(|u| peer_client_from_url(home, u)).transpose()?.flatten();
        let s3 = match s3_url.map(RemoteTransport::parse).transpose()? {
            Some(t @ RemoteTransport::S3 { .. }) => Some(Arc::new(S3Store::from_transport(&t, None)?)),
            _ => None,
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

    pub async fn fetch_batch_with_tier_async(&self, ids: &[ObjectId]) -> Result<TieredFrames> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        match self {
            Self::None => Ok(HashMap::new()),
            Self::Peer(peer) => fetch_peer_frames(peer, ids).await,
            Self::S3(s3) => Ok(fetch_s3_frames(s3, ids).await),
            Self::PeerWithS3 { peer, s3 } => {
                let mut got = fetch_peer_frames(peer, ids).await.unwrap_or_default();
                let missing: Vec<_> = ids.iter().copied().filter(|id| !got.contains_key(id)).collect();
                got.extend(fetch_s3_frames(s3, &missing).await);
                Ok(got)
            }
        }
    }

    pub fn fetch_batch_with_tier(&self, rt: &Handle, ids: &[ObjectId]) -> Result<TieredFrames> {
        rt.block_on(self.fetch_batch_with_tier_async(ids))
    }
}

/// Raw object frames keyed by id, each with the remote tier that served it.
pub type TieredFrames = HashMap<ObjectId, (Vec<u8>, FetchTier)>;

const PEER_FETCH_MAX_ATTEMPTS: usize = 5;
const PEER_FETCH_INITIAL_BACKOFF: Duration = Duration::from_millis(200);

fn is_retryable_peer_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    !["(400 ", "(401 ", "(403 ", "(404 ", "(405 "].iter().any(|s| msg.contains(s))
}

async fn retry_peer_op<T, F, Fut>(label: &str, mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut backoff = PEER_FETCH_INITIAL_BACKOFF;
    for attempt in 1..=PEER_FETCH_MAX_ATTEMPTS {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) if attempt < PEER_FETCH_MAX_ATTEMPTS && is_retryable_peer_error(&e) => {
                eprintln!("layr-node: {label} retry {attempt}/{PEER_FETCH_MAX_ATTEMPTS}: {e:#}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

async fn fetch_peer_frames(peer: &PeerClient, ids: &[ObjectId]) -> Result<TieredFrames> {
    let mut out = HashMap::with_capacity(ids.len());
    let mut rem: Vec<ObjectId> = {
        let mut seen = HashSet::with_capacity(ids.len());
        ids.iter().copied().filter(|id| seen.insert(*id)).collect()
    };
    let mut csz = rem.len().clamp(2, 512);
    while rem.len() >= 2 {
        let before = rem.len();
        let mut next = vec![];
        let mut ok_all = true;
        for chunk in rem.chunks(csz) {
            let Some((frames, absent)) = retry_peer_op("batch_get", || peer.batch_get(chunk, &[])).await? else {
                ok_all = false;
                next.extend_from_slice(chunk);
                continue;
            };
            cost::add(Cost::NetObjectsReceived, frames.len() as u64);
            let mut got = HashSet::with_capacity(frames.len());
            for (kind, id_hex, frame) in frames {
                if kind == layr_net::protocol::BATCH_KIND_BLOB
                    && let Ok(id) = ObjectId::from_hex(&id_hex)
                {
                    got.insert(id_hex);
                    out.insert(id, (frame, FetchTier::Peer));
                }
            }
            for &id in chunk {
                let hex = id.to_hex();
                if !got.contains(&hex) && !absent.contains(&hex) {
                    next.push(id);
                }
            }
        }
        let per_reply = (before - next.len()) / before.div_ceil(csz);
        rem = next;
        if !ok_all || per_reply < 2 {
            break;
        }
        csz = per_reply.min(csz);
    }
    for id in rem {
        if let Some(frame) = retry_peer_op("get_blob", || peer.get_blob(&id)).await? {
            cost::inc(Cost::NetObjectsReceived);
            out.insert(id, (frame, FetchTier::Peer));
        }
    }
    Ok(out)
}

async fn fetch_s3_frames(s3: &S3Store, ids: &[ObjectId]) -> TieredFrames {
    let sem = Arc::new(tokio::sync::Semaphore::new(16));
    let mut set = tokio::task::JoinSet::new();
    for &id in ids {
        let (s3, sem) = (s3.clone(), sem.clone());
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.ok()?;
            s3.get_blob_async(&id).await.ok().flatten().map(|frame| (id, (frame, FetchTier::S3)))
        });
    }
    let mut out = HashMap::with_capacity(ids.len());
    while let Some(res) = set.join_next().await {
        if let Ok(Some((id, val))) = res {
            out.insert(id, val);
        }
    }
    out
}

/// Verify the frame of a data chunk and return its payload.
fn decode_raw_chunk(oid: &ObjectId, frame: &[u8]) -> Result<Arc<Vec<u8>>> {
    match decode_and_verify_blob_frame(oid, frame)? {
        DecodedBlobFrame::Raw(payload) => Ok(Arc::new(payload)),
        _ => bail!("expected raw chunk frame for {oid}"),
    }
}

/// Strictly byte-bounded true-LRU chunk cache shared across all mounted trees in a
/// `layr-node-daemon` instance so multi-tree nodes never multiply RAM usage by `ro_trees`.
pub struct ChunkLru {
    cap_bytes: usize,
    total_bytes: usize,
    seq: u64,
    map: HashMap<ObjectId, (Arc<Vec<u8>>, u64)>,
    order: VecDeque<(ObjectId, u64)>,
}

impl ChunkLru {
    pub fn with_max_bytes(cap_bytes: usize) -> Self {
        let cap_bytes = cap_bytes.max(4 * 1024 * 1024);
        let est_chunks = (cap_bytes / (256 * 1024)).clamp(16, 4096);
        Self {
            cap_bytes,
            total_bytes: 0,
            seq: 0,
            map: HashMap::with_capacity(est_chunks),
            order: VecDeque::with_capacity(est_chunks),
        }
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        self.map.contains_key(id)
    }

    fn get(&mut self, id: &ObjectId) -> Option<Arc<Vec<u8>>> {
        let (data, stamp) = self.map.get_mut(id)?;
        self.seq = self.seq.wrapping_add(1);
        *stamp = self.seq;
        let out = data.clone();
        self.order.push_back((*id, self.seq));
        if self.order.len() > self.map.len().saturating_mul(2).max(256) {
            self.order.retain(|(k, s)| self.map.get(k).is_some_and(|(_, cur)| *cur == *s));
        }
        Some(out)
    }

    fn insert(&mut self, id: ObjectId, data: Arc<Vec<u8>>) {
        let added = data.len();
        if self.map.contains_key(&id) || added > self.cap_bytes {
            return;
        }
        while self.total_bytes.saturating_add(added) > self.cap_bytes
            && let Some((evicted, stamp)) = self.order.pop_front()
        {
            if self.map.get(&evicted).is_some_and(|(_, cur)| *cur == stamp)
                && let Some((removed, _)) = self.map.remove(&evicted)
            {
                self.total_bytes = self.total_bytes.saturating_sub(removed.len());
            }
        }
        self.seq = self.seq.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(added);
        self.map.insert(id, (data, self.seq));
        self.order.push_back((id, self.seq));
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
        self.bytes_fetched.fetch_add(bytes, Relaxed);
        self.remote_fetches.fetch_add(1, Relaxed);
        let tier_hits = match tier {
            FetchTier::Peer => &self.peer_hits,
            FetchTier::S3 => &self.s3_hits,
        };
        tier_hits.fetch_add(1, Relaxed);
    }

    /// Render node chunk cache and mount metrics in Prometheus text exposition format (v0.0.4).
    pub fn render_prometheus_metrics(&self, active_mounts: usize) -> String {
        let g = |a: &AtomicU64| a.load(Relaxed);
        format!(
            "# HELP layr_node_chunk_hits_total Total chunk reads satisfied by cache tier.\n\
             # TYPE layr_node_chunk_hits_total counter\n\
             layr_node_chunk_hits_total{{tier=\"ram\"}} {}\n\
             layr_node_chunk_hits_total{{tier=\"nvme\"}} {}\n\
             layr_node_chunk_hits_total{{tier=\"peer\"}} {}\n\
             layr_node_chunk_hits_total{{tier=\"s3\"}} {}\n\
             # HELP layr_node_remote_rpcs_total Total remote batch-get RPCs issued by this node.\n\
             # TYPE layr_node_remote_rpcs_total counter\n\
             layr_node_remote_rpcs_total {}\n\
             # HELP layr_node_bytes_fetched_total Total compressed chunk bytes fetched from remote tiers.\n\
             # TYPE layr_node_bytes_fetched_total counter\n\
             layr_node_bytes_fetched_total {}\n\
             # HELP layr_node_mounts_active Current number of active mounts on this node.\n\
             # TYPE layr_node_mounts_active gauge\n\
             layr_node_mounts_active {active_mounts}\n\
             # HELP layr_node_hotset_prefetched_chunks_total Total learned hot-set chunks enqueued for async prefetch.\n\
             # TYPE layr_node_hotset_prefetched_chunks_total counter\n\
             layr_node_hotset_prefetched_chunks_total {}\n",
            g(&self.mem_hits),
            g(&self.nvme_hits),
            g(&self.peer_hits),
            g(&self.s3_hits),
            g(&self.remote_rpcs),
            g(&self.bytes_fetched),
            g(&self.hotset_prefetched_chunks),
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
    data_root.join("hotsets").join(format!("{tree_id_hex}.bin"))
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
    let mut seen = HashSet::new();
    let kept: Vec<_> = paths
        .iter()
        .filter(|p| !p.is_empty() && p.len() <= u16::MAX as usize && seen.insert(p.as_str()))
        .take(HOTSET_MAX_PATHS)
        .collect();
    let mut buf = Vec::with_capacity(8 + kept.iter().map(|p| 2 + p.len()).sum::<usize>());
    buf.extend_from_slice(HOTSET_PATHS_MAGIC);
    buf.extend_from_slice(&(kept.len() as u32).to_le_bytes());
    for p in kept {
        buf.extend_from_slice(&(p.len() as u16).to_le_bytes());
        buf.extend_from_slice(p.as_bytes());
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
        let s =
            std::str::from_utf8(&bytes[pos..pos + len]).context("corrupt LHS2 hotset payload: invalid UTF-8 path")?.to_string();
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
    let (dir, file) = rel_path.split_at(rel_path.rfind('/').map_or(0, |slash| slash + 1));
    let (base, ext) = file.split_at(file.find('.').unwrap_or(file.len()));
    let (stem, hash) = base.rsplit_once('-')?;
    let is_hashed = !stem.is_empty() && hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    is_hashed.then(|| format!("{dir}{stem}.*{ext}"))
}

/// Map recorded hot chunk indices back to unique relative EROFS file paths ordered by first
/// recorded access (capped at [`HOTSET_MAX_PATHS`]).
pub fn map_chunks_to_hotset_paths(indices: &[u32], ranges: &[(String, u32, u32)]) -> Vec<String> {
    let mut rank_by_chunk: HashMap<u32, usize> = HashMap::with_capacity(indices.len());
    for (pos, &idx) in indices.iter().enumerate() {
        rank_by_chunk.entry(idx).or_insert(pos);
    }
    let mut matched: Vec<(usize, &str)> = ranges
        .iter()
        .filter_map(|(path, first, last)| {
            let rank = (*first..=*last).filter_map(|c| rank_by_chunk.get(&c)).min()?;
            Some((*rank, path.as_str()))
        })
        .collect();
    matched.sort_by_key(|(rank, _)| *rank);
    let mut seen = HashSet::new();
    matched.into_iter().map(|(_, p)| p).filter(|p| seen.insert(*p)).take(HOTSET_MAX_PATHS).map(str::to_string).collect()
}

/// Resolve cross-tree `LHS2` hot relative paths into chunk indices for a new EROFS tree (exact
/// path match first, falling back to canonical Cargo artifact stem when a crate hash changed).
pub fn resolve_hotset_paths_to_chunks(paths: &[String], ranges: &[(String, u32, u32)]) -> Vec<u32> {
    let mut exact = HashMap::with_capacity(ranges.len());
    let mut by_stem: HashMap<String, Vec<(u32, u32)>> = HashMap::new();
    for (p, first, last) in ranges {
        exact.insert(p.as_str(), (*first, *last));
        if let Some(stem) = canonical_artifact_stem(p) {
            by_stem.entry(stem).or_default().push((*first, *last));
        }
    }
    let ranges_of = |p: &String| -> &[(u32, u32)] {
        match exact.get(p.as_str()) {
            Some(range) => std::slice::from_ref(range),
            None => canonical_artifact_stem(p).and_then(|stem| by_stem.get(&stem)).map_or(&[], Vec::as_slice),
        }
    };
    let mut seen = HashSet::new();
    paths
        .iter()
        .flat_map(ranges_of)
        .flat_map(|&(first, last)| first..=last)
        .filter(|c| seen.insert(*c))
        .take(HOTSET_MAX_CHUNKS)
        .collect()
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
    let needed = 8usize.checked_add(count.saturating_mul(4)).context("corrupt hotset payload: count overflow")?;
    if bytes.len() < needed {
        bail!("corrupt hotset payload: expected {needed} bytes, got {}", bytes.len());
    }
    let mut seen = HashSet::new();
    Ok(bytes[8..needed]
        .as_chunks()
        .0
        .iter()
        .take(HOTSET_MAX_CHUNKS)
        .map(|b| u32::from_le_bytes(*b))
        .filter(|idx| seen.insert(*idx))
        .collect())
}

/// Atomically persist a learned hot-set chunk index list (tmp + `sync_all` + rename).
pub fn save_hotset_indices(path: &Path, indices: &[u32]) -> Result<()> {
    layr_objects::fsutil::write_file_atomic(path, &encode_hotset_indices(indices), "hotset", None, true)
}

/// Load a persisted hot-set chunk index list. Returns an empty `Vec` if the file does not exist.
pub fn load_hotset_indices(path: &Path) -> Result<Vec<u32>> {
    if !path.exists() {
        return Ok(vec![]);
    }
    let bytes = fs::read(path).with_context(|| format!("read hotset file {}", path.display()))?;
    decode_hotset_indices(&bytes).with_context(|| format!("decode hotset file {}", path.display()))
}

#[derive(Default)]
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
    rt: Handle,
}

impl HotsetPeerSync {
    fn publish(&self, format: &str, key: &str, payload: &[u8]) {
        let oid = ObjectId::hash_tagged(b"RAW1", payload);
        if let Err(err) = self.peer.put_action_blocking(&self.project, key, &oid, payload) {
            eprintln!("layr-node: failed to upload {format} hotset {key} to peer: {err}");
        }
    }

    fn named_file_chunks(&self) -> Option<(&str, Arc<Vec<(String, u32, u32)>>)> {
        Some((self.cache_name.as_deref()?, self.file_chunks.lock().unwrap().clone()?))
    }

    /// Hot chunk indices the cluster already learned for this tree. Without an exact `LHS1` set, the
    /// `LHS2` paths learned for the same named cache are resolved against the newly mounted EROFS
    /// tree, so the first PR after a `main` push still hits.
    fn fetch_learned(&self, tree_id_hex: &str) -> Option<Vec<u32>> {
        let fetch = |key: &str| self.peer.get_action_blocking(&self.project, key).ok().flatten().map(|(_, bytes)| bytes);
        if let Some(indices) = fetch(&hotset_action_key(tree_id_hex)).and_then(|bytes| decode_hotset_indices(&bytes).ok()) {
            return Some(indices);
        }
        let (cache_name, ranges) = self.named_file_chunks()?;
        let paths = decode_hotset_paths(&fetch(&hotset_paths_action_key(cache_name))?).ok()?;
        Some(resolve_hotset_paths_to_chunks(&paths, &ranges)).filter(|indices| !indices.is_empty())
    }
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
    pub fn with_window(tree_id_hex: impl Into<String>, data_root: impl Into<PathBuf>, window: Duration) -> Self {
        Self {
            tree_id_hex: tree_id_hex.into(),
            data_root: data_root.into(),
            window,
            recording_active: AtomicBool::new(true),
            peer_sync: None,
            state: Mutex::new(HotsetRecorderState::default()),
        }
    }

    pub fn path(&self) -> PathBuf {
        hotset_file_path(&self.data_root, &self.tree_id_hex)
    }
    pub fn window(&self) -> Duration {
        self.window
    }
    #[cfg(test)]
    pub fn is_recording(&self) -> bool {
        self.recording_active.load(Relaxed)
    }
    #[cfg(test)]
    pub fn recorded_indices(&self) -> Vec<u32> {
        self.state.lock().unwrap().order.clone()
    }

    fn spawn_peer_upload(&self, snapshot: Vec<u32>) {
        let Some(sync) = self.peer_sync.clone().filter(|_| !snapshot.is_empty()) else {
            return;
        };
        let key = hotset_action_key(&self.tree_id_hex);
        sync.rt.clone().spawn_blocking(move || {
            sync.publish("LHS1", &key, &encode_hotset_indices(&snapshot));
            if let Some((cache_name, ranges)) = sync.named_file_chunks() {
                let paths = map_chunks_to_hotset_paths(&snapshot, &ranges);
                if !paths.is_empty() {
                    sync.publish("LHS2", &hotset_paths_action_key(cache_name), &encode_hotset_paths(&paths));
                }
            }
        });
    }

    /// Record a chunk index access if still within the recording window and under the 4096-chunk cap.
    /// Returns `true` on the very first recorded access (when the lazy window timer should start).
    pub fn record(&self, chunk_idx: usize) -> bool {
        if !self.recording_active.load(Relaxed) {
            return false;
        }
        let Ok(idx_u32) = u32::try_from(chunk_idx) else {
            return false;
        };

        let mut start_timer = false;
        let to_persist: Option<Vec<u32>> = {
            let mut st = self.state.lock().unwrap();
            if st.closed {
                self.recording_active.store(false, Relaxed);
                return false;
            }
            let started_at = *st.started_at.get_or_insert_with(|| {
                start_timer = true;
                Instant::now()
            });
            let expired = started_at.elapsed() >= self.window;
            if !expired && st.seen.insert(idx_u32) {
                st.order.push(idx_u32);
            }
            if expired || st.order.len() >= HOTSET_MAX_CHUNKS {
                st.closed = true;
                self.recording_active.store(false, Relaxed);
                let unsaved = st.order.len() != st.persisted_len;
                st.persisted_len = st.order.len();
                unsaved.then(|| st.order.clone())
            } else {
                None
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
                self.recording_active.store(false, Relaxed);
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
    reply: ChunkReply,
}

type ChunkReply = oneshot::Sender<Result<Arc<Vec<u8>>>>;
type InflightMap = Arc<Mutex<HashMap<ObjectId, Vec<ChunkReply>>>>;

/// Cache tiers and single-flight state shared by page faults, the coalescing actor and hot-set prefetch.
#[derive(Clone)]
struct ChunkIo {
    pool: ObjectPool,
    fetcher: RemoteChunkFetcher,
    lru: Arc<Mutex<ChunkLru>>,
    inflight: InflightMap,
    stats: Arc<ChunkStats>,
    nvme_tx: mpsc::Sender<(ObjectId, Vec<u8>)>,
}

impl ChunkIo {
    fn lru_l(&self) -> MutexGuard<'_, ChunkLru> {
        self.lru.lock().unwrap()
    }
    fn in_ram(&self, id: &ObjectId) -> bool {
        self.lru_l().contains(id)
    }

    /// Mark up to `limit` of `candidates` that no local tier holds and nobody is fetching as in
    /// flight, and return them for [`Self::spawn_batch`].
    fn reserve_missing(&self, candidates: &[ObjectId], limit: usize) -> Vec<ObjectId> {
        let lru = self.lru_l();
        let mut inflight = self.inflight.lock().unwrap();
        let mut reserved = vec![];
        for id in candidates {
            if reserved.len() >= limit {
                break;
            }
            if lru.contains(id) || inflight.contains_key(id) || self.pool.has_blob(id) {
                continue;
            }
            inflight.insert(*id, vec![]);
            reserved.push(*id);
        }
        reserved
    }

    fn spawn_batch(&self, permit: OwnedSemaphorePermit, batch_ids: Vec<ObjectId>) {
        let io = self.clone();
        tokio::spawn(async move {
            let _permit = permit;
            io.fetch_batch(batch_ids).await;
        });
    }

    fn take_waiters(&self, id: &ObjectId) -> Vec<ChunkReply> {
        self.inflight.lock().unwrap().remove(id).unwrap_or_default()
    }

    /// Fetch in-flight chunks in one RPC, answer their waiters, then hand the frames to the NVMe worker.
    async fn fetch_batch(self, batch_ids: Vec<ObjectId>) {
        self.stats.remote_rpcs.fetch_add(1, Relaxed);
        let decoded = match self.fetcher.fetch_batch_with_tier_async(&batch_ids).await {
            Ok(frames) => spawn_blocking(move || {
                let frames: Vec<_> = frames.into_iter().collect();
                frames
                    .into_par_iter()
                    .filter_map(|(oid, (frame, tier))| Some((oid, (decode_raw_chunk(&oid, &frame).ok()?, frame, tier))))
                    .collect::<HashMap<_, _>>()
            })
            .await
            .map_err(|e| anyhow!("decode worker panicked: {e}")),
            Err(e) => Err(e),
        };
        let mut chunks = match decoded {
            Ok(chunks) => chunks,
            Err(e) => {
                for id in &batch_ids {
                    for tx in self.take_waiters(id) {
                        let _ = tx.send(Err(anyhow!("remote chunk fetch failed for {id}: {e:#}")));
                    }
                }
                return;
            }
        };
        {
            let mut lru = self.lru_l();
            for (oid, (payload, frame, tier)) in &chunks {
                self.stats.record_remote_hit(*tier, frame.len() as u64);
                lru.insert(*oid, payload.clone());
            }
        }
        for id in &batch_ids {
            let payload = chunks.get(id).map(|(payload, _, _)| payload);
            for tx in self.take_waiters(id) {
                let _ = tx.send(payload.cloned().ok_or_else(|| anyhow!("chunk {id} missing on all remotes")));
            }
        }
        for id in batch_ids {
            if let Some((_, frame, _)) = chunks.remove(&id) {
                let _ = self.nvme_tx.try_send((id, frame));
            }
        }
    }
}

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
    io: ChunkIo,
    rt: Handle,
    fetch_tx: mpsc::UnboundedSender<FetchReq>,
    hotset: Option<Arc<HotsetRecorder>>,
    pub stats: Arc<ChunkStats>,
}

impl ChunkedBlockDevice {
    pub fn new(
        manifest: BlockImageManifest,
        chunks: Vec<ObjectId>,
        pool: ObjectPool,
        fetcher: RemoteChunkFetcher,
        rt: Handle,
        mem_cache_mb: usize,
        stats: Arc<ChunkStats>,
    ) -> Self {
        let lru = Arc::new(Mutex::new(ChunkLru::with_max_bytes(mem_cache_mb.saturating_mul(1024 * 1024))));
        Self::new_with_shared_lru(manifest, chunks, pool, fetcher, rt, lru, stats)
    }

    pub fn new_with_shared_lru(
        manifest: BlockImageManifest,
        chunks: Vec<ObjectId>,
        pool: ObjectPool,
        fetcher: RemoteChunkFetcher,
        rt: Handle,
        lru: Arc<Mutex<ChunkLru>>,
        stats: Arc<ChunkStats>,
    ) -> Self {
        let chunks = Arc::new(chunks);

        // Background NVMe persistence worker (off the NBD page-fault hot path!).
        // Bounded to 128 frames (~16 MiB compressed) so bursty cold-node streaming
        // never balloons RSS into a container cgroup OOMKill.
        let (nvme_tx, mut nvme_rx) = mpsc::channel::<(ObjectId, Vec<u8>)>(128);
        let pool_bg = pool.clone();
        rt.spawn(async move {
            let mut batch = Vec::with_capacity(64);
            while nvme_rx.recv_many(&mut batch, 64).await > 0 {
                let (items, p) = (std::mem::take(&mut batch), pool_bg.clone());
                let _ = spawn_blocking(move || {
                    items.into_par_iter().for_each(|(oid, frame)| {
                        let _ = p.put_blob_raw_frame(&oid, &frame, false);
                    });
                })
                .await;
            }
        });

        // Async coalescing HTTP/2 batch-get actor
        let io = ChunkIo { pool, fetcher, lru, inflight: InflightMap::default(), stats: stats.clone(), nvme_tx };
        let (fetch_tx, fetch_rx) = mpsc::unbounded_channel::<FetchReq>();
        rt.spawn(run_coalescing_fetcher(fetch_rx, chunks.clone(), io.clone()));

        Self { manifest, chunks, io, rt, fetch_tx, hotset: None, stats }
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
        self.with_hotset_window_and_peer(tree_id_hex, data_root, HOTSET_RECORD_WINDOW, project, cache_name)
    }

    #[cfg(test)]
    pub fn with_hotset(self, tree_id_hex: impl Into<String>, data_root: impl Into<PathBuf>) -> Self {
        self.with_hotset_window_and_peer(tree_id_hex, data_root, HOTSET_RECORD_WINDOW, None, None)
    }

    #[cfg(test)]
    pub fn with_hotset_window(self, tree_id_hex: impl Into<String>, data_root: impl Into<PathBuf>, window: Duration) -> Self {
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
        let non_empty = |s: Option<&str>| s.map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string);
        if let (Some(peer), Some(project)) = (self.io.fetcher.peer_client(), non_empty(project)) {
            recorder.peer_sync = Some(HotsetPeerSync {
                peer,
                project,
                cache_name: non_empty(cache_name),
                file_chunks: Arc::default(),
                rt: self.rt.clone(),
            });
        }
        self.hotset = Some(Arc::new(recorder));
        self
    }

    /// Parse the already-prefetched EROFS metadata prefix (`0..metadata_chunks`) in RAM and attach
    /// the `(rel_path, first_chunk, last_chunk)` index for cross-tree `LHS2` hot-set translation.
    pub fn attach_erofs_metadata_index(&self) {
        let Some(sync) = self.hotset.as_ref().and_then(|rec| rec.peer_sync.as_ref()) else {
            return;
        };
        if sync.cache_name.is_none() || self.manifest.metadata_chunks == 0 {
            return;
        }
        let count = self.manifest.metadata_chunks.min(self.chunks.len());
        let mut meta_bytes = Vec::with_capacity(count * self.manifest.chunk_size);
        for oid in &self.chunks[..count] {
            let cached = self.io.lru_l().get(oid);
            match cached.map_or_else(|| self.io.pool.get_blob(oid).map(Arc::new), Ok) {
                Ok(buf) => meta_bytes.extend_from_slice(&buf),
                Err(_) => return,
            }
        }
        if let Ok(ranges) = erofs_file_chunk_ranges(&meta_bytes, self.manifest.chunk_size)
            && !ranges.is_empty()
        {
            *sync.file_chunks.lock().unwrap() = Some(Arc::new(ranges));
        }
    }

    /// Record a chunk index access in the attached hot-set recorder (if within the learning window).
    pub fn record_chunk_access(&self, chunk_idx: usize) {
        if let Some(ref rec) = self.hotset
            && rec.record(chunk_idx)
        {
            let (weak, win) = (Arc::downgrade(rec), rec.window());
            self.rt.spawn(async move {
                tokio::time::sleep(win).await;
                if let Some(r) = weak.upgrade() {
                    let _ = spawn_blocking(move || r.flush()).await;
                }
            });
        }
    }

    /// Persist the currently learned hot-set chunk indices atomically and close the recording window.
    pub fn flush_hotset(&self) -> Result<usize> {
        self.hotset.as_ref().map_or(Ok(0), |r| r.flush())
    }
    /// Atomically persist the currently learned hot-set snapshot without closing the window.
    pub fn persist_hotset_snapshot(&self) -> Result<usize> {
        self.hotset.as_ref().map_or(Ok(0), |r| r.persist_snapshot())
    }

    #[cfg(test)]
    pub fn load_learned_hotset(&self) -> Result<Vec<usize>> {
        let Some(ref rec) = self.hotset else {
            return Ok(vec![]);
        };
        let raw = load_hotset_indices(&rec.path())?;
        Ok(raw.into_iter().map(|i| i as usize).filter(|&i| i < self.chunks.len()).collect())
    }

    #[cfg(test)]
    pub fn is_chunk_in_ram(&self, chunk_idx: usize) -> bool {
        let Some(&oid) = self.chunks.get(chunk_idx) else {
            return false;
        };
        self.io.in_ram(&oid)
    }

    /// Eagerly prefetch the leading metadata chunks (EROFS superblock + inodes + dirents) in a
    /// pipelined `batch-get` RPC with parallel `rayon` zstd decompression.
    pub fn prefetch_metadata(&self) -> Result<usize> {
        let count = self.manifest.metadata_chunks.min(self.chunks.len());
        let missing: Vec<_> =
            self.chunks[..count].iter().copied().filter(|id| !self.io.pool.has_blob(id) && !self.io.in_ram(id)).collect();
        let mut fetched = 0usize;
        for batch in missing.chunks(64) {
            let frames: Vec<_> = self.io.fetcher.fetch_batch_with_tier(&self.rt, batch)?.into_iter().collect();
            let decoded: Vec<Result<_>> = frames
                .into_par_iter()
                .map(|(oid, (frame, tier))| Ok((oid, decode_raw_chunk(&oid, &frame)?, frame, tier)))
                .collect();
            for item in decoded {
                let (oid, payload, frame, tier) = item?;
                self.stats.record_remote_hit(tier, frame.len() as u64);
                self.io.lru_l().insert(oid, payload);
                let _ = self.io.nvme_tx.try_send((oid, frame));
                fetched += 1;
            }
        }
        Ok(fetched)
    }

    /// Load `<data_root>/hotsets/<tree_id_hex>.bin` first and enqueue those learned hot chunk IDs
    /// for immediate async prefetch (incrementing `stats.hotset_prefetched_chunks`), falling back
    /// to / complementing static hot-tier heuristics (`metadata_chunks..hot_data_chunks`).
    ///
    /// Returns the ordered list of learned hot-set chunk indices enqueued for prefetch.
    pub fn prefetch_hot_chunks(&self) -> Vec<usize> {
        let mut seen = HashSet::new();
        let mut learned_indices = vec![];
        if let Some(ref rec) = self.hotset
            && let Ok(saved) = load_hotset_indices(&rec.path())
        {
            learned_indices = saved
                .into_iter()
                .map(|i| i as usize)
                .filter(|&i| i < self.chunks.len() && seen.insert(i) && !self.io.in_ram(&self.chunks[i]))
                .collect();
        }
        self.stats.hotset_prefetched_chunks.fetch_add(learned_indices.len() as u64, Relaxed);
        let mut learned_ids: Vec<_> = learned_indices.iter().map(|&idx| self.chunks[idx]).collect();

        // Complement / fall back to existing static Tier-0 + Tier-1 hot-data heuristics.
        let start = self.manifest.metadata_chunks.min(self.chunks.len());
        let end = self.manifest.hot_data_chunks.min(self.chunks.len());
        let heuristic_ids: Vec<_> = (start..end).filter(|&i| seen.insert(i)).map(|i| self.chunks[i]).collect();

        // Without a local hot set, ask the peer for the one the cluster already learned.
        let remote_hotset = self.hotset.clone().filter(|rec| learned_ids.is_empty() && rec.peer_sync.is_some());
        if learned_ids.is_empty() && heuristic_ids.is_empty() && remote_hotset.is_none() {
            return learned_indices;
        }

        let (io, chunks) = (self.io.clone(), self.chunks.clone());
        self.rt.spawn(async move {
            if let Some(rec) = remote_hotset {
                let fetched = spawn_blocking(move || {
                    let indices = rec.peer_sync.as_ref()?.fetch_learned(&rec.tree_id_hex)?;
                    let _ = save_hotset_indices(&rec.path(), &indices);
                    Some(indices)
                })
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
                let mut remote_seen = HashSet::new();
                learned_ids = fetched
                    .into_iter()
                    .map(|i| i as usize)
                    .filter(|&i| i < chunks.len() && remote_seen.insert(i))
                    .map(|i| chunks[i])
                    .filter(|oid| !io.in_ram(oid))
                    .collect();
                io.stats.hotset_prefetched_chunks.fetch_add(learned_ids.len() as u64, Relaxed);
            }

            // 1. Warm learned hot-set chunks that already reside in local NVMe into RAM LRU.
            let local_warm: Vec<_> = learned_ids.iter().copied().filter(|oid| !io.in_ram(oid) && io.pool.has_blob(oid)).collect();
            if !local_warm.is_empty() {
                let (pool, lru) = (io.pool.clone(), io.lru.clone());
                let _ = spawn_blocking(move || {
                    for oid in local_warm {
                        if let Ok(data) = pool.get_blob(&oid) {
                            lru.lock().unwrap().insert(oid, Arc::new(data));
                        }
                    }
                })
                .await;
            }

            // 2. Fetch any remaining missing chunks (learned hot-set first, then heuristic tier)
            //    from remote peer / S3 in pipelined batches of 32.
            let sem = Arc::new(Semaphore::new(6));
            let all_ids = [learned_ids, heuristic_ids].concat();
            for batch in all_ids.chunks(32) {
                let to_fetch = io.reserve_missing(batch, batch.len());
                if to_fetch.is_empty() {
                    continue;
                }
                let Ok(permit) = sem.clone().acquire_owned().await else { break };
                io.spawn_batch(permit, to_fetch);
            }
        });

        learned_indices
    }

    pub fn load_chunk(&self, chunk_idx: usize) -> Result<Arc<Vec<u8>>> {
        let id = *self
            .chunks
            .get(chunk_idx)
            .ok_or_else(|| anyhow!("chunk index {chunk_idx} out of bounds ({})", self.chunks.len()))?;

        // Record access during the initial hot-set learning window (relaxed atomic no-op once closed).
        self.record_chunk_access(chunk_idx);

        // Tier 1: RAM LRU (fast path, zero actor hop)
        if let Some(hit) = self.io.lru_l().get(&id) {
            self.stats.mem_hits.fetch_add(1, Relaxed);
            return Ok(hit);
        }

        // Tier 2: Local NVMe ObjectPool
        if self.io.pool.has_blob(&id) {
            let data = Arc::new(self.io.pool.get_blob(&id)?);
            self.stats.nvme_hits.fetch_add(1, Relaxed);
            self.io.lru_l().insert(id, data.clone());
            return Ok(data);
        }

        // Tier 3: Coalescing async batcher (dedup + micro-batch + parallel zstd + async NVMe)
        let (tx, rx) = oneshot::channel();
        self.fetch_tx.send(FetchReq { id, chunk_idx, reply: tx }).map_err(|_| anyhow!("chunk fetcher actor shut down"))?;
        rx.blocking_recv().map_err(|_| anyhow!("chunk fetcher dropped reply for {id}"))?
    }
}

/// Demand faults collected for one RPC, with the chunk index span they cover.
struct CoalescedBatch {
    ids: Vec<ObjectId>,
    min_idx: usize,
    last_idx: usize,
}

impl CoalescedBatch {
    fn is_full(&self) -> bool {
        self.ids.len() >= MAX_COALESCE_BATCH
    }

    fn add(&mut self, io: &ChunkIo, req: FetchReq) {
        // Re-check RAM LRU first (a previous batch might have just resolved this chunk)
        if let Some(hit) = io.lru_l().get(&req.id) {
            io.stats.mem_hits.fetch_add(1, Relaxed);
            let _ = req.reply.send(Ok(hit));
            return;
        }
        let mut inflight = io.inflight.lock().unwrap();
        if let Some(waiters) = inflight.get_mut(&req.id) {
            // Already in flight (either demand or prefetched neighbor) -> zero duplicate fetch!
            waiters.push(req.reply);
            return;
        }
        inflight.insert(req.id, vec![req.reply]);
        self.ids.push(req.id);
        self.min_idx = self.min_idx.min(req.chunk_idx);
        self.last_idx = self.last_idx.max(req.chunk_idx);
    }
}

async fn run_coalescing_fetcher(mut rx: mpsc::UnboundedReceiver<FetchReq>, chunks: Arc<Vec<ObjectId>>, io: ChunkIo) {
    let sem = Arc::new(Semaphore::new(MAX_INFLIGHT_RPCS));
    let mut prev_tail_idx = None;
    let mut seq_window: usize = RANDOM_PREFETCH_NEIGHBORS;

    while let Some(first) = rx.recv().await {
        let mut batch =
            CoalescedBatch { ids: Vec::with_capacity(MAX_COALESCE_BATCH), min_idx: first.chunk_idx, last_idx: first.chunk_idx };
        batch.add(&io, first);

        // Drain any immediately pending requests without sleeping
        while !batch.is_full()
            && let Ok(req) = rx.try_recv()
        {
            batch.add(&io, req);
        }
        if batch.ids.is_empty() {
            continue;
        }

        // Brief 1.2 ms coalescing window to bundle bursty rustc/ld faults into one HTTP/2 batch-get
        let deadline = tokio::time::Instant::now() + COALESCE_WINDOW;
        while !batch.is_full()
            && let Ok(Some(req)) = tokio::time::timeout_at(deadline, rx.recv()).await
        {
            batch.add(&io, req);
        }

        // Adaptive sequential read-ahead: ramp 4 -> 8 -> 16 -> 32 -> 48 chunks on sequential
        // reads (e.g. rustc .rlib / linker scans), drop to 2 chunks on random faults.
        let CoalescedBatch { mut ids, min_idx, last_idx } = batch;
        let is_sequential = prev_tail_idx.is_some_and(|p| min_idx > p && min_idx <= p.saturating_add(seq_window.max(8) + 4))
            || (ids.len() >= 2 && last_idx.saturating_sub(min_idx) <= ids.len() + 2);
        seq_window = if is_sequential { (seq_window.max(2) * 2).min(MAX_SEQ_READAHEAD) } else { RANDOM_PREFETCH_NEIGHBORS };
        prev_tail_idx = Some(last_idx);

        let end_idx = (last_idx + 1 + seq_window).min(chunks.len());
        ids.extend(io.reserve_missing(&chunks[last_idx + 1..end_idx], MAX_COALESCE_BATCH - ids.len()));

        let Ok(permit) = sem.clone().acquire_owned().await else { break };
        io.spawn_batch(permit, ids);
    }
}

impl BlockBackend for ChunkedBlockDevice {
    fn total_bytes(&self) -> u64 {
        self.manifest.total_bytes
    }
    fn read_only(&self) -> bool {
        true
    }
    fn runtime_handle(&self) -> Option<Handle> {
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
    state: Mutex<CowState>,
}

struct CowState {
    file: File,
    /// Maps base block index -> slot index inside `file`.
    map: HashMap<u64, u64>,
    next_slot: u64,
}

impl CowBlockDevice {
    fn state_l(&self) -> MutexGuard<'_, CowState> {
        self.state.lock().unwrap()
    }
    pub fn create(base: Arc<ChunkedBlockDevice>, cow_path: PathBuf) -> Result<Self> {
        if let Some(parent) = cow_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&cow_path)
            .with_context(|| format!("create CoW block store {}", cow_path.display()))?;
        let block_size = base.manifest.chunk_size;
        Ok(Self { base, block_size, state: Mutex::new(CowState { file, map: HashMap::new(), next_slot: 0 }) })
    }

    #[cfg(test)]
    pub fn dirty_block_count(&self) -> usize {
        self.state_l().map.len()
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
            let st = self.state_l();
            if let Some(slot) = st.map.get(&blk_idx) {
                #[cfg(unix)]
                st.file.read_exact_at(&mut buf[..take], slot * bs + in_blk as u64)?;
                #[cfg(not(unix))]
                file_read_exact_at(&st.file, &mut buf[..take], slot * bs + in_blk as u64)?;
            } else {
                drop(st);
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

            let mut st = self.state_l();
            let slot = if let Some(&existing) = st.map.get(&blk_idx) {
                existing
            } else {
                // Copy-on-write ONLY this single 64 KiB block!
                let mut full_blk = vec![0u8; self.block_size];
                if take < self.block_size {
                    drop(st);
                    self.base.read_at(blk_idx * bs, &mut full_blk)?;
                    st = self.state_l();
                }
                if let Some(&existing) = st.map.get(&blk_idx) {
                    existing
                } else {
                    let s = st.next_slot;
                    st.next_slot += 1;
                    #[cfg(unix)]
                    st.file.write_all_at(&full_blk, s * bs)?;
                    #[cfg(not(unix))]
                    file_write_all_at(&st.file, &full_blk, s * bs)?;
                    st.map.insert(blk_idx, s);
                    s
                }
            };
            #[cfg(unix)]
            st.file.write_all_at(&data[..take], slot * bs + in_blk as u64)?;
            #[cfg(not(unix))]
            file_write_all_at(&st.file, &data[..take], slot * bs + in_blk as u64)?;

            data = &data[take..];
            pos += take as u64;
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        self.state_l().file.sync_data()?;
        Ok(())
    }

    fn runtime_handle(&self) -> Option<Handle> {
        self.base.runtime_handle()
    }
}

#[cfg(windows)]
fn file_io_all(
    n: usize,
    mut off: u64,
    eof: std::io::ErrorKind,
    mut step: impl FnMut(usize, u64) -> std::io::Result<usize>,
) -> std::io::Result<()> {
    let mut pos = 0;
    while pos < n {
        match step(pos, off) {
            Ok(0) => return Err(std::io::Error::from(eof)),
            Ok(k) => {
                pos += k;
                off += k as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn file_read_exact_at(file: &File, buf: &mut [u8], off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    file_io_all(buf.len(), off, std::io::ErrorKind::UnexpectedEof, |p, o| file.seek_read(&mut buf[p..], o))
}

#[cfg(windows)]
fn file_write_all_at(file: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    file_io_all(buf.len(), off, std::io::ErrorKind::WriteZero, |p, o| file.seek_write(&buf[p..], o))
}

#[cfg(test)]
mod push_closure_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn push_tree_closure_handles_incomplete_has_404_batch_and_missing_local_frame() {
        let tmp = std::env::temp_dir().join(format!("layr-push-closure-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let cfg = GlobalConfig::load_or_init(&tmp).unwrap();
        let pool = ObjectPool::open(tmp.join("objects")).unwrap();
        let b1 = pool.put_blob(b"hello-world").unwrap();
        let mut tree = layr_objects::Tree::default();
        tree.entries.insert(
            "a.txt".into(),
            layr_objects::TreeEntry {
                name: "a.txt".into(),
                kind: layr_objects::EntryKind::File,
                mode: 0o644,
                size: 11,
                mtime: 1,
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(b1),
                symlink_target: None,
            },
        );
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
                        let (st, body) = if line.starts_with("POST /v2/objects/has ") {
                            (200, has_body)
                        } else if line.starts_with("POST /v2/objects/batch-put ") {
                            bh.fetch_add(1, Relaxed);
                            (batch_status, "{}")
                        } else if line.starts_with("PUT /v2/objects/blob/") {
                            ph.fetch_add(1, Relaxed);
                            (200, "{}")
                        } else {
                            (404, "{}")
                        };
                        let _ =
                            write!(s, "HTTP/1.1 {st} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    });
                }
            });
            (format!("http://{addr}"), batch_hits, put_hits)
        };
        let mk_client = |url: String| Arc::new(PeerClient::new(url, cfg.peer.clone()).unwrap());

        // 1. Incomplete `has` reply (`have_blobs: []`, absent `missing_blobs`) still uploads all objects.
        let (u1, bh1, ph1) = spawn_peer(r#"{"have_blobs":[]}"#, 200);
        assert_eq!(push_tree_closure_to_peer(&pool, mk_client(u1), tree_id, None).unwrap(), 2);
        assert_eq!((bh1.load(Relaxed), ph1.load(Relaxed)), (1, 0));

        // 2. Unsupported `batch-put` (404) falls back to individual PUTs.
        let (u2, bh2, ph2) = spawn_peer(r#"{"have_blobs":[]}"#, 404);
        assert_eq!(push_tree_closure_to_peer(&pool, mk_client(u2), tree_id, None).unwrap(), 2);
        assert_eq!((bh2.load(Relaxed), ph2.load(Relaxed)), (1, 2));

        // 3. Fully present `have_blobs` skips upload cleanly.
        let both = Box::leak(format!(r#"{{"have_blobs":["{}","{}"]}}"#, tree_id.to_hex(), b1.to_hex()).into_boxed_str());
        let (u3, bh3, ph3) = spawn_peer(both, 200);
        assert_eq!(push_tree_closure_to_peer(&pool, mk_client(u3), tree_id, None).unwrap(), 0);
        assert_eq!((bh3.load(Relaxed), ph3.load(Relaxed)), (0, 0));

        // 4. Missing local blob frame returns Err instead of silently skipping.
        fs::remove_file(pool.blob_path(&b1)).unwrap();
        let (u4, _, _) = spawn_peer(r#"{"have_blobs":[]}"#, 200);
        assert!(push_tree_closure_to_peer(&pool, mk_client(u4), tree_id, None).is_err());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn concurrent_cow_writes_to_same_unallocated_block_preserve_both_halves() {
        let dir = std::env::temp_dir().join(format!("layr-cow-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (img, pool) = (dir.join("base.ext4"), ObjectPool::open(dir.join("pool")).unwrap());
        fs::write(&img, vec![0xAAu8; 256 * 1024]).unwrap();
        let rep = crate::erofs::build_raw_ext4_tree_to_pool(&img, 1, 64 * 1024, &pool).unwrap();
        let cm = pool.get_chunk_manifest(&rep.image_oid).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let base = Arc::new(ChunkedBlockDevice::new(
            rep.manifest,
            cm.chunks,
            pool,
            RemoteChunkFetcher::None,
            rt.handle().clone(),
            32,
            Arc::new(ChunkStats::default()),
        ));
        let cow = Arc::new(CowBlockDevice::create(base, dir.join("cow.bin")).unwrap());
        let (c1, c2) = (cow.clone(), cow.clone());
        let t1 = std::thread::spawn(move || c1.write_at(0, &[0x11u8; 4096]).unwrap());
        let t2 = std::thread::spawn(move || c2.write_at(4096, &[0x22u8; 4096]).unwrap());
        t1.join().unwrap();
        t2.join().unwrap();
        assert_eq!(cow.dirty_block_count(), 1);
        let mut out = vec![0u8; 12288];
        cow.read_at(0, &mut out).unwrap();
        assert_eq!(&out[..4096], &[0x11u8; 4096]);
        assert_eq!(&out[4096..8192], &[0x22u8; 4096]);
        assert_eq!(&out[8192..], &[0xAAu8; 4096]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunk_lru_order_is_bounded_on_repeated_hits() {
        let mut l = ChunkLru::with_max_bytes(64 << 20);
        let id = ObjectId::hash_tagged(b"RAW1", b"hot");
        l.insert(id, Arc::new(vec![0u8; 4096]));
        for _ in 0..500_000u32 {
            assert!(l.get(&id).is_some());
        }
        assert!(l.order.len() < 1024, "expected bounded order queue, got {}", l.order.len());
        // Oversized entry (> cap_bytes) must be skipped without evicting existing entries.
        let huge = ObjectId::hash_tagged(b"RAW1", b"huge");
        l.insert(huge, Arc::new(vec![0u8; (64 << 20) + 1]));
        assert!(l.contains(&id), "oversized entry must not evict live cache entries");
        assert!(!l.contains(&huge), "oversized entry must not be admitted");
    }

    #[test]
    fn peer_client_from_cfg_omits_bearer_token_for_unconfigured_peer() {
        let dir = std::env::temp_dir().join(format!("layr-bs-auth-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut cfg = GlobalConfig::load_or_init(&dir).unwrap();
        cfg.remotes.insert(
            "trusted".into(),
            layr_core::RemotePolicyConfig {
                url: "http://127.0.0.1:9900".into(),
                auth_token: Some("secret-tok".into()),
                ..Default::default()
            },
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = std::io::Read::read(&mut s, &mut buf).unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            let body = r#"{"ok":true,"peer_id":"p","version":"2","protocol":"2.2"}"#;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = std::io::Write::write_all(&mut s, resp.as_bytes());
            raw
        });
        let untrusted_url = format!("http://{addr}");
        let client = peer_client_from_cfg(&cfg, &untrusted_url, Some(Duration::from_secs(5))).unwrap().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _ = rt.block_on(client.health());
        let received = server.join().unwrap();
        assert!(!received.contains("authorization:"), "unconfigured peer must not receive bearer token: {received}");
        let _ = fs::remove_dir_all(&dir);
    }
}
