//! `layr-node-daemon` — per-node EKS AL2023 DaemonSet exposing instant `<100ms` CoW mounts
//! (`EROFS + NBD + overlayfs` for `target/` & datasets, 64 KiB block-CoW `ext4 + NBD` for
//! `PGDATA`, and 32-byte `freeze` handoff / `debug freeze` crash snapshots) over a Unix socket.
//!
//! Shares a single `NodeImageEngine` with the optional in-process `containerd` snapshotter.

use crate::block_store::{
    peer_client_from_url, BlockBackend, ChunkStats, ChunkedBlockDevice, CowBlockDevice,
    RemoteChunkFetcher,
};
use crate::engine::{
    mount_fs, umount_lazy, AttachedBlockDevice, NodeImageEngine, RoLeaseRequest, RoReleaseRequest,
    MAX_IDLE_RO_MOUNTS,
};
use crate::erofs::{
    build_erofs_tree_to_pool_filtered, extract_erofs_bytes, BlockImageKind, BlockImageManifest,
    DEFAULT_IMAGE_CHUNK_SIZE, IMAGE_ENTRY_EROFS, IMAGE_ENTRY_MANIFEST,
};
use crate::ublk::{resolve_block_backend, BlockBackendMode};
use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use layr_net::{RemoteTransport, S3Store};
use layr_objects::{ObjectId, ObjectPool, Tree};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, UnixListener};

pub const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

fn default_drain_timeout_secs() -> u64 { 30 }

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
    /// Optional Unix socket to also serve `containerd` Snapshots v1 in-process on the shared engine.
    #[serde(default)]
    pub snapshotter_socket: Option<PathBuf>,
    /// Snapshotter metadata root when `snapshotter_socket` is enabled.
    #[serde(default)]
    pub snapshotter_root: Option<PathBuf>,
    /// Graceful drain window on SIGTERM before force-unmounting active leases (default 30s).
    #[serde(default = "default_drain_timeout_secs")]
    pub drain_timeout_secs: u64,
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
            snapshotter_socket: None,
            snapshotter_root: None,
            drain_timeout_secs: default_drain_timeout_secs(),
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
    /// Optional frozen PR `state_id` prepended as highest-priority read-only `lowerdir`.
    #[serde(default)]
    pub from_state: Option<String>,
    #[serde(default)]
    pub remote_url: Option<String>,
    #[serde(default)]
    pub s3_url: Option<String>,
    /// `"erofs-overlay"` (default) or `"cow-block"` (writable 64 KiB CoW `ext4`).
    #[serde(default = "default_mount_mode")]
    pub mode: String,
    #[serde(default)]
    pub owner_uid: Option<u32>,
    #[serde(default)]
    pub owner_gid: Option<u32>,
    /// Optional compatibility/toolchain filter (e.g. `rustc 1.100.0`).
    #[serde(default)]
    pub toolchain: Option<String>,
    /// Optional content key (e.g. lockfile digest) preferred before fallback to newest image.
    #[serde(default)]
    pub key: Option<String>,
    /// When true with `key`, fail with cache miss instead of falling back to another key.
    #[serde(default)]
    pub exact_key: bool,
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
            toolchain: None,
            key: None,
            exact_key: false,
        }
    }
}

fn default_mount_mode() -> String { "erofs-overlay".to_string() }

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
pub struct LeaseQueryRequest {
    #[serde(default)]
    pub pod_id: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
}

/// First-class metadata for an active `layr-node-daemon` mount lease.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MountLeaseInfo {
    pub pod_id: String,
    pub project: String,
    #[serde(default)]
    pub cache_name: Option<String>,
    pub merged_path: String,
    #[serde(default)]
    pub upper_path: Option<String>,
    pub tree_id: String,
    pub baseline_mtime: i64,
    pub mode: String,
    pub mounted_at: i64,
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

fn default_health_block_backend() -> String { BlockBackendMode::Nbd.as_str().to_string() }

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
    /// The daemon attaches only verified/clean block images by name (never partial `v3/` build trees).
    #[serde(default)]
    pub raw_images_by_name: bool,
    #[serde(default)]
    pub draining: bool,
    #[serde(default)]
    pub active_ro_leases: usize,
}

/// Compose overlayfs `lowerdir` paths in exact highest-to-lowest precedence order:
/// 1. `from_state_dir` (frozen PR artifact / `node freeze` state) — highest priority
/// 2. `extra_lowers` (explicit extra lower layers, in order)
/// 3. `base_lower` (warm `main` `target-erofs` base) — lowest priority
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
    if let Some(state_dir) = from_state_dir { push_unique(state_dir); }
    for extra in extra_lowers { push_unique(extra); }
    push_unique(base_lower);
    out
}

