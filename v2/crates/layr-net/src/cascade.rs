//! Priority-ordered read-through object cascade (`local NVMe -> LAN peers -> local S3 -> cloud`)
//! implementing `layr_objects::ReadThroughFetcher` (ADR-0005, ADR-0008).

use crate::protocol::{net_runtime, validate_raw_blob_frame, PeerClient};
use crate::remote::{RemoteTransport, S3Store};
use anyhow::Result;
use layr_core::{GlobalConfig, LocalPeerConfig, RemotePolicyConfig};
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
