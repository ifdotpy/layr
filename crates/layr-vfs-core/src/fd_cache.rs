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

use crate::chunk_cache::StampedLru;
use crate::types::{VfsError, VfsResult};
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
    inner: Mutex<StampedLru<FdKey, Arc<File>>>,
    inval_gen: AtomicU64,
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
            inner: Mutex::new(StampedLru::with_capacity(capacity)),
            inval_gen: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    /// Snapshot the invalidation generation before reading an inode's backing path.
    pub fn inval_gen(&self) -> u64 {
        self.inval_gen.load(Ordering::Acquire)
    }

    /// Obtain a cached read-only FD (or open `path` with `O_RDONLY` on miss), inserting into the
    /// cache only if no invalidation raced since `expected_gen` was captured.
    pub fn get_or_open_read_checked(&self, ino: u64, path: &Path, expected_gen: u64) -> VfsResult<Arc<File>> {
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(f) = g
                .touch(&FdKey { ino, mode: FdMode::Read })
                .cloned()
                .or_else(|| g.touch(&FdKey { ino, mode: FdMode::ReadWrite }).cloned())
            {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(f);
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        let arc = Arc::new(OpenOptions::new().read(true).open(path)?);
        self.insert_checked(FdKey { ino, mode: FdMode::Read }, arc.clone(), Some(expected_gen));
        Ok(arc)
    }

    /// Obtain a cached read-only FD (or open `path` with `O_RDONLY` on miss).
    /// Also accepts a cached `ReadWrite` FD if present so reads after writes don't need a second FD.
    pub fn get_or_open_read(&self, ino: u64, path: &Path) -> VfsResult<Arc<File>> {
        self.get_or_open_read_checked(ino, path, self.inval_gen())
    }

    /// Pre-seed a newly created upper file descriptor (`O_RDWR`) so the immediate follow-up `write()`
    /// skips a redundant `open(2)` syscall on the backing filesystem.
    pub fn seed_write_fd(&self, ino: u64, file: Arc<File>) {
        self.insert_checked(FdKey { ino, mode: FdMode::ReadWrite }, file, None);
    }

    /// Obtain a cached read-write FD (`O_RDWR`, never `O_WRONLY`), opening `path` on miss.
    pub fn get_or_open_write(&self, ino: u64, path: &Path) -> VfsResult<Arc<File>> {
        if let Some(f) = self.inner.lock().unwrap().touch(&FdKey { ino, mode: FdMode::ReadWrite }).cloned() {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(f);
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        let file = OpenOptions::new().read(true).write(true).open(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                VfsError::PermissionDenied
            } else {
                VfsError::from(e)
            }
        })?;
        let arc = Arc::new(file);
        self.insert_checked(FdKey { ino, mode: FdMode::ReadWrite }, arc.clone(), None);
        Ok(arc)
    }

    fn insert_checked(&self, key: FdKey, file: Arc<File>, expected_gen: Option<u64>) {
        // Check `inval_gen` under `self.inner` so invalidation and insertion are strictly linearizable.
        // Evicted files are collected and dropped OUTSIDE the mutex so `close(2)` never holds the lock.
        let (replaced, evicted) = {
            let mut g = self.inner.lock().unwrap();
            if expected_gen.is_some_and(|want| self.inval_gen.load(Ordering::Acquire) != want) {
                return;
            }
            let replaced = g.insert(key, file);
            let evicted = g.evict_to_len(self.capacity);
            if !evicted.is_empty() {
                self.evictions.fetch_add(evicted.len() as u64, Ordering::Relaxed);
            }
            (replaced, evicted)
        };
        drop(replaced);
        drop(evicted);
    }

    /// Drop any cached read-only FD for `ino` (mandatory on copy-up / hardlink mutation).
    pub fn drop_read_fd(&self, ino: u64) {
        let removed = {
            let mut g = self.inner.lock().unwrap();
            self.inval_gen.fetch_add(1, Ordering::AcqRel);
            g.remove(&FdKey { ino, mode: FdMode::Read })
        };
        drop(removed);
    }

    /// Drop BOTH read and write cached FDs for `ino` (on copy-up, unlink/reclaim, epoch CoW, truncate).
    pub fn drop_all_for_ino(&self, ino: u64) {
        let (r, w) = {
            let mut g = self.inner.lock().unwrap();
            self.inval_gen.fetch_add(1, Ordering::AcqRel);
            (
                g.remove(&FdKey { ino, mode: FdMode::Read }),
                g.remove(&FdKey { ino, mode: FdMode::ReadWrite }),
            )
        };
        drop(r);
        drop(w);
    }

    /// Close and release ALL cached FDs (called on unmount, rollback, or `switch_base`).
    pub fn clear(&self) {
        let drained = {
            let mut g = self.inner.lock().unwrap();
            self.inval_gen.fetch_add(1, Ordering::AcqRel);
            g.drain_values()
        };
        drop(drained);
    }

    pub fn stats(&self) -> FdCacheStats {
        FdCacheStats {
            active_fds: self.inner.lock().unwrap().len(),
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

/// Positional read (`pread`) directly into uninitialized `dst` without zero-filling or extra copies.
#[cfg(unix)]
pub fn pread_into(file: &File, offset: u64, dst: &mut [std::mem::MaybeUninit<u8>]) -> VfsResult<usize> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    let mut total = 0usize;
    while total < dst.len() {
        let off = libc::off_t::try_from(offset.saturating_add(total as u64))
            .map_err(|_| VfsError::InvalidInput("read offset overflow".into()))?;
        // SAFETY: `dst` points to `dst.len() - total` writable bytes starting at `total`.
        let n = unsafe { libc::pread(fd, dst.as_mut_ptr().add(total).cast(), dst.len() - total, off) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted { continue; }
            return Err(err.into());
        }
        if n == 0 { break; }
        total += n as usize;
    }
    Ok(total)
}

/// Positional read (`pread`) on a cached `File` without mutating file cursor.
#[cfg(unix)]
pub fn pread_exact_or_eof(file: &File, offset: u64, size: usize) -> VfsResult<Vec<u8>> {
    let mut buf = Vec::with_capacity(size);
    let total = pread_into(file, offset, &mut buf.spare_capacity_mut()[..size])?;
    // SAFETY: `pread_into` initialized the first `total` bytes of `buf`'s spare capacity.
    unsafe { buf.set_len(total); }
    Ok(buf)
}

/// Positional write (`pwrite`) on a cached `File` without mutating file cursor. Like `pwrite(2)`,
/// a write that fails after a prefix landed returns that prefix's length, so the caller can account
/// for the bytes that really changed. It fails only when nothing was written.
#[cfg(unix)]
pub fn pwrite(file: &File, offset: u64, data: &[u8]) -> VfsResult<usize> {
    use std::os::unix::fs::FileExt;
    let mut written = 0usize;
    while written < data.len() {
        match file.write_at(&data[written..], offset.saturating_add(written as u64)) {
            Ok(0) if written == 0 => return Err(VfsError::Io("short write".into())),
            Err(e) if written == 0 => return Err(e.into()),
            Ok(0) | Err(_) => break,
            Ok(n) => written += n,
        }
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
