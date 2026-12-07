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

use crate::erofs::BlockImageManifest;
use anyhow::{anyhow, bail, Context, Result};
use layr_core::GlobalConfig;
use layr_net::{PeerClient, RemoteTransport, S3Store};
use layr_objects::{decode_and_verify_blob_frame, DecodedBlobFrame, ObjectId, ObjectPool};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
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

impl RemoteChunkFetcher {
    pub fn from_urls(
        home: &Path,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
    ) -> Result<Self> {
        let cfg = GlobalConfig::load_or_init(home)?;
        let peer = if let Some(u) = peer_url {
            let t = RemoteTransport::parse(u)?;
            let tok = cfg
                .remotes
                .values()
                .find(|r| r.url == u)
                .and_then(|r| r.auth_token.clone())
                .or_else(|| std::env::var("LAYR_AUTH_TOKEN").ok().filter(|s| !s.is_empty()));
            match t {
                RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
                    Some(Arc::new(PeerClient::new(base_url, cfg.peer)?.with_bearer_token(tok)))
                }
                _ => None,
            }
        } else {
            None
        };
        let s3 = if let Some(u) = s3_url {
            let t = RemoteTransport::parse(u)?;
            match t {
                RemoteTransport::S3 { .. } => Some(Arc::new(S3Store::from_transport(&t, None)?)),
                _ => None,
            }
        } else {
            None
        };
        Ok(match (peer, s3) {
            (Some(p), Some(s)) => Self::PeerWithS3 { peer: p, s3: s },
            (Some(p), None) => Self::Peer(p),
            (None, Some(s)) => Self::S3(s),
            (None, None) => Self::None,
        })
    }

    pub async fn fetch_batch_async(&self, ids: &[ObjectId]) -> Result<HashMap<ObjectId, Vec<u8>>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let hexes: Vec<String> = ids.iter().map(|id| id.to_hex()).collect();
        match self {
            Self::None => Ok(HashMap::new()),
            Self::Peer(peer) => fetch_peer_frames_async(peer, &hexes).await,
            Self::S3(s3) => fetch_s3_frames_async(s3, ids).await,
            Self::PeerWithS3 { peer, s3 } => {
                let mut got = fetch_peer_frames_async(peer, &hexes).await.unwrap_or_default();
                let missing: Vec<ObjectId> =
                    ids.iter().copied().filter(|id| !got.contains_key(id)).collect();
                if !missing.is_empty() {
                    if let Ok(extra) = fetch_s3_frames_async(s3, &missing).await {
                        got.extend(extra);
                    }
                }
                Ok(got)
            }
        }
    }

    pub fn fetch_batch(&self, rt: &tokio::runtime::Handle, ids: &[ObjectId]) -> Result<HashMap<ObjectId, Vec<u8>>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        rt.block_on(self.fetch_batch_async(ids))
    }
}