/// Decide whether a `cache_entries` row is eligible for by-name image mounting.
///
/// Decouples block-image `format` (`erofs` | `ext4`) from adapter `toolchain` while preserving
/// the build-evidence invariant: partial/obligation-bearing build trees (`v3/...`) and plain
/// non-`noop` directory trees are never mounted by name.
pub fn is_mountable_image_entry(
    ce: &layr_net::CacheEntryRecord,
    cache_name: &str,
    raw_noop: &str,
    wanted_toolchain: Option<&str>,
) -> bool {
    if ce.cache_name != cache_name || ce.toolchain.starts_with("v3/") {
        return false;
    }
    let is_block_image = matches!(
        ce.format.as_str(),
        layr_core::db::CACHE_FORMAT_EROFS | layr_core::db::CACHE_FORMAT_EXT4
    ) || ce.toolchain == raw_noop;
    if !is_block_image {
        return false;
    }
    match wanted_toolchain {
        Some(tc) if !tc.is_empty() => ce.toolchain == tc || ce.toolchain == raw_noop,
        _ => true,
    }
}

struct PodMount {
    info: MountLeaseInfo,
    merged_path: PathBuf,
    upper_path: Option<PathBuf>,
    pod_dir: PathBuf,
    devices: Vec<Arc<ChunkedBlockDevice>>,
    ro_keys: Vec<String>,
    is_cow: bool,
    _cow_dev: Option<AttachedBlockDevice>,
}

const META_CACHE_TTL: Duration = Duration::from_secs(5);
const MAX_CACHED_STATE_DIRS: usize = 16;

pub struct DaemonState {
    cfg: NodeDaemonConfig,
    engine: Arc<NodeImageEngine>,
    draining: AtomicBool,
    state_materialize_lock: Mutex<()>,
    pod_mounts: Mutex<HashMap<String, PodMount>>,
    meta_cache: Mutex<HashMap<String, (Instant, layr_net::ProjectMetaSnapshot)>>,
}

