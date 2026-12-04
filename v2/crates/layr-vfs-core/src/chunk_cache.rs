//! Bounded process-wide in-memory LRU chunk/blob cache for lower-layer reads.
//!
//! Avoids re-running zstd/zlib decompression, chunk manifest reassembly, or
//! ChaCha20-Poly1305 AEAD decryption on repeated reads of immutable lower-layer
//! Git, Layr, and encrypted blobs.
//!
//! Never holds its mutex across disk I/O, decompression, decryption, or buffer drops.

use layr_objects::{GitOid, LayerKey, ObjectId};
use std::collections::{HashMap, VecDeque};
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
