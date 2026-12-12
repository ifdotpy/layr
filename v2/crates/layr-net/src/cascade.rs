//! Priority-ordered read-through object cascade (`local NVMe -> LAN peers -> local S3 -> cloud`)
//! implementing `layr_objects::ReadThroughFetcher` (ADR-0005, ADR-0008).

use crate::protocol::{net_runtime, validate_raw_blob_frame, PeerClient};
use crate::remote::{effective_remotes, RemoteTransport, S3Store};
use anyhow::Result;
use layr_cache::{ActionCacheRemote, RemoteActionGet};
use layr_core::{CacheSyncPolicy, GlobalConfig, LocalPeerConfig, RemotePolicyConfig, Repo};
use layr_objects::{GitOid, ObjectId, ObjectPool, ReadThroughFetcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const MAX_PREFETCH_CACHE_ENTRIES: usize = 256;
const PEER_OFFLINE_BACKOFF: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Clone, Debug)]
enum CascadeBackend {
    Peer(PeerClient),
    S3(S3Store),
}

#[derive(Clone, Debug)]
struct CascadeRemote {
    name: String,
    priority: u32,
    backend: CascadeBackend,
}

#[derive(Clone, Debug, Default)]
pub struct CascadeStats {
    pub blob_hits: u64,
    pub git_hits: u64,
    pub prefetch_hits: u64,
    pub misses: u64,
}

/// Transparent read-through object fetcher sorting configured remotes by ascending `priority`.
///
/// Plug directly into `ObjectPool::open(...).with_fetcher(Arc::new(cascade))` so missing chunks,
/// blobs, cache trees, and Git objects resolve seamlessly from the nearest available peer/S3/cloud.
pub struct ReadThroughCascade {
    remotes: Arc<Vec<CascadeRemote>>,
    objects_dir: Option<PathBuf>,
    prefetch_blobs_cache: Arc<Mutex<HashMap<ObjectId, Vec<u8>>>>,
    prefetch_git_cache: Arc<Mutex<HashMap<GitOid, Vec<u8>>>>,
    inflight_blobs: Arc<Mutex<HashSet<ObjectId>>>,
    offline_until: Arc<Mutex<HashMap<String, std::time::Instant>>>,
    blob_hits: AtomicU64,
    git_hits: AtomicU64,
    prefetch_hits: AtomicU64,
    misses: AtomicU64,
}

impl std::fmt::Debug for ReadThroughCascade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadThroughCascade")
            .field("remotes", &self.ordered_remote_names())
            .field("objects_dir", &self.objects_dir)
            .finish()
    }
}

impl ReadThroughCascade {
    /// Build a cascade from `~/.layr/config.toml`, writing prefetched objects directly into
    /// `home/objects` when fetched in the background.
    pub fn from_home(home: impl AsRef<Path>) -> Result<Self> {
        let home = home.as_ref();
        let cfg = GlobalConfig::load_or_init(home)?;
        Self::from_config(&cfg, Some(home.join("objects")))
    }

    /// Build a cascade from merged global + project `layr.toml` remotes for `repo`.
    pub fn from_repo(repo: &Repo) -> Result<Self> {
        let (cfg, merged) = effective_remotes(repo);
        let merged_cfg = GlobalConfig {
            peer: cfg.peer,
            remotes: merged,
            defaults: cfg.defaults,
            author: cfg.author,
        };
        Self::from_config(&merged_cfg, Some(repo.home.join("objects")))
    }

    pub fn is_empty(&self) -> bool {
        self.remotes.is_empty()
    }

    /// Build a cascade from an explicit `GlobalConfig` and optional local `objects_dir`.
    pub fn from_config(cfg: &GlobalConfig, objects_dir: Option<PathBuf>) -> Result<Self> {
        let mut entries: Vec<(&String, &RemotePolicyConfig)> = cfg.remotes.iter().collect();
        entries.sort_by(|(na, pa), (nb, pb)| pa.priority.cmp(&pb.priority).then_with(|| na.cmp(nb)));

        let mut remotes = Vec::new();
        for (name, policy) in entries {
            let Ok(transport) = RemoteTransport::parse(&policy.url) else {
                continue;
            };
            match transport {
                RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
                    if let Ok(client) = PeerClient::new(base_url, cfg.peer.clone()).map(|c| c.with_bearer_token(policy.auth_token.clone())) {
                        remotes.push(CascadeRemote {
                            name: name.clone(),
                            priority: policy.priority,
                            backend: CascadeBackend::Peer(client),
                        });
                    }
                }
                RemoteTransport::S3 { .. } => {
                    if let Ok(store) =
                        S3Store::from_transport(&transport, policy.auth_token.clone())
                    {
                        remotes.push(CascadeRemote {
                            name: name.clone(),
                            priority: policy.priority,
                            backend: CascadeBackend::S3(store),
                        });
                    }
                }
                RemoteTransport::Git { .. } => {
                    // Canonical Git remotes do not serve arbitrary random-access loose objects.
                }
            }
        }

