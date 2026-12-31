//! Shared, cross-platform, racy-safe file BLAKE3 digest cache for `layr-cc` and the cache adapters.
//!
//! Soundness invariants (cf. `ifdotpy/layr#461` Case 5):
//! - Keys on `(dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec)` so same-size
//!   in-place edits with a restored `mtime` (e.g. `touch -r` or Layr cache mtime handover)
//!   always invalidate the cache because the kernel advances `ctime`.
//! - Requires BOTH `mtime` and `ctime` to be positive and strictly outside the 1-second racy
//!   window (`sec + 1 < now`) on both lookup and insert.
//! - Only trusts local filesystems with kernel-maintained `ctime` (ext2/3/4, btrfs, XFS,
//!   ZFS on Linux; APFS/HFS+ on macOS). Files on LayrFS (FUSE/FSKit),
//!   network mounts, or non-Unix platforms are always hashed directly.
//! - Opens the file once, reads `fstat` on that descriptor, hashes it, and verifies `fstat` is
//!   unchanged before inserting into the memo.

use crate::action_cache::probes::contains_bytes;
use anyhow::{Result, bail};
use layr_core::now_unix;
use layr_objects::fsutil::FileStatKey;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

const MAX_DIGEST_CACHE_ENTRIES: usize = 65_536;

/// Single-pass content flags captured alongside a file's BLAKE3 digest and stat key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HeaderFlags {
    pub(crate) has_wdate_time: bool,
    pub(crate) has_rewrite_sentinel: bool,
    pub(crate) gcc_raw_safe: bool,
}

impl HeaderFlags {
    pub(crate) fn scan(bytes: &[u8]) -> Self {
        let has_wdate_time = contains_bytes(bytes, b"Wdate-time");
        let has_rewrite_sentinel = contains_bytes(bytes, b"disabled by -frewrite-includes")
            || contains_bytes(bytes, b"evaluated by -frewrite-includes")
            || contains_bytes(bytes, b"expanded by -frewrite-includes")
            || contains_bytes(bytes, b"clang -E -dI");
        let gcc_raw_safe = !bytes.contains(&0)
            && std::str::from_utf8(bytes)
                .is_ok_and(|s| !["__has_include", "__has_embed", "??", "##", "%:"].iter().any(|p| s.contains(p)));
        Self { has_wdate_time, has_rewrite_sentinel, gcc_raw_safe }
    }
}

/// Open `path` once and return `(blake3_hex, stat_key, content_flags)` with a racy-safe
/// process-local memo on trusted local filesystems. Bails if `fstat` changes mid-read.
pub(crate) fn hash_and_scan_file_cached(path: &Path) -> Result<(String, FileStatKey, HeaderFlags)> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, (FileStatKey, String, HeaderFlags)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));

    let mut file = File::open(path)?;
    let meta_before = file.metadata()?;
    if !meta_before.is_file() {
        bail!("not a regular file: {}", path.display());
    }
    let key_before = FileStatKey::of(&meta_before);
    let safe_before = key_before.trusted(&file, now_unix());

    if safe_before
        && let Ok(guard) = cache.read()
        && let Some((cached_key, cached_hex, cached_flags)) = guard.get(path)
        && *cached_key == key_before
    {
        return Ok((cached_hex.clone(), key_before, *cached_flags));
    }

    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if !file.metadata().is_ok_and(|m| FileStatKey::of(&m) == key_before) {
        bail!("file changed during read: {}", path.display());
    }
    let hex = blake3::hash(&bytes).to_hex().to_string();
    let flags = HeaderFlags::scan(&bytes);
    if safe_before && let Ok(mut guard) = cache.write() {
        if guard.len() >= MAX_DIGEST_CACHE_ENTRIES {
            guard.clear();
        }
        guard.insert(path.to_path_buf(), (key_before.clone(), hex.clone(), flags));
    }
    Ok((hex, key_before, flags))
}

pub(crate) fn stat_and_hash_file(path: &Path) -> Result<(String, FileStatKey)> {
    hash_and_scan_file_cached(path).map(|(h, s, _)| (h, s))
}

/// Hash a file's contents using BLAKE3 with a process-local, racy-safe stat memo on trusted
/// local filesystems, consulting optional persistent memo hooks on a memory miss.
pub(crate) fn hash_file_blake3_with_memo(
    path: &Path,
    on_miss: impl FnOnce(&FileStatKey) -> Option<String>,
    on_store: impl FnOnce(&FileStatKey, &str),
) -> Result<String> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, (FileStatKey, String)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));

    let mut file = File::open(path)?;
    let meta_before = file.metadata()?;
    if !meta_before.is_file() {
        anyhow::bail!("not a regular file: {}", path.display());
    }
    let key_before = FileStatKey::of(&meta_before);
    let safe_before = key_before.trusted(&file, now_unix());

    if safe_before
        && let Ok(guard) = cache.read()
        && let Some((cached_key, cached_hex)) = guard.get(path)
        && *cached_key == key_before
    {
        return Ok(cached_hex.clone());
    }
    let remember = |hex: &str| {
        if let Ok(mut guard) = cache.write() {
            if guard.len() >= MAX_DIGEST_CACHE_ENTRIES {
                guard.clear();
            }
            guard.insert(path.to_path_buf(), (key_before.clone(), hex.to_owned()));
        }
    };
    if safe_before && let Some(hex) = on_miss(&key_before) {
        remember(&hex);
        return Ok(hex);
    }

    let hex = hash_open_file_blake3(&mut file)?;
    if safe_before && file.metadata().is_ok_and(|m| FileStatKey::of(&m) == key_before) {
        remember(&hex);
        on_store(&key_before, &hex);
    }
    Ok(hex)
}

/// Hash a file's contents using BLAKE3 with a process-local, racy-safe stat memo on trusted
/// local filesystems. Always hashes directly on FUSE/FSKit, non-Unix, or within the 1s racy window.
pub(crate) fn hash_file_blake3_cached(path: &Path) -> Result<String> {
    hash_file_blake3_with_memo(path, |_| None, |_, _| {})
}

pub(crate) fn hash_file_blake3(path: &Path) -> Result<String> {
    hash_open_file_blake3(&mut File::open(path)?)
}

pub(crate) fn hash_open_file_blake3(file: &mut File) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file)?;
    Ok(hasher.finalize().to_hex().to_string())
}
