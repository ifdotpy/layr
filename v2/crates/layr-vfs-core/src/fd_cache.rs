//! Bounded LRU file-descriptor cache for upper-layer read and write FDs.
//!
//! Fixes critical bugs from the LayrFS review:
//! - Hard capacity bound with deterministic `close` on eviction (no `EMFILE` leaks).
//! - Explicit `drop_read_fd(ino)` / `drop_all_for_ino(ino)` invoked on copy-up,
//!   hardlink mutation, rename-over, unlink, truncate, and epoch rollback so readers
//!   never read stale bytes from an old FD.
//! - Separate read (`O_RDONLY`) and read-write (`O_RDWR`) slots — never opens `O_WRONLY`
//!   and falsely marks it readable (`EBADF`).
//! - Guaranteed full cleanup on `clear()` and `Drop` (zero leaks across unmount cycles).
//! - Lock-free `pread`/`pwrite` execution: the cache mutex is held ONLY for O(1) map/LRU
//!   bookkeeping, NEVER during disk I/O.

use crate::types::{VfsError, VfsResult};
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Default maximum open FDs cached per `LineVfs`.
pub const DEFAULT_FD_CACHE_CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FdMode {
    Read,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct FdKey {
    ino: u64,
    mode: FdMode,
}

struct CachedEntry {
    file: Arc<File>,
    stamp: u64,
}

struct LruState {
    map: HashMap<FdKey, CachedEntry>,
    /// Chronological access queue `(FdKey, stamp)`; stale entries are lazily skipped on eviction.
    order: VecDeque<(FdKey, u64)>,
    next_stamp: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FdCacheStats {
    pub active_fds: usize,
    pub capacity: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

/// Bounded thread-safe LRU cache of open OS file descriptors.
pub struct FdCache {
    capacity: usize,
    inner: Mutex<LruState>,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
}

impl std::fmt::Debug for FdCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FdCache")
            .field("capacity", &self.capacity)
            .field("stats", &self.stats())
            .finish()
    }
}

impl FdCache {
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(2);
        Self {
            capacity,
            inner: Mutex::new(LruState {
                map: HashMap::with_capacity(capacity),
                order: VecDeque::with_capacity(capacity * 2),
                next_stamp: 1,
            }),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    /// Obtain a cached read-only FD (or open `path` with `O_RDONLY` on miss).
    /// Also accepts a cached `ReadWrite` FD if present so reads after writes don't need a second FD.
    pub fn get_or_open_read(&self, ino: u64, path: &Path) -> VfsResult<Arc<File>> {
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(f) = Self::touch_locked(&mut g, FdKey { ino, mode: FdMode::Read }) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(f);
            }
            if let Some(f) = Self::touch_locked(&mut g, FdKey { ino, mode: FdMode::ReadWrite }) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(f);
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        // Open outside lock!
        let file = OpenOptions::new().read(true).open(path)?;
        let arc = Arc::new(file);
        self.insert(FdKey { ino, mode: FdMode::Read }, arc.clone());
        Ok(arc)
    }

    /// Obtain a cached read-write FD (`O_RDWR`, never `O_WRONLY`), opening `path` on miss.
    pub fn get_or_open_write(&self, ino: u64, path: &Path) -> VfsResult<Arc<File>> {
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(f) = Self::touch_locked(&mut g, FdKey { ino, mode: FdMode::ReadWrite }) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(f);
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        // Ensure owner read+write permissions on upper host file if needed (logical mode lives in VFS).
        let file = OpenOptions::new().read(true).write(true).open(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                VfsError::PermissionDenied
            } else {
                VfsError::from(e)
            }
        })?;
        let arc = Arc::new(file);
        self.insert(FdKey { ino, mode: FdMode::ReadWrite }, arc.clone());
        Ok(arc)
    }

    fn touch_locked(g: &mut LruState, key: FdKey) -> Option<Arc<File>> {
        let stamp = g.next_stamp;
        if let Some(entry) = g.map.get_mut(&key) {
            g.next_stamp = g.next_stamp.wrapping_add(1).max(1);
            entry.stamp = stamp;
            let file = entry.file.clone();
            g.order.push_back((key, stamp));
            Self::compact_queue_if_needed(g);
            return Some(file);
        }
        None
    }

    fn insert(&self, key: FdKey, file: Arc<File>) {
        // Evicted files are collected and dropped OUTSIDE the mutex so `close(2)` never holds the lock.
        let mut evicted_files: Vec<Arc<File>> = Vec::new();
        {
            let mut g = self.inner.lock().unwrap();
            let stamp = g.next_stamp;
            g.next_stamp = g.next_stamp.wrapping_add(1).max(1);

            if let Some(old) = g.map.insert(key, CachedEntry { file, stamp }) {
                evicted_files.push(old.file);
            }
            g.order.push_back((key, stamp));

            while g.map.len() > self.capacity {
                if let Some((cand_key, cand_stamp)) = g.order.pop_front() {
                    let should_remove = g
                        .map
                        .get(&cand_key)
                        .map(|e| e.stamp == cand_stamp)
                        .unwrap_or(false);
                    if should_remove {
                        if let Some(removed) = g.map.remove(&cand_key) {
                            evicted_files.push(removed.file);
                            self.evictions.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                } else {
                    break;
                }
            }
            Self::compact_queue_if_needed(&mut g);
        }
        drop(evicted_files);
    }

    fn compact_queue_if_needed(g: &mut LruState) {
        if g.order.len() > g.map.len().saturating_mul(4).max(64) {
            let map = &g.map;
            g.order
                .retain(|(k, s)| map.get(k).map(|e| e.stamp == *s).unwrap_or(false));
        }
    }

    /// Drop any cached read-only FD for `ino` (mandatory on copy-up / hardlink mutation).
    pub fn drop_read_fd(&self, ino: u64) {
        let removed = {
            let mut g = self.inner.lock().unwrap();
            g.map.remove(&FdKey { ino, mode: FdMode::Read })
        };
        drop(removed);
    }

    /// Drop BOTH read and write cached FDs for `ino` (on copy-up, unlink/reclaim, epoch CoW, truncate).
    pub fn drop_all_for_ino(&self, ino: u64) {
        let (r, w) = {
            let mut g = self.inner.lock().unwrap();
            let r = g.map.remove(&FdKey { ino, mode: FdMode::Read });
            let w = g.map.remove(&FdKey { ino, mode: FdMode::ReadWrite });
            (r, w)
        };
        drop(r);
        drop(w);
    }

    /// Close and release ALL cached FDs (called on unmount, rollback, or `switch_base`).
    pub fn clear(&self) {
        let drained: Vec<CachedEntry> = {
            let mut g = self.inner.lock().unwrap();
            g.order.clear();
            g.map.drain().map(|(_, v)| v).collect()
        };
        drop(drained);
    }

    pub fn stats(&self) -> FdCacheStats {
        let active = self.inner.lock().unwrap().map.len();
        FdCacheStats {
            active_fds: active,
            capacity: self.capacity,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }
}

impl Drop for FdCache {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Positional read (`pread`) on a cached `File` without mutating file cursor.
#[cfg(unix)]
pub fn pread_exact_or_eof(file: &File, offset: u64, size: usize) -> VfsResult<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; size];
    let mut total = 0usize;
    while total < size {
        let n = file.read_at(&mut buf[total..], offset.saturating_add(total as u64))?;
        if n == 0 {
            break;
        }
        total += n;
    }
    buf.truncate(total);
    Ok(buf)
}

/// Positional write (`pwrite`) on a cached `File` without mutating file cursor.
#[cfg(unix)]
pub fn pwrite_all(file: &File, offset: u64, data: &[u8]) -> VfsResult<usize> {
    use std::os::unix::fs::FileExt;
    let mut written = 0usize;
    while written < data.len() {
        let n = file.write_at(&data[written..], offset.saturating_add(written as u64))?;
        if n == 0 {
            return Err(VfsError::Io("short write".into()));
        }
        written += n;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn lru_evicts_and_drops_fds_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "layr-fdcache-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = FdCache::new(3);

        for i in 1u64..=8 {
            let p = dir.join(format!("f{i}"));
            let mut f = File::create(&p).unwrap();
            writeln!(f, "hello-{i}").unwrap();
            let fd = cache.get_or_open_read(i, &p).unwrap();
            let data = pread_exact_or_eof(&fd, 0, 64).unwrap();
            assert_eq!(String::from_utf8(data).unwrap().trim(), format!("hello-{i}"));
        }

        let stats = cache.stats();
        assert!(stats.active_fds <= 3);
        assert!(stats.evictions >= 5);

        // Drop specific inode
        cache.drop_read_fd(8);
        cache.drop_all_for_ino(7);
        cache.clear();
        assert_eq!(cache.stats().active_fds, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