async fn fetch_peer_frames_async(
    peer: &Arc<PeerClient>,
    hexes: &[String],
) -> Result<HashMap<ObjectId, Vec<u8>>> {
    let res = peer.batch_get(hexes, &[]).await?;
    let mut out = HashMap::new();
    if let Some(batch) = res {
        for (kind, id_hex, frame) in batch {
            if kind == layr_net::protocol::BATCH_KIND_BLOB {
                if let Ok(oid) = ObjectId::from_hex(&id_hex) {
                    out.insert(oid, frame);
                }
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

struct ChunkLru {
    cap_chunks: usize,
    map: HashMap<ObjectId, Arc<Vec<u8>>>,
    order: VecDeque<ObjectId>,
}

impl ChunkLru {
    fn new(cap_chunks: usize) -> Self {
        Self {
            cap_chunks: cap_chunks.max(16),
            map: HashMap::with_capacity(cap_chunks.min(4096)),
            order: VecDeque::with_capacity(cap_chunks.min(4096)),
        }
    }

    fn get(&self, id: &ObjectId) -> Option<Arc<Vec<u8>>> {
        self.map.get(id).cloned()
    }

    fn insert(&mut self, id: ObjectId, data: Arc<Vec<u8>>) {
        if self.map.contains_key(&id) {
            return;
        }
        while self.map.len() >= self.cap_chunks {
            if let Some(evicted) = self.order.pop_front() {
                self.map.remove(&evicted);
            } else {
                break;
            }
        }
        self.map.insert(id, data);
        self.order.push_back(id);
    }
}

#[derive(Default)]
pub struct ChunkStats {
    pub mem_hits: AtomicU64,
    pub nvme_hits: AtomicU64,
    pub remote_fetches: AtomicU64,
    pub bytes_fetched: AtomicU64,
}

struct FetchReq {
    id: ObjectId,
    chunk_idx: usize,
    reply: oneshot::Sender<Result<Arc<Vec<u8>>>>,
}

type InflightMap = Arc<Mutex<HashMap<ObjectId, Vec<oneshot::Sender<Result<Arc<Vec<u8>>>>>>>>;

const COALESCE_WINDOW: Duration = Duration::from_micros(1200);
const MAX_COALESCE_BATCH: usize = 32;
const MAX_INFLIGHT_RPCS: usize = 8;
const SEQ_PREFETCH_NEIGHBORS: usize = 6;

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
        let cap_chunks = ((mem_cache_mb * 1024 * 1024) / manifest.chunk_size.max(4096)).max(64);
        let chunks = Arc::new(chunks);
        let lru = Arc::new(Mutex::new(ChunkLru::new(cap_chunks)));
        let inflight: InflightMap = Arc::new(Mutex::new(HashMap::new()));

        // Background NVMe persistence worker (off the NBD page-fault hot path!)
        let (nvme_tx, mut nvme_rx) = mpsc::channel::<(ObjectId, Vec<u8>)>(2048);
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
            stats,
        }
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

    /// Stream Tier-0 + Tier-1 hot data chunks (e.g. Cargo `.fingerprint/**`, `*.rmeta`, `*.d`)
    /// asynchronously in the background right after mount so Cargo's initial scan and metadata
    /// loads hit RAM with zero network RTTs.
    pub fn spawn_prefetch_hot_data(&self) {
        let start = self.manifest.metadata_chunks.min(self.chunks.len());
        let end = self.manifest.hot_data_chunks.min(self.chunks.len());
        if end <= start {
            return;
        }
        let ids: Vec<ObjectId> = self.chunks[start..end].to_vec();
        let pool = self.pool.clone();
        let fetcher = self.fetcher.clone();
        let lru = self.lru.clone();
        let inflight = self.inflight.clone();
        let stats = self.stats.clone();
        let nvme_tx = self.nvme_tx.clone();
        self.rt.spawn(async move {
            let sem = Arc::new(Semaphore::new(6));
            for batch in ids.chunks(32) {
                let mut to_fetch = Vec::with_capacity(batch.len());
                {
                    let lru_g = lru.lock().unwrap();
                    let mut inf_g = inflight.lock().unwrap();
                    for &oid in batch {
                        if lru_g.get(&oid).is_some() || pool.has_blob(&oid) || inf_g.contains_key(&oid) {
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
                let f = fetcher.clone();
                let l = lru.clone();
                let inf = inflight.clone();
                let st = stats.clone();
                let nv = nvme_tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    execute_remote_batch(to_fetch, f, l, inf, st, nv).await;
                });
            }
        });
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
            let frames = self.fetcher.fetch_batch(&self.rt, batch)?;
            let frame_vec: Vec<(ObjectId, Vec<u8>)> = frames.into_iter().collect();
            let decoded: Vec<Result<(ObjectId, Vec<u8>, Vec<u8>)>> = frame_vec
                .into_par_iter()
                .map(|(oid, frame)| {
                    match decode_and_verify_blob_frame(&oid, &frame)? {
                        DecodedBlobFrame::Raw(payload) => Ok((oid, payload, frame)),
                        _ => bail!("expected raw chunk frame for {oid}"),
                    }
                })
                .collect();
            for item in decoded {
                let (oid, payload, frame) = item?;
                self.stats
                    .bytes_fetched
                    .fetch_add(frame.len() as u64, Ordering::Relaxed);
                self.stats.remote_fetches.fetch_add(1, Ordering::Relaxed);
                self.lru.lock().unwrap().insert(oid, Arc::new(payload));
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

    while let Some(first) = rx.recv().await {
        let mut batch_ids: Vec<ObjectId> = Vec::with_capacity(MAX_COALESCE_BATCH);
        let mut batch_seen: HashSet<ObjectId> = HashSet::with_capacity(MAX_COALESCE_BATCH);
        let mut last_idx = first.chunk_idx;

        let mut try_enqueue = |req: FetchReq,
                               batch_ids: &mut Vec<ObjectId>,
                               batch_seen: &mut HashSet<ObjectId>,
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
                *last_idx = req.chunk_idx;
            }
        };

        try_enqueue(first, &mut batch_ids, &mut batch_seen, &mut last_idx);

        // Drain any immediately pending requests without sleeping
        while batch_ids.len() < MAX_COALESCE_BATCH {
            match rx.try_recv() {
                Ok(req) => try_enqueue(req, &mut batch_ids, &mut batch_seen, &mut last_idx),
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
                        try_enqueue(req, &mut batch_ids, &mut batch_seen, &mut last_idx);
                    }
                    _ => break,
                }
            }
        }

        if batch_ids.is_empty() {
            continue;
        }

        // For small sequential reads, opportunistically prefetch up to `SEQ_PREFETCH_NEIGHBORS`
        // sequential chunks AND register them in `inflight` so concurrent faults never re-fetch!
        if batch_ids.len() <= 16 {
            let end_idx = (last_idx + 1 + SEQ_PREFETCH_NEIGHBORS).min(chunks.len());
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
        let f = fetcher.clone();
        let l = lru.clone();
        let inf = inflight.clone();
        let st = stats.clone();
        let nv = nvme_tx.clone();
        rt.spawn(async move {
            let _permit = permit;
            execute_remote_batch(batch_ids, f, l, inf, st, nv).await;
        });
    }
}

async fn execute_remote_batch(
    batch_ids: Vec<ObjectId>,
    fetcher: RemoteChunkFetcher,
    lru: Arc<Mutex<ChunkLru>>,
    inflight: InflightMap,
    stats: Arc<ChunkStats>,
    nvme_tx: mpsc::Sender<(ObjectId, Vec<u8>)>,
) {
    let fetch_res = fetcher.fetch_batch_async(&batch_ids).await;
    let decoded_map: Result<HashMap<ObjectId, (Arc<Vec<u8>>, Vec<u8>)>> = match fetch_res {
        Ok(frames) => {
            let frame_vec: Vec<(ObjectId, Vec<u8>)> = frames.into_iter().collect();
            tokio::task::spawn_blocking(move || {
                let decoded: Vec<Option<(ObjectId, Arc<Vec<u8>>, Vec<u8>)>> = frame_vec
                    .into_par_iter()
                    .map(|(oid, frame)| {
                        if let Ok(DecodedBlobFrame::Raw(payload)) =
                            decode_and_verify_blob_frame(&oid, &frame)
                        {
                            Some((oid, Arc::new(payload), frame))
                        } else {
                            None
                        }
                    })
                    .collect();
                let mut map = HashMap::with_capacity(decoded.len());
                for item in decoded.into_iter().flatten() {
                    map.insert(item.0, (item.1, item.2));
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
                for (&oid, (arc, frame)) in &map {
                    stats
                        .bytes_fetched
                        .fetch_add(frame.len() as u64, Ordering::Relaxed);
                    stats.remote_fetches.fetch_add(1, Ordering::Relaxed);
                    lru_g.insert(oid, arc.clone());
                }
            }

            let mut to_persist: Vec<(ObjectId, Vec<u8>)> = Vec::with_capacity(map.len());
            for id in batch_ids {
                let waiters = inflight.lock().unwrap().remove(&id).unwrap_or_default();
                if let Some((arc, frame)) = map.remove(&id) {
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
