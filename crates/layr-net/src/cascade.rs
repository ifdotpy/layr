//! Priority-ordered read-through object cascade (`local NVMe -> LAN peers -> local S3 -> cloud`)
//! implementing `layr_objects::ReadThroughFetcher` (ADR-0005, ADR-0008).

use crate::protocol::{PeerClient, block_on_net, net_runtime};
use crate::remote::{ObjectBackend, RemoteTransport, WireId, effective_remotes, fetch_items_concurrent};
use crate::util::run_blocking;
use anyhow::Result;
use layr_cache::action_cache::{MAX_REMOTE_ERROR_BYTES, truncate_diagnostic};
use layr_cache::{ActionCacheRemote, RemoteActionErrors, RemoteActionGet};
use layr_core::{CacheSyncPolicy, GlobalConfig, RemotePolicyConfig, Repo};
use layr_objects::{GitOid, ObjectId, ObjectPool, ReadThroughFetcher};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_PREFETCH_CACHE_ENTRIES: usize = 256;
/// Concurrent object downloads from one peer during a prefetch.
const PREFETCH_PEER_PARALLEL: usize = 8;
const PEER_OFFLINE_BACKOFF: Duration = Duration::from_secs(10);

/// Blobs fetched ahead of use, when there is no local pool to put them in.
type PrefetchCache = Arc<Mutex<HashMap<ObjectId, Vec<u8>>>>;

#[derive(Clone, Debug)]
struct CascadeRemote {
    name: String,
    priority: u32,
    backend: ObjectBackend,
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
#[derive(Default)]
pub struct ReadThroughCascade {
    remotes: Arc<Vec<CascadeRemote>>,
    objects_dir: Option<PathBuf>,
    prefetch_blobs_cache: PrefetchCache,
    inflight_blobs: Arc<Mutex<HashSet<ObjectId>>>,
    offline_until: Mutex<HashMap<String, Instant>>,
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
    #[cfg(test)]
    pub fn from_home(home: impl AsRef<Path>) -> Result<Self> {
        let home = home.as_ref();
        let cfg = GlobalConfig::load_or_init(home)?;
        Self::from_config(&cfg, Some(home.join("objects")))
    }

    /// Build a cascade from merged global + project `layr.toml` remotes for `repo`.
    pub fn from_repo(repo: &Repo) -> Result<Self> {
        let (mut cfg, mut remotes) = effective_remotes(repo);
        remotes.retain(|_, p| serves_project(p, &repo.project));
        cfg.remotes = remotes;
        Self::from_config(&cfg, Some(repo.home.join("objects")))
    }

    pub fn is_empty(&self) -> bool {
        self.remotes.is_empty()
    }

    /// Build a cascade from an explicit `GlobalConfig` and optional local `objects_dir`.
    pub fn from_config(cfg: &GlobalConfig, objects_dir: Option<PathBuf>) -> Result<Self> {
        let remotes = by_priority(cfg.remotes.clone())
            .into_iter()
            .filter_map(|(name, policy)| {
                let transport = RemoteTransport::parse(&policy.url).ok()?;
                // `connect` refuses canonical Git remotes: they do not serve random-access loose objects.
                let backend = ObjectBackend::connect(&transport, cfg.peer.clone(), policy.auth_token).ok()?;
                Some(CascadeRemote { name, priority: policy.priority, backend })
            })
            .collect();
        Ok(Self { remotes: Arc::new(remotes), objects_dir, ..Self::default() })
    }

    /// Return the configured remotes in cascade resolution order `(name, priority)`.
    pub fn ordered_remote_names(&self) -> Vec<(String, u32)> {
        self.remotes.iter().map(|r| (r.name.clone(), r.priority)).collect()
    }

    pub fn stats(&self) -> CascadeStats {
        CascadeStats {
            blob_hits: self.blob_hits.load(Ordering::Relaxed),
            git_hits: self.git_hits.load(Ordering::Relaxed),
            prefetch_hits: self.prefetch_hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
        }
    }
    fn is_remote_backed_off(&self, name: &str) -> bool {
        self.offline_until.lock().ok().and_then(|g| g.get(name).copied()).is_some_and(|until| Instant::now() < until)
    }

