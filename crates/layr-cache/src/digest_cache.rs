//! Shared, cross-platform, racy-safe file BLAKE3 digest cache for `layr-cc` and the cache adapters.
//!
//! Soundness invariants (cf. `ifdotpy/layr#461` Case 5):
//! - Keys on `(dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec)` so same-size
//!   in-place edits with a restored `mtime` (e.g. `touch -r` or Layr cache mtime handover)
//!   always invalidate the cache because the kernel advances `ctime`.
//! - Requires BOTH `mtime` and `ctime` to be positive and strictly outside the 1-second racy
//!   window (`sec + 1 < now`) on both lookup and insert.
//! - Only trusts filesystems that advance `ctime` on every change: ext2/3/4, btrfs, XFS and ZFS
//!   on Linux, APFS/HFS+ on macOS, and a LayrFS mount its live host vouches for. Other FUSE or
//!   FSKit mounts, network mounts and non-Unix platforms are always hashed directly.
//! - Opens the file once, reads `fstat` on that descriptor, hashes it, and verifies `fstat` is
//!   unchanged before inserting into the memo.

use anyhow::Result;
use layr_core::now_unix;
use layr_objects::fsutil::FileStatKey;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

/// Hash a file's contents using BLAKE3 with a process-local, racy-safe stat memo on trusted
/// filesystems (see the module docs). Always hashes directly elsewhere or within the 1s racy window.
pub(crate) fn hash_file_blake3_cached(path: &Path) -> Result<String> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, (FileStatKey, String)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));

    let now = now_unix();
    let mut file = File::open(path)?;
    let meta_before = file.metadata()?;
    let key_before = FileStatKey::of(&meta_before);
    let safe_before = key_before.trusted(&file, now);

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
        if file.metadata().is_ok_and(|m| FileStatKey::of(&m) == key_before)
            && let Ok(mut guard) = cache.write()
        {
            if guard.len() >= 65_536 {
                guard.clear();
            }
            guard.insert(path.to_path_buf(), (key_before, hex_digest.clone()));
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
