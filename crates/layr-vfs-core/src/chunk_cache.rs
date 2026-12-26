//! Bounded process-wide in-memory LRU chunk/blob cache for lower-layer reads.
//!
//! Avoids re-running zstd/zlib decompression, chunk manifest reassembly, or
//! ChaCha20-Poly1305 AEAD decryption on repeated reads of immutable lower-layer
//! Git, Layr, and encrypted blobs.
//!
//! Never holds its mutex across disk I/O, decompression, decryption, or buffer drops.

use layr_objects::{GitOid, LayerKey, ObjectId};
use std::borrow::Borrow;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Generic stamped LRU map (`HashMap` + lazy chronological `VecDeque`).
///
/// Evicted and drained values are returned to the caller so heavy drops (`Arc<Vec<u8>>`,
/// `Arc<File>`) can execute outside any mutex.
pub struct StampedLru<K, V> {
    map: HashMap<K, (V, u64)>,
    order: VecDeque<(K, u64)>,
    next_stamp: u64,
}

impl<K: Eq + Hash + Clone, V> Default for StampedLru<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq + Hash + Clone, V> StampedLru<K, V> {
    pub fn new() -> Self {
        Self { map: HashMap::new(), order: VecDeque::new(), next_stamp: 1 }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            map: HashMap::with_capacity(cap),
            order: VecDeque::with_capacity(cap.saturating_mul(2)),
            next_stamp: 1,
        }
    }

    pub fn len(&self) -> usize { self.map.len() }

    pub fn contains_key<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.map.contains_key(key)
    }

    pub fn get<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        self.map.get(key).map(|(v, _)| v)
    }

    pub fn get_mut<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        self.map.get_mut(key).map(|(v, _)| v)
    }

    fn alloc_stamp(&mut self) -> u64 {
        let s = self.next_stamp;
        self.next_stamp = self.next_stamp.wrapping_add(1).max(1);
        s
    }

    /// Promote `key` to MRU and return a shared reference to its value if present.
    pub fn touch<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let owned = self.map.get_key_value(key)?.0.clone();
        let stamp = self.alloc_stamp();
        self.order.push_back((owned, stamp));
        if let Some((_, s)) = self.map.get_mut(key) {
            *s = stamp;
        }
        self.compact_if_needed();
        self.map.get(key).map(|(v, _)| v)
    }

    /// Insert or replace `key` as MRU, returning the displaced value if any.
    pub fn insert(&mut self, key: K, val: V) -> Option<V> {
        let stamp = self.alloc_stamp();
        let old = self.map.insert(key.clone(), (val, stamp)).map(|(v, _)| v);
        self.order.push_back((key, stamp));
        self.compact_if_needed();
        old
    }

    pub fn remove<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        let removed = self.map.remove(key).map(|(v, _)| v);
        if removed.is_some() {
            self.compact_if_needed();
        }
        removed
    }

    /// Remove every entry whose key matches `pred`, returning the removed values.
    pub fn remove_where(&mut self, mut pred: impl FnMut(&K) -> bool) -> Vec<V> {
        let keys: Vec<K> = self.map.keys().filter(|k| pred(k)).cloned().collect();
        let removed = keys.iter().filter_map(|k| self.map.remove(k).map(|(v, _)| v)).collect();
        self.compact_if_needed();
        removed
    }

    /// Pop the oldest still-live `(key, stamp)` entry from the queue without removing it from `map`.
    pub fn pop_oldest_live(&mut self) -> Option<(K, u64)> {
        while let Some((k, s)) = self.order.pop_front() {
            if self.map.get(&k).is_some_and(|(_, cur)| *cur == s) {
                return Some((k, s));
            }
        }
        None
    }

    /// Re-insert skipped `(key, stamp)` entries at the front preserving their original LRU order.
    pub fn requeue_front(&mut self, skipped: Vec<(K, u64)>) {
        for item in skipped.into_iter().rev() {
            self.order.push_front(item);
        }
        self.compact_if_needed();
    }

    /// Remove and return the least-recently-used live `(key, value)`.
    pub fn pop_lru(&mut self) -> Option<(K, V)> {
        let (k, _) = self.pop_oldest_live()?;
        self.map.remove(&k).map(|(v, _)| (k, v))
    }

    /// Evict LRU entries until `self.len() <= max_len`, returning all evicted values.
    pub fn evict_to_len(&mut self, max_len: usize) -> Vec<V> {
        let mut evicted = Vec::new();
        while self.map.len() > max_len {
            let Some((_, v)) = self.pop_lru() else { break };
            evicted.push(v);
        }
        self.compact_if_needed();
        evicted
    }

    pub fn drain_values(&mut self) -> Vec<V> {
        self.order.clear();
        self.map.drain().map(|(_, (v, _))| v).collect()
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.map.clear();
    }

    pub fn compact_if_needed(&mut self) {
        if self.order.len() > self.map.len().saturating_mul(4).max(64) {
            let map = &self.map;
            self.order
                .retain(|(k, s)| map.get(k).is_some_and(|(_, cur)| *cur == *s));
        }
    }
}