        Ok(Self {
            remotes: Arc::new(remotes),
            objects_dir,
            prefetch_blobs_cache: Arc::new(Mutex::new(HashMap::new())),
            prefetch_git_cache: Arc::new(Mutex::new(HashMap::new())),
            inflight_blobs: Arc::new(Mutex::new(HashSet::new())),
            offline_until: Arc::new(Mutex::new(HashMap::new())),
            blob_hits: AtomicU64::new(0),
            git_hits: AtomicU64::new(0),
            prefetch_hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        })
    }

    /// Build a cascade directly from `(name, priority, url)` tuples for programmatic use.
    pub fn from_remotes(
        local_peer: LocalPeerConfig,
        remote_specs: Vec<(String, RemotePolicyConfig)>,
        objects_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let mut cfg = GlobalConfig {
            peer: local_peer,
            remotes: Default::default(),
            defaults: Default::default(),
            author: None,
        };
        for (name, policy) in remote_specs {
            cfg.remotes.insert(name, policy);
        }
        Self::from_config(&cfg, objects_dir)
    }

    /// Return the configured remotes in cascade resolution order `(name, priority)`.
    pub fn ordered_remote_names(&self) -> Vec<(String, u32)> {
        self.remotes
            .iter()
            .map(|r| (r.name.clone(), r.priority))
            .collect()
    }

    pub fn stats(&self) -> CascadeStats {
        CascadeStats {
            blob_hits: self.blob_hits.load(Ordering::Relaxed),
            git_hits: self.git_hits.load(Ordering::Relaxed),
            prefetch_hits: self.prefetch_hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
        }
    }
}

impl ReadThroughFetcher for ReadThroughCascade {
    fn fetch_blob(&self, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        // 1. Check in-memory prefetch cache first.
        if let Ok(mut guard) = self.prefetch_blobs_cache.lock() {
            if let Some(bytes) = guard.remove(id) {
                self.prefetch_hits.fetch_add(1, Ordering::Relaxed);
                self.blob_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(bytes));
            }
        }

