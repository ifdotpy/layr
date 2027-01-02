//! `layr-node-daemon` — per-node EKS AL2023 DaemonSet exposing instant `<100ms` CoW mounts
//! (`EROFS + NBD + overlayfs` for `target/` & datasets, 64 KiB block-CoW `ext4 + NBD` for
//! `PGDATA`, and 32-byte `freeze` handoff / `debug freeze` crash snapshots) over a Unix socket.
//!
//! Shares a single `NodeImageEngine` with the optional in-process `containerd` snapshotter.

#[cfg(unix)]
use crate::engine::MAX_BLOCKING_OPS;
use crate::{
    block_store::{
        BlockBackend, ChunkedBlockDevice, CowBlockDevice, RemoteChunkFetcher, peer_client_from_url, push_tree_closure_to_peer,
    },
    client::{DEFAULT_CACHE_NAME, DEFAULT_NODE_SOCKET},
    debug::DebugSnapshotManifest,
    engine::{AttachedBlockDevice, MAX_IDLE_RO_MOUNTS, NodeImageEngine, RoLeaseRequest, RoReleaseRequest, keyed_lock, mount_fs},
    erofs::{
        BlockImageKind, DEFAULT_IMAGE_CHUNK_SIZE, IMAGE_ENTRY_EROFS, IMAGE_ENTRY_MANIFEST, build_erofs_tree_to_pool_filtered,
        extract_erofs_bytes,
    },
    ublk::{BlockBackendMode, resolve_block_backend},
};
use Ordering::*;
use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use layr_core::{
    db::{CACHE_FORMAT_EROFS, CACHE_FORMAT_EXT4},
    now_unix,
};
use layr_net::{CacheEntryRecord, ProjectMetaSnapshot, RemoteTransport, S3Store};
use layr_objects::{
    ObjectId, ObjectPool, Tree,
    cost::{Cost, inc},
    fsutil::{elapsed_ms, now_unix_nanos, path_lossy, unpoison},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::HashMap,
    fs,
    mem::DropGuard,
    net::SocketAddr,
    path::{Path, PathBuf},
    process,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpListener, runtime::Handle, spawn, sync::Mutex as AsyncMutex, task::JoinHandle};
#[cfg(unix)]
use tokio::{
    net::UnixListener,
    pin, select,
    signal::ctrl_c,
    task::spawn_blocking,
    time::{MissedTickBehavior, interval, sleep, timeout},
};

pub use layr_net::PROMETHEUS_CONTENT_TYPE;
#[cfg(unix)]
use layr_objects::fsutil::{LocalTool, ensure_parent_dir, local_tool_cmd, lossy};
use serde_json::{from_slice, json, to_vec};