impl DaemonState {
    pub fn new(cfg: NodeDaemonConfig, rt: tokio::runtime::Handle) -> Result<Self> {
        let engine = Arc::new(NodeImageEngine::new(
            cfg.data_root.clone(),
            cfg.mount_root.clone(),
            cfg.layr_home.clone(),
            cfg.peer_url.clone(),
            cfg.s3_prefix.clone(),
            cfg.mem_cache_mb,
            cfg.block_backend,
            rt,
        )?);
        Ok(Self {
            cfg,
            engine,
            draining: AtomicBool::new(false),
            state_materialize_lock: Mutex::new(()),
            pod_mounts: Mutex::new(HashMap::new()),
            meta_cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn engine(&self) -> &Arc<NodeImageEngine> { &self.engine }
    pub fn refresh_nvme_pool_bytes(&self) { self.engine.refresh_nvme_pool_bytes(); }
    pub fn pool(&self) -> &ObjectPool { self.engine.pool() }
    pub fn stats(&self) -> &Arc<ChunkStats> { self.engine.stats() }
    pub fn active_mounts(&self) -> usize { self.pod_mounts.lock().unwrap().len() }
    pub fn is_draining(&self) -> bool { self.draining.load(Ordering::Acquire) }
    pub fn begin_drain(&self) { self.draining.store(true, Ordering::Release); }

    pub fn render_prometheus_metrics(&self) -> String {
        self.engine.stats().render_prometheus_metrics(self.active_mounts())
    }

    pub fn list_leases(&self) -> Vec<MountLeaseInfo> {
        self.pod_mounts.lock().unwrap().values().map(|pm| pm.info.clone()).collect()
    }

    pub fn find_lease(&self, req: &LeaseQueryRequest) -> Option<MountLeaseInfo> {
        let pods = self.pod_mounts.lock().unwrap();
        if let Some(ref pod_id) = req.pod_id {
            return pods.get(pod_id).map(|pm| pm.info.clone());
        }
        if let Some(ref raw_path) = req.path {
            let target = fs::canonicalize(raw_path).unwrap_or_else(|_| PathBuf::from(raw_path));
            return pods.values().find(|pm| {
                pm.merged_path == target
                    || fs::canonicalize(&pm.merged_path).ok().as_ref() == Some(&target)
            }).map(|pm| pm.info.clone());
        }
        None
    }

    fn resolve_tree_id(&self, req: &MountRequest) -> Result<(ObjectId, i64, Option<String>)> {
        if let Some(ref tid) = req.tree_id {
            return Ok((ObjectId::from_hex(tid)?, 0, None));
        }
        let cache_name = req.cache_name.as_deref().unwrap_or(crate::client::DEFAULT_CACHE_NAME);
        let peer_url = req.remote_url.as_deref().or(self.cfg.peer_url.as_deref());
        let s3_url = req.s3_url.as_deref().or(self.cfg.s3_prefix.as_deref());

        let snap = self.fetch_meta_snapshot(&req.project, peer_url, s3_url)?;
        let mut by_commit: HashMap<&str, &layr_net::CacheEntryRecord> = HashMap::new();
        let raw = layr_cache::PlatformKey::for_adapter("noop").toolchain;
        for ce in &snap.cache_entries {
            if is_mountable_image_entry(ce, cache_name, &raw, req.toolchain.as_deref()) {
                match by_commit.get(ce.commit_oid.as_str()) {
                    Some(prev) if prev.created_at >= ce.created_at => {}
                    _ => { by_commit.insert(ce.commit_oid.as_str(), ce); }
                }
            }
        }
        let matched = if let Some(ref key) = req.key {
            by_commit.get(key.as_str()).copied().or_else(|| {
                (!req.exact_key).then(|| by_commit.values().copied().max_by_key(|ce| ce.created_at)).flatten()
            })
        } else {
            req.ancestors
                .iter()
                .find_map(|oid| by_commit.get(oid.as_str()).copied())
                .or_else(|| by_commit.values().copied().max_by_key(|ce| ce.created_at))
        }
        .ok_or_else(|| anyhow!(
            "no mountable image '{cache_name}' found for project '{}'; publish an EROFS/ext4 image or pass --tree-id",
            req.project
        ))?;

        Ok((
            ObjectId::from_hex(&matched.tree_id)?,
            matched.baseline_mtime,
            Some(matched.commit_oid.clone()),
        ))
    }

    fn fetch_meta_snapshot(
        &self, project: &str, peer_url: Option<&str>, s3_url: Option<&str>,
    ) -> Result<layr_net::ProjectMetaSnapshot> {
        let cache_key = format!("{project}|{}|{}", peer_url.unwrap_or(""), s3_url.unwrap_or(""));
        if let Some((ts, snap)) = self.meta_cache.lock().unwrap().get(&cache_key) && ts.elapsed() < META_CACHE_TTL {
            return Ok(snap.clone());
        }
        if let Some(u) = peer_url
            && let Ok(Some(client)) = self.engine.get_or_create_peer_client(u)
            && let Ok(snap) = client.get_project_meta_blocking(project, None, true)
        {
            self.meta_cache.lock().unwrap().insert(cache_key, (Instant::now(), snap.clone()));
            return Ok(snap);
        }
        if let Some(u) = s3_url {
            let t = RemoteTransport::parse(u)?;
            if let Some(snap) = S3Store::from_transport(&t, None)?.get_project_meta(project)? {
                self.meta_cache.lock().unwrap().insert(cache_key, (Instant::now(), snap.clone()));
                return Ok(snap);
            }
        }
        bail!("failed to fetch project metadata for '{project}' from peer or S3")
    }

    fn materialize_tree_to_dir(
        &self,
        tree_id: ObjectId,
        fetcher: &RemoteChunkFetcher,
        dst: &Path,
    ) -> Result<()> {
        self.engine.ensure_blob_local(tree_id, fetcher)?;
        let tree = Tree::decode(&self.engine.pool.get_blob(&tree_id)?)?;

        if let (Some(meta_oid), Some(img_oid)) = (
            tree.entries.get(IMAGE_ENTRY_MANIFEST).and_then(|e| e.object_id),
            tree.entries.get(IMAGE_ENTRY_EROFS).and_then(|e| e.object_id),
        ) {
            self.engine.ensure_blob_local(meta_oid, fetcher)?;
            let manifest: BlockImageManifest =
                serde_json::from_slice(&self.engine.pool.get_blob(&meta_oid)?)?;
            if manifest.kind != BlockImageKind::Erofs {
                bail!("from_state tree {tree_id} has unsupported block image kind {:?}", manifest.kind);
            }
            self.engine.ensure_blob_local(img_oid, fetcher)?;
            let cm = self.engine.pool.get_chunk_manifest(&img_oid)?;
            self.engine.ensure_blobs_batch_local(&cm.chunks, fetcher)?;

            let dev = ChunkedBlockDevice::new_with_shared_lru(
                manifest.clone(),
                cm.chunks,
                self.engine.pool.clone(),
                fetcher.clone(),
                self.engine.rt.clone(),
                self.engine.shared_lru.clone(),
                self.engine.stats.clone(),
            );
            let mut img_bytes = vec![0u8; manifest.total_bytes as usize];
            dev.read_at(0, &mut img_bytes)?;
            fs::create_dir_all(dst)?;
            extract_erofs_bytes(&img_bytes, dst)?;
            return Ok(());
        }

        self.engine.ensure_tree_closure_local(tree_id, fetcher)?;
        self.engine.pool.checkout_cache_tree(&tree_id, dst)?;
        Ok(())
    }

    fn clean_state_id(state_id: &str) -> Result<&str> {
        let clean = state_id.trim();
        if clean.is_empty() || clean.contains('/') || clean.contains('\\') || clean.contains("..") {
            bail!("invalid from_state identifier '{state_id}'");
        }
        Ok(clean)
    }

    fn resolve_from_state_target(
        &self,
        state_id: &str,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
    ) -> Result<(String, ObjectId, RemoteChunkFetcher)> {
        let clean_id = Self::clean_state_id(state_id)?;
        let state_oid = ObjectId::from_hex(clean_id)
            .with_context(|| format!("invalid from_state ObjectId '{clean_id}'"))?;
        let fetcher = RemoteChunkFetcher::from_urls(&self.cfg.layr_home, peer_url, s3_url)?;
        self.engine.ensure_blob_local(state_oid, &fetcher)?;
        let raw = self.engine.pool.get_blob(&state_oid)?;
        let target_tree_id = if Tree::decode(&raw).is_ok() {
            state_oid
        } else if let Ok(snap) = serde_json::from_slice::<crate::debug::DebugSnapshotManifest>(&raw) {
            let hex = snap.body.overlay_tree_id.as_deref().or(snap.body.capture_tree_id.as_deref())
                .ok_or_else(|| anyhow!("debug snapshot '{clean_id}' contains no artifact tree"))?;
            ObjectId::from_hex(hex)?
        } else {
            bail!("state '{clean_id}' is neither a Layr tree nor a debug snapshot manifest");
        };
        Ok((clean_id.to_string(), target_tree_id, fetcher))
    }

    pub fn resolve_from_state_dir(
        &self,
        state_id: &str,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
    ) -> Result<PathBuf> {
        let clean_id = Self::clean_state_id(state_id)?;
        let states_root = self.cfg.data_root.join("states");
        let state_dir = states_root.join(clean_id);
        if state_dir.is_dir() { return Ok(state_dir); }
        let _guard = self.state_materialize_lock.lock().unwrap();
        if state_dir.is_dir() { return Ok(state_dir); }
        fs::create_dir_all(&states_root)?;
        let (clean_id, target_tree_id, fetcher) = self.resolve_from_state_target(clean_id, peer_url, s3_url)?;
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let staging_dir = states_root.join(format!(".tmp-{clean_id}-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&staging_dir)?;
        if let Err(err) = self.materialize_tree_to_dir(target_tree_id, &fetcher, &staging_dir) {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }
        if let Err(err) = fs::rename(&staging_dir, &state_dir) {
            let _ = fs::remove_dir_all(&staging_dir);
            if state_dir.is_dir() { return Ok(state_dir); }
            return Err(err).with_context(|| format!("publish materialized state {} -> {}", staging_dir.display(), state_dir.display()));
        }
        prune_old_state_dirs(&states_root, MAX_CACHED_STATE_DIRS);
        Ok(state_dir)
    }

    pub fn resolve_from_state_erofs_tree_id(
        &self,
        state_id: &str,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
    ) -> Result<Option<ObjectId>> {
        let (_, target_tree_id, fetcher) = self.resolve_from_state_target(state_id, peer_url, s3_url)?;
        self.engine.ensure_blob_local(target_tree_id, &fetcher)?;
        let tree = Tree::decode(&self.engine.pool.get_blob(&target_tree_id)?)?;
        Ok((tree.entries.contains_key(IMAGE_ENTRY_MANIFEST) && tree.entries.contains_key(IMAGE_ENTRY_EROFS)).then_some(target_tree_id))
    }

    fn handle_mount(&self, req: MountRequest) -> Result<MountResponse> {
        if self.is_draining() {
            bail!("node daemon is draining; refusing new mount for '{}'", req.pod_id);
        }
        let t0 = Instant::now();
        let peer_url = req.remote_url.as_deref().or(self.cfg.peer_url.as_deref());
        let s3_url = req.s3_url.as_deref().or(self.cfg.s3_prefix.as_deref());
        let (tree_id, fallback_baseline, matched_commit) = self.resolve_tree_id(&req)?;

        let _ = self.handle_unmount(&req.pod_id);

        let pod_dir = self.cfg.data_root.join("pods").join(&req.pod_id);
        let merged_path = self.cfg.mount_root.join("pods").join(&req.pod_id);
        fs::create_dir_all(&pod_dir)?;
        fs::create_dir_all(&merged_path)?;

        let lease_holder = format!("pod:{}", req.pod_id);
        let pod_id_for_finish = req.pod_id.clone();
        let finish_mount = |mut pod_mount: PodMount,
                            upper_path: Option<String>,
                            manifest_baseline: i64,
                            total_bytes: u64,
                            shared_ro_hit: bool,
                            metadata_chunks_fetched: usize| {
            let baseline = if manifest_baseline > 0 { manifest_baseline } else { fallback_baseline };
            pod_mount.info.baseline_mtime = baseline;
            self.pod_mounts.lock().unwrap().insert(pod_id_for_finish.clone(), pod_mount);
            MountResponse {
                ok: true,
                pod_id: pod_id_for_finish,
                tree_id: tree_id.to_hex(),
                commit_oid: matched_commit,
                merged_path: merged_path.to_string_lossy().to_string(),
                upper_path,
                baseline_mtime: baseline,
                total_bytes,
                shared_ro_hit,
                metadata_chunks_fetched,
                mount_ms: t0.elapsed().as_millis() as u64,
            }
        };

        let base_info = |upper: Option<String>| MountLeaseInfo {
            pod_id: req.pod_id.clone(),
            project: req.project.clone(),
            cache_name: req.cache_name.clone(),
            merged_path: merged_path.to_string_lossy().to_string(),
            upper_path: upper,
            tree_id: tree_id.to_hex(),
            baseline_mtime: 0,
            mode: req.mode.clone(),
            mounted_at: layr_core::now_unix(),
        };

        if req.mode == "cow-block" {
            let (manifest, base_dev, prefetched) = self.engine.load_block_device(
                tree_id, peer_url, s3_url, Some(&req.project), req.cache_name.as_deref(),
            )?;
            let _ = base_dev.prefetch_hot_chunks();
            self.engine.pin_tree_on_peer(peer_url, tree_id);
            let cow_dev = Arc::new(CowBlockDevice::create(base_dev.clone(), pod_dir.join("cow.blk"))?);
            let block_dev = self.engine.attach_block_device(cow_dev)?;
            mount_fs("ext4", block_dev.dev_path(), &merged_path, "rw,noatime,nodiratime")?;
            return Ok(finish_mount(
                PodMount {
                    info: base_info(None),
                    merged_path: merged_path.clone(), upper_path: None, pod_dir,
                    devices: vec![base_dev], ro_keys: Vec::new(), is_cow: true, _cow_dev: Some(block_dev),
                },
                None, manifest.baseline_mtime, manifest.total_bytes, false, prefetched,
            ));
        }

        let base_cache_name = req.cache_name.as_deref().or(Some(crate::client::DEFAULT_CACHE_NAME));
        let (base_ro, ro_hit, mut prefetched) = self.engine.ensure_shared_ro_erofs(
            tree_id, peer_url, s3_url, Some(&req.project), base_cache_name, Some(&lease_holder),
        )?;
        let mut devices: Vec<Arc<ChunkedBlockDevice>> = Vec::new();
        let mut ro_keys: Vec<String> = vec![tree_id.to_hex()];

        let from_state_dir = match req.from_state.as_deref() {
            Some(state_id) if !state_id.trim().is_empty() => {
                match self.resolve_from_state_erofs_tree_id(state_id, peer_url, s3_url)? {
                    Some(state_erofs_id) => {
                        let (state_ro, _, state_pf) = self.engine.ensure_shared_ro_erofs(
                            state_erofs_id, peer_url, s3_url, Some(&req.project), None, Some(&lease_holder),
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
            let (extra_ro, _, extra_pf) = self.engine.ensure_shared_ro_erofs(
                extra_id, peer_url, s3_url, Some(&req.project), None, Some(&lease_holder),
            )?;
            prefetched += extra_pf;
            devices.push(extra_ro.device.clone());
            ro_keys.push(extra_id.to_hex());
            extra_lower_paths.push(extra_ro.mount_point.clone());
        }
        devices.push(base_ro.device.clone());
        let lower_dirs: Vec<String> = build_overlay_lowerdirs(
            &base_ro.mount_point, from_state_dir.as_deref(), &extra_lower_paths,
        )
        .into_iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();

        let (upper_dir, work_dir) = (pod_dir.join("upper"), pod_dir.join("work"));
        fs::create_dir_all(&upper_dir)?;
        fs::create_dir_all(&work_dir)?;

        let uid = req.owner_uid.unwrap_or(self.cfg.default_uid as u32);
        let gid = req.owner_gid.unwrap_or(self.cfg.default_gid as u32);
        chown_path(&upper_dir, uid, gid);
        chown_path(&merged_path, uid, gid);

        let opts = format!(
            "lowerdir={},upperdir={},workdir={},index=off,metacopy=off",
            lower_dirs.join(":"), upper_dir.display(), work_dir.display(),
        );
        mount_fs("overlay", Path::new("overlay"), &merged_path, &opts)?;

        let upper_str = Some(upper_dir.to_string_lossy().to_string());
        Ok(finish_mount(
            PodMount {
                info: base_info(upper_str.clone()),
                merged_path: merged_path.clone(), upper_path: Some(upper_dir), pod_dir,
                devices, ro_keys, is_cow: false, _cow_dev: None,
            },
            upper_str, base_ro.manifest.baseline_mtime, base_ro.manifest.total_bytes, ro_hit, prefetched,
        ))
    }

    fn handle_unmount(&self, pod_id: &str) -> Result<bool> {
        let pm = self.pod_mounts.lock().unwrap().remove(pod_id);
        let Some(mut pm) = pm else { return Ok(false); };
        for dev in &pm.devices {
            if pm.is_cow { let _ = dev.flush_hotset(); } else { let _ = dev.persist_hotset_snapshot(); }
        }
        let _ = umount_lazy(&pm.merged_path);
        if let Some(ref mut dev) = pm._cow_dev { dev.detach(); }
        let _ = fs::remove_dir_all(&pm.merged_path);
        let _ = fs::remove_dir_all(&pm.pod_dir);
        let lease_holder = format!("pod:{pod_id}");
        if !self.engine.release_ro_lease(&lease_holder, None) {
            self.engine.evict_idle_ro_mounts(MAX_IDLE_RO_MOUNTS);
        }
        Ok(true)
    }

    fn handle_freeze(&self, req: FreezeRequest) -> Result<FreezeResponse> {
        let t0 = Instant::now();
        let (upper, devices, ro_keys) = {
            let guard = self.pod_mounts.lock().unwrap();
            let pm = guard.get(&req.pod_id)
                .ok_or_else(|| anyhow!("no overlayfs upperdir mounted for pod '{}'", req.pod_id))?;
            let upper = pm.upper_path.clone()
                .ok_or_else(|| anyhow!("no overlayfs upperdir mounted for pod '{}'", req.pod_id))?;
            (upper, pm.devices.clone(), pm.ro_keys.clone())
        };
        let base_mtime_cutoff = {
            let guard = self.engine.ro_mounts.lock().unwrap();
            ro_keys.iter()
                .filter_map(|k| guard.get(k).map(|ro| ro.manifest.baseline_mtime))
                .filter(|&m| m > 0)
                .max()
        };
        for dev in &devices { let _ = dev.persist_hotset_snapshot(); }
        let now = layr_core::now_unix();
        let skip_cutoff = base_mtime_cutoff.filter(|&m| m < now);
        let rep = build_erofs_tree_to_pool_filtered(
            &upper, now, self.cfg.default_uid, self.cfg.default_gid,
            DEFAULT_IMAGE_CHUNK_SIZE, None, skip_cutoff, &self.engine.pool,
        )?;
        let mut chunks_pushed = 0usize;
        if req.push_to_peer
            && let Some(u) = req.remote_url.as_deref().or(self.cfg.peer_url.as_deref())
        {
            chunks_pushed = self.push_erofs_tree_to_peer(u, rep.tree_id)?;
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
        let client = peer_client_from_url(&self.cfg.layr_home, peer_url)?
            .ok_or_else(|| anyhow!("freeze push requires a peer:// or layr:// remote"))?;
        let mut all_ids = std::collections::HashSet::new();
        all_ids.insert(tree_id);
        let tree = Tree::decode(&self.engine.pool.get_blob(&tree_id)?)?;
        for te in tree.entries.values() {
            if let Some(oid) = te.object_id { self.engine.pool.collect_blob_closure(&oid, &mut all_ids)?; }
        }
        let id_list: Vec<ObjectId> = all_ids.into_iter().collect();
        let missing_ids: Vec<ObjectId> = self.engine.rt.block_on(async {
            let mut missing = Vec::new();
            for page in id_list.chunks(4096) {
                match client.has_objects(page, &[]).await {
                    Ok(resp) => missing.extend(resp.missing_blobs.into_iter().filter_map(|h| ObjectId::from_hex(&h).ok())),
                    Err(_) => missing.extend_from_slice(page),
                }
            }
            missing
        });
        if missing_ids.is_empty() { return Ok(0); }
        let pool = self.engine.pool.clone();
        let batches: Vec<Vec<ObjectId>> = missing_ids.chunks(128).map(|c| c.to_vec()).collect();
        self.engine.rt.block_on(async move {
            let sem = Arc::new(tokio::sync::Semaphore::new(8));
            let mut join_set = tokio::task::JoinSet::new();
            for batch in batches {
                let permit = sem.clone().acquire_owned().await?;
                let (c, p) = (client.clone(), pool.clone());
                join_set.spawn(async move {
                    let _permit = permit;
                    let mut items = Vec::with_capacity(batch.len());
                    for oid in &batch {
                        if let Ok(frame) = p.get_blob_raw_frame(oid) {
                            items.push((layr_net::protocol::BATCH_KIND_BLOB, oid.to_hex(), frame));
                        }
                    }
                    if items.is_empty() { return Ok::<usize, anyhow::Error>(0); }
                    let n = items.len();
                    c.batch_put(&items).await?;
                    Ok(n)
                });
            }
            let mut total = 0usize;
            while let Some(res) = join_set.join_next().await { total += res??; }
            Ok::<usize, anyhow::Error>(total)
        })
    }

    pub fn handle_health(&self) -> NodeHealthResponse {
        let draining = self.is_draining();
        NodeHealthResponse {
            status: if draining { "draining" } else { "ok" }.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            active_ro_trees: self.engine.active_ro_trees(),
            active_pod_mounts: self.active_mounts(),
            mem_hits: self.engine.stats.mem_hits.load(Ordering::Relaxed),
            nvme_hits: self.engine.stats.nvme_hits.load(Ordering::Relaxed),
            remote_fetches: self.engine.stats.remote_fetches.load(Ordering::Relaxed),
            bytes_fetched: self.engine.stats.bytes_fetched.load(Ordering::Relaxed),
            nvme_pool_bytes: self.engine.nvme_pool_bytes(),
            hotset_prefetched_chunks: self.engine.stats.hotset_prefetched_chunks.load(Ordering::Relaxed),
            block_backend: resolve_block_backend(self.cfg.block_backend).as_str().to_string(),
            raw_images_by_name: true,
            draining,
            active_ro_leases: self.engine.active_ro_lease_count(),
        }
    }
}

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

/// Start the per-node Unix-socket HTTP daemon (`layr node serve`), optionally hosting the
/// `containerd` proxy snapshotter in-process on the exact same `NodeImageEngine`.
pub async fn run_node_daemon(cfg: NodeDaemonConfig) -> Result<()> {
    fs::create_dir_all(&cfg.data_root)?;
    fs::create_dir_all(&cfg.mount_root)?;
    if let Some(parent) = cfg.socket_path.parent() { fs::create_dir_all(parent)?; }
    if cfg.socket_path.exists() { let _ = fs::remove_file(&cfg.socket_path); }

    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("modprobe").arg("erofs").status();
        let _ = Command::new("modprobe").arg("overlay").status();
        if matches!(cfg.block_backend, BlockBackendMode::Auto | BlockBackendMode::Ublk) {
            let _ = Command::new("modprobe").arg("ublk_drv").status();
        }
        let _ = crate::nbd::ensure_nbd_module();
    }

    let state = Arc::new(DaemonState::new(cfg.clone(), tokio::runtime::Handle::current())?);

    let metrics_task = if let Some(ref addr) = cfg.metrics_listen {
        let (bound, handle) = spawn_metrics_server(addr, state.clone()).await?;
        eprintln!("Layr v2 NodeDaemon metrics listening on http://{bound}/metrics");
        Some(handle)
    } else {
        None
    };

    let snapshotter_task = if let Some(ref snap_sock) = cfg.snapshotter_socket {
        let snap_cfg = crate::snapshotter::SnapshotterConfig {
            socket_path: snap_sock.clone(),
            root_dir: cfg.snapshotter_root.clone().unwrap_or_else(|| cfg.data_root.join("snapshotter")),
            node_socket: cfg.socket_path.clone(),
            default_peer: cfg.peer_url.clone(),
        };
        let eng = state.engine().clone();
        Some(tokio::spawn(async move {
            if let Err(e) = crate::snapshotter::run_snapshotter_server_with_engine(snap_cfg, Some(eng)).await {
                eprintln!("Layr in-process snapshotter exited with error: {e:#}");
            }
        }))
    } else {
        None
    };

    let disk_stats_state = state.clone();
    let disk_stats_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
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

    eprintln!(
        "Layr v2 NodeDaemon listening on unix://{} (nvme={}, mounts={}, drain={}s)",
        cfg.socket_path.display(), cfg.data_root.display(), cfg.mount_root.display(), cfg.drain_timeout_secs,
    );

    let mut drain_deadline: Option<Instant> = None;
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        if let Some(deadline) = drain_deadline {
            if state.active_mounts() == 0 || Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                accept_res = listener.accept() => {
                    if let Ok((stream, _)) = accept_res {
                        let st = state.clone();
                        tokio::spawn(async move {
                            let svc = service_fn(move |req| handle_http(req, st.clone()));
                            let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
                        });
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
            continue;
        }
        tokio::select! {
            accept_res = listener.accept() => {
                let (stream, _) = accept_res?;
                let st = state.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req| handle_http(req, st.clone()));
                    let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
                });
            }
            _ = &mut shutdown => {
                state.begin_drain();
                let active = state.active_mounts();
                if active > 0 && cfg.drain_timeout_secs > 0 {
                    eprintln!("Layr NodeDaemon draining {active} active mount(s) for up to {}s...", cfg.drain_timeout_secs);
                    drain_deadline = Some(Instant::now() + Duration::from_secs(cfg.drain_timeout_secs));
                } else {
                    break;
                }
            }
        }
    }

    eprintln!("Layr NodeDaemon shutting down cleanly...");
    if let Some(handle) = metrics_task { handle.abort(); }
    if let Some(handle) = snapshotter_task { handle.abort(); }
    disk_stats_task.abort();
    let pod_ids: Vec<String> = state.pod_mounts.lock().unwrap().keys().cloned().collect();
    for pid in pod_ids { let _ = state.handle_unmount(&pid); }
    state.engine.shutdown_ro_mounts();
    let _ = fs::remove_file(&cfg.socket_path);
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
            let code = if h.draining { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::OK };
            Ok((code, "application/json", serde_json::to_vec(&h)?))
        }
        (Method::GET, "/metrics") => Ok((StatusCode::OK, PROMETHEUS_CONTENT_TYPE, state.render_prometheus_metrics().into_bytes())),
        (Method::GET, "/v1/leases") => Ok((StatusCode::OK, "application/json", serde_json::to_vec(&state.list_leases())?)),
        (Method::POST, "/v1/lease-info") => {
            let body = req.into_body().collect().await?.to_bytes();
            let q: LeaseQueryRequest = serde_json::from_slice(&body)?;
            match state.find_lease(&q) {
                Some(info) => Ok((StatusCode::OK, "application/json", serde_json::to_vec(&info)?)),
                None => Ok((StatusCode::NOT_FOUND, "application/json", serde_json::to_vec(&serde_json::json!({ "error": "lease not found" }))?)),
            }
        }
        (Method::POST, "/v1/ro-acquire") => {
            if state.is_draining() {
                return Ok((StatusCode::SERVICE_UNAVAILABLE, "application/json", serde_json::to_vec(&serde_json::json!({ "error": "node daemon is draining" }))?));
            }
            let body = req.into_body().collect().await?.to_bytes();
            let rreq: RoLeaseRequest = serde_json::from_slice(&body)?;
            let eng = state.engine().clone();
            let rep = tokio::task::spawn_blocking(move || eng.acquire_ro_lease(&rreq))
                .await.map_err(|e| anyhow!("ro-acquire task panicked: {e}"))??;
            Ok((StatusCode::OK, "application/json", serde_json::to_vec(&rep)?))
        }
        (Method::POST, "/v1/ro-release") => {
            let body = req.into_body().collect().await?.to_bytes();
            let rreq: RoReleaseRequest = serde_json::from_slice(&body)?;
            let eng = state.engine().clone();
            let released = tokio::task::spawn_blocking(move || eng.release_ro_lease(&rreq.holder_id, rreq.tree_id.as_deref()))
                .await.map_err(|e| anyhow!("ro-release task panicked: {e}"))?;
            Ok((StatusCode::OK, "application/json", serde_json::to_vec(&serde_json::json!({ "ok": true, "released": released }))?))
        }
        (Method::POST, "/v1/mount") => {
            if state.is_draining() {
                return Ok((StatusCode::SERVICE_UNAVAILABLE, "application/json", serde_json::to_vec(&serde_json::json!({ "error": "node daemon is draining" }))?));
            }
            let body = req.into_body().collect().await?.to_bytes();
            let mreq: MountRequest = serde_json::from_slice(&body)?;
            let st = state.clone();
            let mrep = tokio::task::spawn_blocking(move || st.handle_mount(mreq))
                .await.map_err(|e| anyhow!("mount task panicked: {e}"))??;
            Ok((StatusCode::OK, "application/json", serde_json::to_vec(&mrep)?))
        }
        (Method::POST, "/v1/unmount") => {
            let body = req.into_body().collect().await?.to_bytes();
            let ureq: UnmountRequest = serde_json::from_slice(&body)?;
            let st = state.clone();
            let removed = tokio::task::spawn_blocking(move || st.handle_unmount(&ureq.pod_id))
                .await.map_err(|e| anyhow!("unmount task panicked: {e}"))??;
            Ok((StatusCode::OK, "application/json", serde_json::to_vec(&serde_json::json!({ "ok": true, "unmounted": removed }))?))
        }
        (Method::POST, "/v1/freeze") => {
            let body = req.into_body().collect().await?.to_bytes();
            let freq: FreezeRequest = serde_json::from_slice(&body)?;
            let st = state.clone();
            let frep = tokio::task::spawn_blocking(move || st.handle_freeze(freq))
                .await.map_err(|e| anyhow!("freeze task panicked: {e}"))??;
            Ok((StatusCode::OK, "application/json", serde_json::to_vec(&frep)?))
        }
        _ => Ok((StatusCode::NOT_FOUND, "application/json", serde_json::to_vec(&serde_json::json!({ "error": "not found" }))?)),
    }
}

fn build_http_resp(code: StatusCode, content_type: &'static str, body: Vec<u8>) -> Response<Full<Bytes>> {
    Response::builder().status(code).header("content-type", content_type).body(Full::new(Bytes::from(body))).unwrap()
}

pub(crate) async fn handle_http(
    req: Request<Incoming>,
    state: Arc<DaemonState>,
) -> std::result::Result<Response<Full<Bytes>>, hyper::Error> {
    let (code, ct, body) = match handle_http_inner(req, state).await {
        Ok(ok) => ok,
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "application/json",
            serde_json::to_vec(&serde_json::json!({ "error": format!("{err:#}") })).unwrap_or_default(),
        ),
    };
    Ok(build_http_resp(code, ct, body))
}

async fn handle_metrics_http(
    req: Request<Incoming>,
    state: Arc<DaemonState>,
) -> std::result::Result<Response<Full<Bytes>>, hyper::Error> {
    let (code, ct, body) = match (req.method().clone(), req.uri().path()) {
        (Method::GET, "/metrics") => (StatusCode::OK, PROMETHEUS_CONTENT_TYPE, state.render_prometheus_metrics().into_bytes()),
        (Method::GET, "/health") | (Method::GET, "/v1/health") => {
            let h = state.handle_health();
            let status = if h.draining { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::OK };
            (status, "application/json", serde_json::to_vec(&h).unwrap_or_default())
        }
        _ => (StatusCode::NOT_FOUND, "application/json", serde_json::to_vec(&serde_json::json!({ "error": "not found" })).unwrap_or_default()),
    };
    Ok(build_http_resp(code, ct, body))
}

pub(crate) fn prune_old_state_dirs(states_root: &Path, max_keep: usize) {
    let Ok(rd) = fs::read_dir(states_root) else { return; };
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name();
            if name.to_string_lossy().starts_with(".tmp-") { return None; }
            let meta = e.metadata().ok()?;
            if !meta.is_dir() { return None; }
            Some((meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH), e.path()))
        })
        .collect();
    if entries.len() <= max_keep { return; }
    entries.sort_by_key(|(mtime, _)| *mtime);
    let remove_count = entries.len() - max_keep;
    for (_, path) in entries.into_iter().take(remove_count) {
        let _ = fs::remove_dir_all(path);
    }
}

fn chown_path(path: &Path, uid: u32, gid: u32) {
    #[cfg(unix)]
    if let Ok(cpath) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) {
        unsafe { let _ = libc::chown(cpath.as_ptr(), uid, gid); }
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