        // 2. Try remotes in ascending priority order (nearest -> farthest),
        // skipping peers currently in short offline backoff so a sleeping laptop
        // never stalls repeated chunk reads.
        for remote in self.remotes.iter() {
            if let Ok(guard) = self.offline_until.lock() {
                if let Some(until) = guard.get(&remote.name) {
                    if std::time::Instant::now() < *until {
                        continue;
                    }
                }
            }
            let fetched = match &remote.backend {
                CascadeBackend::Peer(client) => match client.get_blob_blocking(id) {
                    Ok(opt) => opt,
                    Err(_) => {
                        if let Ok(mut guard) = self.offline_until.lock() {
                            guard.insert(remote.name.clone(), std::time::Instant::now() + PEER_OFFLINE_BACKOFF);
                        }
                        None
                    }
                },
                CascadeBackend::S3(store) => store.get_blob(id).ok().flatten(),
            };
            if let Some(bytes) = fetched {
                if validate_raw_blob_frame(&bytes).is_ok() {
                    self.blob_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(Some(bytes));
                }
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        Ok(None)
    }

    fn fetch_git(&self, oid: &GitOid) -> Result<Option<Vec<u8>>> {
        if let Ok(mut guard) = self.prefetch_git_cache.lock() {
            if let Some(bytes) = guard.remove(oid) {
                self.prefetch_hits.fetch_add(1, Ordering::Relaxed);
                self.git_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(bytes));
            }
        }

        for remote in self.remotes.iter() {
            if let Ok(guard) = self.offline_until.lock() {
                if let Some(until) = guard.get(&remote.name) {
                    if std::time::Instant::now() < *until {
                        continue;
                    }
                }
            }
            let fetched = match &remote.backend {
                CascadeBackend::Peer(client) => match client.get_git_blocking(oid) {
                    Ok(opt) => opt,
                    Err(_) => {
                        if let Ok(mut guard) = self.offline_until.lock() {
                            guard.insert(remote.name.clone(), std::time::Instant::now() + PEER_OFFLINE_BACKOFF);
                        }
                        None
                    }
                },
                CascadeBackend::S3(store) => store.get_git(oid).ok().flatten(),
            };
            if let Some(bytes) = fetched {
                self.git_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(bytes));
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        Ok(None)
    }

    /// Batched background prefetch of missing chunks/blobs across priority-ordered remotes.
    fn prefetch_blobs(&self, ids: &[ObjectId]) {
        if ids.is_empty() || self.remotes.is_empty() {
            return;
        }

        // Filter out already cached or currently in-flight IDs.
        let mut to_fetch = Vec::new();
        {
            let cache = self.prefetch_blobs_cache.lock().ok();
            let mut inflight = match self.inflight_blobs.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            for &id in ids {
                if cache.as_ref().map(|c| c.contains_key(&id)).unwrap_or(false) {
                    continue;
                }
                if inflight.insert(id) {
                    to_fetch.push(id);
                }
            }
        }
        if to_fetch.is_empty() {
            return;
        }

        let remotes = self.remotes.clone();
        let cache = self.prefetch_blobs_cache.clone();
        let inflight = self.inflight_blobs.clone();
        let objects_dir = self.objects_dir.clone();

        net_runtime().spawn(async move {
            let mut remaining: Vec<ObjectId> = to_fetch.clone();
            let pool = objects_dir.as_deref().and_then(|d| ObjectPool::open(d).ok());

            for remote in remotes.iter() {
                if remaining.is_empty() {
                    break;
                }
                match &remote.backend {
                    CascadeBackend::Peer(client) => {
                        // Batch check which chunks this peer holds via POST /v2/objects/has!
                        let available: Vec<ObjectId> = match client.has_objects(&remaining, &[]).await
                        {
                            Ok(has) => has
                                .have_blobs
                                .into_iter()
                                .filter_map(|h| ObjectId::from_hex(&h).ok())
                                .collect(),
                            Err(_) => continue,
                        };
                        if available.is_empty() {
                            continue;
                        }
                        let mut fetched_ids = HashSet::new();
                        // Fetch chunks concurrently in small batches of 8.
                        for batch in available.chunks(8) {
                            let mut handles = Vec::with_capacity(batch.len());
                            for &id in batch {
                                let c = client.clone();
                                handles.push(tokio::spawn(async move {
                                    (id, c.get_blob(&id).await.ok().flatten())
                                }));
                            }
                            for h in handles {
                                if let Ok((id, Some(frame))) = h.await {
                                    if validate_raw_blob_frame(&frame).is_err() {
                                        continue;
                                    }
                                    fetched_ids.insert(id);
                                    if let Some(ref p) = pool {
                                        let _ = p.put_blob_raw_frame(&id, &frame, false);
                                    } else if let Ok(mut g) = cache.lock() {
                                        if g.len() < MAX_PREFETCH_CACHE_ENTRIES {
                                            g.insert(id, frame);
                                        }
                                    }
                                }
                            }
                        }
                        remaining.retain(|id| !fetched_ids.contains(id));
                    }
                    CascadeBackend::S3(store) => {
                        let store = store.clone();
                        let batch = remaining.clone();
                        let pool_clone = pool.clone();
                        let cache_clone = cache.clone();
                        let fetched = tokio::task::spawn_blocking(move || {
                            let mut done = HashSet::new();
                            for id in batch {
                                if let Ok(Some(frame)) = store.get_blob(&id) {
                                    if validate_raw_blob_frame(&frame).is_err() {
                                        continue;
                                    }
                                    done.insert(id);
                                    if let Some(ref p) = pool_clone {
                                        let _ = p.put_blob_raw_frame(&id, &frame, false);
                                    } else if let Ok(mut g) = cache_clone.lock() {
                                        if g.len() < MAX_PREFETCH_CACHE_ENTRIES {
                                            g.insert(id, frame);
                                        }
                                    }
                                }
                            }
                            done
                        })
                        .await
                        .unwrap_or_default();
                        remaining.retain(|id| !fetched.contains(id));
                    }
                }
            }

            if let Ok(mut g) = inflight.lock() {
                for id in to_fetch {
                    g.remove(&id);
                }
            }
        });
    }

    fn prefetch_git(&self, oids: &[GitOid]) {
        if oids.is_empty() || self.remotes.is_empty() {
            return;
        }
        let oids = oids.to_vec();
        let remotes = self.remotes.clone();
        let cache = self.prefetch_git_cache.clone();
        let objects_dir = self.objects_dir.clone();

        net_runtime().spawn(async move {
            let mut remaining = oids;
            let pool = objects_dir.as_deref().and_then(|d| ObjectPool::open(d).ok());
            for remote in remotes.iter() {
                if remaining.is_empty() {
                    break;
                }
                if let CascadeBackend::Peer(client) = &remote.backend {
                    let available: Vec<GitOid> = match client.has_objects(&[], &remaining).await {
                        Ok(has) => has
                            .have_git
                            .into_iter()
                            .filter_map(|h| GitOid::from_hex(&h).ok())
                            .collect(),
                        Err(_) => continue,
                    };
                    let mut done = HashSet::new();
                    for oid in available {
                        if let Ok(Some(raw)) = client.get_git(&oid).await {
                            done.insert(oid);
                            if let Some(ref p) = pool {
                                let _ = p.put_git_raw(&oid, &raw);
                            } else if let Ok(mut g) = cache.lock() {
                                if g.len() < MAX_PREFETCH_CACHE_ENTRIES {
                                    g.insert(oid, raw);
                                }
                            }
                        }
                    }
                    remaining.retain(|id| !done.contains(id));
                }
            }
        });
    }
}

// =============================================================================
// PeerActionCache: fail-open read/write-through for `layr-cc` over Layr peers
// =============================================================================

const ACTION_PEER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);
const ACTION_PEER_BACKOFF_SECS: u64 = 15;

