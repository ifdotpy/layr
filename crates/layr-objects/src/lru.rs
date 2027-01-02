//! Generic stamped LRU map shared by VFS caches (`layr-vfs-core`, `layr-vfs-fuse`) and node
//! block caches (`layr-node`).

use std::{
    borrow::Borrow,
    collections::{HashMap, VecDeque},
    hash::Hash,
};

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
        Self { map: HashMap::with_capacity(cap), order: VecDeque::with_capacity(cap.saturating_mul(2)), next_stamp: 1 }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
    pub fn contains_key<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.map.contains_key(key)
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
        let keys: Vec<_> = self.map.keys().filter(|k| pred(k)).cloned().collect();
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

    fn evict_excess(&mut self, excess: usize, mut weight: impl FnMut(&V) -> usize) -> (usize, Vec<V>) {
        let (mut removed, mut evicted) = (0usize, vec![]);
        while removed < excess {
            let Some((_, v)) = self.pop_lru() else { break };
            removed = removed.saturating_add(weight(&v));
            evicted.push(v);
        }
        self.compact_if_needed();
        (removed, evicted)
    }

    /// Evict LRU entries until `self.len() <= max_len`, returning all evicted values.
    pub fn evict_to_len(&mut self, max_len: usize) -> Vec<V> {
        self.evict_excess(self.map.len().saturating_sub(max_len), |_| 1).1
    }

    /// Evict LRU entries until `*used <= cap`, returning all evicted values.
    pub fn evict_bytes(&mut self, used: &mut usize, cap: usize, item_len: impl Fn(&V) -> usize) -> Vec<V> {
        let (removed, evicted) = self.evict_excess(used.saturating_sub(cap), item_len);
        *used = used.saturating_sub(removed);
        evicted
    }

    pub fn drain_values(&mut self) -> Vec<V> {
        self.order.clear();
        self.map.drain().map(|(_, (v, _))| v).collect()
    }

    pub fn compact_if_needed(&mut self) {
        if self.order.len() > self.map.len().saturating_mul(4).max(64) {
            let map = &self.map;
            self.order.retain(|(k, s)| map.get(k).is_some_and(|(_, cur)| *cur == *s));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::StampedLru;

    #[test]
    fn order_queue_stays_bounded_under_repeated_hits() {
        let mut lru = StampedLru::with_capacity(8);
        lru.insert(1u64, 42u64);
        for _ in 0..500_000u32 {
            assert_eq!(lru.touch(&1), Some(&42));
        }
        assert!(lru.order.len() < 1024, "expected bounded order queue, got {}", lru.order.len());
    }
}
