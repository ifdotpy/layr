//! Bounded process-wide in-memory LRU chunk/blob cache for lower-layer reads.
//!
//! Avoids re-running zstd/zlib decompression, chunk manifest reassembly, or
//! ChaCha20-Poly1305 AEAD decryption on repeated reads of immutable lower-layer
//! Git, Layr, and encrypted blobs.
//!
//! Never holds its mutex across disk I/O, decompression, decryption, or buffer drops.

use layr_objects::{GitOid, LayerKey, ObjectId};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Default memory budget for [`ChunkCache`] (64 MiB).
pub const DEFAULT_CHUNK_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Cache key identifying an immutable lower-layer blob in [`ChunkCache`].
///
/// Encrypted blobs include the full 256-bit BLAKE3 hash of the `LayerKey` so a caller
/// presenting an unauthorized or wrong key can NEVER hit a cached plaintext entry.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ChunkCacheKey {
    /// Unencrypted Layr blob (`ObjectId`).
    Blob(ObjectId),
    /// Canonical Git blob (`GitOid`).
    Git(GitOid),
    /// AEAD-encrypted private layer blob (`ObjectId` + layer name + key hash).
    Encrypted {
        id: ObjectId,
        layer_name: String,
        key_hash: [u8; 32],
    },
}

impl ChunkCacheKey {
    /// Construct a key for an AEAD-encrypted private layer blob.
    pub fn encrypted(id: ObjectId, layer_name: impl Into<String>, key: &LayerKey) -> Self {
        Self::Encrypted {
            id,
            layer_name: layer_name.into(),
            key_hash: *blake3::hash(&key.0).as_bytes(),
        }
    }
}

/// Snapshot of [`ChunkCache`] utilization and hit/miss counters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkCacheStats {
    pub entries: usize,
    pub max_bytes: usize,
    pub bytes_used: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

struct CachedChunk {
    data: Arc<Vec<u8>>,
    stamp: u64,
}

struct LruState {
    map: HashMap<ChunkCacheKey, CachedChunk>,
    /// Chronological access queue `(key, stamp)`; stale entries are lazily skipped on eviction.
    order: VecDeque<(ChunkCacheKey, u64)>,
    next_stamp: u64,
    used_bytes: usize,
}

/// Bounded thread-safe LRU cache of immutable lower-layer blob payloads (`Arc<Vec<u8>>`).
///
/// Single blobs larger than `max_bytes / 2` are never cached so one huge artifact
/// cannot thrash the entire working set.
pub struct ChunkCache {
    max_bytes: usize,
    inner: Mutex<LruState>,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    bytes_used: AtomicUsize,
}

impl std::fmt::Debug for ChunkCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkCache")
            .field("stats", &self.stats())
            .finish()
    }
}

impl Default for ChunkCache {
    fn default() -> Self {
        Self::new(DEFAULT_CHUNK_CACHE_BYTES)
    }
}

