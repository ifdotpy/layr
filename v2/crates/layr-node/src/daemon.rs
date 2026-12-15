//! `layr-node-daemon` — per-node EKS AL2023 DaemonSet exposing instant `<100ms` CoW mounts
//! (`EROFS + NBD + overlayfs` for `target/` & datasets, 64 KiB block-CoW `ext4 + NBD` for
//! `PGDATA`, and 32-byte `freeze` handoff / `debug freeze` crash snapshots) over a Unix socket.

use crate::block_store::{
    BlockBackend, ChunkLru, ChunkStats, ChunkedBlockDevice, CowBlockDevice, RemoteChunkFetcher,
};
use crate::erofs::{
    build_erofs_tree_to_pool_filtered, extract_erofs_bytes, BlockImageKind, BlockImageManifest,
    DEFAULT_IMAGE_CHUNK_SIZE, IMAGE_ENTRY_EROFS, IMAGE_ENTRY_EXT4, IMAGE_ENTRY_MANIFEST,
};
use crate::nbd::NbdServer;
use crate::ublk::{
    is_ublk_fallback_error, resolve_block_backend, BlockBackendMode, UblkServer,
};
use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use layr_core::GlobalConfig;
use layr_net::{PeerClient, RemoteTransport, S3Store};
use layr_objects::{decode_and_verify_blob_frame, EntryKind, ObjectId, ObjectPool, Tree};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::net::{TcpListener, UnixListener};

pub const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeDaemonConfig {
    pub socket_path: PathBuf,
    pub data_root: PathBuf,
    pub mount_root: PathBuf,
    pub layr_home: PathBuf,
    #[serde(default)]
    pub peer_url: Option<String>,
    #[serde(default)]
    pub s3_prefix: Option<String>,
    pub mem_cache_mb: usize,
    pub default_uid: u16,
    pub default_gid: u16,
    /// Optional TCP bind address (e.g. `"0.0.0.0:9420"`) serving `GET /metrics` and `GET /health`.
    #[serde(default)]
    pub metrics_listen: Option<String>,
    /// Block device backend (`auto` | `ublk` | `nbd`; defaults to `auto`).
    #[serde(default)]
    pub block_backend: BlockBackendMode,
}