#[derive(Clone, Debug)]
pub struct NodeDaemonConfig {
    pub socket_path: PathBuf,
    pub data_root: PathBuf,
    pub mount_root: PathBuf,
    pub layr_home: PathBuf,
    pub peer_url: Option<String>,
    pub s3_prefix: Option<String>,
    pub mem_cache_mb: usize,
    pub default_uid: u16,
    pub default_gid: u16,
    /// Optional TCP bind address (e.g. `"0.0.0.0:9420"`) serving `GET /metrics` and `GET /health`.
    pub metrics_listen: Option<String>,
    /// Block device backend (`auto` | `ublk` | `nbd`; defaults to `auto`).
    pub block_backend: BlockBackendMode,
    /// Optional Unix socket to also serve `containerd` Snapshots v1 in-process on the shared engine.
    pub snapshotter_socket: Option<PathBuf>,
    /// Snapshotter metadata root when `snapshotter_socket` is enabled.
    pub snapshotter_root: Option<PathBuf>,
    /// Graceful drain window on SIGTERM before force-unmounting active leases (default 30s).
    pub drain_timeout_secs: u64,
    /// Maximum idle read-only EROFS mounts retained on the node before LRU eviction (default 8).
    pub max_ro_trees: usize,
    /// Maximum local NVMe chunk cache size in GiB before LRU eviction (0 = unlimited).
    pub max_nvme_gb: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MountRequest {
    pub project: String,
    pub pod_id: String,
    pub tree_id: Option<String>,
    pub cache_name: Option<String>,
    pub ancestors: Vec<String>,
    pub extra_lower_trees: Vec<String>,
    /// Optional frozen PR `state_id` prepended as highest-priority read-only `lowerdir`.
    pub from_state: Option<String>,
    pub remote_url: Option<String>,
    pub s3_url: Option<String>,
    /// `"erofs-overlay"` (default) or `"cow-block"` (writable 64 KiB CoW `ext4`).
    pub mode: String,
    pub owner_uid: Option<u32>,
    pub owner_gid: Option<u32>,
    /// Optional compatibility/toolchain filter (e.g. `rustc 1.100.0`).
    pub toolchain: Option<String>,
    /// Optional content key (e.g. lockfile digest) preferred before fallback to newest image.
    pub key: Option<String>,
    /// When true with `key`, fail with cache miss instead of falling back to another key.
    pub exact_key: bool,
    /// Opt-in Linux 5.10+ `overlayfs volatile` mode for disposable ephemeral pods (skips fsync/syncfs
    /// on upperdir; cannot be frozen or remounted after host crash).
    pub volatile: bool,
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

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LeaseQueryRequest {
    pub pod_id: Option<String>,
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
    #[serde(default)]
    pub volatile: bool,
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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeHealthResponse {
    pub status: String,
    pub version: String,
    pub active_ro_trees: usize,
    pub active_pod_mounts: usize,
    pub mem_hits: u64,
    pub nvme_hits: u64,
    pub remote_fetches: u64,
    #[serde(default)]
    pub remote_rpcs: u64,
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

impl Default for NodeDaemonConfig {
    fn default() -> Self {
        Self {
            socket_path: PathBuf::from(DEFAULT_NODE_SOCKET),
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
            drain_timeout_secs: 30,
            max_ro_trees: MAX_IDLE_RO_MOUNTS,
            max_nvme_gb: 0,
        }
    }
}

impl Default for MountRequest {
    fn default() -> Self {
        Self {
            project: String::new(),
            pod_id: String::new(),
            tree_id: None,
            cache_name: None,
            ancestors: vec![],
            extra_lower_trees: vec![],
            from_state: None,
            remote_url: None,
            s3_url: None,
            mode: "erofs-overlay".into(),
            owner_uid: None,
            owner_gid: None,
            toolchain: None,
            key: None,
            exact_key: false,
            volatile: false,
        }
    }
}

fn default_health_block_backend() -> String {
    BlockBackendMode::Nbd.as_str().to_string()
}

/// Compose overlayfs `lowerdir` paths in exact highest-to-lowest precedence order:
/// 1. `from_state_dir` (frozen PR artifact / `node freeze` state) — highest priority
/// 2. `extra_lowers` (explicit extra lower layers, in order)
/// 3. `base_lower` (warm `main` `target-erofs` base) — lowest priority
pub fn build_overlay_lowerdirs(base_lower: &Path, from_state_dir: Option<&Path>, extra_lowers: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(extra_lowers.len() + 2);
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

/// Decide whether a `cache_entries` row is eligible for by-name image mounting.
///
/// Decouples block-image `format` (`erofs` | `ext4`) from adapter `toolchain` while preserving
/// the build-evidence invariant: partial/obligation-bearing build trees (`v3/...`) and plain
/// non-`noop` directory trees are never mounted by name.
pub fn is_mountable_image_entry(ce: &CacheEntryRecord, cache_name: &str, raw_noop: &str, wanted_toolchain: Option<&str>) -> bool {
    if ce.cache_name != cache_name || ce.toolchain.starts_with("v3/") {
        return false;
    }
    let is_block_image = matches!(ce.format.as_str(), CACHE_FORMAT_EROFS | CACHE_FORMAT_EXT4) || ce.toolchain == raw_noop;
    if !is_block_image {
        return false;
    }
    match wanted_toolchain {
        Some(tc) if !tc.is_empty() => ce.toolchain == tc || ce.toolchain == raw_noop,
        _ => true,
    }
}

fn is_erofs_image_tree(tree: &Tree) -> bool {
    [IMAGE_ENTRY_MANIFEST, IMAGE_ENTRY_EROFS].iter().all(|name| tree.entries.get(*name).is_some_and(|e| e.object_id.is_some()))
}

struct PodMount {
    info: MountLeaseInfo,
    merged_path: PathBuf,
    upper_path: Option<PathBuf>,
    pod_dir: PathBuf,
    devices: Vec<Arc<ChunkedBlockDevice>>,
    ro_keys: Vec<String>,
    cow_dev: Option<AttachedBlockDevice>,
    /// Keeps the `from_state` entry pinned in `state_locks` so concurrent prunes skip active lowers.
    _state_pin: Option<Arc<Mutex<()>>>,
}

const META_CACHE_TTL: Duration = Duration::from_secs(5);
const MAX_CACHED_STATE_DIRS: usize = 16;

pub struct DaemonState {
    cfg: NodeDaemonConfig,
    engine: Arc<NodeImageEngine>,
    draining: AtomicBool,
    state_locks: Mutex<HashMap<String, Weak<Mutex<()>>>>,
    pod_locks: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    pod_mounts: Mutex<HashMap<String, PodMount>>,
    meta_cache: Mutex<HashMap<String, (Instant, ProjectMetaSnapshot)>>,
}

impl DaemonState {
    fn pods_l(&self) -> MutexGuard<'_, HashMap<String, PodMount>> {
        unpoison(self.pod_mounts.lock())
    }
    fn meta_l(&self) -> MutexGuard<'_, HashMap<String, (Instant, ProjectMetaSnapshot)>> {
        unpoison(self.meta_cache.lock())
    }
    fn pod_lock(&self, pod_id: &str) -> Arc<AsyncMutex<()>> {
        keyed_lock(&self.pod_locks, pod_id.to_owned())
    }
    pub fn new(cfg: NodeDaemonConfig, rt: Handle) -> Result<Self> {
        let engine = Arc::new(
            NodeImageEngine::new(
                cfg.data_root.clone(),
                cfg.mount_root.clone(),
                cfg.layr_home.clone(),
                cfg.peer_url.clone(),
                cfg.s3_prefix.clone(),
                cfg.mem_cache_mb,
                cfg.block_backend,
                rt,
            )?
            .with_limits(cfg.max_ro_trees, cfg.max_nvme_gb.saturating_mul(1024 * 1024 * 1024)),
        );
        Ok(Self {
            cfg,
            engine,
            draining: AtomicBool::new(false),
            state_locks: Mutex::new(HashMap::new()),
            pod_locks: Mutex::new(HashMap::new()),
            pod_mounts: Mutex::new(HashMap::new()),
            meta_cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn engine(&self) -> &Arc<NodeImageEngine> {
        &self.engine
    }
    pub fn refresh_nvme_pool_bytes(&self) {
        self.engine.refresh_nvme_pool_bytes();
    }
    pub fn pool(&self) -> &ObjectPool {
        self.engine.pool()
    }
    pub fn active_mounts(&self) -> usize {
        self.pods_l().len()
    }
    pub fn is_draining(&self) -> bool {
        self.draining.load(Acquire)
    }
    pub fn begin_drain(&self) {
        self.draining.store(true, Release);
    }

    pub fn render_prometheus_metrics(&self) -> String {
        self.engine.stats().render_prometheus_metrics(self.active_mounts())
    }

    pub fn list_leases(&self) -> Vec<MountLeaseInfo> {
        self.pods_l().values().map(|pm| pm.info.clone()).collect()
    }

    pub fn find_lease(&self, req: &LeaseQueryRequest) -> Option<MountLeaseInfo> {
        let pods = self.pods_l();
        if let Some(ref pod_id) = req.pod_id {
            return pods.get(pod_id).map(|pm| pm.info.clone());
        }
        if let Some(ref raw_path) = req.path {
            let target = fs::canonicalize(raw_path).unwrap_or_else(|_| PathBuf::from(raw_path));
            return pods
                .values()
                .find(|pm| pm.merged_path == target || fs::canonicalize(&pm.merged_path).ok().as_ref() == Some(&target))
                .map(|pm| pm.info.clone());
        }
        None
    }

    fn resolve_tree_id(&self, req: &MountRequest) -> Result<(ObjectId, i64, Option<String>)> {
        if let Some(ref tid) = req.tree_id {
            return Ok((ObjectId::from_hex(tid)?, 0, None));
        }
        let cache_name = req.cache_name.as_deref().unwrap_or(DEFAULT_CACHE_NAME);
        let peer_url = req.remote_url.as_deref().or(self.cfg.peer_url.as_deref());
        let s3_url = req.s3_url.as_deref().or(self.cfg.s3_prefix.as_deref());

        let snap = self.fetch_meta_snapshot(&req.project, peer_url, s3_url)?;
        let mut by_commit: HashMap<&str, &CacheEntryRecord> = HashMap::new();
        let raw = layr_cache::PlatformKey::for_adapter("noop").toolchain;
        for ce in &snap.cache_entries {
            if is_mountable_image_entry(ce, cache_name, &raw, req.toolchain.as_deref()) {
                by_commit
                    .entry(ce.commit_oid.as_str())
                    .and_modify(|prev| {
                        if ce.created_at > prev.created_at {
                            *prev = ce;
                        }
                    })
                    .or_insert(ce);
            }
        }
        let matched = if let Some(ref key) = req.key {
            by_commit
                .get(key.as_str())
                .copied()
                .or_else(|| (!req.exact_key).then(|| by_commit.values().copied().max_by_key(|ce| ce.created_at)).flatten())
        } else {
            req.ancestors
                .iter()
                .find_map(|oid| by_commit.get(oid.as_str()).copied())
                .or_else(|| by_commit.values().copied().max_by_key(|ce| ce.created_at))
        }
        .ok_or_else(|| {
            anyhow!(
                "no mountable image '{cache_name}' found for project '{}'; publish an EROFS/ext4 image or pass --tree-id",
                req.project
            )
        })?;

        Ok((matched.tree_id, matched.baseline_mtime, Some(matched.commit_oid.clone())))
    }

    fn fetch_meta_snapshot(&self, project: &str, peer_url: Option<&str>, s3_url: Option<&str>) -> Result<ProjectMetaSnapshot> {
        let cache_key = format!("{project}|{}|{}", peer_url.unwrap_or(""), s3_url.unwrap_or(""));
        if let Some((ts, snap)) = self.meta_l().get(&cache_key)
            && ts.elapsed() < META_CACHE_TTL
        {
            return Ok(snap.clone());
        }
        if let Some(u) = peer_url
            && let Ok(Some(client)) = self.engine.get_or_create_peer_client(u)
            && let Ok(snap) = client.get_project_meta_blocking(project, None, true)
        {
            self.meta_l().insert(cache_key, (Instant::now(), snap.clone()));
            return Ok(snap);
        }
        if let Some(u) = s3_url {
            let t = RemoteTransport::parse(u)?;
            if let Some(snap) = S3Store::from_transport(&t, None)?.get_project_meta(project)? {
                self.meta_l().insert(cache_key, (Instant::now(), snap.clone()));
                return Ok(snap);
            }
        }
        bail!("failed to fetch project metadata for '{project}' from peer or S3")
    }

    fn materialize_tree_to_dir(&self, tree_id: ObjectId, fetcher: &RemoteChunkFetcher, dst: &Path) -> Result<()> {
        let tree = self.engine.load_tree(tree_id, fetcher)?;
        if is_erofs_image_tree(&tree) {
            let (manifest, chunks) = self.engine.load_image_chunks(tree_id, &tree, fetcher)?;
            if manifest.kind != BlockImageKind::Erofs {
                bail!("from_state tree {tree_id} has unsupported block image kind {:?}", manifest.kind);
            }
            self.engine.ensure_blobs_batch_local(&chunks, fetcher)?;
            let mut img_bytes = vec![0u8; manifest.total_bytes as usize];
            self.engine.open_chunked_device(manifest, chunks, fetcher.clone()).read_at(0, &mut img_bytes)?;
            create_dir_all(dst)?;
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

    fn validate_pod_id(pod_id: &str) -> Result<()> {
        if pod_id.is_empty()
            || pod_id.len() > 128
            || pod_id.starts_with('-')
            || matches!(pod_id, "." | "..")
            || !pod_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            bail!("invalid pod_id '{pod_id}'");
        }
        Ok(())
    }

    fn resolve_from_state_target(
        &self,
        state_id: &str,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
    ) -> Result<(String, ObjectId, RemoteChunkFetcher)> {
        let clean_id = Self::clean_state_id(state_id)?;
        let state_oid = ObjectId::from_hex(clean_id).with_context(|| format!("invalid from_state ObjectId '{clean_id}'"))?;
        let fetcher = RemoteChunkFetcher::from_urls(&self.cfg.layr_home, peer_url, s3_url)?;
        self.engine.ensure_blob_local(state_oid, &fetcher)?;
        let raw = self.engine.pool.get_blob(&state_oid)?;
        let target_tree_id = if Tree::decode(&raw).is_ok() {
            state_oid
        } else if let Ok(snap) = from_slice::<DebugSnapshotManifest>(&raw) {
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
        Ok((clean_id.to_string(), target_tree_id, fetcher))
    }

    pub fn resolve_from_state_dir(&self, state_id: &str, peer_url: Option<&str>, s3_url: Option<&str>) -> Result<PathBuf> {
        self.resolve_from_state_dir_pinned(state_id, peer_url, s3_url).map(|(dir, _)| dir)
    }

    fn resolve_from_state_dir_pinned(
        &self,
        state_id: &str,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
    ) -> Result<(PathBuf, Arc<Mutex<()>>)> {
        let clean_id = Self::clean_state_id(state_id)?;
        let states_root = self.cfg.data_root.join("states");
        let state_dir = states_root.join(clean_id);
        let state_lock = keyed_lock(&self.state_locks, clean_id.to_owned());
        let materialized = {
            let _guard = unpoison(state_lock.lock());
            if state_dir.is_dir() {
                false
            } else {
                create_dir_all(&states_root)?;
                let (clean_id, target_tree_id, fetcher) = self.resolve_from_state_target(clean_id, peer_url, s3_url)?;
                let nonce = now_unix_nanos();
                let staging_dir = states_root.join(format!(".tmp-{clean_id}-{}-{nonce}", process::id()));
                create_dir_all(&staging_dir)?;
                if let Err(err) = self.materialize_tree_to_dir(target_tree_id, &fetcher, &staging_dir) {
                    let _ = remove_dir_all(&staging_dir);
                    return Err(err);
                }
                if let Err(err) = fs::rename(&staging_dir, &state_dir) {
                    let _ = remove_dir_all(&staging_dir);
                    if !state_dir.is_dir() {
                        return Err(err).with_context(|| {
                            format!("publish materialized state {} -> {}", staging_dir.display(), state_dir.display())
                        });
                    }
                    false
                } else {
                    true
                }
            }
        };
        if materialized {
            prune_old_state_dirs(&states_root, MAX_CACHED_STATE_DIRS, &self.state_locks);
        }
        Ok((state_dir, state_lock))
    }

    pub fn resolve_from_state_erofs_tree_id(
        &self,
        state_id: &str,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
    ) -> Result<Option<ObjectId>> {
        let (_, target_tree_id, fetcher) = self.resolve_from_state_target(state_id, peer_url, s3_url)?;
        let tree = self.engine.load_tree(target_tree_id, &fetcher)?;
        Ok(is_erofs_image_tree(&tree).then_some(target_tree_id))
    }

    fn handle_mount(&self, req: MountRequest) -> Result<MountResponse> {
        Self::validate_pod_id(&req.pod_id)?;
        if req.project.trim().is_empty() {
            bail!("missing project in mount request");
        }
        if self.is_draining() {
            bail!("node daemon is draining; refusing new mount for '{}'", req.pod_id);
        }
        let t0 = Instant::now();
        if req.volatile && req.mode != "erofs-overlay" {
            bail!("--volatile is only supported for 'erofs-overlay' mounts (got mode '{}')", req.mode);
        }
        let peer_url = req.remote_url.as_deref().or(self.cfg.peer_url.as_deref());
        let s3_url = req.s3_url.as_deref().or(self.cfg.s3_prefix.as_deref());
        let (tree_id, fallback_baseline, matched_commit) = self.resolve_tree_id(&req)?;

        self.unmount_pod_locked(&req.pod_id)?;

        let lease_holder = format!("pod:{}", req.pod_id);
        let mut lease_guard = DropGuard::new(true, |armed| {
            if armed {
                self.engine.release_ro_lease(&lease_holder, None);
            }
        });
        let ensure_ro =
            |id, cache| self.engine.ensure_shared_ro_erofs(id, peer_url, s3_url, Some(&req.project), cache, Some(&lease_holder));
        let base_cache = req.cache_name.as_deref().or(Some(DEFAULT_CACHE_NAME));
        let mut state_pin = None;
        let (merged_path, upper_path, pod_dir, devices, ro_keys, cow_dev, manifest, shared_ro_hit, metadata_chunks_fetched) =
            match req.mode.as_str() {
                "erofs-ro" => {
                    let (ro, hit, pf) = ensure_ro(tree_id, base_cache)?;
                    (
                        ro.mount_point.clone(),
                        None,
                        PathBuf::new(),
                        vec![ro.device.clone()],
                        vec![tree_id.to_hex()],
                        None,
                        ro.manifest.clone(),
                        hit,
                        pf,
                    )
                }
                mode => {
                    let pod_dir = self.cfg.data_root.join("pods").join(&req.pod_id);
                    let merged_path = self.cfg.mount_root.join("pods").join(&req.pod_id);
                    create_dir_all(&pod_dir)?;
                    create_dir_all(&merged_path)?;
                    if mode == "cow-block" {
                        detach_stale_mount(&merged_path)?;
                        let (manifest, base_dev, pf) = self.engine.load_block_device(
                            tree_id,
                            peer_url,
                            s3_url,
                            Some(&req.project),
                            req.cache_name.as_deref(),
                        )?;
                        let _ = base_dev.prefetch_hot_chunks();
                        self.engine.pin_tree_on_peer(peer_url, tree_id);
                        let cow_dev = Arc::new(CowBlockDevice::create(base_dev.clone(), pod_dir.join("cow.blk"))?);
                        let block_dev = self.engine.attach_block_device(cow_dev)?;
                        mount_fs("ext4", block_dev.dev_path(), &merged_path, "rw,noatime,nodiratime")?;
                        (merged_path, None, pod_dir, vec![base_dev], vec![], Some(block_dev), manifest, false, pf)
                    } else {
                        let (base_ro, ro_hit, mut prefetched) = ensure_ro(tree_id, base_cache)?;
                        let (mut devices, mut ro_keys) = (vec![], vec![tree_id.to_hex()]);
                        let mut add_ro = |id: ObjectId| -> Result<PathBuf> {
                            let (ro, _, pf) = ensure_ro(id, None)?;
                            prefetched += pf;
                            devices.push(ro.device.clone());
                            ro_keys.push(id.to_hex());
                            Ok(ro.mount_point.clone())
                        };
                        let from_state_dir = req
                            .from_state
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .map(|s| match self.resolve_from_state_erofs_tree_id(s, peer_url, s3_url)? {
                                Some(id) => add_ro(id),
                                None => {
                                    let (dir, pin) = self.resolve_from_state_dir_pinned(s, peer_url, s3_url)?;
                                    state_pin = Some(pin);
                                    Ok(dir)
                                }
                            })
                            .transpose()?;
                        let extra_lower_paths = req
                            .extra_lower_trees
                            .iter()
                            .rev()
                            .map(|h| add_ro(ObjectId::from_hex(h)?))
                            .collect::<Result<Vec<_>>>()?;
                        devices.push(base_ro.device.clone());
                        let lower_dirs: Vec<_> =
                            build_overlay_lowerdirs(&base_ro.mount_point, from_state_dir.as_deref(), &extra_lower_paths)
                                .into_iter()
                                .map(path_lossy)
                                .collect();
                        let (upper_dir, work_dir) = (pod_dir.join("upper"), pod_dir.join("work"));
                        // Verify any stale mount left by a crashed daemon detaches cleanly before touching dirs.
                        detach_stale_mount(&merged_path)?;
                        // If Linux overlayfs left `work/incompat/volatile` after an unclean shutdown/crash, both
                        // `upper` and `work` must be discarded together; durable non-volatile workdirs stay intact.
                        prepare_overlay_dirs(&upper_dir, &work_dir)?;
                        let uid = req.owner_uid.unwrap_or(self.cfg.default_uid as u32);
                        let gid = req.owner_gid.unwrap_or(self.cfg.default_gid as u32);
                        chown_path(&upper_dir, uid, gid);
                        chown_path(&merged_path, uid, gid);
                        let (upper_s, work_s) = (upper_dir.to_string_lossy(), work_dir.to_string_lossy());
                        if lower_dirs.iter().any(|d| d.contains([',', ':']))
                            || upper_s.contains([',', ':'])
                            || work_s.contains([',', ':'])
                        {
                            bail!("overlayfs mount path must not contain ',' or ':'");
                        }
                        let opts = format!(
                            "lowerdir={},upperdir={},workdir={},index=off,metacopy=off",
                            lower_dirs.join(":"),
                            upper_s,
                            work_s
                        );
                        let mount_ovl = |o: &str| mount_fs("overlay", Path::new("overlay"), &merged_path, o);
                        if req.volatile {
                            if let Err(err) = mount_ovl(&format!("{opts},volatile")) {
                                if !is_unsupported_volatile_option(&err) {
                                    return Err(err);
                                }
                                // Reset only `work_dir` in case a late EINVAL created `work/incompat/volatile`;
                                // keep `upper_dir` (and its ownership) intact.
                                let _ = remove_dir_all(&work_dir);
                                create_dir_all(&work_dir)?;
                                mount_ovl(&opts)?;
                            }
                        } else {
                            mount_ovl(&opts)?;
                        }
                        (
                            merged_path,
                            Some(upper_dir),
                            pod_dir,
                            devices,
                            ro_keys,
                            None,
                            base_ro.manifest.clone(),
                            ro_hit,
                            prefetched,
                        )
                    }
                }
            };

        let tree_hex = tree_id.to_hex();
        let baseline = if manifest.baseline_mtime > 0 { manifest.baseline_mtime } else { fallback_baseline };
        let merged_str = path_lossy(&merged_path);
        let upper_str = upper_path.as_ref().map(path_lossy);
        let info = MountLeaseInfo {
            pod_id: req.pod_id.clone(),
            project: req.project,
            cache_name: req.cache_name,
            merged_path: merged_str.clone(),
            upper_path: upper_str.clone(),
            tree_id: tree_hex.clone(),
            baseline_mtime: baseline,
            mode: req.mode,
            mounted_at: now_unix(),
            volatile: req.volatile,
        };
        let draining = {
            let mut pods = self.pods_l();
            pods.insert(
                req.pod_id.clone(),
                PodMount { info, merged_path, upper_path, pod_dir, devices, ro_keys, cow_dev, _state_pin: state_pin },
            );
            *lease_guard = false;
            self.is_draining()
        };
        if draining {
            let _ = self.unmount_pod_locked(&req.pod_id);
            bail!("node daemon is draining");
        }
        Ok(MountResponse {
            ok: true,
            pod_id: req.pod_id,
            tree_id: tree_hex,
            commit_oid: matched_commit,
            merged_path: merged_str,
            upper_path: upper_str,
            baseline_mtime: baseline,
            total_bytes: manifest.total_bytes,
            shared_ro_hit,
            metadata_chunks_fetched,
            mount_ms: elapsed_ms(t0),
        })
    }

    fn unmount_pod_locked(&self, pod_id: &str) -> Result<bool> {
        Self::validate_pod_id(pod_id)?;
        let Some((mode, merged_path, devices, has_cow)) = self
            .pods_l()
            .get(pod_id)
            .map(|pm| (pm.info.mode.clone(), pm.merged_path.clone(), pm.devices.clone(), pm.cow_dev.is_some()))
        else {
            return Ok(false);
        };
        for dev in &devices {
            let _ = if has_cow { dev.flush_hotset() } else { dev.persist_hotset_snapshot() };
        }
        if mode != "erofs-ro" {
            // Require verified detachment before removing the lease or deleting backing dirs.
            detach_stale_mount(&merged_path)?;
        }
        let Some(mut pm) = self.pods_l().remove(pod_id) else {
            return Ok(false);
        };
        if pm.info.mode != "erofs-ro" {
            if let Some(ref mut dev) = pm.cow_dev {
                dev.detach();
            }
            let _ = remove_dir_all(&pm.merged_path);
            let _ = remove_dir_all(&pm.pod_dir);
        }
        let lease_holder = format!("pod:{pod_id}");
        if !self.engine.release_ro_lease(&lease_holder, None) {
            self.engine.evict_idle_ro_mounts(MAX_IDLE_RO_MOUNTS);
        }
        Ok(true)
    }

    fn handle_freeze(&self, req: FreezeRequest) -> Result<FreezeResponse> {
        Self::validate_pod_id(&req.pod_id)?;
        let t0 = Instant::now();
        let (upper, devices, ro_keys) = {
            let guard = self.pods_l();
            let pm = guard.get(&req.pod_id).ok_or_else(|| anyhow!("no overlayfs upperdir mounted for pod '{}'", req.pod_id))?;
            if pm.info.volatile {
                bail!("cannot freeze volatile disposable pod '{}'; mount without --volatile to freeze", req.pod_id);
            }
            let upper = pm.upper_path.clone().ok_or_else(|| anyhow!("no overlayfs upperdir mounted for pod '{}'", req.pod_id))?;
            (upper, pm.devices.clone(), pm.ro_keys.clone())
        };
        let base_mtime_cutoff = {
            let guard = self.engine.mounts_l();
            ro_keys.iter().filter_map(|k| guard.get(k).map(|ro| ro.manifest.baseline_mtime)).filter(|&m| m > 0).max()
        };
        for dev in &devices {
            let _ = dev.persist_hotset_snapshot();
        }
        let now = now_unix();
        let skip_cutoff = base_mtime_cutoff.filter(|&m| m < now);
        let rep = build_erofs_tree_to_pool_filtered(
            &upper,
            now,
            self.cfg.default_uid,
            self.cfg.default_gid,
            DEFAULT_IMAGE_CHUNK_SIZE,
            None,
            skip_cutoff,
            &self.engine.pool,
        )?;
        let mut chunks_pushed = 0usize;
        if req.push_to_peer
            && let Some(u) = req.remote_url.as_deref().or(self.cfg.peer_url.as_deref())
        {
            let client =
                peer_client_from_url(&self.cfg.layr_home, u)?.context("freeze push requires a peer:// or layr:// remote")?;
            chunks_pushed = push_tree_closure_to_peer(&self.engine.pool, client, rep.tree_id, Some(&self.engine.rt))?;
        }
        Ok(FreezeResponse {
            ok: true,
            state_id: rep.tree_id.to_hex(),
            files: rep.manifest.file_count,
            bytes: rep.manifest.total_bytes,
            chunks_pushed,
            freeze_ms: elapsed_ms(t0),
        })
    }

    pub fn handle_health(&self) -> NodeHealthResponse {
        let (draining, s) = (self.is_draining(), &self.engine.stats);
        let g = |a: &AtomicU64| a.load(Relaxed);
        NodeHealthResponse {
            status: if draining { "draining" } else { "ok" }.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            active_ro_trees: self.engine.active_ro_trees(),
            active_pod_mounts: self.active_mounts(),
            mem_hits: g(&s.mem_hits),
            nvme_hits: g(&s.nvme_hits),
            remote_fetches: g(&s.remote_fetches),
            remote_rpcs: g(&s.remote_rpcs),
            bytes_fetched: g(&s.bytes_fetched),
            nvme_pool_bytes: self.engine.nvme_pool_bytes(),
            hotset_prefetched_chunks: g(&s.hotset_prefetched_chunks),
            block_backend: resolve_block_backend(self.cfg.block_backend).as_str().into(),
            raw_images_by_name: true,
            draining,
            active_ro_leases: self.engine.active_ro_lease_count(),
        }
    }

    #[cfg(test)]
    pub(crate) fn insert_test_ro_pod_mount(&self, pod_id: &str, ro_path: PathBuf) {
        self.pods_l().insert(
            pod_id.to_string(),
            PodMount {
                info: MountLeaseInfo {
                    pod_id: pod_id.to_string(),
                    project: "test".into(),
                    cache_name: Some("cargo-registry-erofs".into()),
                    merged_path: ro_path.to_string_lossy().to_string(),
                    upper_path: None,
                    tree_id: "deadbeef".into(),
                    baseline_mtime: 0,
                    mode: "erofs-ro".into(),
                    mounted_at: 0,
                    volatile: false,
                },
                merged_path: ro_path,
                upper_path: None,
                pod_dir: PathBuf::new(),
                devices: vec![],
                ro_keys: vec!["deadbeef".into()],
                cow_dev: None,
                _state_pin: None,
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn insert_test_volatile_pod_mount(&self, pod_id: &str, upper: PathBuf) {
        self.pods_l().insert(
            pod_id.to_string(),
            PodMount {
                info: MountLeaseInfo {
                    pod_id: pod_id.to_string(),
                    project: "test".into(),
                    cache_name: Some("target-erofs".into()),
                    merged_path: upper.to_string_lossy().to_string(),
                    upper_path: Some(upper.to_string_lossy().to_string()),
                    tree_id: "deadbeef".into(),
                    baseline_mtime: 0,
                    mode: "erofs-overlay".into(),
                    mounted_at: 0,
                    volatile: true,
                },
                merged_path: upper.clone(),
                upper_path: Some(upper),
                pod_dir: PathBuf::new(),
                devices: vec![],
                ro_keys: vec!["deadbeef".into()],
                cow_dev: None,
                _state_pin: None,
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn freeze_for_test(&self, pod_id: &str) -> Result<FreezeResponse> {
        self.handle_freeze(FreezeRequest { project: "test".into(), pod_id: pod_id.into(), remote_url: None, push_to_peer: false })
    }

    #[cfg(test)]
    pub(crate) fn unmount_for_test(&self, pod_id: &str) -> Result<bool> {
        self.unmount_pod_locked(pod_id)
    }
}

pub async fn spawn_metrics_server(addr: &str, state: Arc<DaemonState>) -> Result<(SocketAddr, JoinHandle<()>)> {
    let tcp = TcpListener::bind(addr).await.with_context(|| format!("bind NodeDaemon metrics TCP listener on {addr}"))?;
    let local_addr = tcp.local_addr()?;
    let handle = spawn(async move {
        while let Ok((stream, _)) = tcp.accept().await {
            let st = state.clone();
            spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req| {
                    let st = st.clone();
                    async move { Ok::<_, hyper::Error>(build_http_resp(observability_reply(req.method(), req.uri().path(), &st))) }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    Ok((local_addr, handle))
}

/// Start the per-node Unix-socket HTTP daemon (`layr node serve`), optionally hosting the
/// `containerd` proxy snapshotter in-process on the exact same `NodeImageEngine`.
#[cfg(not(unix))]
pub async fn run_node_daemon(_cfg: NodeDaemonConfig) -> Result<()> {
    bail!("NodeDaemon is unsupported on this OS")
}

#[cfg(unix)]
pub(crate) fn bind_unix_listener(path: &Path, label: &str) -> Result<UnixListener> {
    ensure_parent_dir(path)?;
    let _ = fs::remove_file(path);
    UnixListener::bind(path).with_context(|| format!("bind {label} {}", path.display()))
}

#[cfg(unix)]
pub async fn run_node_daemon(cfg: NodeDaemonConfig) -> Result<()> {
    fs::create_dir_all(&cfg.data_root)?;
    fs::create_dir_all(&cfg.mount_root)?;

    #[cfg(target_os = "linux")]
    {
        for module in ["erofs", "overlay"] {
            let _ = local_tool_cmd(LocalTool::Modprobe).arg(module).status();
        }
        if matches!(cfg.block_backend, BlockBackendMode::Auto | BlockBackendMode::Ublk) {
            let _ = local_tool_cmd(LocalTool::Modprobe).args(["-q", "ublk_drv"]).status();
        }
        let _ = crate::nbd::ensure_nbd_module();
    }

    let state = Arc::new(DaemonState::new(cfg.clone(), Handle::current())?);

    let mut background_tasks = vec![];
    if let Some(ref addr) = cfg.metrics_listen {
        let (bound, handle) = spawn_metrics_server(addr, state.clone()).await?;
        eprintln!("Layr v2 NodeDaemon metrics listening on http://{bound}/metrics");
        background_tasks.push(handle);
    }

    if let Some(ref snap_sock) = cfg.snapshotter_socket {
        let snap_cfg = crate::snapshotter::SnapshotterConfig {
            socket_path: snap_sock.clone(),
            root_dir: cfg.snapshotter_root.clone().unwrap_or_else(|| cfg.data_root.join("snapshotter")),
            node_socket: cfg.socket_path.clone(),
            default_peer: cfg.peer_url.clone(),
        };
        let eng = state.engine().clone();
        background_tasks.push(spawn(async move {
            if let Err(e) = crate::snapshotter::run_snapshotter_server_with_engine(snap_cfg, Some(eng)).await {
                eprintln!("Layr in-process snapshotter exited with error: {e:#}");
            }
        }));
    }

    let disk_stats_state = state.clone();
    background_tasks.push(spawn(async move {
        let mut interval = interval(Duration::from_secs(30));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let st = disk_stats_state.clone();
            let _ = spawn_blocking(move || st.refresh_nvme_pool_bytes()).await;
        }
    }));

    let listener = bind_unix_listener(&cfg.socket_path, "Unix socket")?;
    let _ = fs::set_permissions(&cfg.socket_path, fs::Permissions::from_mode(0o660));

    eprintln!(
        "Layr v2 NodeDaemon listening on unix://{} (nvme={}, mounts={}, drain={}s)",
        cfg.socket_path.display(),
        cfg.data_root.display(),
        cfg.mount_root.display(),
        cfg.drain_timeout_secs,
    );

    let mut drain_deadline = None;
    let shutdown = shutdown_signal();
    pin!(shutdown);

    let spawn_conn = |stream, st: Arc<DaemonState>| {
        spawn(async move {
            let svc = service_fn(move |req| handle_http(req, st.clone()));
            let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
        });
    };

    loop {
        if let Some(deadline) = drain_deadline {
            if state.active_mounts() == 0 || Instant::now() >= deadline {
                break;
            }
            select! {
                accept_res = listener.accept() => if let Ok((stream, _)) = accept_res { spawn_conn(stream, state.clone()); },
                _ = sleep(Duration::from_millis(200)) => {}
            }
            continue;
        }
        select! {
            accept_res = listener.accept() => spawn_conn(accept_res?.0, state.clone()),
            _ = &mut shutdown => {
                state.begin_drain();
                let active = state.active_mounts();
                if active > 0 && cfg.drain_timeout_secs > 0 {
                    eprintln!("Layr NodeDaemon draining {active} active mount(s) for up to {}s...", cfg.drain_timeout_secs);
                    drain_deadline = Some(Instant::now() + Duration::from_secs(cfg.drain_timeout_secs));
                } else { break; }
            }
        }
    }

    state.begin_drain();
    drop(listener);
    eprintln!("Layr NodeDaemon shutting down cleanly...");
    for task in background_tasks {
        task.abort();
    }
    // Wait for in-flight mount/unmount/snapshotter ops to finish, then close the semaphore and
    // drop the permits BEFORE acquiring pod locks so no waiter can AB-BA deadlock shutdown.
    let drain_ops = timeout(Duration::from_secs(5), state.engine.blocking_ops.acquire_many(MAX_BLOCKING_OPS as u32)).await;
    state.engine.blocking_ops.close();
    drop(drain_ops);
    let pod_ids: Vec<_> = state.pods_l().keys().cloned().collect();
    for pid in pod_ids {
        let _g = state.pod_lock(&pid).lock_owned().await;
        let _ = state.unmount_pod_locked(&pid);
    }
    state.engine.shutdown_ro_mounts();
    let _ = fs::remove_file(&cfg.socket_path);
    Ok(())
}

/// Status, content type and body of a reply.
type HttpReply = (StatusCode, &'static str, Vec<u8>);

fn json_resp<T: Serialize>(code: StatusCode, val: &T) -> Result<HttpReply> {
    Ok((code, "application/json", to_vec(val)?))
}

fn json_ok<T: Serialize>(val: &T) -> Result<HttpReply> {
    json_resp(StatusCode::OK, val)
}

fn json_err(code: StatusCode, msg: &str) -> Result<HttpReply> {
    json_resp(code, &json!({ "error": msg }))
}

async fn read_json_body<T: DeserializeOwned>(req: Request<Incoming>) -> Result<T> {
    Ok(from_slice(&req.into_body().collect().await?.to_bytes())?)
}

/// `GET /health` and `GET /metrics`, the only routes of the TCP listener; anything else is a 404.
fn observability_reply(method: &Method, path: &str, state: &DaemonState) -> Result<HttpReply> {
    match (method, path) {
        (&Method::GET, "/v1/health" | "/health") => {
            let h = state.handle_health();
            json_resp(if h.draining { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::OK }, &h)
        }
        (&Method::GET, "/metrics") => {
            Ok((StatusCode::OK, PROMETHEUS_CONTENT_TYPE, state.render_prometheus_metrics().into_bytes()))
        }
        _ => json_err(StatusCode::NOT_FOUND, "not found"),
    }
}

async fn post_blocking<Req: DeserializeOwned + Send + 'static, Resp: Serialize + Send + 'static>(
    req: Request<Incoming>,
    state: Arc<DaemonState>,
    reject_draining: bool,
    pod_id: Option<fn(&Req) -> &str>,
    f: impl FnOnce(Arc<DaemonState>, Req) -> Result<Resp> + Send + 'static,
) -> Result<HttpReply> {
    if reject_draining && state.is_draining() {
        return json_err(StatusCode::SERVICE_UNAVAILABLE, "node daemon is draining");
    }
    let path = req.uri().path().to_string();
    let body: Req = read_json_body(req).await?;
    // Acquire the per-pod async mutex and blocking-op permit BEFORE dispatching to Tokio's
    // blocking pool so slow mounts never block unrelated pods or starve NVMe reads / DNS.
    let pod_guard = match pod_id {
        Some(id_of) => Some(state.pod_lock(id_of(&body)).lock_owned().await),
        None => None,
    };
    let engine = state.engine().clone();
    let resp = engine
        .run_blocking(&path, move || {
            let _guard = pod_guard;
            f(state, body)
        })
        .await?;
    json_ok(&resp)
}

async fn handle_http_inner(req: Request<Incoming>, state: Arc<DaemonState>) -> Result<HttpReply> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    match (method, path.as_str()) {
        (Method::GET, "/v1/leases") => json_ok(&state.list_leases()),
        (Method::POST, "/v1/lease-info") => match state.find_lease(&read_json_body::<LeaseQueryRequest>(req).await?) {
            Some(info) => json_ok(&info),
            None => json_err(StatusCode::NOT_FOUND, "lease not found"),
        },
        (Method::POST, "/v1/ro-acquire") => {
            post_blocking(req, state, true, None, |st, r: RoLeaseRequest| st.engine().acquire_ro_lease(&r)).await
        }
        (Method::POST, "/v1/ro-release") => {
            post_blocking(req, state, false, None, |st, r: RoReleaseRequest| {
                Ok(json!({ "ok": true, "released": st.engine().release_ro_lease(&r.holder_id, r.tree_id.as_deref()) }))
            })
            .await
        }
        (Method::POST, "/v1/mount") => {
            post_blocking(req, state, true, Some(|r: &MountRequest| r.pod_id.as_str()), |st, r| st.handle_mount(r)).await
        }
        (Method::POST, "/v1/unmount") => {
            post_blocking(req, state, false, Some(|r: &UnmountRequest| r.pod_id.as_str()), |st, r| {
                Ok(json!({ "ok": true, "unmounted": st.unmount_pod_locked(&r.pod_id)? }))
            })
            .await
        }
        (Method::POST, "/v1/freeze") => {
            post_blocking(req, state, false, Some(|r: &FreezeRequest| r.pod_id.as_str()), |st, r| st.handle_freeze(r)).await
        }
        (method, path) => observability_reply(&method, path, &state),
    }
}

fn build_http_resp(reply: Result<HttpReply>) -> Response<Full<Bytes>> {
    let (code, content_type, body) = reply.unwrap_or_else(|err| {
        (StatusCode::INTERNAL_SERVER_ERROR, "application/json", json!({ "error": format!("{err:#}") }).to_string().into_bytes())
    });
    Response::builder().status(code).header("content-type", content_type).body(Full::new(Bytes::from(body))).unwrap()
}

pub(crate) async fn handle_http(
    req: Request<Incoming>,
    state: Arc<DaemonState>,
) -> std::result::Result<Response<Full<Bytes>>, hyper::Error> {
    inc(Cost::Served);
    Ok(build_http_resp(handle_http_inner(req, state).await))
}

pub(crate) fn prune_old_state_dirs(states_root: &Path, max_keep: usize, state_locks: &Mutex<HashMap<String, Weak<Mutex<()>>>>) {
    let Ok(rd) = fs::read_dir(states_root) else {
        return;
    };
    let mut entries: Vec<(SystemTime, String, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = path_lossy(e.file_name());
            if name.starts_with(".tmp-") {
                return None;
            }
            let meta = e.metadata().ok()?;
            if !meta.is_dir() {
                return None;
            }
            Some((meta.modified().unwrap_or(UNIX_EPOCH), name, e.path()))
        })
        .collect();
    if entries.len() <= max_keep {
        return;
    }
    entries.sort_by_key(|(mtime, _, _)| *mtime);
    let remove_count = entries.len() - max_keep;
    for (_, name, path) in entries.into_iter().take(remove_count) {
        let claim = {
            let mut map = unpoison(state_locks.lock());
            if map.get(&name).is_some_and(|w| w.strong_count() > 0) {
                continue;
            }
            let lk = Arc::new(Mutex::new(()));
            map.insert(name, Arc::downgrade(&lk));
            lk
        };
        let _guard = unpoison(claim.lock());
        // Re-check under the per-state mutex: if a concurrent resolver grabbed a pin, keep the dir.
        if Arc::strong_count(&claim) == 1 {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn prepare_overlay_dirs(upper_dir: &Path, work_dir: &Path) -> Result<()> {
    if work_dir.join("work/incompat/volatile").exists() {
        for dir in [upper_dir, work_dir] {
            if dir.exists() {
                fs::remove_dir_all(dir).with_context(|| format!("remove crashed volatile dir {}", dir.display()))?;
            }
        }
    }
    fs::create_dir_all(upper_dir)?;
    fs::create_dir_all(work_dir)?;
    Ok(())
}

fn is_unsupported_volatile_option(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    let stderr = msg.rsplit_once(" failed: ").map_or(msg.as_str(), |(_, s)| s).trim();
    ["unrecognized mount option", "unknown mount option", "unknown parameter", "bad option"].iter().any(|s| stderr.contains(s))
        || stderr == "invalid argument"
}

#[cfg(unix)]
fn detach_stale_mount(path: &Path) -> Result<()> {
    use std::io::ErrorKind;
    use std::os::unix::fs::MetadataExt;
    let is_mounted = || -> Result<bool> {
        let m = match fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => return Ok(true),
            Err(e) => return Err(e).with_context(|| format!("stat mount path {}", path.display())),
        };
        let parent = path.parent().ok_or_else(|| anyhow!("mount path {} has no parent", path.display()))?;
        Ok(m.dev() != fs::metadata(parent).with_context(|| format!("stat parent {}", parent.display()))?.dev())
    };
    if !is_mounted()? {
        return Ok(());
    }
    let out = local_tool_cmd(LocalTool::Umount)
        .arg("--")
        .arg(path)
        .output()
        .with_context(|| format!("exec umount {}", path.display()))?;
    if !out.status.success() || is_mounted()? {
        bail!("stale mount at {} could not be detached: {}", path.display(), lossy(&out.stderr).trim());
    }
    Ok(())
}

#[cfg(not(unix))]
fn detach_stale_mount(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn chown_path(path: &Path, uid: u32, gid: u32) {
    let _ = std::os::unix::fs::chown(path, Some(uid), Some(gid));
}

#[cfg(not(unix))]
fn chown_path(_path: &Path, _uid: u32, _gid: u32) {}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut sigterm) = signal(SignalKind::terminate()) else {
        let _ = ctrl_c().await;
        return;
    };
    select! {
        _ = ctrl_c() => {}
        _ = sigterm.recv() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{DaemonState, is_unsupported_volatile_option, prepare_overlay_dirs};
    use anyhow::anyhow;
    use std::fs;

    #[test]
    fn validate_pod_id_rejects_traversal_and_overlay_delimiters() {
        for bad in ["", ".", "..", "../escape", "a/b", "a,b", "a:b", "-flag", &"a".repeat(129)] {
            assert!(DaemonState::validate_pod_id(bad).is_err(), "must reject {bad:?}");
        }
        assert!(DaemonState::validate_pod_id("pod-123_a.b").is_ok());
    }

    #[test]
    fn volatile_crash_cleanup_wipes_upper_and_work_together_and_keeps_durable_dirs() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("layr-vol-clean-{}-{nanos}", std::process::id()));
        let upper = root.join("upper");
        let work = root.join("work");
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(work.join("work")).unwrap();
        fs::write(upper.join("durable.txt"), b"keep").unwrap();

        // Durable overlay (no incompat/volatile marker): existing files stay intact.
        prepare_overlay_dirs(&upper, &work).unwrap();
        assert!(upper.join("durable.txt").exists());
        assert!(work.join("work").exists());

        // Crashed volatile overlay (incompat/volatile exists): BOTH upper and work are wiped and recreated empty.
        fs::create_dir_all(work.join("work/incompat")).unwrap();
        fs::write(work.join("work/incompat/volatile"), b"").unwrap();
        prepare_overlay_dirs(&upper, &work).unwrap();
        assert!(!upper.join("durable.txt").exists(), "crashed volatile upperdir must be discarded");
        assert!(!work.join("work/incompat/volatile").exists(), "crashed volatile workdir must be discarded");
        assert!(upper.is_dir() && work.is_dir());

        assert!(is_unsupported_volatile_option(&anyhow!("mount: bad option volatile")));
        assert!(is_unsupported_volatile_option(&anyhow!("Unrecognized mount option \"volatile\"")));
        assert!(is_unsupported_volatile_option(&anyhow!("mount -t overlay overlay /pods/p failed: Invalid argument")));
        assert!(!is_unsupported_volatile_option(&anyhow!(
            "mount -t overlay overlay /pods/unknown failed: mount: /pods/unknown: Operation not permitted"
        )));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mount_rejects_volatile_on_non_overlay_modes_and_empty_project() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("layr-vol-mode-{}-{nanos}", std::process::id()));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let cfg = super::NodeDaemonConfig {
            socket_path: root.join("api.sock"),
            data_root: root.join("data"),
            mount_root: root.join("mounts"),
            layr_home: root.join("home"),
            ..Default::default()
        };
        let state = DaemonState::new(cfg, rt.handle().clone()).unwrap();
        for mode in ["erofs-ro", "cow-block"] {
            let err = state
                .handle_mount(super::MountRequest {
                    project: "demo".into(),
                    pod_id: "pod-1".into(),
                    mode: mode.into(),
                    volatile: true,
                    ..Default::default()
                })
                .unwrap_err();
            assert!(err.to_string().contains("--volatile is only supported for 'erofs-overlay'"), "{mode}: {err}");
        }
        let err = state.handle_mount(super::MountRequest { pod_id: "pod-1".into(), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("missing project"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }
}