/// Default memory budget for [`ChunkCache`] (128 MiB).
pub const DEFAULT_CHUNK_CACHE_BYTES: usize = 128 * 1024 * 1024;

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

struct LruState {
    lru: StampedLru<ChunkCacheKey, Arc<Vec<u8>>>,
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
        f.debug_struct("ChunkCache").field("stats", &self.stats()).finish()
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
            inner: Mutex::new(LruState { lru: StampedLru::new(), used_bytes: 0 }),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            bytes_used: AtomicUsize::new(0),
        }
    }

    #[inline]
    pub fn max_bytes(&self) -> usize { self.max_bytes }
    #[inline]
    pub fn is_enabled(&self) -> bool { self.max_bytes > 0 }
    #[inline]
    pub fn hits(&self) -> u64 { self.hits.load(Ordering::Relaxed) }
    #[inline]
    pub fn misses(&self) -> u64 { self.misses.load(Ordering::Relaxed) }
    #[inline]
    pub fn evictions(&self) -> u64 { self.evictions.load(Ordering::Relaxed) }
    #[inline]
    pub fn bytes_used(&self) -> usize { self.bytes_used.load(Ordering::Relaxed) }

    /// Look up `key` in the cache, promoting it to MRU on hit.
    pub fn contains_key(&self, key: &ChunkCacheKey) -> bool {
        self.inner.lock().unwrap().lru.contains_key(key)
    }

    pub fn get(&self, key: &ChunkCacheKey) -> Option<Arc<Vec<u8>>> {
        if self.max_bytes == 0 {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let hit = self.inner.lock().unwrap().lru.touch(key).cloned();
        if hit.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        hit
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
            if let Some(old) = g.lru.insert(key, data) {
                g.used_bytes = g.used_bytes.saturating_sub(old.len());
                evicted.push(old);
            }
            g.used_bytes = g.used_bytes.saturating_add(len);
            while g.used_bytes > self.max_bytes {
                let Some((_, removed)) = g.lru.pop_lru() else { break };
                g.used_bytes = g.used_bytes.saturating_sub(removed.len());
                evicted.push(removed);
                self.evictions.fetch_add(1, Ordering::Relaxed);
            }
            g.lru.compact_if_needed();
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
        let drained = {
            let mut g = self.inner.lock().unwrap();
            g.used_bytes = 0;
            self.bytes_used.store(0, Ordering::Relaxed);
            g.lru.drain_values()
        };
        drop(drained);
    }

    /// Return a consistent snapshot of cache statistics.
    pub fn stats(&self) -> ChunkCacheStats {
        let g = self.inner.lock().unwrap();
        ChunkCacheStats {
            entries: g.lru.len(),
            max_bytes: self.max_bytes,
            bytes_used: g.used_bytes,
            hits: self.hits(),
            misses: self.misses(),
            evictions: self.evictions(),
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
}

struct AssetBudgetState {
    max_bytes: u64,
    lru: StampedLru<String, HydratedAssetEntry>,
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
        f.debug_struct("AssetHydrationBudget").field("stats", &self.stats()).finish()
    }
}

impl AssetHydrationBudget {
    /// Create a pin-aware hydration LRU budget capped at `max_bytes` on disk.
    pub fn new(max_bytes: u64) -> Self {
        Self {
            inner: Mutex::new(AssetBudgetState {
                max_bytes,
                lru: StampedLru::new(),
                hydrated_bytes: 0,
                pinned_bytes: 0,
                pinned_count: 0,
                evicted_files: 0,
                evicted_bytes: 0,
            }),
        }
    }

    pub fn max_bytes(&self) -> u64 { self.inner.lock().unwrap().max_bytes }
    pub fn set_max_bytes(&self, max_bytes: u64) { self.inner.lock().unwrap().max_bytes = max_bytes; }

    /// Record (or update) a hydrated asset at `rel_path` backed on disk by `disk_path`.
    pub fn record_hydrated(&self, rel_path: &str, disk_path: PathBuf, bytes: u64, pinned: bool) {
        if rel_path.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        if let Some(old) = g.lru.insert(rel_path.to_string(), HydratedAssetEntry { disk_path, bytes, pinned }) {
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
    }

    /// Promote `rel_path` to most-recently-used in the eviction queue.
    pub fn touch(&self, rel_path: &str) {
        self.inner.lock().unwrap().lru.touch(rel_path);
    }

    /// Mark or unmark `rel_path` as pinned (pinned entries are never evicted).
    pub fn set_pinned(&self, rel_path: &str, pinned: bool) {
        let mut g = self.inner.lock().unwrap();
        let bytes = match g.lru.get_mut(rel_path) {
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

    /// Stop tracking `rel_path` without deleting its disk file.
    pub fn remove(&self, rel_path: &str) -> bool {
        let mut g = self.inner.lock().unwrap();
        let Some(removed) = g.lru.remove(rel_path) else { return false };
        g.hydrated_bytes = g.hydrated_bytes.saturating_sub(removed.bytes);
        if removed.pinned {
            g.pinned_bytes = g.pinned_bytes.saturating_sub(removed.bytes);
            g.pinned_count = g.pinned_count.saturating_sub(1);
        }
        true
    }

    /// Evict oldest **unpinned** hydrated entries until `hydrated_bytes <= max_bytes`.
    ///
    /// Removes each evicted entry's `disk_path` via `std::fs::remove_file`, ignoring
    /// `ErrorKind::NotFound`. Pinned entries are NEVER evicted.
    pub fn evict_to_budget(&self) -> AssetEvictionStats {
        let mut g = self.inner.lock().unwrap();
        let (mut evicted_files, mut evicted_bytes) = (0u64, 0u64);
        let mut evicted_paths = Vec::new();
        let mut skipped = Vec::new();

        while g.hydrated_bytes > g.max_bytes {
            let Some((cand_key, cand_stamp)) = g.lru.pop_oldest_live() else { break };
            let Some(entry) = g.lru.get(&cand_key) else { continue };
            if entry.pinned {
                skipped.push((cand_key, cand_stamp));
                continue;
            }
            match std::fs::remove_file(&entry.disk_path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    skipped.push((cand_key, cand_stamp));
                    continue;
                }
            }
            if let Some(removed) = g.lru.remove(&cand_key) {
                g.hydrated_bytes = g.hydrated_bytes.saturating_sub(removed.bytes);
                g.evicted_files = g.evicted_files.saturating_add(1);
                g.evicted_bytes = g.evicted_bytes.saturating_add(removed.bytes);
                evicted_files = evicted_files.saturating_add(1);
                evicted_bytes = evicted_bytes.saturating_add(removed.bytes);
                evicted_paths.push(cand_key);
            }
        }

        g.lru.requeue_front(skipped);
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
            entry_count: g.lru.len(),
            pinned_count: g.pinned_count,
            evicted_files: g.evicted_files,
            evicted_bytes: g.evicted_bytes,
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