    fn mark_remote_backoff(&self, name: &str) {
        if let Ok(mut guard) = self.offline_until.lock() {
            guard.insert(name.to_string(), Instant::now() + PEER_OFFLINE_BACKOFF);
        }
    }

    fn fetch_through(&self, key: impl WireId, hits: &AtomicU64) -> Result<Option<Vec<u8>>> {
        for remote in self.remotes.iter().filter(|r| !self.is_remote_backed_off(&r.name)) {
            let backend = remote.backend.clone();
            match block_on_net(async move { backend.get(key.wire()).await }) {
                Ok(Some(bytes)) if key.wire().check_frame(&bytes).is_ok() => {
                    hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(Some(bytes));
                }
                Err(_) if matches!(remote.backend, ObjectBackend::Peer(_)) => self.mark_remote_backoff(&remote.name),
                _ => {}
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        Ok(None)
    }
}

/// Download `wanted` from the nearest remotes that hold them.
async fn prefetch(remotes: &[CascadeRemote], pool: Option<ObjectPool>, cache: PrefetchCache, mut wanted: Vec<ObjectId>) {
    for remote in remotes {
        if wanted.is_empty() {
            break;
        }
        let (backend, pool, cache) = (remote.backend.clone(), pool.clone(), cache.clone());
        let kept: Result<Vec<ObjectId>> = match &remote.backend {
            ObjectBackend::Peer(client) => {
                let Ok(has) = client.has_objects(&wanted, &[]).await else { continue };
                let held: HashSet<ObjectId> = has.have_blobs.iter().filter_map(|hex| ObjectId::from_hex(hex).ok()).collect();
                let offered = wanted.iter().copied().filter(|id| held.contains(id)).collect();
                // Each object is stored as soon as it arrives.
                fetch_items_concurrent(offered, PREFETCH_PEER_PARALLEL, move |id: ObjectId| {
                    let (backend, pool, cache) = (backend.clone(), pool.clone(), cache.clone());
                    async move {
                        let Some(frame) = backend.get(id.wire()).await.ok().flatten() else { return Ok(None) };
                        run_blocking("store prefetched object", move || {
                            Ok(keep_prefetched(pool.as_ref(), &cache, id, frame).then_some(id))
                        })
                        .await
                    }
                })
                .await
            }
            // S3 has no batched presence check, so one blocking task asks for each blob in turn.
            ObjectBackend::S3(_) => {
                let ids = wanted.clone();
                run_blocking("prefetch from S3", move || {
                    Ok(ids
                        .into_iter()
                        .filter(|&id| {
                            net_runtime()
                                .block_on(backend.get(id.wire()))
                                .ok()
                                .flatten()
                                .is_some_and(|frame| keep_prefetched(pool.as_ref(), &cache, id, frame))
                        })
                        .collect())
                })
                .await
            }
        };
        let done: HashSet<ObjectId> = kept.unwrap_or_default().into_iter().collect();
        wanted.retain(|id| !done.contains(id));
    }
}

/// Put a prefetched blob into the pool, or into the bounded `cache` without one. `false` for a malformed frame.
fn keep_prefetched(pool: Option<&ObjectPool>, cache: &PrefetchCache, id: ObjectId, frame: Vec<u8>) -> bool {
    if id.wire().check_frame(&frame).is_err() {
        return false;
    }
    if let Some(pool) = pool {
        let _ = id.wire().store(pool, &frame);
    } else if let Ok(mut g) = cache.lock()
        && g.len() < MAX_PREFETCH_CACHE_ENTRIES
    {
        g.insert(id, frame);
    }
    true
}

impl ReadThroughFetcher for ReadThroughCascade {
    fn fetch_blob(&self, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        if let Some(bytes) = self.prefetch_blobs_cache.lock().ok().and_then(|mut g| g.remove(id)) {
            self.prefetch_hits.fetch_add(1, Ordering::Relaxed);
            self.blob_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Some(bytes));
        }
        self.fetch_through(*id, &self.blob_hits)
    }

    fn fetch_git(&self, oid: &GitOid) -> Result<Option<Vec<u8>>> {
        self.fetch_through(*oid, &self.git_hits)
    }

    /// Batched background prefetch of missing chunks/blobs across priority-ordered remotes.
    fn prefetch_blobs(&self, ids: &[ObjectId]) {
        if ids.is_empty() || self.remotes.is_empty() {
            return;
        }
        let to_fetch: Vec<ObjectId> = {
            let cache = self.prefetch_blobs_cache.lock().ok();
            let Ok(mut inflight) = self.inflight_blobs.lock() else { return };
            ids.iter().copied().filter(|id| !cache.as_ref().is_some_and(|c| c.contains_key(id)) && inflight.insert(*id)).collect()
        };
        if to_fetch.is_empty() {
            return;
        }
        let (remotes, objects_dir) = (self.remotes.clone(), self.objects_dir.clone());
        let (cache, inflight) = (self.prefetch_blobs_cache.clone(), self.inflight_blobs.clone());
        net_runtime().spawn(async move {
            let pool = objects_dir.as_deref().and_then(|d| ObjectPool::open(d).ok());
            prefetch(&remotes, pool, cache, to_fetch.clone()).await;
            if let Ok(mut g) = inflight.lock() {
                for id in to_fetch {
                    g.remove(&id);
                }
            }
        });
    }
}

// =============================================================================
// PeerActionCache: fail-open read/write-through for `layr-cc` over Layr peers
// =============================================================================

const ACTION_PEER_TIMEOUT: Duration = Duration::from_secs(6);
const ACTION_PEER_BACKOFF_SECS: u64 = 15;
const ACTION_PEER_MAX_BACKOFF_SECS: u64 = 300;
const ACTION_PEER_RO_BACKOFF_SECS: u64 = 120;
const ACTION_PEER_RO_MAX_BACKOFF_SECS: u64 = 900;

#[derive(Clone, Debug)]
struct ActionPeerEndpoint {
    name: String,
    client: PeerClient,
    read_backoff: PathBuf,
    read_proj_backoff: PathBuf,
    write_backoff: PathBuf,
}

/// Priority-ordered Layr peer client for `layr-cc` (`ActionCacheRemote`).
///
/// Uses separate cross-process read and write circuit-breaker files under `<home>/peer_backoff/`
/// so a read-only or degraded peer stays readable while writes back off exponentially without
/// hammering the server, emitting a visible degraded-mode diagnostic on each backoff window entry.
#[derive(Clone, Debug)]
pub struct PeerActionCache {
    project: String,
    peers: Vec<ActionPeerEndpoint>,
    last_degraded: Arc<Mutex<Option<String>>>,
}

/// Remotes by ascending `priority`, then by name.
fn by_priority(remotes: BTreeMap<String, RemotePolicyConfig>) -> Vec<(String, RemotePolicyConfig)> {
    let mut entries: Vec<_> = remotes.into_iter().collect();
    entries.sort_by_key(|(_, policy)| policy.priority);
    entries
}

/// A remote URL scoped to another Layr Cloud project (or malformed as one) never serves `project`.
fn serves_project(policy: &RemotePolicyConfig, project: &str) -> bool {
    RemoteTransport::parse(&policy.url).is_ok_and(|t| t.ensure_serves_project("", project).is_ok())
}

impl PeerActionCache {
    /// Build a `PeerActionCache` from merged global + project remotes for `repo`.
    /// Returns `Ok(None)` when `LAYR_CC_LOCAL_ONLY=1` or no cache-enabled `peer://`/`layr://`
    /// remotes are configured.
    pub fn from_repo(repo: &Repo) -> Result<Option<Self>> {
        if layr_cache::env_flag("LAYR_CC_LOCAL_ONLY") {
            return Ok(None);
        }
        Self::from_repo_ignoring_env(repo)
    }

