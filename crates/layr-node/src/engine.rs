//! Unified node image engine shared by `layr-node-daemon` (CI CoW overlays & block-CoW mounts)
//! and `layr-snapshotter` (`containerd` OCI proxy snapshotter).
//!
//! Owns the single per-node NVMe `ObjectPool`, RAM `ChunkLru`, `ChunkStats`, and lease-counted
//! shared read-only EROFS mounts (`SharedRoMount`).

use crate::{
    block_store::{BlockBackend, ChunkLru, ChunkStats, ChunkedBlockDevice, RemoteChunkFetcher, peer_client_from_url},
    erofs::{BlockImageKind, BlockImageManifest, IMAGE_ENTRY_EROFS, IMAGE_ENTRY_EXT4, IMAGE_ENTRY_MANIFEST},
    nbd::NbdServer,
    ublk::{BlockBackendMode, UblkServer, is_ublk_fallback_error, resolve_block_backend},
};
use EntryKind::*;
use Ordering::*;
use anyhow::{Context, Result, anyhow, bail};
use layr_net::PeerClient;
use layr_objects::{
    EntryKind, ObjectId, ObjectPool, Tree, decode_and_verify_blob_frame,
    fsutil::{LocalTool, local_tool_cmd, lossy, path_lossy, unpoison},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, create_dir_all, read_dir},
    hash::Hash,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

pub(crate) fn keyed_lock<K: Eq + Hash, L: Default>(map: &Mutex<HashMap<K, Weak<L>>>, key: K) -> Arc<L> {
    let mut g = unpoison(map.lock());
    g.retain(|_, w| w.strong_count() > 0);
    g.get(&key).and_then(Weak::upgrade).unwrap_or_else(|| {
        let lock = Arc::new(L::default());
        g.insert(key, Arc::downgrade(&lock));
        lock
    })
}

