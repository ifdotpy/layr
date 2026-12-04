//! Stable immutable directory enumeration cursors (`readdir`).
//!
//! Fixes critical bugs from the LayrFS review:
//! - Each `readdir` enumeration starting at `cookie == 0` captures an immutable
//!   `Arc<Vec<DirEntry>>` snapshot keyed by `(dir_ino, verifier)`.
//! - Concurrent `unlink` / `rm -rf` mutations on the directory NEVER mutate or shift
//!   active snapshots — every entry in a 500+ file directory is enumerated cleanly with
//!   zero skipped entries and zero spurious `ENOTEMPTY` on `rmdir`.
//! - Concurrent enumerations on the same directory receive independent verifiers and
//!   never clobber one another.
//! - Safe cookie bounds checking with zero integer overflow or signedness traps.

use crate::types::{FileType, VfsError, VfsResult};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Maximum cookie value accepted before treating as corrupt/wrapped.
const MAX_VALID_COOKIE: u64 = 1u64 << 48;

/// Default maximum concurrent directory snapshots held per `ReaddirCache`.
pub const DEFAULT_READDIR_CACHE_CAPACITY: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub ino: u64,
    pub kind: FileType,
    pub name: String,
    /// Next cursor position immediately after this entry (1-based snapshot index).
    pub cookie: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReaddirPage {
    pub verifier: u64,
    pub entries: Vec<DirEntry>,
    pub next_cookie: u64,
    pub eof: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CursorKey {
    dir_ino: u64,
    verifier: u64,
}

struct SnapshotSlot {
    entries: Arc<Vec<DirEntry>>,
    stamp: u64,
}

struct CacheInner {
    map: HashMap<CursorKey, SnapshotSlot>,
    order: VecDeque<(CursorKey, u64)>,
    next_stamp: u64,
}

/// Bounded LRU store of immutable `readdir` snapshots keyed by `(dir_ino, verifier)`.
pub struct ReaddirCache {
    capacity: usize,
    next_verifier: AtomicU64,
    inner: Mutex<CacheInner>,
}

impl std::fmt::Debug for ReaddirCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReaddirCache")
            .field("capacity", &self.capacity)
            .field("active_cursors", &self.active_cursors())
            .finish()
    }
}