    /// Build a `PeerActionCache` without consulting `LAYR_CC_LOCAL_ONLY` in the current process
    /// (used by long-lived `layr` daemons where `local_only` is passed per-request by each client).
    pub fn from_repo_ignoring_env(repo: &Repo) -> Result<Option<Self>> {
        let (cfg, merged) = effective_remotes(repo);
        let backoff_dir = repo.home.join("peer_backoff");
        let proj_tag = hex::encode(&blake3::hash(repo.project.as_bytes()).as_bytes()[..8]);
        let peers: Vec<ActionPeerEndpoint> = by_priority(merged)
            .into_iter()
            .filter(|(_, p)| p.caches != CacheSyncPolicy::Never && serves_project(p, &repo.project))
            .filter_map(|(name, policy)| {
                let (RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url }) =
                    RemoteTransport::parse(&policy.url).ok()?
                else {
                    return None;
                };
                let tag = hex::encode(&blake3::hash(base_url.as_bytes()).as_bytes()[..8]);
                let client = PeerClient::new_with_timeout(base_url, cfg.peer.clone(), ACTION_PEER_TIMEOUT)
                    .ok()?
                    .with_bearer_token(policy.auth_token);
                Some(ActionPeerEndpoint {
                    name,
                    client,
                    read_backoff: backoff_dir.join(format!("action-r-{tag}.ts")),
                    read_proj_backoff: backoff_dir.join(format!("action-r-{tag}-{proj_tag}.ts")),
                    write_backoff: backoff_dir.join(format!("action-w-{tag}-{proj_tag}.ts")),
                })
            })
            .collect();
        if peers.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self { project: repo.project.clone(), peers, last_degraded: Arc::new(Mutex::new(None)) }))
    }

    /// True if at least one peer's write circuit is currently closed (eligible for background PUT).
    pub fn has_writable_peer(&self) -> bool {
        self.peers.iter().any(|ep| !Self::is_in_backoff(&ep.write_backoff))
    }

    /// Return the most recent degraded-mode diagnostic emitted by this instance.
    #[cfg(test)]
    pub fn last_degraded_notice(&self) -> Option<String> {
        self.last_degraded.lock().ok().and_then(|g| g.clone())
    }

    /// Pop the most recent degraded-mode diagnostic so a daemon can forward it to the client's stderr.
    pub fn take_degraded_notice(&self) -> Option<String> {
        self.last_degraded.lock().ok().and_then(|mut g| g.take())
    }

    fn with_backoff_lock<T>(path: &Path, f: impl FnOnce() -> T) -> T {
        static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
        let _mem = LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner());
        let _file = path.parent().and_then(|dir| {
            let _ = std::fs::create_dir_all(dir);
            let f =
                std::fs::OpenOptions::new().create(true).read(true).append(true).open(dir.join("action-backoff.lock")).ok()?;
            let _ = f.lock();
            Some(f)
        });
        f()
    }

    fn parse_backoff(raw: &str) -> (i64, u32) {
        let mut it = raw.split_whitespace();
        let until = it.next().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        let strikes = it.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(u32::from(until > 0));
        (until, strikes)
    }

    fn read_backoff_state(path: &Path) -> (i64, u32) {
        std::fs::read_to_string(path).map_or((0, 0), |raw| Self::parse_backoff(&raw))
    }

    fn is_in_backoff(path: &Path) -> bool {
        layr_core::now_unix() < Self::read_backoff_state(path).0
    }

    fn is_write_storage_err(compact: &str) -> bool {
        compact.contains("readonly_db")
            || compact.contains("readonly database")
            || compact.contains("storage_full")
            || compact.contains("(503 ")
            || compact.contains("(403 ")
            || compact.contains("(507 ")
    }

    fn record_backoff(path: &Path, base: u64, max: u64) -> (bool, u64) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self::with_backoff_lock(path, || {
            let now = layr_core::now_unix();
            let (prev_until, prev_strikes) = Self::read_backoff_state(path);
            if now < prev_until {
                return (true, (prev_until - now) as u64);
            }
            let strikes = prev_strikes.saturating_add(1);
            let secs = base.saturating_mul(1u64 << (strikes - 1).min(4)).min(max);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let pid = std::process::id();
            let state = format!("{} {strikes} {pid}-{seq}", now + secs as i64);
            let tmp = path.with_extension(format!("tmp.{pid}.{seq}"));
            if std::fs::write(&tmp, &state).is_ok() {
                if std::fs::rename(&tmp, path).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                    let _ = std::fs::write(path, &state);
                }
            } else {
                let _ = std::fs::write(path, &state);
            }
            (false, secs)
        })
    }

    fn mark_backoff(&self, ep: &ActionPeerEndpoint, op: &str, err: &anyhow::Error) -> String {
        let raw = err.to_string();
        let first = raw.lines().next().unwrap_or("unreachable").trim();
        let compact = first.find("failed (").map(|i| &first[i..]).unwrap_or(first);
        let (was_active, backoff_secs) = if op == "put" {
            let (base, max) = if Self::is_write_storage_err(compact) {
                (ACTION_PEER_RO_BACKOFF_SECS, ACTION_PEER_RO_MAX_BACKOFF_SECS)
            } else {
                (ACTION_PEER_BACKOFF_SECS, ACTION_PEER_MAX_BACKOFF_SECS)
            };
            Self::record_backoff(&ep.write_backoff, base, max)
        } else {
            // Scope HTTP status failures (e.g., 500 on a legacy/broken project) to this project so
            // healthy sibling projects on the same peer keep reading; reserve endpoint-wide backoff
            // for transport errors.
            let target = if compact.starts_with("failed (") { &ep.read_proj_backoff } else { &ep.read_backoff };
            let res = Self::record_backoff(target, ACTION_PEER_BACKOFF_SECS, ACTION_PEER_MAX_BACKOFF_SECS);
            let _ = Self::record_backoff(&ep.write_backoff, ACTION_PEER_BACKOFF_SECS, ACTION_PEER_MAX_BACKOFF_SECS);
            res
        };
        let reason = truncate_diagnostic(&format!("{} ({op}): {compact}", ep.name), MAX_REMOTE_ERROR_BYTES);
        if !was_active {
            let note =
                if op == "put" { "skipping remote uploads; remote reads remain active" } else { "falling back to local cache" };
            let notice = format!(
                "layr-cc: peer_degraded peer={} url={} op={} backoff_secs={} reason={} ({note})",
                ep.name,
                ep.client.base_url(),
                op,
                backoff_secs,
                truncate_diagnostic(compact, 140),
            );
            eprintln!("{notice}");
            if let Ok(mut g) = self.last_degraded.lock() {
                *g = Some(notice);
            }
        }
        reason
    }

    /// Call `request` on each reachable peer until one returns a value. A failure starts that peer's backoff.
    fn try_peers<T>(
        &self,
        op: &str,
        mut request: impl FnMut(&PeerClient) -> Result<Option<T>>,
    ) -> (Option<T>, RemoteActionErrors) {
        let mut errors = RemoteActionErrors::default();
        for ep in &self.peers {
            let files: &[&Path] = if op == "put" { &[&ep.write_backoff] } else { &[&ep.read_backoff, &ep.read_proj_backoff] };
            let observed: Option<Vec<(&Path, Option<String>)>> = Self::with_backoff_lock(files[0], || {
                let now = layr_core::now_unix();
                let mut seen = Vec::with_capacity(files.len());
                for &f in files {
                    let raw = std::fs::read_to_string(f).ok();
                    if raw.as_deref().is_some_and(|s| now < Self::parse_backoff(s).0) {
                        return None;
                    }
                    seen.push((f, raw));
                }
                Some(seen)
            });
            let Some(observed) = observed else {
                continue;
            };
            match request(&ep.client) {
                Ok(value) => {
                    if observed.iter().any(|(_, r)| r.is_some()) {
                        Self::with_backoff_lock(files[0], || {
                            for (f, prev) in &observed {
                                if let Some(prev_s) = prev
                                    && std::fs::read_to_string(f).ok().as_deref() == Some(prev_s.as_str())
                                {
                                    let _ = std::fs::remove_file(f);
                                }
                            }
                        });
                    }
                    if value.is_some() {
                        return (value, errors);
                    }
                }
                Err(err) => {
                    errors.count += 1;
                    errors.last_error = Some(self.mark_backoff(ep, op, &err));
                }
            }
        }
        (None, errors)
    }
}