pub const MAX_IDLE_RO_MOUNTS: usize = 8;
/// Bound concurrent blocking mount/unmount/snapshotter operations well below Tokio's default 512
/// blocking-pool threads so concurrent requests never starve NVMe reads or DNS resolution.
pub(crate) const MAX_BLOCKING_OPS: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoLeaseRequest {
    pub holder_id: String,
    pub project: String,
    pub tree_id: String,
    #[serde(default)]
    pub cache_name: Option<String>,
    #[serde(default)]
    pub remote_url: Option<String>,
    #[serde(default)]
    pub s3_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoLeaseResponse {
    pub ok: bool,
    pub tree_id: String,
    pub mount_point: String,
    pub baseline_mtime: i64,
    pub total_bytes: u64,
    pub shared_ro_hit: bool,
    pub metadata_chunks_fetched: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoReleaseRequest {
    pub holder_id: String,
    #[serde(default)]
    pub tree_id: Option<String>,
}

pub(crate) enum AttachedBlockDevice {
    Ublk(UblkServer),
    Nbd(NbdServer),
}

impl AttachedBlockDevice {
    pub(crate) fn dev_path(&self) -> &Path {
        match self {
            Self::Ublk(srv) => srv.dev_path(),
            Self::Nbd(srv) => srv.dev_path(),
        }
    }

    pub(crate) fn detach(&mut self) {
        match self {
            Self::Ublk(srv) => srv.stop(),
            Self::Nbd(srv) => srv.detach(),
        }
    }
}

pub(crate) struct SharedRoMount {
    pub(crate) mount_point: PathBuf,
    pub(crate) manifest: BlockImageManifest,
    pub(crate) device: Arc<ChunkedBlockDevice>,
    pub(crate) last_used_seq: AtomicU64,
    pub(crate) _block_dev: AttachedBlockDevice,
}

/// Shared node-level EROFS/chunk/block runtime used by both CI overlay leases and `containerd`.
pub struct NodeImageEngine {
    pub(crate) data_root: PathBuf,
    pub(crate) mount_root: PathBuf,
    pub(crate) layr_home: PathBuf,
    pub(crate) default_peer_url: Option<String>,
    pub(crate) default_s3_prefix: Option<String>,
    pub(crate) block_backend: BlockBackendMode,
    pub(crate) pool: ObjectPool,
    pub(crate) rt: tokio::runtime::Handle,
    pub(crate) stats: Arc<ChunkStats>,
    pub(crate) shared_lru: Arc<Mutex<ChunkLru>>,
    pub(crate) nvme_pool_bytes: Arc<AtomicU64>,
    pub(crate) max_idle_ro_mounts: usize,
    pub(crate) max_nvme_bytes: u64,
    pub(crate) blocking_ops: Arc<tokio::sync::Semaphore>,
    ro_tree_locks: Mutex<HashMap<ObjectId, Weak<Mutex<()>>>>,
    ro_use_seq: AtomicU64,
    pub(crate) ro_mounts: Mutex<HashMap<String, Arc<SharedRoMount>>>,
    /// Maps `tree_hex` -> active lease holder IDs (CI pod IDs and containerd snapshot keys).
    ro_leases: Mutex<HashMap<String, HashSet<String>>>,
    peer_clients: Mutex<HashMap<String, Arc<PeerClient>>>,
}

impl NodeImageEngine {
    pub(crate) fn mounts_l(&self) -> MutexGuard<'_, HashMap<String, Arc<SharedRoMount>>> {
        unpoison(self.ro_mounts.lock())
    }
    fn leases_l(&self) -> MutexGuard<'_, HashMap<String, HashSet<String>>> {
        unpoison(self.ro_leases.lock())
    }
    pub fn new(
        data_root: PathBuf,
        mount_root: PathBuf,
        layr_home: PathBuf,
        default_peer_url: Option<String>,
        default_s3_prefix: Option<String>,
        mem_cache_mb: usize,
        block_backend: BlockBackendMode,
        rt: tokio::runtime::Handle,
    ) -> Result<Self> {
        create_dir_all(&data_root)?;
        create_dir_all(&mount_root)?;
        let pool = ObjectPool::open(data_root.join("objects"))?;
        let shared_lru = Arc::new(Mutex::new(ChunkLru::with_max_bytes(mem_cache_mb.saturating_mul(1024 * 1024))));
        Ok(Self {
            data_root,
            mount_root,
            layr_home,
            default_peer_url,
            default_s3_prefix,
            block_backend,
            pool,
            rt,
            stats: Arc::new(ChunkStats::default()),
            shared_lru,
            nvme_pool_bytes: Arc::new(AtomicU64::new(0)),
            max_idle_ro_mounts: MAX_IDLE_RO_MOUNTS,
            max_nvme_bytes: 0,
            blocking_ops: Arc::new(tokio::sync::Semaphore::new(MAX_BLOCKING_OPS)),
            ro_tree_locks: Mutex::new(HashMap::new()),
            ro_use_seq: AtomicU64::new(1),
            ro_mounts: Mutex::new(HashMap::new()),
            ro_leases: Mutex::new(HashMap::new()),
            peer_clients: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) async fn run_blocking<T: Send + 'static>(
        &self,
        label: &str,
        f: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = self.blocking_ops.clone().acquire_owned().await.map_err(|_| anyhow!("node engine shutting down"))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f()
        })
        .await
        .map_err(|e| anyhow!("{label} task panicked: {e}"))?
    }

    pub fn with_limits(mut self, max_idle_ro_mounts: usize, max_nvme_bytes: u64) -> Self {
        if max_idle_ro_mounts > 0 {
            self.max_idle_ro_mounts = max_idle_ro_mounts;
        }
        self.max_nvme_bytes = max_nvme_bytes;
        self
    }

    pub fn pool(&self) -> &ObjectPool {
        &self.pool
    }
    pub fn stats(&self) -> &Arc<ChunkStats> {
        &self.stats
    }
    pub fn active_ro_trees(&self) -> usize {
        self.mounts_l().len()
    }
    pub fn active_ro_lease_count(&self) -> usize {
        self.leases_l().values().map(HashSet::len).sum()
    }
    pub fn nvme_pool_bytes(&self) -> u64 {
        self.nvme_pool_bytes.load(Relaxed)
    }

    pub fn refresh_nvme_pool_bytes(&self) {
        if let Ok((_, mut bytes)) = self.pool.disk_stats() {
            if self.max_nvme_bytes > 0 && bytes > self.max_nvme_bytes {
                bytes = self.evict_nvme_to_cap(bytes);
            }
            self.nvme_pool_bytes.store(bytes, Relaxed);
        }
    }

    /// Evict oldest loose NVMe cache blobs not currently in RAM LRU until pool size falls to 85%
    /// of `max_nvme_bytes` (safe because NVMe is a read-through cache backed by peer/S3).
    pub fn evict_nvme_to_cap(&self, current_bytes: u64) -> u64 {
        let target = self.max_nvme_bytes.saturating_mul(85) / 100;
        if current_bytes <= target {
            return current_bytes;
        }
        let blobs_root = self.pool.root().join("blobs");
        let Ok(buckets) = read_dir(&blobs_root) else { return current_bytes };
        let mut files = vec![];
        for b in buckets.flatten() {
            let Ok(rd) = read_dir(b.path()) else { continue };
            for f in rd.flatten() {
                let p = f.path();
                let Ok(m) = fs::symlink_metadata(&p) else { continue };
                if !m.is_file() {
                    continue;
                }
                let fname = path_lossy(f.file_name());
                let Ok(id) = ObjectId::from_hex(&fname) else { continue };
                files.push((m.modified().unwrap_or(std::time::UNIX_EPOCH), m.len(), id, p));
            }
        }
        files.sort_by_key(|(mt, _, _, _)| *mt);
        let mut bytes = current_bytes;
        for (_, len, id, path) in files {
            if bytes <= target {
                break;
            }
            if self.shared_lru.lock().unwrap().contains(&id) {
                continue;
            }
            if fs::remove_file(&path).is_ok() {
                bytes = bytes.saturating_sub(len);
            }
        }
        bytes
    }

    pub(crate) fn get_or_create_peer_client(&self, peer_url: &str) -> Result<Option<Arc<PeerClient>>> {
        if let Some(existing) = self.peer_clients.lock().unwrap().get(peer_url).cloned() {
            return Ok(Some(existing));
        }
        let Some(client) = peer_client_from_url(&self.layr_home, peer_url)? else {
            return Ok(None);
        };
        self.peer_clients.lock().unwrap().insert(peer_url.to_string(), client.clone());
        Ok(Some(client))
    }

    /// Best-effort pin of `tree_id` on `peer_url` via `/v2/objects/has` so peer GC does not sweep
    /// chunks backing a freshly acquired node lease.
    pub(crate) fn pin_tree_on_peer(&self, peer_url: Option<&str>, tree_id: ObjectId) {
        let Some(u) = peer_url.or(self.default_peer_url.as_deref()) else {
            return;
        };
        let Ok(Some(client)) = self.get_or_create_peer_client(u) else {
            return;
        };
        let mut ids = vec![tree_id];
        if let Ok(raw) = self.pool.get_blob(&tree_id)
            && let Ok(tree) = Tree::decode(&raw)
        {
            ids.extend(tree.entries.values().filter_map(|te| te.object_id));
        }
        let _ = self.rt.block_on(client.has_objects(&ids, &[]));
    }

    pub(crate) fn ensure_blob_local(&self, id: ObjectId, fetcher: &RemoteChunkFetcher) -> Result<()> {
        self.ensure_blobs_batch_local(&[id], fetcher)
    }

    pub(crate) fn ensure_blobs_batch_local(&self, ids: &[ObjectId], fetcher: &RemoteChunkFetcher) -> Result<()> {
        let missing: Vec<_> = ids.iter().copied().filter(|id| !self.pool.has_blob(id)).collect();
        for batch in missing.chunks(64) {
            let frames = fetcher.fetch_batch_with_tier(&self.rt, batch)?;
            for id in batch {
                let (frame, tier) = frames.get(id).ok_or_else(|| anyhow!("blob {id} not found on peer or S3"))?;
                let _ = decode_and_verify_blob_frame(id, frame)?;
                self.pool.put_blob_raw_frame(id, frame, false)?;
                self.stats.record_remote_hit(*tier, frame.len() as u64);
            }
        }
        Ok(())
    }

    pub(crate) fn ensure_tree_closure_local(&self, tree_id: ObjectId, fetcher: &RemoteChunkFetcher) -> Result<()> {
        let tree = self.load_tree(tree_id, fetcher)?;
        let mut file_oids = vec![];
        for entry in tree.entries.values() {
            match (&entry.kind, entry.object_id) {
                (Dir, Some(sub)) => self.ensure_tree_closure_local(sub, fetcher)?,
                (File | Executable | Conflict, Some(oid)) => file_oids.push(oid),
                _ => {}
            }
        }
        self.ensure_blobs_batch_local(&file_oids, fetcher)?;
        let needed_chunks: Vec<_> =
            file_oids.iter().filter_map(|oid| self.pool.get_chunk_manifest(oid).ok()).flat_map(|cm| cm.chunks).collect();
        self.ensure_blobs_batch_local(&needed_chunks, fetcher)
    }

    /// Load the manifest and the ordered chunk ids of the block image published as `tree`, fetching
    /// whichever of their blobs are missing locally.
    pub(crate) fn load_image_chunks(
        &self,
        tree_id: ObjectId,
        tree: &Tree,
        fetcher: &RemoteChunkFetcher,
    ) -> Result<(BlockImageManifest, Vec<ObjectId>)> {
        let fetch_entry = |name: &str| -> Result<ObjectId> {
            let oid = tree.entries.get(name).and_then(|e| e.object_id).ok_or_else(|| anyhow!("tree {tree_id} missing {name}"))?;
            self.ensure_blob_local(oid, fetcher)?;
            Ok(oid)
        };
        let manifest: BlockImageManifest = serde_json::from_slice(&self.pool.get_blob(&fetch_entry(IMAGE_ENTRY_MANIFEST)?)?)?;
        let image_entry = match manifest.kind {
            BlockImageKind::Erofs => IMAGE_ENTRY_EROFS,
            BlockImageKind::Ext4 => IMAGE_ENTRY_EXT4,
        };
        let chunks = self.pool.get_chunk_manifest(&fetch_entry(image_entry)?)?.chunks;
        Ok((manifest, chunks))
    }

    /// Fetch and decode the tree object `tree_id`.
    pub(crate) fn load_tree(&self, tree_id: ObjectId, fetcher: &RemoteChunkFetcher) -> Result<Tree> {
        self.ensure_blob_local(tree_id, fetcher)?;
        Tree::decode(&self.pool.get_blob(&tree_id)?)
    }

    /// Block device over `chunks` that shares this node's pool, RAM cache and counters.
    pub(crate) fn open_chunked_device(
        &self,
        manifest: BlockImageManifest,
        chunks: Vec<ObjectId>,
        fetcher: RemoteChunkFetcher,
    ) -> ChunkedBlockDevice {
        ChunkedBlockDevice::new_with_shared_lru(
            manifest,
            chunks,
            self.pool.clone(),
            fetcher,
            self.rt.clone(),
            self.shared_lru.clone(),
            self.stats.clone(),
        )
    }

    pub(crate) fn load_block_device(
        &self,
        tree_id: ObjectId,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
        project: Option<&str>,
        cache_name: Option<&str>,
    ) -> Result<(BlockImageManifest, Arc<ChunkedBlockDevice>, usize)> {
        let fetcher = RemoteChunkFetcher::from_urls(&self.layr_home, peer_url, s3_url)?;
        let tree = self.load_tree(tree_id, &fetcher)?;
        let (manifest, chunks) = self.load_image_chunks(tree_id, &tree, &fetcher)?;
        let dev = Arc::new(self.open_chunked_device(manifest.clone(), chunks, fetcher).with_hotset_peer_and_cache(
            tree_id.to_hex(),
            self.data_root.clone(),
            project,
            cache_name,
        ));
        let prefetched = dev.prefetch_metadata()?;
        if manifest.kind == BlockImageKind::Erofs {
            dev.attach_erofs_metadata_index();
        }
        Ok((manifest, dev, prefetched))
    }

    pub(crate) fn attach_block_device(&self, backend: Arc<dyn BlockBackend>) -> Result<AttachedBlockDevice> {
        let effective = resolve_block_backend(self.block_backend);
        if effective == BlockBackendMode::Ublk {
            match UblkServer::start(backend.clone()) {
                Ok(ublk) => return Ok(AttachedBlockDevice::Ublk(ublk)),
                Err(err) if is_ublk_fallback_error(&err) => {
                    eprintln!("layr-node: ublk unavailable ({err:#}), falling back cleanly to NBD");
                }
                Err(err) => return Err(err),
            }
        }
        Ok(AttachedBlockDevice::Nbd(NbdServer::start(backend)?))
    }

    fn try_hit_ro_mount(&self, key: &str, holder_id: Option<&str>) -> Option<(Arc<SharedRoMount>, bool, usize)> {
        // Hold `ro_mounts` while recording the lease (consistent `ro_mounts` -> `ro_leases` order)
        // so `evict_idle_ro_mounts` can never evict a mount between hit lookup and lease insert.
        let mounts = self.mounts_l();
        let existing = mounts.get(key)?.clone();
        existing.last_used_seq.store(self.ro_use_seq.fetch_add(1, Relaxed), Relaxed);
        if let Some(h) = holder_id {
            self.leases_l().entry(key.to_owned()).or_default().insert(h.to_owned());
        }
        Some((existing, true, 0))
    }

    pub(crate) fn ensure_shared_ro_erofs(
        &self,
        tree_id: ObjectId,
        peer_url: Option<&str>,
        s3_url: Option<&str>,
        project: Option<&str>,
        cache_name: Option<&str>,
        holder_id: Option<&str>,
    ) -> Result<(Arc<SharedRoMount>, bool, usize)> {
        let key = tree_id.to_hex();
        if let Some(hit) = self.try_hit_ro_mount(&key, holder_id) {
            return Ok(hit);
        }

        // Per-tree lock so a slow remote fetch for tree A never blocks mounting local tree B.
        let tree_lock = keyed_lock(&self.ro_tree_locks, tree_id);
        let _guard = unpoison(tree_lock.lock());
        if let Some(hit) = self.try_hit_ro_mount(&key, holder_id) {
            return Ok(hit);
        }

        self.evict_idle_ro_mounts(self.max_idle_ro_mounts);

        let (manifest, dev, prefetched) = self.load_block_device(tree_id, peer_url, s3_url, project, cache_name)?;
        if manifest.kind != BlockImageKind::Erofs {
            bail!("expected EROFS image for shared RO mount, got {:?}", manifest.kind);
        }

        let seq = self.ro_use_seq.fetch_add(1, Relaxed);
        let mount_point = self.mount_root.join("ro").join(&key);
        create_dir_all(&mount_point)?;
        let rm_empty = |_: &anyhow::Error| {
            let _ = fs::remove_dir(&mount_point);
        };
        let block_dev = self.attach_block_device(dev.clone()).inspect_err(rm_empty)?;
        mount_fs("erofs", block_dev.dev_path(), &mount_point, "ro").inspect_err(rm_empty)?;
        let _ = dev.prefetch_hot_chunks();

        let shared = Arc::new(SharedRoMount {
            mount_point,
            manifest,
            device: dev,
            last_used_seq: AtomicU64::new(seq),
            _block_dev: block_dev,
        });
        let entry = {
            let mut mounts = self.mounts_l();
            if self.blocking_ops.is_closed() {
                drop(mounts);
                Self::teardown_ro_mount(shared);
                bail!("node daemon is shutting down");
            }
            let entry = mounts.entry(key.clone()).or_insert_with(|| shared.clone()).clone();
            if let Some(h) = holder_id {
                self.leases_l().entry(key).or_default().insert(h.to_owned());
            }
            entry
        };
        self.pin_tree_on_peer(peer_url, tree_id);
        Ok((entry, false, prefetched))
    }

    /// Acquire a lease-counted shared read-only EROFS mount (used by `containerd` snapshotter and
    /// `/v1/ro-acquire` without creating any writable pod overlay).
    pub fn acquire_ro_lease(&self, req: &RoLeaseRequest) -> Result<RoLeaseResponse> {
        let tree_id = ObjectId::from_hex(&req.tree_id)?;
        let peer_url = req.remote_url.as_deref().or(self.default_peer_url.as_deref());
        let s3_url = req.s3_url.as_deref().or(self.default_s3_prefix.as_deref());
        let (ro, hit, prefetched) = self.ensure_shared_ro_erofs(
            tree_id,
            peer_url,
            s3_url,
            Some(&req.project),
            req.cache_name.as_deref(),
            Some(&req.holder_id),
        )?;
        Ok(RoLeaseResponse {
            ok: true,
            tree_id: tree_id.to_hex(),
            mount_point: path_lossy(&ro.mount_point),
            baseline_mtime: ro.manifest.baseline_mtime,
            total_bytes: ro.manifest.total_bytes,
            shared_ro_hit: hit,
            metadata_chunks_fetched: prefetched,
        })
    }

    /// Release RO lease(s) held by `holder_id` (optionally scoped to one `tree_id`) and evict idle
    /// RO mounts above `MAX_IDLE_RO_MOUNTS`.
    pub fn release_ro_lease(&self, holder_id: &str, tree_id: Option<&str>) -> bool {
        let mut removed = false;
        let mut leases = self.leases_l();
        if let Some(wanted) = tree_id {
            if let Some(holders) = leases.get_mut(wanted) {
                removed = holders.remove(holder_id);
                if holders.is_empty() {
                    leases.remove(wanted);
                }
            }
        } else {
            leases.retain(|_, holders| {
                removed |= holders.remove(holder_id);
                !holders.is_empty()
            });
        }
        drop(leases);
        if removed {
            self.evict_idle_ro_mounts(self.max_idle_ro_mounts);
        }
        removed
    }

    /// Evict least-recently-used RO EROFS mounts not referenced by any active lease holder.
    pub fn evict_idle_ro_mounts(&self, keep_idle: usize) {
        let mut candidates: Vec<(u64, String)> = {
            let ro_map = self.mounts_l();
            let leases = self.leases_l();
            ro_map
                .iter()
                .filter(|(k, _)| !leases.contains_key(*k))
                .map(|(k, v)| (v.last_used_seq.load(Relaxed), k.clone()))
                .collect()
        };
        if candidates.len() <= keep_idle {
            return;
        }
        candidates.sort_by_key(|(seq, _)| *seq);
        let mut to_evict = candidates.len() - keep_idle;
        for (_, key) in candidates {
            if to_evict == 0 {
                break;
            }
            let Ok(tree_id) = ObjectId::from_hex(&key) else { continue };
            let tree_lock = keyed_lock(&self.ro_tree_locks, tree_id);
            let Ok(_tg) = tree_lock.try_lock() else { continue };
            // Re-check under consistent `ro_mounts` -> `ro_leases` order while holding the tree lock.
            let victim = {
                let mut ro_map = self.mounts_l();
                let leases = self.leases_l();
                (!leases.contains_key(&key)).then(|| ro_map.remove(&key)).flatten()
            };
            let Some(ro) = victim else { continue };
            to_evict -= 1;
            Self::teardown_ro_mount(ro);
        }
    }

    fn teardown_ro_mount(ro: Arc<SharedRoMount>) {
        let _ = ro.device.flush_hotset();
        let _ = umount_lazy(&ro.mount_point);
        let mount_point = ro.mount_point.clone();
        drop(ro);
        let _ = fs::remove_dir(&mount_point);
    }

    /// Tear down all RO mounts on daemon shutdown.
    pub fn shutdown_ro_mounts(&self) {
        self.blocking_ops.close();
        let ro_list: Vec<Arc<SharedRoMount>> = {
            let mut ro_map = self.mounts_l();
            self.leases_l().clear();
            ro_map.drain().map(|(_, v)| v).collect()
        };
        for ro in ro_list {
            Self::teardown_ro_mount(ro);
        }
    }
}

pub(crate) fn mount_fs(fstype: &str, src: &Path, target: &Path, options: &str) -> Result<()> {
    let out = local_tool_cmd(LocalTool::Mount)
        .args(["-t", fstype, "-o", options, "--"])
        .arg(src)
        .arg(target)
        .output()
        .with_context(|| format!("exec mount -t {fstype}"))?;
    if !out.status.success() {
        bail!("mount -t {fstype} -o {options} {} {} failed: {}", src.display(), target.display(), lossy(&out.stderr).trim());
    }
    Ok(())
}

pub(crate) fn umount_lazy(target: &Path) -> Result<()> {
    let _ = local_tool_cmd(LocalTool::Umount).args(["-l", "--"]).arg(target).status();
    Ok(())
}