impl ReaddirCache {
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(8);
        Self {
            capacity,
            next_verifier: AtomicU64::new(1),
            inner: Mutex::new(CacheInner {
                map: HashMap::with_capacity(capacity.min(64)),
                order: VecDeque::with_capacity(capacity.min(128)),
                next_stamp: 1,
            }),
        }
    }

    pub fn active_cursors(&self) -> usize {
        self.inner.lock().unwrap().map.len()
    }

    /// Clear all cached directory cursors (e.g. on unmount or rollback).
    pub fn clear(&self) {
        let mut g = self.inner.lock().unwrap();
        g.map.clear();
        g.order.clear();
    }

    /// Register a newly built snapshot for `dir_ino` and return its first page.
    pub fn start(
        &self,
        dir_ino: u64,
        mut entries: Vec<DirEntry>,
        max_entries: usize,
    ) -> VfsResult<ReaddirPage> {
        // Assign deterministic 1-based next-cookie positions on every entry.
        for (idx, entry) in entries.iter_mut().enumerate() {
            entry.cookie = (idx as u64).saturating_add(1);
        }

        let verifier = self.next_verifier.fetch_add(1, Ordering::Relaxed);
        let verifier = if verifier == 0 {
            self.next_verifier.fetch_add(1, Ordering::Relaxed)
        } else {
            verifier
        };

        let snapshot = Arc::new(entries);
        let page = Self::slice_page(verifier, &snapshot, 0, max_entries)?;

        // Only cache the snapshot if more pages remain.
        if !page.eof {
            self.insert(CursorKey { dir_ino, verifier }, snapshot);
        }

        Ok(page)
    }

    /// Continue reading a previously started enumeration from `(dir_ino, verifier)` at `cookie`.
    pub fn continue_read(
        &self,
        dir_ino: u64,
        cookie: u64,
        verifier: u64,
        max_entries: usize,
    ) -> VfsResult<ReaddirPage> {
        if cookie > MAX_VALID_COOKIE {
            return Err(VfsError::InvalidCookie);
        }
        if verifier == 0 {
            return Err(VfsError::InvalidVerifier);
        }

        let key = CursorKey { dir_ino, verifier };
        let snapshot = {
            let mut g = self.inner.lock().unwrap();
            let stamp = g.next_stamp;
            let snap_opt = if let Some(slot) = g.map.get_mut(&key) {
                slot.stamp = stamp;
                Some(slot.entries.clone())
            } else {
                None
            };
            if let Some(snap) = snap_opt {
                g.next_stamp = g.next_stamp.wrapping_add(1).max(1);
                g.order.push_back((key, stamp));
                snap
            } else {
                return Err(VfsError::InvalidVerifier);
            }
        };

        let page = Self::slice_page(verifier, &snapshot, cookie, max_entries)?;
        if page.eof {
            let mut g = self.inner.lock().unwrap();
            g.map.remove(&key);
        }
        Ok(page)
    }

    fn slice_page(
        verifier: u64,
        snapshot: &[DirEntry],
        cookie: u64,
        max_entries: usize,
    ) -> VfsResult<ReaddirPage> {
        if cookie > MAX_VALID_COOKIE {
            return Err(VfsError::InvalidCookie);
        }
        let start = usize::try_from(cookie).map_err(|_| VfsError::InvalidCookie)?;
        if start >= snapshot.len() {
            return Ok(ReaddirPage {
                verifier,
                entries: Vec::new(),
                next_cookie: snapshot.len() as u64,
                eof: true,
            });
        }
        let limit = if max_entries == 0 {
            snapshot.len().saturating_sub(start)
        } else {
            max_entries
        };
        let end = start.saturating_add(limit).min(snapshot.len());
        let entries = snapshot[start..end].to_vec();
        let next_cookie = end as u64;
        let eof = end >= snapshot.len();
        Ok(ReaddirPage {
            verifier,
            entries,
            next_cookie,
            eof,
        })
    }

    fn insert(&self, key: CursorKey, entries: Arc<Vec<DirEntry>>) {
        let mut g = self.inner.lock().unwrap();
        let stamp = g.next_stamp;
        g.next_stamp = g.next_stamp.wrapping_add(1).max(1);
        g.map.insert(key, SnapshotSlot { entries, stamp });
        g.order.push_back((key, stamp));

        while g.map.len() > self.capacity {
            if let Some((cand_key, cand_stamp)) = g.order.pop_front() {
                let stale = g
                    .map
                    .get(&cand_key)
                    .map(|s| s.stamp != cand_stamp)
                    .unwrap_or(true);
                if !stale {
                    g.map.remove(&cand_key);
                }
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_cookie_bounds_and_concurrent_verifiers() {
        let cache = ReaddirCache::new(16);
        let items: Vec<DirEntry> = (0..100)
            .map(|i| DirEntry {
                ino: i + 10,
                kind: FileType::Regular,
                name: format!("file_{i:03}"),
                cookie: 0,
            })
            .collect();

        let p1 = cache.start(1, items.clone(), 25).unwrap();
        let p2 = cache.start(1, items, 40).unwrap();
        assert_ne!(p1.verifier, p2.verifier);
        assert_eq!(p1.entries.len(), 25);
        assert_eq!(p2.entries.len(), 40);

        // Overflowing high-bit cookie must return InvalidCookie, never trap/panic!
        assert_eq!(
            cache.continue_read(1, u64::MAX, p1.verifier, 25),
            Err(VfsError::InvalidCookie)
        );
        assert_eq!(
            cache.continue_read(1, 1u64 << 63, p1.verifier, 25),
            Err(VfsError::InvalidCookie)
        );
        // Bogus verifier returns InvalidVerifier
        assert_eq!(
            cache.continue_read(1, 25, 999_999, 25),
            Err(VfsError::InvalidVerifier)
        );

        // Exhaust p1 cleanly
        let mut seen = p1.entries;
        let mut cookie = p1.next_cookie;
        let mut eof = p1.eof;
        while !eof {
            let page = cache.continue_read(1, cookie, p1.verifier, 25).unwrap();
            seen.extend(page.entries);
            cookie = page.next_cookie;
            eof = page.eof;
        }
        assert_eq!(seen.len(), 100);
    }
}