impl ActionCacheRemote for PeerActionCache {
    fn get_action(&self, key: &str) -> RemoteActionGet {
        let (hit, errors) = self.try_peers("get", |peer| peer.get_action_blocking(&self.project, key));
        RemoteActionGet { hit, errors }
    }

    fn put_action(&self, key: &str, object_id: &ObjectId, payload: &[u8]) -> RemoteActionErrors {
        self.try_peers("put", |peer| peer.put_action_blocking(&self.project, key, object_id, payload).map(|()| None::<()>)).1
    }
}

#[cfg(test)]
mod prefetch_tests {
    use super::*;
    use crate::remote::mock_peer;

    #[tokio::test(flavor = "multi_thread")]
    async fn prefetched_objects_are_stored_before_the_slowest_download_ends() {
        let dir = std::env::temp_dir().join(format!("layr-prefetch-{}", rand::random::<u64>()));
        let (remote, local) = (ObjectPool::open(dir.join("remote")).unwrap(), ObjectPool::open(dir.join("local")).unwrap());
        let ids: Vec<ObjectId> = (0..4).map(|n| remote.put_blob(format!("prefetch-{n}").as_bytes()).unwrap()).collect();
        let (slow, fast) = (ids[0], ids[1..].to_vec());
        let have: Vec<String> = ids.iter().map(|id| id.to_hex().to_uppercase()).collect();
        let has = serde_json::json!({ "have_blobs": have, "missing_blobs": [], "have_git": [], "missing_git": [] }).to_string();
        let pool = local.clone();
        let client = mock_peer(move |request, _| {
            let Some(hex) = request.strip_prefix("GET /v2/objects/blob/") else { return (200, has.clone().into_bytes()) };
            let id = ObjectId::from_hex(hex).unwrap();
            // The slow object is served only once every other one is in the local pool.
            let deadline = Instant::now() + Duration::from_secs(10);
            while id == slow && !fast.iter().all(|f| pool.has_blob(f)) {
                if Instant::now() > deadline {
                    return (500, Vec::new());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            (200, remote.get_blob_raw_frame(&id).unwrap())
        });
        let remotes = [CascadeRemote { name: "peer".into(), priority: 1, backend: ObjectBackend::Peer(client) }];
        prefetch(&remotes, Some(local.clone()), PrefetchCache::default(), ids.clone()).await;
        assert!(ids.iter().all(|id| local.has_blob(id)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn s3_prefetch_stores_the_blobs_that_the_bucket_holds() {
        let dir = std::env::temp_dir().join(format!("layr-prefetch-s3-{}", rand::random::<u64>()));
        let (remote, local) = (ObjectPool::open(dir.join("remote")).unwrap(), ObjectPool::open(dir.join("local")).unwrap());
        let id = remote.put_blob(b"in the bucket").unwrap();
        let bucket = dir.join("bucket");
        let object = bucket.join("objects/blobs").join(id.bucket()).join(id.to_hex());
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(object, remote.get_blob_raw_frame(&id).unwrap()).unwrap();
        let transport = RemoteTransport::parse(&format!("s3+file://{}", bucket.display())).unwrap();
        let backend = ObjectBackend::connect(&transport, layr_core::LocalPeerConfig::generate("t"), None).unwrap();
        let absent = ObjectId([1; 32]);
        prefetch(
            &[CascadeRemote { name: "s3".into(), priority: 1, backend }],
            Some(local.clone()),
            PrefetchCache::default(),
            vec![absent, id],
        )
        .await;
        assert!(local.has_blob(&id) && !local.has_blob(&absent));
        let _ = std::fs::remove_dir_all(dir);
    }
}