impl Default for NodeDaemonConfig {
    fn default() -> Self {
        Self {
            socket_path: PathBuf::from(crate::client::DEFAULT_NODE_SOCKET),
            data_root: PathBuf::from("/var/lib/layr/node"),
            mount_root: PathBuf::from("/run/layr/mounts"),
            layr_home: PathBuf::from("/var/lib/layr"),
            peer_url: None,
            s3_prefix: None,
            mem_cache_mb: 512,
            default_uid: 1000,
            default_gid: 1000,
            metrics_listen: None,
            block_backend: BlockBackendMode::Auto,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MountRequest {
    pub project: String,
    pub pod_id: String,
    #[serde(default)]
    pub tree_id: Option<String>,
    #[serde(default)]
    pub cache_name: Option<String>,
    #[serde(default)]
    pub ancestors: Vec<String>,
    #[serde(default)]
    pub extra_lower_trees: Vec<String>,
    /// Optional frozen PR `state_id` (from `layr snap --artifact ...` / `node freeze`)
    /// prepended as the highest-priority read-only `lowerdir` above `extra_lower_trees` and base.
    #[serde(default)]
    pub from_state: Option<String>,
    #[serde(default)]
    pub remote_url: Option<String>,
    #[serde(default)]
    pub s3_url: Option<String>,
    /// `"erofs-overlay"` (default, for `target/` & datasets) or `"cow-block"` (writable 64 KiB CoW `ext4` for `PGDATA`).
    #[serde(default = "default_mount_mode")]
    pub mode: String,
    #[serde(default)]
    pub owner_uid: Option<u32>,
    #[serde(default)]
    pub owner_gid: Option<u32>,
}

impl Default for MountRequest {
    fn default() -> Self {
        Self {
            project: String::new(),
            pod_id: String::new(),
            tree_id: None,
            cache_name: None,
            ancestors: Vec::new(),
            extra_lower_trees: Vec::new(),
            from_state: None,
            remote_url: None,
            s3_url: None,
            mode: default_mount_mode(),
            owner_uid: None,
            owner_gid: None,
        }
    }
}

fn default_mount_mode() -> String {
    "erofs-overlay".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MountResponse {
    pub ok: bool,
    pub pod_id: String,
    pub tree_id: String,
    #[serde(default)]
    pub commit_oid: Option<String>,
    pub merged_path: String,
    pub upper_path: Option<String>,
    pub baseline_mtime: i64,
    pub total_bytes: u64,
    pub shared_ro_hit: bool,
    pub metadata_chunks_fetched: usize,
    pub mount_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UnmountRequest {
    pub pod_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FreezeRequest {
    pub project: String,
    pub pod_id: String,
    #[serde(default)]
    pub remote_url: Option<String>,
    #[serde(default)]
    pub push_to_peer: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FreezeResponse {
    pub ok: bool,
    pub state_id: String,
    pub files: u64,
    pub bytes: u64,
    pub chunks_pushed: usize,
    pub freeze_ms: u64,
}

fn default_health_block_backend() -> String {
    BlockBackendMode::Nbd.as_str().to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeHealthResponse {
    pub status: String,
    pub version: String,
    pub active_ro_trees: usize,
    pub active_pod_mounts: usize,
    pub mem_hits: u64,
    pub nvme_hits: u64,
    pub remote_fetches: u64,
    pub bytes_fetched: u64,
    pub nvme_pool_bytes: u64,
    #[serde(default)]
    pub hotset_prefetched_chunks: u64,
    #[serde(default = "default_health_block_backend")]
    pub block_backend: String,
}

enum AttachedBlockDevice {
    Ublk(UblkServer),
    Nbd(NbdServer),
}

impl AttachedBlockDevice {
    fn dev_path(&self) -> &Path {
        match self {
            Self::Ublk(srv) => srv.dev_path(),
            Self::Nbd(srv) => srv.dev_path(),
        }
    }

    fn detach(&mut self) {
        match self {
            Self::Ublk(srv) => srv.stop(),
            Self::Nbd(srv) => srv.detach(),
        }
    }
}

/// Compose overlayfs `lowerdir` paths in exact highest-to-lowest precedence order:
/// 1. `from_state_dir` (frozen PR artifact / `node freeze` state) — highest priority
/// 2. `extra_lowers` (explicit extra lower layers, in order)
/// 3. `base_lower` (warm `main` `target-erofs` base) — lowest priority
///
/// Duplicate paths are removed while preserving the highest-precedence occurrence.
pub fn build_overlay_lowerdirs(
    base_lower: &Path,
    from_state_dir: Option<&Path>,
    extra_lowers: &[PathBuf],
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::with_capacity(extra_lowers.len() + 2);
    let mut push_unique = |p: &Path| {
        if !out.iter().any(|existing| existing == p) {
            out.push(p.to_path_buf());
        }
    };
    if let Some(state_dir) = from_state_dir {
        push_unique(state_dir);
    }
    for extra in extra_lowers {
        push_unique(extra);
    }
    push_unique(base_lower);
    out
}

struct SharedRoMount {
    mount_point: PathBuf,
    manifest: BlockImageManifest,
    device: Arc<ChunkedBlockDevice>,
    last_used_seq: AtomicU64,
    _block_dev: AttachedBlockDevice,
}

struct PodMount {
    merged_path: PathBuf,
    upper_path: Option<PathBuf>,
    pod_dir: PathBuf,
    devices: Vec<Arc<ChunkedBlockDevice>>,
    ro_keys: Vec<String>,
    is_cow: bool,
    _cow_dev: Option<AttachedBlockDevice>,
}

const META_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);
const MAX_IDLE_RO_MOUNTS: usize = 8;
const MAX_CACHED_STATE_DIRS: usize = 16;

pub struct DaemonState {
    cfg: NodeDaemonConfig,
    pool: ObjectPool,
    rt: tokio::runtime::Handle,
    stats: Arc<ChunkStats>,
    shared_lru: Arc<Mutex<ChunkLru>>,
    ro_mount_lock: Mutex<()>,
    state_materialize_lock: Mutex<()>,
    ro_use_seq: AtomicU64,
    ro_mounts: Mutex<HashMap<String, Arc<SharedRoMount>>>,
    pod_mounts: Mutex<HashMap<String, PodMount>>,
    meta_cache: Mutex<HashMap<String, (Instant, layr_net::ProjectMetaSnapshot)>>,
    peer_clients: Mutex<HashMap<String, Arc<PeerClient>>>,
    nvme_pool_bytes: Arc<AtomicU64>,
}

impl DaemonState {
    pub fn new(cfg: NodeDaemonConfig, rt: tokio::runtime::Handle) -> Result<Self> {
        fs::create_dir_all(&cfg.data_root)?;
        fs::create_dir_all(&cfg.mount_root)?;
        let pool = ObjectPool::open(cfg.data_root.join("objects"))?;
        let shared_lru = Arc::new(Mutex::new(ChunkLru::with_max_bytes(
            cfg.mem_cache_mb.saturating_mul(1024 * 1024),
        )));
        Ok(Self {
            cfg,
            pool,
            rt,
            stats: Arc::new(ChunkStats::default()),
            shared_lru,
            ro_mount_lock: Mutex::new(()),
            state_materialize_lock: Mutex::new(()),
            ro_use_seq: AtomicU64::new(1),
            ro_mounts: Mutex::new(HashMap::new()),
            pod_mounts: Mutex::new(HashMap::new()),
            meta_cache: Mutex::new(HashMap::new()),
            peer_clients: Mutex::new(HashMap::new()),
            nvme_pool_bytes: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn refresh_nvme_pool_bytes(&self) {
        if let Ok((_, bytes)) = self.pool.disk_stats() {
            self.nvme_pool_bytes.store(bytes, Ordering::Relaxed);
        }
    }

    pub fn pool(&self) -> &ObjectPool {
        &self.pool
    }

    pub fn stats(&self) -> &Arc<ChunkStats> {
        &self.stats
    }

    pub fn active_mounts(&self) -> usize {
        self.pod_mounts.lock().unwrap().len()
    }

    /// Render Prometheus v0.0.4 text metrics for this node daemon.
    pub fn render_prometheus_metrics(&self) -> String {
        self.stats.render_prometheus_metrics(self.active_mounts())
    }
    fn resolve_tree_id(&self, req: &MountRequest) -> Result<(ObjectId, i64, Option<String>)> {
        if let Some(ref tid) = req.tree_id {
            return Ok((ObjectId::from_hex(tid)?, 0, None));
        }
        let cache_name = req.cache_name.as_deref().unwrap_or(crate::client::DEFAULT_CACHE_NAME);
        let peer_url = req
            .remote_url
            .as_deref()
            .or(self.cfg.peer_url.as_deref());
        let s3_url = req.s3_url.as_deref().or(self.cfg.s3_prefix.as_deref());

        let snap = self.fetch_meta_snapshot(&req.project, peer_url, s3_url)?;
        let mut by_commit: HashMap<&str, &layr_net::CacheEntryRecord> = HashMap::new();
        for ce in &snap.cache_entries {
            if ce.cache_name == cache_name {
                match by_commit.get(ce.commit_oid.as_str()) {
                    Some(prev) if prev.created_at >= ce.created_at => {}
                    _ => {
                        by_commit.insert(ce.commit_oid.as_str(), ce);
                    }
                }
            }
        }
        let matched = req
            .ancestors
            .iter()
            .find_map(|oid| by_commit.get(oid.as_str()).copied())
            .or_else(|| by_commit.values().copied().max_by_key(|ce| ce.created_at))
            .ok_or_else(|| anyhow!("no warm '{cache_name}' entry found for project '{}'", req.project))?;

        Ok((
            ObjectId::from_hex(&matched.tree_id)?,
            matched.baseline_mtime,
            Some(matched.commit_oid.clone()),
        ))
    }

    fn get_or_create_peer_client(&self, peer_url: &str) -> Result<Option<Arc<PeerClient>>> {
        if let Some(existing) = self.peer_clients.lock().unwrap().get(peer_url).cloned() {
            return Ok(Some(existing));
        }
        let gcfg = GlobalConfig::load_or_init(&self.cfg.layr_home)?;
        let Ok(RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url }) =
            RemoteTransport::parse(peer_url)
        else {
            return Ok(None);
        };
        let tok = gcfg
            .remotes
            .values()
            .find(|r| r.url == peer_url)
            .and_then(|r| r.auth_token.clone())
            .or_else(|| std::env::var("LAYR_AUTH_TOKEN").ok().filter(|s| !s.is_empty()));
        let client = Arc::new(PeerClient::new(base_url, gcfg.peer)?.with_bearer_token(tok));
        self.peer_clients
            .lock()
            .unwrap()
            .insert(peer_url.to_string(), client.clone());
        Ok(Some(client))
    }

    fn fetch_meta_snapshot(
        &self,
        project: &str,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
    ) -> Result<layr_net::ProjectMetaSnapshot> {
        let cache_key = format!(
            "{project}|{}|{}",
            peer_url.unwrap_or(""),
            s3_url.unwrap_or("")
        );
        if let Some((ts, snap)) = self.meta_cache.lock().unwrap().get(&cache_key) {
            if ts.elapsed() < META_CACHE_TTL {
                return Ok(snap.clone());
            }
        }
        if let Some(u) = peer_url {
            if let Ok(Some(client)) = self.get_or_create_peer_client(u) {
                if let Ok(snap) = client.get_project_meta_blocking(project, None, true) {
                    self.meta_cache
                        .lock()
                        .unwrap()
                        .insert(cache_key, (Instant::now(), snap.clone()));
                    return Ok(snap);
                }
            }
        }
        if let Some(u) = s3_url {
            let t = RemoteTransport::parse(u)?;
            let s3 = S3Store::from_transport(&t, None)?;
            if let Some(snap) = s3.get_project_meta(project)? {
                self.meta_cache
                    .lock()
                    .unwrap()
                    .insert(cache_key, (Instant::now(), snap.clone()));
                return Ok(snap);
            }
        }
        bail!("failed to fetch project metadata for '{project}' from peer or S3")
    }

    fn load_block_device(
        &self,
        tree_id: ObjectId,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
        project: Option<&str>,
        cache_name: Option<&str>,
    ) -> Result<(BlockImageManifest, Arc<ChunkedBlockDevice>, usize)> {
        let fetcher = RemoteChunkFetcher::from_urls(&self.cfg.layr_home, peer_url, s3_url)?;

        // Ensure Tree blob is in local NVMe ObjectPool
        self.ensure_blob_local(tree_id, &fetcher)?;
        let tree_bytes = self.pool.get_blob(&tree_id)?;
        let tree = Tree::decode(&tree_bytes)?;

        let meta_entry = tree
            .entries
            .get(IMAGE_ENTRY_MANIFEST)
            .and_then(|e| e.object_id)
            .ok_or_else(|| anyhow!("tree {tree_id} missing {IMAGE_ENTRY_MANIFEST}"))?;
        self.ensure_blob_local(meta_entry, &fetcher)?;
        let manifest: BlockImageManifest = serde_json::from_slice(&self.pool.get_blob(&meta_entry)?)?;

        let img_entry_name = match manifest.kind {
            BlockImageKind::Erofs => IMAGE_ENTRY_EROFS,
            BlockImageKind::Ext4 => IMAGE_ENTRY_EXT4,
        };
        let img_oid = tree
            .entries
            .get(img_entry_name)
            .and_then(|e| e.object_id)
            .ok_or_else(|| anyhow!("tree {tree_id} missing {img_entry_name}"))?;
        self.ensure_blob_local(img_oid, &fetcher)?;
        let chunk_manifest = self.pool.get_chunk_manifest(&img_oid)?;

        let dev = Arc::new(
            ChunkedBlockDevice::new_with_shared_lru(
                manifest.clone(),
                chunk_manifest.chunks,
                self.pool.clone(),
                fetcher,
                self.rt.clone(),
                self.shared_lru.clone(),
                self.stats.clone(),
            )
            .with_hotset_peer_and_cache(
                tree_id.to_hex(),
                self.cfg.data_root.clone(),
                project,
                cache_name,
            ),
        );
        let prefetched = dev.prefetch_metadata()?;
        if manifest.kind == BlockImageKind::Erofs {
            dev.attach_erofs_metadata_index();
        }
        Ok((manifest, dev, prefetched))
    }

    fn ensure_blob_local(&self, id: ObjectId, fetcher: &RemoteChunkFetcher) -> Result<()> {
        if self.pool.has_blob(&id) {
            return Ok(());
        }
        let frames = fetcher.fetch_batch_with_tier(&self.rt, &[id])?;
        let (frame, tier) = frames
            .get(&id)
            .ok_or_else(|| anyhow!("blob {id} not found on peer or S3"))?;
        let _ = decode_and_verify_blob_frame(&id, frame)?;
        self.pool.put_blob_raw_frame(&id, frame, false)?;
        self.stats.record_remote_hit(*tier, frame.len() as u64);
        Ok(())
    }

    fn attach_block_device(&self, backend: Arc<dyn BlockBackend>) -> Result<AttachedBlockDevice> {
        let effective = resolve_block_backend(self.cfg.block_backend);
        if effective == BlockBackendMode::Ublk {
            match UblkServer::start(backend.clone()) {
                Ok(ublk) => return Ok(AttachedBlockDevice::Ublk(ublk)),
                Err(err) if is_ublk_fallback_error(&err) => {
                    eprintln!(
                        "layr-node: ublk unavailable ({err:#}), falling back cleanly to NBD"
                    );
                }
                Err(err) => return Err(err),
            }
        }
        Ok(AttachedBlockDevice::Nbd(NbdServer::start(backend)?))
    }

    fn ensure_tree_closure_local(
        &self,
        tree_id: ObjectId,
        fetcher: &RemoteChunkFetcher,
    ) -> Result<()> {
        self.ensure_blob_local(tree_id, fetcher)?;
        let tree = Tree::decode(&self.pool.get_blob(&tree_id)?)?;
        let mut needed_blobs: Vec<ObjectId> = Vec::new();
        for entry in tree.entries.values() {
            match entry.kind {
                EntryKind::Dir => {
                    if let Some(sub) = entry.object_id {
                        self.ensure_tree_closure_local(sub, fetcher)?;
                    }
                }
                EntryKind::File | EntryKind::Executable | EntryKind::Conflict => {
                    if let Some(oid) = entry.object_id {
                        if !self.pool.has_blob(&oid) {
                            needed_blobs.push(oid);
                        }
                    }
                }
                EntryKind::Symlink => {}
            }
        }
        self.ensure_blobs_batch_local(&needed_blobs, fetcher)?;

        // If any fetched file is itself chunked, fetch its data chunks too.
        let mut needed_chunks: Vec<ObjectId> = Vec::new();
        for entry in tree.entries.values() {
            if matches!(
                entry.kind,
                EntryKind::File | EntryKind::Executable | EntryKind::Conflict
            ) {
                if let Some(oid) = entry.object_id {
                    if let Ok(cm) = self.pool.get_chunk_manifest(&oid) {
                        for chunk_oid in cm.chunks {
                            if !self.pool.has_blob(&chunk_oid) {
                                needed_chunks.push(chunk_oid);
                            }
                        }
                    }
                }
            }
        }
        self.ensure_blobs_batch_local(&needed_chunks, fetcher)?;
        Ok(())
    }

    fn ensure_blobs_batch_local(
        &self,
        ids: &[ObjectId],
        fetcher: &RemoteChunkFetcher,
    ) -> Result<()> {
        let missing: Vec<ObjectId> = ids
            .iter()
            .copied()
            .filter(|id| !self.pool.has_blob(id))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        for batch in missing.chunks(64) {
            let frames = fetcher.fetch_batch_with_tier(&self.rt, batch)?;
            for id in batch {
                let (frame, tier) = frames
                    .get(id)
                    .ok_or_else(|| anyhow!("blob {id} not found on peer or S3"))?;
                let _ = decode_and_verify_blob_frame(id, frame)?;
                self.pool.put_blob_raw_frame(id, frame, false)?;
                self.stats.record_remote_hit(*tier, frame.len() as u64);
            }
        }
        Ok(())
    }

    fn materialize_tree_to_dir(
        &self,
        tree_id: ObjectId,
        fetcher: &RemoteChunkFetcher,
        dst: &Path,
    ) -> Result<()> {
        self.ensure_blob_local(tree_id, fetcher)?;
        let raw = self.pool.get_blob(&tree_id)?;
        let tree = Tree::decode(&raw)?;

        // Case 1: Frozen EROFS delta tree (`node freeze` / `layr snap --artifact --format erofs`)
        if let (Some(meta_oid), Some(img_oid)) = (
            tree.entries
                .get(IMAGE_ENTRY_MANIFEST)
                .and_then(|e| e.object_id),
            tree.entries.get(IMAGE_ENTRY_EROFS).and_then(|e| e.object_id),
        ) {
            self.ensure_blob_local(meta_oid, fetcher)?;
            let manifest: BlockImageManifest =
                serde_json::from_slice(&self.pool.get_blob(&meta_oid)?)?;
            if manifest.kind != BlockImageKind::Erofs {
                bail!(
                    "from_state tree {tree_id} has unsupported block image kind {:?}",
                    manifest.kind
                );
            }
            self.ensure_blob_local(img_oid, fetcher)?;
            let cm = self.pool.get_chunk_manifest(&img_oid)?;
            self.ensure_blobs_batch_local(&cm.chunks, fetcher)?;

            let dev = ChunkedBlockDevice::new_with_shared_lru(
                manifest.clone(),
                cm.chunks,
                self.pool.clone(),
                fetcher.clone(),
                self.rt.clone(),
                self.shared_lru.clone(),
                self.stats.clone(),
            );
            let mut img_bytes = vec![0u8; manifest.total_bytes as usize];
            dev.read_at(0, &mut img_bytes)?;
            fs::create_dir_all(dst)?;
            extract_erofs_bytes(&img_bytes, dst)?;
            return Ok(());
        }

        // Case 2: Standard Layr cache `Tree` (`layr snap --artifact --format tree`)
        self.ensure_tree_closure_local(tree_id, fetcher)?;
        self.pool.checkout_cache_tree(&tree_id, dst)?;
        Ok(())
    }

    /// Resolve a frozen PR `state_id` into an immutable local directory under
    /// `<data_root>/states/<state_id>` for zero-copy read-only `lowerdir` composition.
    ///
    /// Checks `<data_root>/states/<state_id>` first; if absent, fetches its blobs from local
    /// `ObjectPool` or configured `peer`/`s3` and materializes them atomically via staging rename.
    pub fn resolve_from_state_dir(
        &self,
        state_id: &str,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
    ) -> Result<PathBuf> {
        let clean_id = state_id.trim();
        if clean_id.is_empty()
            || clean_id.contains('/')
            || clean_id.contains('\\')
            || clean_id.contains("..")
        {
            bail!("invalid from_state identifier '{state_id}'");
        }

        let states_root = self.cfg.data_root.join("states");
        let state_dir = states_root.join(clean_id);
        if state_dir.is_dir() {
            return Ok(state_dir);
        }

        // Serialize concurrent pod mounts referencing the same state_id so it materializes once.
        let _guard = self.state_materialize_lock.lock().unwrap();
        if state_dir.is_dir() {
            return Ok(state_dir);
        }

        fs::create_dir_all(&states_root)?;
        let state_oid = ObjectId::from_hex(clean_id)
            .with_context(|| format!("invalid from_state ObjectId '{clean_id}'"))?;
        let fetcher = RemoteChunkFetcher::from_urls(&self.cfg.layr_home, peer_url, s3_url)?;
        self.ensure_blob_local(state_oid, &fetcher)?;

        let raw = self.pool.get_blob(&state_oid)?;
        let target_tree_id = if Tree::decode(&raw).is_ok() {
            state_oid
        } else if let Ok(snap) = serde_json::from_slice::<crate::debug::DebugSnapshotManifest>(&raw)
        {
            let hex = snap
                .body
                .overlay_tree_id
                .as_deref()
                .or(snap.body.capture_tree_id.as_deref())
                .ok_or_else(|| anyhow!("debug snapshot '{clean_id}' contains no artifact tree"))?;
            ObjectId::from_hex(hex)?
        } else {
            bail!("state '{clean_id}' is neither a Layr tree nor a debug snapshot manifest");
        };

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let staging_dir = states_root.join(format!(".tmp-{clean_id}-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&staging_dir)?;

        if let Err(err) = self.materialize_tree_to_dir(target_tree_id, &fetcher, &staging_dir) {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }

        if let Err(err) = fs::rename(&staging_dir, &state_dir) {
            let _ = fs::remove_dir_all(&staging_dir);
            if state_dir.is_dir() {
                return Ok(state_dir);
            }
            return Err(err).with_context(|| {
                format!(
                    "publish materialized state {} -> {}",
                    staging_dir.display(),
                    state_dir.display()
                )
            });
        }
        prune_old_state_dirs(&states_root, MAX_CACHED_STATE_DIRS);
        Ok(state_dir)
    }

    /// Resolve a `from_state` identifier (raw tree or debug snapshot manifest) and return
    /// `Some(tree_id)` when it points to an EROFS block image tree that can be mounted lazily via
    /// `ensure_shared_ro_erofs` (zero full-image RAM buffering, shared global `ChunkLru`).
    pub fn resolve_from_state_erofs_tree_id(
        &self,
        state_id: &str,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
    ) -> Result<Option<ObjectId>> {
        let clean_id = state_id.trim();
        if clean_id.is_empty()
            || clean_id.contains('/')
            || clean_id.contains('\\')
            || clean_id.contains("..")
        {
            bail!("invalid from_state identifier '{state_id}'");
        }
        let state_oid = ObjectId::from_hex(clean_id)
            .with_context(|| format!("invalid from_state ObjectId '{clean_id}'"))?;
        let fetcher = RemoteChunkFetcher::from_urls(&self.cfg.layr_home, peer_url, s3_url)?;
        self.ensure_blob_local(state_oid, &fetcher)?;

        let raw = self.pool.get_blob(&state_oid)?;
        let target_tree_id = if Tree::decode(&raw).is_ok() {
            state_oid
        } else if let Ok(snap) = serde_json::from_slice::<crate::debug::DebugSnapshotManifest>(&raw)
        {
            let hex = snap
                .body
                .overlay_tree_id
                .as_deref()
                .or(snap.body.capture_tree_id.as_deref())
                .ok_or_else(|| anyhow!("debug snapshot '{clean_id}' contains no artifact tree"))?;
            ObjectId::from_hex(hex)?
        } else {
            bail!("state '{clean_id}' is neither a Layr tree nor a debug snapshot manifest");
        };

        self.ensure_blob_local(target_tree_id, &fetcher)?;
        let tree_raw = self.pool.get_blob(&target_tree_id)?;
        let tree = Tree::decode(&tree_raw)?;
        if tree.entries.contains_key(IMAGE_ENTRY_MANIFEST)
            && tree.entries.contains_key(IMAGE_ENTRY_EROFS)
        {
            Ok(Some(target_tree_id))
        } else {
            Ok(None)
        }
    }

    /// Evict least-recently-used RO EROFS mounts not referenced by any active pod when idle RO
    /// mounts exceed `keep_idle` so long-lived nodes never exhaust `/dev/nbd*` devices.
    fn evict_idle_ro_mounts(&self, keep_idle: usize) {
        let active_keys: std::collections::HashSet<String> = {
            let pods = self.pod_mounts.lock().unwrap();
            pods.values()
                .flat_map(|pm| pm.ro_keys.iter().cloned())
                .collect()
        };
        let evicted: Vec<Arc<SharedRoMount>> = {
            let mut ro_map = self.ro_mounts.lock().unwrap();
            let mut idle: Vec<(u64, String)> = ro_map
                .iter()
                .filter(|(k, _)| !active_keys.contains(*k))
                .map(|(k, v)| (v.last_used_seq.load(Ordering::Relaxed), k.clone()))
                .collect();
            if idle.len() <= keep_idle {
                return;
            }
            idle.sort_by_key(|(seq, _)| *seq);
            let remove_count = idle.len() - keep_idle;
            idle.into_iter()
                .take(remove_count)
                .filter_map(|(_, key)| ro_map.remove(&key))
                .collect()
        };
        for ro in evicted {
            let _ = ro.device.flush_hotset();
            let _ = umount_lazy(&ro.mount_point);
            let mount_point = ro.mount_point.clone();
            drop(ro);
            let _ = fs::remove_dir(&mount_point);
        }
    }

    fn ensure_shared_ro_erofs(
        &self,
        tree_id: ObjectId,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
        project: Option<&str>,
        cache_name: Option<&str>,
    ) -> Result<(Arc<SharedRoMount>, bool, usize)> {
        let key = tree_id.to_hex();
        if let Some(existing) = self.ro_mounts.lock().unwrap().get(&key).cloned() {
            existing
                .last_used_seq
                .store(self.ro_use_seq.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
            return Ok((existing, true, 0));
        }

        // Serialize cold RO mounts per node so 7 concurrent pods share one single block+EROFS attach!
        let _guard = self.ro_mount_lock.lock().unwrap();
        if let Some(existing) = self.ro_mounts.lock().unwrap().get(&key).cloned() {
            existing
                .last_used_seq
                .store(self.ro_use_seq.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
            return Ok((existing, true, 0));
        }

        self.evict_idle_ro_mounts(MAX_IDLE_RO_MOUNTS);

        let (manifest, dev, prefetched) =
            self.load_block_device(tree_id, peer_url, s3_url, project, cache_name)?;
        if manifest.kind != BlockImageKind::Erofs {
            bail!("expected EROFS image for shared RO mount, got {:?}", manifest.kind);
        }

        let mount_point = self.cfg.mount_root.join("ro").join(&key);
        fs::create_dir_all(&mount_point)?;
        let block_dev = self.attach_block_device(dev.clone())?;
        mount_fs("erofs", block_dev.dev_path(), &mount_point, "ro")?;

        // Stream learned hot-set chunks first, then Tier-0/Tier-1 hot data asynchronously into RAM
        // right after mount so initial scans hit RAM with zero network RTTs.
        let _ = dev.prefetch_hot_chunks();

        let shared = Arc::new(SharedRoMount {
            mount_point,
            manifest,
            device: dev,
            last_used_seq: AtomicU64::new(self.ro_use_seq.fetch_add(1, Ordering::Relaxed)),
            _block_dev: block_dev,
        });
        let mut map = self.ro_mounts.lock().unwrap();
        let entry = map.entry(key).or_insert_with(|| shared.clone());
        Ok((entry.clone(), false, prefetched))
    }

    fn handle_mount(&self, req: MountRequest) -> Result<MountResponse> {
        let t0 = Instant::now();
        let peer_url = req.remote_url.as_deref().or(self.cfg.peer_url.as_deref());
        let s3_url = req.s3_url.as_deref().or(self.cfg.s3_prefix.as_deref());
        let (tree_id, fallback_baseline, matched_commit) = self.resolve_tree_id(&req)?;

        // Clean any stale mount for this pod_id first.
        let _ = self.handle_unmount(&req.pod_id);

        let pod_dir = self.cfg.data_root.join("pods").join(&req.pod_id);
        let merged_path = self.cfg.mount_root.join("pods").join(&req.pod_id);
        fs::create_dir_all(&pod_dir)?;
        fs::create_dir_all(&merged_path)?;

        if req.mode == "cow-block" {
            // Writable 64 KiB block-CoW ext4 mount (ideal for PGDATA — zero 500 MB file copy-up!)
            let (manifest, base_dev, prefetched) = self.load_block_device(
                tree_id,
                peer_url,
                s3_url,
                Some(&req.project),
                req.cache_name.as_deref(),
            )?;
            let _ = base_dev.prefetch_hot_chunks();
            let cow_path = pod_dir.join("cow.blk");
            let cow_dev = Arc::new(CowBlockDevice::create(base_dev.clone(), cow_path)?);
            let block_dev = self.attach_block_device(cow_dev)?;
            mount_fs("ext4", block_dev.dev_path(), &merged_path, "rw,noatime,nodiratime")?;

            let baseline = if manifest.baseline_mtime > 0 {
                manifest.baseline_mtime
            } else {
                fallback_baseline
            };
            self.pod_mounts.lock().unwrap().insert(
                req.pod_id.clone(),
                PodMount {
                    merged_path: merged_path.clone(),
                    upper_path: None,
                    pod_dir,
                    devices: vec![base_dev],
                    ro_keys: Vec::new(),
                    is_cow: true,
                    _cow_dev: Some(block_dev),
                },
            );
            return Ok(MountResponse {
                ok: true,
                pod_id: req.pod_id,
                tree_id: tree_id.to_hex(),
                commit_oid: matched_commit,
                merged_path: merged_path.to_string_lossy().to_string(),
                upper_path: None,
                baseline_mtime: baseline,
                total_bytes: manifest.total_bytes,
                shared_ro_hit: false,
                metadata_chunks_fetched: prefetched,
                mount_ms: t0.elapsed().as_millis() as u64,
            });
        }

        // Default: shared read-only EROFS (+ optional frozen `from_state` & stacked delta layers)
        // + per-pod NVMe overlayfs!
        let base_cache_name = req.cache_name.as_deref().or(Some(crate::client::DEFAULT_CACHE_NAME));
        let (base_ro, ro_hit, mut prefetched) = self.ensure_shared_ro_erofs(
            tree_id,
            peer_url,
            s3_url,
            Some(&req.project),
            base_cache_name,
        )?;
        let mut devices: Vec<Arc<ChunkedBlockDevice>> = Vec::new();
        let mut ro_keys: Vec<String> = vec![tree_id.to_hex()];

        let from_state_dir = match req.from_state.as_deref() {
            Some(state_id) if !state_id.trim().is_empty() => {
                match self.resolve_from_state_erofs_tree_id(state_id, peer_url, s3_url)? {
                    Some(state_erofs_id) => {
                        let (state_ro, _, state_pf) = self.ensure_shared_ro_erofs(
                            state_erofs_id,
                            peer_url,
                            s3_url,
                            Some(&req.project),
                            None,
                        )?;
                        prefetched += state_pf;
                        devices.push(state_ro.device.clone());
                        ro_keys.push(state_erofs_id.to_hex());
                        Some(state_ro.mount_point.clone())
                    }
                    None => Some(self.resolve_from_state_dir(state_id, peer_url, s3_url)?),
                }
            }
            _ => None,
        };
        let mut extra_lower_paths: Vec<PathBuf> = Vec::new();
        for extra_hex in req.extra_lower_trees.iter().rev() {
            let extra_id = ObjectId::from_hex(extra_hex)?;
            let (extra_ro, _, extra_pf) = self.ensure_shared_ro_erofs(
                extra_id,
                peer_url,
                s3_url,
                Some(&req.project),
                None,
            )?;
            prefetched += extra_pf;
            devices.push(extra_ro.device.clone());
            ro_keys.push(extra_id.to_hex());
            extra_lower_paths.push(extra_ro.mount_point.clone());
        }
        devices.push(base_ro.device.clone());
        let lower_dirs: Vec<String> = build_overlay_lowerdirs(
            &base_ro.mount_point,
            from_state_dir.as_deref(),
            &extra_lower_paths,
        )
        .into_iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();

        let upper_dir = pod_dir.join("upper");
        let work_dir = pod_dir.join("work");
        fs::create_dir_all(&upper_dir)?;
        fs::create_dir_all(&work_dir)?;

        let uid = req.owner_uid.unwrap_or(self.cfg.default_uid as u32);
        let gid = req.owner_gid.unwrap_or(self.cfg.default_gid as u32);
        chown_path(&upper_dir, uid, gid);
        chown_path(&merged_path, uid, gid);

        let opts = format!(
            "lowerdir={},upperdir={},workdir={},index=off,metacopy=off",
            lower_dirs.join(":"),
            upper_dir.display(),
            work_dir.display(),
        );
        mount_fs("overlay", Path::new("overlay"), &merged_path, &opts)?;

        let baseline = if base_ro.manifest.baseline_mtime > 0 {
            base_ro.manifest.baseline_mtime
        } else {
            fallback_baseline
        };
        let total_bytes = base_ro.manifest.total_bytes;

        self.pod_mounts.lock().unwrap().insert(
            req.pod_id.clone(),
            PodMount {
                merged_path: merged_path.clone(),
                upper_path: Some(upper_dir.clone()),
                pod_dir,
                devices,
                ro_keys,
                is_cow: false,
                _cow_dev: None,
            },
        );

        Ok(MountResponse {
            ok: true,
            pod_id: req.pod_id,
            tree_id: tree_id.to_hex(),
            commit_oid: matched_commit,
            merged_path: merged_path.to_string_lossy().to_string(),
            upper_path: Some(upper_dir.to_string_lossy().to_string()),
            baseline_mtime: baseline,
            total_bytes,
            shared_ro_hit: ro_hit,
            metadata_chunks_fetched: prefetched,
            mount_ms: t0.elapsed().as_millis() as u64,
        })
    }

    fn handle_unmount(&self, pod_id: &str) -> Result<bool> {
        let pm = self.pod_mounts.lock().unwrap().remove(pod_id);
        let Some(mut pm) = pm else {
            return Ok(false);
        };
        for dev in &pm.devices {
            if pm.is_cow {
                let _ = dev.flush_hotset();
            } else {
                let _ = dev.persist_hotset_snapshot();
            }
        }
        let _ = umount_lazy(&pm.merged_path);
        if let Some(ref mut dev) = pm._cow_dev {
            dev.detach();
        }
        let _ = fs::remove_dir_all(&pm.merged_path);
        let _ = fs::remove_dir_all(&pm.pod_dir);
        self.evict_idle_ro_mounts(MAX_IDLE_RO_MOUNTS);
        Ok(true)
    }

    /// Freeze ONLY the dirty CoW `upperdir` of `pod_id` into a compact EROFS delta tree and
    /// optionally push it to `layr-peer` for instant 32-byte job handoff or crash-state replay.
    fn handle_freeze(&self, req: FreezeRequest) -> Result<FreezeResponse> {
        let t0 = Instant::now();
        let (upper, devices, ro_keys) = {
            let guard = self.pod_mounts.lock().unwrap();
            let pm = guard
                .get(&req.pod_id)
                .ok_or_else(|| anyhow!("no overlayfs upperdir mounted for pod '{}'", req.pod_id))?;
            let upper = pm
                .upper_path
                .clone()
                .ok_or_else(|| anyhow!("no overlayfs upperdir mounted for pod '{}'", req.pod_id))?;
            (upper, pm.devices.clone(), pm.ro_keys.clone())
        };
        let base_mtime_cutoff = {
            let guard = self.ro_mounts.lock().unwrap();
            ro_keys
                .iter()
                .filter_map(|k| guard.get(k).map(|ro| ro.manifest.baseline_mtime))
                .filter(|&m| m > 0)
                .max()
        };
        for dev in &devices {
            let _ = dev.persist_hotset_snapshot();
        }
        let now = layr_core::now_unix();
        // Skip untouched overlayfs copy-ups (e.g. Cargo `hard_link()` of base build-script
        // binaries whose mtime stayed at the read-only EROFS `baseline_mtime`) so freezing
        // with uniform `now` does not spuriously invalidate unchanged base artifacts.
        let skip_cutoff = base_mtime_cutoff.filter(|&m| m < now);
        let rep = build_erofs_tree_to_pool_filtered(
            &upper,
            now,
            self.cfg.default_uid,
            self.cfg.default_gid,
            DEFAULT_IMAGE_CHUNK_SIZE,
            None,
            skip_cutoff,
            &self.pool,
        )?;

        let mut chunks_pushed = 0usize;
        if req.push_to_peer {
            let peer_url = req.remote_url.as_deref().or(self.cfg.peer_url.as_deref());
            if let Some(u) = peer_url {
                chunks_pushed = self.push_erofs_tree_to_peer(u, rep.tree_id)?;
            }
        }

        Ok(FreezeResponse {
            ok: true,
            state_id: rep.tree_id.to_hex(),
            files: rep.manifest.file_count,
            bytes: rep.manifest.total_bytes,
            chunks_pushed,
            freeze_ms: t0.elapsed().as_millis() as u64,
        })
    }

    fn push_erofs_tree_to_peer(&self, peer_url: &str, tree_id: ObjectId) -> Result<usize> {
        let gcfg = GlobalConfig::load_or_init(&self.cfg.layr_home)?;
        let (RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url }) =
            RemoteTransport::parse(peer_url)?
        else {
            bail!("freeze push requires a peer:// or layr:// remote");
        };
        let tok = gcfg
            .remotes
            .values()
            .find(|r| r.url == peer_url)
            .and_then(|r| r.auth_token.clone())
            .or_else(|| std::env::var("LAYR_AUTH_TOKEN").ok().filter(|s| !s.is_empty()));
        let client = PeerClient::new(base_url, gcfg.peer)?.with_bearer_token(tok);

        let mut all_ids = std::collections::HashSet::new();
        all_ids.insert(tree_id);
        let tree = Tree::decode(&self.pool.get_blob(&tree_id)?)?;
        for te in tree.entries.values() {
            if let Some(oid) = te.object_id {
                self.pool.collect_blob_closure(&oid, &mut all_ids)?;
            }
        }
        let id_list: Vec<ObjectId> = all_ids.into_iter().collect();
        let missing_ids: Vec<ObjectId> = self.rt.block_on(async {
            let mut missing = Vec::new();
            for page in id_list.chunks(4096) {
                match client.has_objects(page, &[]).await {
                    Ok(resp) => {
                        for hex in resp.missing_blobs {
                            if let Ok(oid) = ObjectId::from_hex(&hex) {
                                missing.push(oid);
                            }
                        }
                    }
                    Err(_) => {
                        missing.extend_from_slice(page);
                    }
                }
            }
            missing
        });

        if missing_ids.is_empty() {
            return Ok(0);
        }

        let pool = self.pool.clone();
        let batches: Vec<Vec<ObjectId>> = missing_ids.chunks(128).map(|c| c.to_vec()).collect();
        let pushed: usize = self.rt.block_on(async move {
            let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
            let mut join_set = tokio::task::JoinSet::new();
            for batch in batches {
                let permit = sem.clone().acquire_owned().await?;
                let c = client.clone();
                let p = pool.clone();
                join_set.spawn(async move {
                    let _permit = permit;
                    let mut items: Vec<(u8, String, Vec<u8>)> = Vec::with_capacity(batch.len());
                    for oid in &batch {
                        if let Ok(frame) = p.get_blob_raw_frame(oid) {
                            items.push((layr_net::protocol::BATCH_KIND_BLOB, oid.to_hex(), frame));
                        }
                    }
                    if items.is_empty() {
                        return Ok::<usize, anyhow::Error>(0);
                    }
                    let n = items.len();
                    c.batch_put(&items).await?;
                    Ok(n)
                });
            }
            let mut total = 0usize;
            while let Some(res) = join_set.join_next().await {
                total += res??;
            }
            Ok::<usize, anyhow::Error>(total)
        })?;
        Ok(pushed)
    }

    pub fn handle_health(&self) -> NodeHealthResponse {
        let nvme_bytes = self.nvme_pool_bytes.load(Ordering::Relaxed);
        NodeHealthResponse {
            status: "ok".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            active_ro_trees: self.ro_mounts.lock().unwrap().len(),
            active_pod_mounts: self.pod_mounts.lock().unwrap().len(),
            mem_hits: self.stats.mem_hits.load(Ordering::Relaxed),
            nvme_hits: self.stats.nvme_hits.load(Ordering::Relaxed),
            remote_fetches: self.stats.remote_fetches.load(Ordering::Relaxed),
            bytes_fetched: self.stats.bytes_fetched.load(Ordering::Relaxed),
            nvme_pool_bytes: nvme_bytes,
            hotset_prefetched_chunks: self
                .stats
                .hotset_prefetched_chunks
                .load(Ordering::Relaxed),
            block_backend: resolve_block_backend(self.cfg.block_backend)
                .as_str()
                .to_string(),
        }
    }
}

/// Bind a lightweight TCP HTTP server exposing only read-only `GET /metrics` and `GET /health`.
pub async fn spawn_metrics_server(
    addr: &str,
    state: Arc<DaemonState>,
) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let tcp = TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind NodeDaemon metrics TCP listener on {addr}"))?;
    let local_addr = tcp.local_addr()?;
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = tcp.accept().await {
            let st = state.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req| handle_metrics_http(req, st.clone()));
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    Ok((local_addr, handle))
}

/// Start the per-node Unix-socket HTTP daemon (`layr node serve`).
pub async fn run_node_daemon(cfg: NodeDaemonConfig) -> Result<()> {
    fs::create_dir_all(&cfg.data_root)?;
    fs::create_dir_all(&cfg.mount_root)?;
    if let Some(parent) = cfg.socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if cfg.socket_path.exists() {
        let _ = fs::remove_file(&cfg.socket_path);
    }

    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("modprobe").arg("erofs").status();
        let _ = Command::new("modprobe").arg("overlay").status();
        if matches!(
            cfg.block_backend,
            BlockBackendMode::Auto | BlockBackendMode::Ublk
        ) {
            let _ = Command::new("modprobe").arg("ublk_drv").status();
        }
        let _ = crate::nbd::ensure_nbd_module();
    }

    let state = Arc::new(DaemonState::new(
        cfg.clone(),
        tokio::runtime::Handle::current(),
    )?);

    let metrics_task = if let Some(ref addr) = cfg.metrics_listen {
        let (bound, handle) = spawn_metrics_server(addr, state.clone()).await?;
        println!("Layr v2 NodeDaemon metrics listening on http://{bound}/metrics");
        Some(handle)
    } else {
        None
    };

    // Refresh NVMe pool disk usage off the request path so `/v1/health` and readiness probes
    // return in <1 ms even when the local pool holds 100k+ blobs.
    let disk_stats_state = state.clone();
    let disk_stats_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let st = disk_stats_state.clone();
            let _ = tokio::task::spawn_blocking(move || st.refresh_nvme_pool_bytes()).await;
        }
    });

    let listener = UnixListener::bind(&cfg.socket_path)
        .with_context(|| format!("bind Unix socket {}", cfg.socket_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&cfg.socket_path, fs::Permissions::from_mode(0o666));
    }

    println!(
        "Layr v2 NodeDaemon listening on unix://{} (nvme={}, mounts={})",
        cfg.socket_path.display(),
        cfg.data_root.display(),
        cfg.mount_root.display(),
    );

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                let (stream, _) = accept_res?;
                let st = state.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req| handle_http(req, st.clone()));
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
            _ = shutdown_signal() => {
                println!("Layr NodeDaemon shutting down cleanly...");
                if let Some(handle) = metrics_task {
                    handle.abort();
                }
                disk_stats_task.abort();
                let pod_ids: Vec<String> = state.pod_mounts.lock().unwrap().keys().cloned().collect();
                for pid in pod_ids {
                    let _ = state.handle_unmount(&pid);
                }
                let ro_list: Vec<Arc<SharedRoMount>> = {
                    let mut guard = state.ro_mounts.lock().unwrap();
                    guard.drain().map(|(_, v)| v).collect()
                };
                for ro in ro_list {
                    let _ = ro.device.flush_hotset();
                    let _ = umount_lazy(&ro.mount_point);
                }
                let _ = fs::remove_file(&cfg.socket_path);
                break;
            }
        }
    }
    Ok(())
}

async fn handle_http_inner(
    req: Request<Incoming>,
    state: Arc<DaemonState>,
) -> Result<(StatusCode, &'static str, Vec<u8>)> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    match (method, path.as_str()) {
        (Method::GET, "/v1/health") | (Method::GET, "/health") => {
            let h = state.handle_health();
            Ok((StatusCode::OK, "application/json", serde_json::to_vec(&h)?))
        }
        (Method::GET, "/metrics") => Ok((
            StatusCode::OK,
            PROMETHEUS_CONTENT_TYPE,
            state.render_prometheus_metrics().into_bytes(),
        )),
        (Method::POST, "/v1/mount") => {
            let body = req.into_body().collect().await?.to_bytes();
            let mreq: MountRequest = serde_json::from_slice(&body)?;
            let st = state.clone();
            let mrep = tokio::task::spawn_blocking(move || st.handle_mount(mreq))
                .await
                .map_err(|e| anyhow!("mount task panicked: {e}"))??;
            Ok((
                StatusCode::OK,
                "application/json",
                serde_json::to_vec(&mrep)?,
            ))
        }
        (Method::POST, "/v1/unmount") => {
            let body = req.into_body().collect().await?.to_bytes();
            let ureq: UnmountRequest = serde_json::from_slice(&body)?;
            let st = state.clone();
            let removed = tokio::task::spawn_blocking(move || st.handle_unmount(&ureq.pod_id))
                .await
                .map_err(|e| anyhow!("unmount task panicked: {e}"))??;
            Ok((
                StatusCode::OK,
                "application/json",
                serde_json::to_vec(&serde_json::json!({ "ok": true, "unmounted": removed }))?,
            ))
        }
        (Method::POST, "/v1/freeze") => {
            let body = req.into_body().collect().await?.to_bytes();
            let freq: FreezeRequest = serde_json::from_slice(&body)?;
            let st = state.clone();
            let frep = tokio::task::spawn_blocking(move || st.handle_freeze(freq))
                .await
                .map_err(|e| anyhow!("freeze task panicked: {e}"))??;
            Ok((
                StatusCode::OK,
                "application/json",
                serde_json::to_vec(&frep)?,
            ))
        }
        _ => Ok((
            StatusCode::NOT_FOUND,
            "application/json",
            serde_json::to_vec(&serde_json::json!({ "error": "not found" }))?,
        )),
    }
}

pub(crate) async fn handle_http(
    req: Request<Incoming>,
    state: Arc<DaemonState>,
) -> std::result::Result<Response<Full<Bytes>>, hyper::Error> {
    match handle_http_inner(req, state).await {
        Ok((code, content_type, body)) => Ok(Response::builder()
            .status(code)
            .header("content-type", content_type)
            .body(Full::new(Bytes::from(body)))
            .unwrap()),
        Err(err) => Ok(Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(
                serde_json::to_vec(&serde_json::json!({ "error": format!("{err:#}") }))
                    .unwrap_or_default(),
            )))
            .unwrap()),
    }
}

async fn handle_metrics_http(
    req: Request<Incoming>,
    state: Arc<DaemonState>,
) -> std::result::Result<Response<Full<Bytes>>, hyper::Error> {
    let (code, content_type, body) = match (req.method().clone(), req.uri().path()) {
        (Method::GET, "/metrics") => (
            StatusCode::OK,
            PROMETHEUS_CONTENT_TYPE,
            state.render_prometheus_metrics().into_bytes(),
        ),
        (Method::GET, "/health") | (Method::GET, "/v1/health") => {
            let h = state.handle_health();
            (
                StatusCode::OK,
                "application/json",
                serde_json::to_vec(&h).unwrap_or_default(),
            )
        }
        _ => (
            StatusCode::NOT_FOUND,
            "application/json",
            serde_json::to_vec(&serde_json::json!({ "error": "not found" })).unwrap_or_default(),
        ),
    };
    Ok(Response::builder()
        .status(code)
        .header("content-type", content_type)
        .body(Full::new(Bytes::from(body)))
        .unwrap())
}

fn mount_fs(fstype: &str, src: &Path, target: &Path, options: &str) -> Result<()> {
    let out = Command::new("mount")
        .args(["-t", fstype, "-o", options])
        .arg(src)
        .arg(target)
        .output()
        .with_context(|| format!("exec mount -t {fstype}"))?;
    if !out.status.success() {
        bail!(
            "mount -t {fstype} -o {options} {} {} failed: {}",
            src.display(),
            target.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn umount_lazy(target: &Path) -> Result<()> {
    let _ = Command::new("umount").args(["-l"]).arg(target).status();
    Ok(())
}

/// Remove oldest materialized non-EROFS state directories under `<data_root>/states/` once count
/// exceeds `max_keep` (skips `.tmp-*` staging directories).
pub(crate) fn prune_old_state_dirs(states_root: &Path, max_keep: usize) {
    let Ok(rd) = fs::read_dir(states_root) else {
        return;
    };
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            if s.starts_with(".tmp-") {
                return None;
            }
            let meta = e.metadata().ok()?;
            if !meta.is_dir() {
                return None;
            }
            let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            Some((mtime, e.path()))
        })
        .collect();
    if entries.len() <= max_keep {
        return;
    }
    entries.sort_by_key(|(mtime, _)| *mtime);
    let remove_count = entries.len() - max_keep;
    for (_, path) in entries.into_iter().take(remove_count) {
        let _ = fs::remove_dir_all(path);
    }
}

fn chown_path(path: &Path, uid: u32, gid: u32) {
    #[cfg(unix)]
    {
        if let Ok(cpath) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) {
            unsafe {
                let _ = libc::chown(cpath.as_ptr(), uid, gid);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (path, uid, gid);
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
