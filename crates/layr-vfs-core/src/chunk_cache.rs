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

impl<K: Eq + Hash + Clone, V> StampedLru<K, V> {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            map: HashMap::with_capacity(cap),
            order: VecDeque::with_capacity(cap.saturating_mul(2)),
            next_stamp: 1,
        }
    }

    pub fn len(&self) -> usize { self.map.len() }
    pub fn is_empty(&self) -> bool { self.map.is_empty() }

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

    /// Remove and return the least-recently-used live `(key, value)`, skipping stale queue entries.
    pub fn pop_lru(&mut self) -> Option<(K, V)> {
        while let Some((k, stamp)) = self.order.pop_front() {
            if self.map.get(&k).is_some_and(|(_, cur)| *cur == stamp) {
                return self.map.remove(&k).map(|(v, _)| (k, v));
            }
        }
        None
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
            inner: Mutex::new(LruState { lru: StampedLru::with_capacity(0), used_bytes: 0 }),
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

    /// Whether `key` is cached, without counting a hit or promoting it.
    pub fn contains_key(&self, key: &ChunkCacheKey) -> bool {
        self.inner.lock().unwrap().lru.map.contains_key(key)
    }

    /// Look up `key` in the cache, promoting it to MRU on hit.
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
}