impl ChunkCache {
    /// Create a bounded LRU chunk cache with a `max_bytes` RAM budget.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            inner: Mutex::new(LruState {
                map: HashMap::new(),
                order: VecDeque::new(),
                next_stamp: 1,
                used_bytes: 0,
            }),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            bytes_used: AtomicUsize::new(0),
        }
    }

    #[inline]
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    #[inline]
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn evictions(&self) -> u64 {
        self.evictions.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn bytes_used(&self) -> usize {
        self.bytes_used.load(Ordering::Relaxed)
    }

    /// Look up `key` in the cache, promoting it to MRU on hit.
    pub fn get(&self, key: &ChunkCacheKey) -> Option<Arc<Vec<u8>>> {
        if self.max_bytes == 0 {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let mut g = self.inner.lock().unwrap();
        let stamp = g.next_stamp;
        if let Some(entry) = g.map.get_mut(key) {
            entry.stamp = stamp;
            let data = entry.data.clone();
            g.next_stamp = g.next_stamp.wrapping_add(1).max(1);
            g.order.push_back((key.clone(), stamp));
            Self::compact_queue_if_needed(&mut g);
            drop(g);
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(data)
        } else {
            drop(g);
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    /// Insert `data` under `key`, evicting least-recently-used entries while `used_bytes > max_bytes`.
    ///
    /// Blobs larger than `max_bytes / 2` are skipped to prevent cache thrashing.
    pub fn insert(&self, key: ChunkCacheKey, data: Arc<Vec<u8>>) {
        let len = data.len();
        if self.max_bytes == 0 || len > self.max_bytes / 2 {
            return;
        }

        // Collect evicted buffers and drop them OUTSIDE the mutex.
        let mut evicted: Vec<Arc<Vec<u8>>> = Vec::new();
        {
            let mut g = self.inner.lock().unwrap();
            let stamp = g.next_stamp;
            g.next_stamp = g.next_stamp.wrapping_add(1).max(1);

            if let Some(old) = g.map.insert(key.clone(), CachedChunk { data, stamp }) {
                g.used_bytes = g.used_bytes.saturating_sub(old.data.len());
                evicted.push(old.data);
            }
            g.used_bytes = g.used_bytes.saturating_add(len);
            g.order.push_back((key, stamp));

            while g.used_bytes > self.max_bytes {
                if let Some((cand_key, cand_stamp)) = g.order.pop_front() {
                    let is_current = g
                        .map
                        .get(&cand_key)
                        .map(|e| e.stamp == cand_stamp)
                        .unwrap_or(false);
                    if is_current {
                        if let Some(removed) = g.map.remove(&cand_key) {
                            g.used_bytes = g.used_bytes.saturating_sub(removed.data.len());
                            evicted.push(removed.data);
                            self.evictions.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                } else {
                    break;
                }
            }
            Self::compact_queue_if_needed(&mut g);
            self.bytes_used.store(g.used_bytes, Ordering::Relaxed);
        }
        drop(evicted);
    }

    /// Return cached payload for `key`, or execute `loader` outside the cache mutex on miss.
    pub fn get_or_load<F, E>(&self, key: ChunkCacheKey, loader: F) -> Result<Arc<Vec<u8>>, E>
    where
        F: FnOnce() -> Result<Vec<u8>, E>,
    {
        if let Some(hit) = self.get(&key) {
            return Ok(hit);
        }
        let loaded = Arc::new(loader()?);
        self.insert(key, loaded.clone());
        Ok(loaded)
    }

    /// Drop all cached entries and reset `bytes_used` to `0`.
    pub fn clear(&self) {
        let drained: Vec<CachedChunk> = {
            let mut g = self.inner.lock().unwrap();
            g.order.clear();
            g.used_bytes = 0;
            self.bytes_used.store(0, Ordering::Relaxed);
            g.map.drain().map(|(_, v)| v).collect()
        };
        drop(drained);
    }

    /// Return a consistent snapshot of cache statistics.
    pub fn stats(&self) -> ChunkCacheStats {
        let g = self.inner.lock().unwrap();
        ChunkCacheStats {
            entries: g.map.len(),
            max_bytes: self.max_bytes,
            bytes_used: g.used_bytes,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }

    fn compact_queue_if_needed(g: &mut LruState) {
        if g.order.len() > g.map.len().saturating_mul(4).max(64) {
            let map = &g.map;
            g.order
                .retain(|(k, s)| map.get(k).map(|e| e.stamp == *s).unwrap_or(false));
        }
    }
}

/// Result of a single [`AssetHydrationBudget::evict_to_budget`] eviction pass.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AssetEvictionStats {
    pub evicted_files: u64,
    pub evicted_bytes: u64,
    pub evicted_paths: Vec<String>,
    pub remaining_bytes: u64,
}

/// Snapshot of [`AssetHydrationBudget`] disk utilization, pin state, and cumulative evictions.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AssetBudgetStats {
    pub max_bytes: u64,
    pub hydrated_bytes: u64,
    pub pinned_bytes: u64,
    pub entry_count: usize,
    pub pinned_count: usize,
    pub evicted_files: u64,
    pub evicted_bytes: u64,
}

struct HydratedAssetEntry {
    disk_path: PathBuf,
    bytes: u64,
    pinned: bool,
    stamp: u64,
}

struct AssetBudgetState {
    max_bytes: u64,
    entries: HashMap<String, HydratedAssetEntry>,
    /// Chronological access queue `(rel_path, stamp)`; stale entries are lazily skipped.
    order: VecDeque<(String, u64)>,
    next_stamp: u64,
    hydrated_bytes: u64,
    pinned_bytes: u64,
    pinned_count: usize,
    evicted_files: u64,
    evicted_bytes: u64,
}

/// Thread-safe, pin-aware LRU disk budget for lazily hydrated remote asset blobs/files.
///
/// Tracks hydrated files on disk, updates LRU order via [`Self::touch`], protects pinned
/// assets via [`Self::set_pinned`], and evicts the oldest unpinned files when over budget
/// via [`Self::evict_to_budget`].
pub struct AssetHydrationBudget {
    inner: Mutex<AssetBudgetState>,
}

impl std::fmt::Debug for AssetHydrationBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssetHydrationBudget")
            .field("stats", &self.stats())
            .finish()
    }
}

impl AssetHydrationBudget {
    /// Create a pin-aware hydration LRU budget capped at `max_bytes` on disk.
    pub fn new(max_bytes: u64) -> Self {
        Self {
            inner: Mutex::new(AssetBudgetState {
                max_bytes,
                entries: HashMap::new(),
                order: VecDeque::new(),
                next_stamp: 1,
                hydrated_bytes: 0,
                pinned_bytes: 0,
                pinned_count: 0,
                evicted_files: 0,
                evicted_bytes: 0,
            }),
        }
    }

    /// Return the configured maximum hydrated byte budget.
    pub fn max_bytes(&self) -> u64 {
        self.inner.lock().unwrap().max_bytes
    }

    /// Update the configured maximum hydrated byte budget.
    pub fn set_max_bytes(&self, max_bytes: u64) {
        self.inner.lock().unwrap().max_bytes = max_bytes;
    }

    /// Record (or update) a hydrated asset at `rel_path` backed on disk by `disk_path`.
    pub fn record_hydrated(&self, rel_path: &str, disk_path: PathBuf, bytes: u64, pinned: bool) {
        if rel_path.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let stamp = g.next_stamp;
        g.next_stamp = g.next_stamp.wrapping_add(1).max(1);

        if let Some(old) = g.entries.insert(
            rel_path.to_string(),
            HydratedAssetEntry {
                disk_path,
                bytes,
                pinned,
                stamp,
            },
        ) {
            g.hydrated_bytes = g.hydrated_bytes.saturating_sub(old.bytes);
            if old.pinned {
                g.pinned_bytes = g.pinned_bytes.saturating_sub(old.bytes);
                g.pinned_count = g.pinned_count.saturating_sub(1);
            }
        }
        g.hydrated_bytes = g.hydrated_bytes.saturating_add(bytes);
        if pinned {
            g.pinned_bytes = g.pinned_bytes.saturating_add(bytes);
            g.pinned_count = g.pinned_count.saturating_add(1);
        }
        g.order.push_back((rel_path.to_string(), stamp));
        Self::compact_queue_if_needed(&mut g);
    }

    /// Promote `rel_path` to most-recently-used in the eviction queue.
    pub fn touch(&self, rel_path: &str) {
        let mut g = self.inner.lock().unwrap();
        let stamp = g.next_stamp;
        if let Some(entry) = g.entries.get_mut(rel_path) {
            entry.stamp = stamp;
            g.next_stamp = g.next_stamp.wrapping_add(1).max(1);
            g.order.push_back((rel_path.to_string(), stamp));
            Self::compact_queue_if_needed(&mut g);
        }
    }

    /// Mark or unmark `rel_path` as pinned (pinned entries are never evicted).
    pub fn set_pinned(&self, rel_path: &str, pinned: bool) {
        let mut g = self.inner.lock().unwrap();
        let bytes = match g.entries.get_mut(rel_path) {
            Some(entry) if entry.pinned != pinned => {
                entry.pinned = pinned;
                entry.bytes
            }
            _ => return,
        };
        if pinned {
            g.pinned_bytes = g.pinned_bytes.saturating_add(bytes);
            g.pinned_count = g.pinned_count.saturating_add(1);
        } else {
            g.pinned_bytes = g.pinned_bytes.saturating_sub(bytes);
            g.pinned_count = g.pinned_count.saturating_sub(1);
        }
    }

    /// Return `true` if `rel_path` is currently tracked as hydrated.
    pub fn is_hydrated(&self, rel_path: &str) -> bool {
        self.inner.lock().unwrap().entries.contains_key(rel_path)
    }

    /// Return `true` if `rel_path` is currently tracked and pinned.
    pub fn is_pinned(&self, rel_path: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .entries
            .get(rel_path)
            .map(|e| e.pinned)
            .unwrap_or(false)
    }

    /// Stop tracking `rel_path` without deleting its disk file.
    pub fn remove(&self, rel_path: &str) -> bool {
        let mut g = self.inner.lock().unwrap();
        if let Some(removed) = g.entries.remove(rel_path) {
            g.hydrated_bytes = g.hydrated_bytes.saturating_sub(removed.bytes);
            if removed.pinned {
                g.pinned_bytes = g.pinned_bytes.saturating_sub(removed.bytes);
                g.pinned_count = g.pinned_count.saturating_sub(1);
            }
            Self::compact_queue_if_needed(&mut g);
            true
        } else {
            false
        }
    }

    /// Evict oldest **unpinned** hydrated entries until `hydrated_bytes <= max_bytes`.
    ///
    /// Removes each evicted entry's `disk_path` via `std::fs::remove_file`, ignoring
    /// `ErrorKind::NotFound`. Pinned entries are NEVER evicted.
    pub fn evict_to_budget(&self) -> AssetEvictionStats {
        let mut g = self.inner.lock().unwrap();
        let mut evicted_files = 0u64;
        let mut evicted_bytes = 0u64;
        let mut evicted_paths = Vec::new();
        let mut skipped: Vec<(String, u64)> = Vec::new();

        while g.hydrated_bytes > g.max_bytes {
            let Some((cand_key, cand_stamp)) = g.order.pop_front() else {
                break;
            };
            let Some(entry) = g.entries.get(&cand_key) else {
                continue;
            };
            if entry.stamp != cand_stamp {
                continue;
            }
            if entry.pinned {
                skipped.push((cand_key, cand_stamp));
                continue;
            }

            let disk_path = entry.disk_path.clone();
            match std::fs::remove_file(&disk_path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    skipped.push((cand_key, cand_stamp));
                    continue;
                }
            }

            if let Some(removed) = g.entries.remove(&cand_key) {
                g.hydrated_bytes = g.hydrated_bytes.saturating_sub(removed.bytes);
                g.evicted_files = g.evicted_files.saturating_add(1);
                g.evicted_bytes = g.evicted_bytes.saturating_add(removed.bytes);
                evicted_files = evicted_files.saturating_add(1);
                evicted_bytes = evicted_bytes.saturating_add(removed.bytes);
                evicted_paths.push(cand_key);
            }
        }

        for item in skipped.into_iter().rev() {
            g.order.push_front(item);
        }
        Self::compact_queue_if_needed(&mut g);

        AssetEvictionStats {
            evicted_files,
            evicted_bytes,
            evicted_paths,
            remaining_bytes: g.hydrated_bytes,
        }
    }

    /// Return a consistent snapshot of hydration budget statistics.
    pub fn stats(&self) -> AssetBudgetStats {
        let g = self.inner.lock().unwrap();
        AssetBudgetStats {
            max_bytes: g.max_bytes,
            hydrated_bytes: g.hydrated_bytes,
            pinned_bytes: g.pinned_bytes,
            entry_count: g.entries.len(),
            pinned_count: g.pinned_count,
            evicted_files: g.evicted_files,
            evicted_bytes: g.evicted_bytes,
        }
    }

    fn compact_queue_if_needed(g: &mut AssetBudgetState) {
        if g.order.len() > g.entries.len().saturating_mul(4).max(64) {
            let entries = &g.entries;
            g.order
                .retain(|(k, s)| entries.get(k).map(|e| e.stamp == *s).unwrap_or(false));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(n: u8) -> ObjectId {
        ObjectId([n; 32])
    }

    #[test]
    fn lru_evicts_cleanly_under_small_budget_and_skips_oversized_blobs() {
        let budget = 256 * 1024; // 256 KiB
        let cache = ChunkCache::new(budget);

        // Single blob > max_bytes / 2 (128 KiB) must be skipped cleanly.
        let oversized = Arc::new(vec![0xFFu8; 160 * 1024]);
        cache.insert(ChunkCacheKey::Blob(oid(99)), oversized);
        assert_eq!(cache.bytes_used(), 0);
        assert!(cache.get(&ChunkCacheKey::Blob(oid(99))).is_none());

        // Insert 3 blobs of 96 KiB each (total 288 KiB > 256 KiB budget):
        // blob 1 and 2 fit (192 KiB); touching blob 1 promotes it to MRU so inserting blob 3
        // evicts blob 2 rather than blob 1!
        let b1 = Arc::new(vec![1u8; 96 * 1024]);
        let b2 = Arc::new(vec![2u8; 96 * 1024]);
        let b3 = Arc::new(vec![3u8; 96 * 1024]);

        cache.insert(ChunkCacheKey::Blob(oid(1)), b1);
        cache.insert(ChunkCacheKey::Blob(oid(2)), b2);
        assert_eq!(cache.bytes_used(), 192 * 1024);

        // Touch blob 1 -> MRU is now [2 (oldest), 1 (newest)].
        let hit1 = cache.get(&ChunkCacheKey::Blob(oid(1))).unwrap();
        assert_eq!(hit1[0], 1);

        // Insert blob 3 -> exceeds 256 KiB -> evicts blob 2!
        cache.insert(ChunkCacheKey::Blob(oid(3)), b3);
        let st = cache.stats();
        assert!(st.bytes_used <= budget);
        assert_eq!(st.bytes_used, 192 * 1024);
        assert_eq!(st.evictions, 1);
        assert!(cache.get(&ChunkCacheKey::Blob(oid(1))).is_some());
        assert!(cache.get(&ChunkCacheKey::Blob(oid(3))).is_some());
        assert!(cache.get(&ChunkCacheKey::Blob(oid(2))).is_none());
    }

    #[test]
    fn asset_hydration_budget_evicts_oldest_unpinned_and_protects_pinned_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "layr-asset-budget-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let p_pinned = dir.join("pinned.bin");
        let p_old = dir.join("old.bin");
        let p_mid = dir.join("mid.bin");
        let p_new = dir.join("new.bin");
        let p_missing = dir.join("already-gone.bin");

        std::fs::write(&p_pinned, vec![1u8; 400]).unwrap();
        std::fs::write(&p_old, vec![2u8; 400]).unwrap();
        std::fs::write(&p_mid, vec![3u8; 400]).unwrap();
        std::fs::write(&p_new, vec![4u8; 400]).unwrap();

        // Budget = 1000 bytes; total hydrated = 1600 bytes (400 pinned + 1200 unpinned).
        let budget = AssetHydrationBudget::new(1000);
        budget.record_hydrated("assets/pinned.bin", p_pinned.clone(), 400, true);
        budget.record_hydrated("assets/old.bin", p_old.clone(), 400, false);
        budget.record_hydrated("assets/mid.bin", p_mid.clone(), 400, false);
        budget.record_hydrated("assets/new.bin", p_new.clone(), 400, false);

        // Touch `old.bin` so LRU order of unpinned becomes: mid (oldest), new, old (newest).
        budget.touch("assets/old.bin");

        let pre = budget.stats();
        assert_eq!(pre.max_bytes, 1000);
        assert_eq!(pre.hydrated_bytes, 1600);
        assert_eq!(pre.pinned_bytes, 400);
        assert_eq!(pre.entry_count, 4);
        assert_eq!(pre.pinned_count, 1);
        assert_eq!(pre.evicted_files, 0);
        assert_eq!(pre.evicted_bytes, 0);

        // Evicting to 1000 bytes must evict `mid.bin` (400B -> 1200B still > 1000) AND `new.bin`
        // (400B -> 800B <= 1000), while keeping `pinned.bin` (oldest overall, pinned!) and `old.bin`
        // (touched recently) intact on disk.
        let ev1 = budget.evict_to_budget();
        assert_eq!(ev1.evicted_files, 2);
        assert_eq!(ev1.evicted_bytes, 800);
        assert_eq!(
            ev1.evicted_paths,
            vec!["assets/mid.bin".to_string(), "assets/new.bin".to_string()]
        );
        assert_eq!(ev1.remaining_bytes, 800);

        assert!(p_pinned.exists(), "pinned asset MUST remain on disk");
        assert!(p_old.exists(), "recently touched asset MUST remain on disk");
        assert!(!p_mid.exists(), "oldest unpinned asset MUST be deleted");
        assert!(!p_new.exists(), "second-oldest unpinned asset MUST be deleted");

        let st1 = budget.stats();
        assert_eq!(st1.hydrated_bytes, 800);
        assert_eq!(st1.pinned_bytes, 400);
        assert_eq!(st1.entry_count, 2);
        assert_eq!(st1.pinned_count, 1);
        assert_eq!(st1.evicted_files, 2);
        assert_eq!(st1.evicted_bytes, 800);

        // Pin `old.bin` as well, lower budget below pinned_bytes -> eviction MUST NOT evict anything!
        budget.set_pinned("assets/old.bin", true);
        budget.set_max_bytes(200);
        let ev_pinned_only = budget.evict_to_budget();
        assert_eq!(ev_pinned_only.evicted_files, 0);
        assert_eq!(ev_pinned_only.evicted_bytes, 0);
        assert_eq!(ev_pinned_only.remaining_bytes, 800);
        assert!(p_pinned.exists());
        assert!(p_old.exists());

        // Unpin `pinned.bin` (which was skipped earlier!) + record a non-existent path ->
        // `pinned.bin` retains its true oldest LRU age and is now cleanly evicted, and missing
        // files ignore `NotFound`.
        budget.set_pinned("assets/pinned.bin", false);
        budget.record_hydrated("assets/missing.bin", p_missing, 300, false);
        let ev2 = budget.evict_to_budget();
        assert_eq!(ev2.evicted_files, 2);
        assert_eq!(ev2.evicted_bytes, 700);
        assert_eq!(
            ev2.evicted_paths,
            vec![
                "assets/pinned.bin".to_string(),
                "assets/missing.bin".to_string()
            ]
        );
        assert!(!p_pinned.exists(), "unpinned asset must now be evicted");
        assert!(p_old.exists(), "still-pinned asset must remain intact");

        let st2 = budget.stats();
        assert_eq!(st2.hydrated_bytes, 400);
        assert_eq!(st2.pinned_bytes, 400);
        assert_eq!(st2.entry_count, 1);
        assert_eq!(st2.pinned_count, 1);
        assert_eq!(st2.evicted_files, 4);
        assert_eq!(st2.evicted_bytes, 1500);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