#[derive(Clone, Debug)]
struct ActionPeerEndpoint {
    name: String,
    priority: u32,
    client: PeerClient,
    backoff_file: PathBuf,
}

/// Priority-ordered Layr peer client for `layr-cc` (`ActionCacheRemote`).
///
/// Uses a short cross-process offline backoff file under `<home>/peer_backoff/` so parallel
/// `ninja`/`make` `layr-cc` invocations skip unreachable peers immediately without stalling,
/// while emitting a visible degraded-mode diagnostic to stderr on every backoff window entry.
#[derive(Clone, Debug)]
pub struct PeerActionCache {
    project: String,
    peers: Vec<ActionPeerEndpoint>,
    last_degraded: Arc<Mutex<Option<String>>>,
}

impl PeerActionCache {
    /// Build a `PeerActionCache` from merged global + project remotes for `repo`.
    /// Returns `Ok(None)` when `LAYR_CC_LOCAL_ONLY=1` or no cache-enabled `peer://`/`layr://`
    /// remotes are configured.
    pub fn from_repo(repo: &Repo) -> Result<Option<Self>> {
        if std::env::var("LAYR_CC_LOCAL_ONLY")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
        {
            return Ok(None);
        }
        Self::from_repo_ignoring_env(repo)
    }

    /// Build a `PeerActionCache` without consulting `LAYR_CC_LOCAL_ONLY` in the current process
    /// (used by long-lived `layr` daemons where `local_only` is passed per-request by each client).
    pub fn from_repo_ignoring_env(repo: &Repo) -> Result<Option<Self>> {
        let (cfg, merged) = effective_remotes(repo);
        let mut entries: Vec<(String, RemotePolicyConfig)> = merged
            .into_iter()
            .filter(|(_, p)| p.caches != CacheSyncPolicy::Never)
            .collect();
        entries.sort_by(|(na, pa), (nb, pb)| pa.priority.cmp(&pb.priority).then_with(|| na.cmp(nb)));

        let backoff_dir = repo.home.join("peer_backoff");
        let mut peers = Vec::new();
        for (name, policy) in entries {
            let Ok(transport) = RemoteTransport::parse(&policy.url) else {
                continue;
            };
            match transport {
                RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
                    if let Ok(client) = PeerClient::new_with_timeout(
                        base_url.clone(),
                        cfg.peer.clone(),
                        ACTION_PEER_TIMEOUT,
                    )
                    .map(|c| c.with_bearer_token(policy.auth_token.clone()))
                    {
                        let tag = hex::encode(&blake3::hash(base_url.as_bytes()).as_bytes()[..8]);
                        peers.push(ActionPeerEndpoint {
                            name,
                            priority: policy.priority,
                            client,
                            backoff_file: backoff_dir.join(format!("action-{tag}.ts")),
                        });
                    }
                }
                RemoteTransport::S3 { .. } | RemoteTransport::Git { .. } => {}
            }
        }
        if peers.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            project: repo.project.clone(),
            peers,
            last_degraded: Arc::new(Mutex::new(None)),
        }))
    }

    pub fn ordered_peer_names(&self) -> Vec<(String, u32)> {
        self.peers
            .iter()
            .map(|p| (p.name.clone(), p.priority))
            .collect()
    }

    /// Return the most recent degraded-mode diagnostic emitted by this instance (for diagnostics/tests).
    pub fn last_degraded_notice(&self) -> Option<String> {
        self.last_degraded.lock().ok().and_then(|g| g.clone())
    }

    /// Pop the most recent degraded-mode diagnostic so a daemon can forward it to the client's stderr.
    pub fn take_degraded_notice(&self) -> Option<String> {
        self.last_degraded.lock().ok().and_then(|mut g| g.take())
    }

    fn is_in_backoff(path: &Path) -> bool {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return false;
        };
        let Ok(until) = raw.trim().parse::<u64>() else {
            return false;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        now < until
    }

    fn mark_backoff(&self, ep: &ActionPeerEndpoint, op: &str, err: &anyhow::Error) {
        let was_active = Self::is_in_backoff(&ep.backoff_file);
        if let Some(parent) = ep.backoff_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let until_str = (now + ACTION_PEER_BACKOFF_SECS).to_string();
        let tmp = ep
            .backoff_file
            .with_extension(format!("tmp.{}", std::process::id()));
        if std::fs::write(&tmp, &until_str).is_ok() {
            let _ = std::fs::rename(&tmp, &ep.backoff_file);
        } else {
            let _ = std::fs::write(&ep.backoff_file, &until_str);
        }
        if !was_active {
            let summary = err
                .to_string()
                .lines()
                .next()
                .unwrap_or("unreachable")
                .trim()
                .to_string();
            let notice = format!(
                "layr-cc: peer_degraded peer={} url={} op={} backoff_secs={} reason={} (falling back to local cache)",
                ep.name,
                ep.client.base_url(),
                op,
                ACTION_PEER_BACKOFF_SECS,
                summary,
            );
            eprintln!("{notice}");
            if let Ok(mut g) = self.last_degraded.lock() {
                *g = Some(notice);
            }
        }
    }

    fn clear_backoff(path: &Path) {
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl ActionCacheRemote for PeerActionCache {
    fn get_action(&self, key: &str) -> RemoteActionGet {
        let mut saw_error = false;
        for ep in &self.peers {
            if Self::is_in_backoff(&ep.backoff_file) {
                saw_error = true;
                continue;
            }
            match ep.client.get_action_blocking(&self.project, key) {
                Ok(Some((oid, bytes))) => {
                    Self::clear_backoff(&ep.backoff_file);
                    return RemoteActionGet::Hit(oid, bytes);
                }
                Ok(None) => {
                    Self::clear_backoff(&ep.backoff_file);
                }
                Err(err) => {
                    saw_error = true;
                    self.mark_backoff(ep, "get", &err);
                }
            }
        }
        if saw_error {
            RemoteActionGet::Error
        } else {
            RemoteActionGet::Miss
        }
    }

    fn put_action(&self, key: &str, object_id: &ObjectId, payload: &[u8]) -> bool {
        let mut all_ok = true;
        for ep in &self.peers {
            if Self::is_in_backoff(&ep.backoff_file) {
                all_ok = false;
                continue;
            }
            match ep
                .client
                .put_action_blocking(&self.project, key, object_id, payload)
            {
                Ok(()) => Self::clear_backoff(&ep.backoff_file),
                Err(err) => {
                    all_ok = false;
                    self.mark_backoff(ep, "put", &err);
                }
            }
        }
        all_ok
    }
}
