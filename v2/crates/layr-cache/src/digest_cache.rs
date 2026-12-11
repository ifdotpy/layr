//! Shared, cross-platform, racy-safe file BLAKE3 digest cache for `layr-cc` and `layr-rustc`.
//!
//! Soundness invariants (cf. `ifdotpy/layr#461` Case 5):
//! - Keys on `(dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec)` so same-size
//!   in-place edits with a restored `mtime` (e.g. `touch -r` or Layr cache mtime handover)
//!   always invalidate the cache because the kernel advances `ctime`.
//! - Requires BOTH `mtime` and `ctime` to be positive and strictly outside the 1-second racy
//!   window (`sec + 1 < now`) on both lookup and insert.
//! - Only trusts local filesystems with kernel-maintained `ctime` (ext2/3/4, btrfs, XFS, tmpfs,
//!   ZFS on Linux; APFS/HFS+ on macOS). Files on LayrFS (FUSE/FSKit, where `ctime == mtime`),
//!   network mounts, or non-Unix platforms are always hashed directly.
//! - Opens the file once, reads `fstat` on that descriptor, hashes it, and verifies `fstat` is
//!   unchanged before inserting into the memo.

use anyhow::Result;
use layr_core::now_unix;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};
use std::time::UNIX_EPOCH;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileStatKey {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub ctime_secs: i64,
    pub ctime_nanos: i64,
}

pub(crate) fn file_stat_key(meta: &fs::Metadata) -> FileStatKey {
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs() as i64, d.subsec_nanos()))
        .unwrap_or((0, 0));
    #[cfg(unix)]
    let (dev, ino, ctime_secs, ctime_nanos) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    #[cfg(not(unix))]
    let (dev, ino, ctime_secs, ctime_nanos) = (0u64, 0u64, 0i64, 0i64);
    FileStatKey {
        dev,
        ino,
        size: meta.len(),
        mtime_secs,
        mtime_nanos,
        ctime_secs,
        ctime_nanos,
    }
}

pub(crate) fn stat_is_outside_racy_window(key: &FileStatKey, now: i64) -> bool {
    #[cfg(unix)]
    {
        key.mtime_secs > 0
            && key.mtime_secs.saturating_add(1) < now
            && key.ctime_secs > 0
            && key.ctime_secs.saturating_add(1) < now
    }
    #[cfg(not(unix))]
    {
        let _ = (key, now);
        false
    }
}

pub(crate) fn dev_has_trusted_ctime(dev: u64, file: &File) -> bool {
    static TRUSTED_DEVS: OnceLock<RwLock<HashMap<u64, bool>>> = OnceLock::new();
    let cache = TRUSTED_DEVS.get_or_init(|| RwLock::new(HashMap::new()));
    if let Ok(guard) = cache.read() {
        if let Some(&trusted) = guard.get(&dev) {
            return trusted;
        }
    }
    let trusted = probe_trusted_ctime_fs(file);
    if let Ok(mut guard) = cache.write() {
        if guard.len() >= 1024 {
            guard.clear();
        }
        guard.insert(dev, trusted);
    }
    trusted
}

#[cfg(target_os = "linux")]
fn probe_trusted_ctime_fs(file: &File) -> bool {
    // Allowlist local filesystems whose kernel driver monotonically updates `ctime` on
    // content writes and `utimensat`. Explicitly excludes FUSE (0x65735546, incl. LayrFS)
    // and network/unknown filesystems.
    const EXT_SUPER_MAGIC: i64 = 0xEF53;
    const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
    const XFS_SUPER_MAGIC: i64 = 0x5846_5342;
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const ZFS_SUPER_MAGIC: i64 = 0x2FC1_2FC1;
    let Ok(st) = rustix::fs::fstatfs(file) else {
        return false;
    };
    let ftype = st.f_type as i64;
    matches!(
        ftype,
        EXT_SUPER_MAGIC | BTRFS_SUPER_MAGIC | XFS_SUPER_MAGIC | TMPFS_MAGIC | ZFS_SUPER_MAGIC
    )
}

#[cfg(target_os = "macos")]
fn probe_trusted_ctime_fs(file: &File) -> bool {
    use std::ffi::CStr;
    use std::os::unix::io::AsRawFd;
    // SAFETY: `statfs` is a C POD struct initialized by `libc::fstatfs` on a valid open fd.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) };
    if rc != 0 {
        return false;
    }
    // SAFETY: `f_fstypename` is a NUL-terminated fixed-size char array populated by macOS `fstatfs`.
    let name = unsafe { CStr::from_ptr(st.f_fstypename.as_ptr()) }
        .to_str()
        .unwrap_or("");
    matches!(name, "apfs" | "hfs")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn probe_trusted_ctime_fs(_file: &File) -> bool {
    false
}

/// Hash a file's contents using BLAKE3 with a process-local, racy-safe stat memo on trusted
/// local filesystems. Always hashes directly on FUSE/FSKit, non-Unix, or within the 1s racy window.
pub(crate) fn hash_file_blake3_cached(path: &Path) -> Result<String> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, (FileStatKey, String)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));

    let mut file = File::open(path)?;
    let meta_before = file.metadata()?;
    let key_before = file_stat_key(&meta_before);
    let now = now_unix();
    let safe_before = stat_is_outside_racy_window(&key_before, now)
        && dev_has_trusted_ctime(key_before.dev, &file);

    if safe_before {
        if let Ok(guard) = cache.read() {
            if let Some((cached_key, cached_hex)) = guard.get(path) {
                if *cached_key == key_before {
                    return Ok(cached_hex.clone());
                }
            }
        }
    }

    let hex_digest = hash_open_file_blake3(&mut file)?;

    if safe_before {
        if let Ok(meta_after) = file.metadata() {
            let key_after = file_stat_key(&meta_after);
            let now_after = now_unix();
            if key_after == key_before && stat_is_outside_racy_window(&key_after, now_after) {
                if let Ok(mut guard) = cache.write() {
                    if guard.len() >= 65_536 {
                        guard.clear();
                    }
                    guard.insert(path.to_path_buf(), (key_after, hex_digest.clone()));
                }
            }
        }
    }
    Ok(hex_digest)
}

pub(crate) fn hash_file_blake3(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    hash_open_file_blake3(&mut f)
}

fn hash_open_file_blake3(file: &mut File) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize().as_bytes()))
}
