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
use std::{
    borrow::Cow,
    collections::HashMap,
    ffi::OsString,
    fs::File,
    io::Read,
    path::Path,
    str::from_utf8,
    sync::{OnceLock, RwLock},
};

const MAX_DIGEST_CACHE_ENTRIES: usize = 65_536;

/// Single-pass content flags captured alongside a file's BLAKE3 digest and stat key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HeaderFlags {
    pub(crate) has_wdate_time: bool,
    pub(crate) has_rewrite_sentinel: bool,
    pub(crate) no_probes: bool,
    pub(crate) gcc_raw_safe: bool,
}

pub(crate) fn strip_line_splices(s: &str) -> Cow<'_, str> {
    if !s.contains('\\') && !s.contains("??/") {
        return Cow::Borrowed(s);
    }
    let norm = s.replace("\r\n", "\n").replace("\n\r", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(norm.len());
    for line in norm.split_inclusive('\n') {
        if let Some(body) = line
            .strip_suffix('\n')
            .map(|l| l.trim_end_matches([' ', '\t', '\x0b', '\x0c']))
            .and_then(|l| l.strip_suffix("??/").or_else(|| l.strip_suffix('\\')))
        {
            out.push_str(body);
        } else {
            out.push_str(line);
        }
    }
    Cow::Owned(out)
}

type MemoMap<V> = RwLock<HashMap<OsString, (FileStatKey, V)>>;

fn memo_get<V: Clone>(c: &MemoMap<V>, p: &Path, k: &FileStatKey) -> Option<V> {
    c.read().ok()?.get(p.as_os_str()).filter(|(ck, _)| ck == k).map(|(_, v)| v.clone())
}

fn memo_put<V>(c: &MemoMap<V>, p: &Path, k: &FileStatKey, v: V) {
    if let Ok(mut g) = c.write() {
        if g.len() >= MAX_DIGEST_CACHE_ENTRIES {
            g.clear();
        }
        g.insert(p.as_os_str().to_owned(), (k.clone(), v));
    }
}

fn open_regular_stat(path: &Path) -> Result<(File, FileStatKey, bool)> {
    let f = File::open(path)?;
    let m = f.metadata()?;
    if !m.is_file() {
        bail!("not a regular file: {}", path.display());
    }
    let k = FileStatKey::of(&m);
    let safe = k.trusted(&f, now_unix());
    Ok((f, k, safe))
}

impl HeaderFlags {
    pub(crate) fn scan(bytes: &[u8]) -> Self {
        let any_b = |xs: &[&str]| xs.iter().any(|p| contains_bytes(bytes, p.as_bytes()));
        let has_wdate_time = contains_bytes(bytes, b"Wdate-time");
        let has_rewrite_sentinel = (contains_bytes(bytes, b" by -frewrite-includes")
            && any_b(&["disabled by -frewrite-includes", "evaluated by -frewrite-includes", "expanded by -frewrite-includes"]))
            || contains_bytes(bytes, b"clang -E -dI");
        let (no_probes, gcc_raw_safe) = match from_utf8(bytes) {
            Ok(s) if !bytes.contains(&0) && !["??", "##", "%:"].iter().any(|p| s.contains(p)) => {
                let n = strip_line_splices(s);
                let ok = !["__has_include", "__has_embed", "??", "##", "%:"].iter().any(|p| n.contains(p));
                (ok, ok && !["__DATE__", "__TIME__", "__TIMESTAMP__"].iter().any(|p| n.contains(p)))
            }
            _ => (false, false),
        };
        Self { has_wdate_time, has_rewrite_sentinel, no_probes, gcc_raw_safe }
    }
}

fn memoize_regular_file<V: Clone>(
    cache: &MemoMap<V>,
    path: &Path,
    stat_fast: bool,
    on_miss: impl FnOnce(&FileStatKey) -> Option<V>,
    compute: impl FnOnce(&mut File) -> Result<V>,
    on_store: impl FnOnce(&FileStatKey, &V),
) -> Result<(V, FileStatKey)> {
    if stat_fast
        && let Ok(m) = std::fs::metadata(path)
        && m.is_file()
    {
        let k = FileStatKey::of(&m);
        if k.settled(now_unix())
            && let Some(v) = memo_get(cache, path, &k)
        {
            return Ok((v, k));
        }
    }
    let (mut file, key_before, safe_before) = open_regular_stat(path)?;
    if safe_before {
        if let Some(v) = memo_get(cache, path, &key_before) {
            return Ok((v, key_before));
        }
        if let Some(v) = on_miss(&key_before) {
            memo_put(cache, path, &key_before, v.clone());
            return Ok((v, key_before));
        }
    }
    let v = compute(&mut file)?;
    if !file.metadata().is_ok_and(|m| FileStatKey::of(&m) == key_before) {
        bail!("file changed during read: {}", path.display());
    }
    if safe_before {
        memo_put(cache, path, &key_before, v.clone());
        on_store(&key_before, &v);
    }
    Ok((v, key_before))
}

/// Open `path` once and return `(blake3_hex, stat_key, content_flags)` with a racy-safe
/// process-local memo on trusted local filesystems. Bails if `fstat` changes mid-read.
pub(crate) fn hash_and_scan_file_cached(path: &Path) -> Result<(String, FileStatKey, HeaderFlags)> {
    static CACHE: OnceLock<MemoMap<(String, HeaderFlags)>> = OnceLock::new();
    let ((hex, flags), key) = memoize_regular_file(
        CACHE.get_or_init(Default::default),
        path,
        true,
        |_| None,
        |file| {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok((blake3::hash(&bytes).to_hex().to_string(), HeaderFlags::scan(&bytes)))
        },
        |_, _| {},
    )?;
    Ok((hex, key, flags))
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
) -> Result<(String, FileStatKey)> {
    static CACHE: OnceLock<MemoMap<String>> = OnceLock::new();
    memoize_regular_file(CACHE.get_or_init(Default::default), path, false, on_miss, hash_open_file_blake3, |k, hex| {
        on_store(k, hex)
    })
}

/// Hash a file's contents using BLAKE3 with a process-local, racy-safe stat memo on trusted
/// local filesystems. Always hashes directly on FUSE/FSKit, non-Unix, or within the 1s racy window.
pub(crate) fn hash_file_blake3_cached(path: &Path) -> Result<String> {
    hash_file_blake3_with_memo(path, |_| None, |_, _| {}).map(|(h, _)| h)
}

pub(crate) fn hash_file_blake3(path: &Path) -> Result<String> {
    hash_open_file_blake3(&mut File::open(path)?)
}

pub(crate) fn hash_open_file_blake3(file: &mut File) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file)?;
    Ok(hasher.finalize().to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gcc_raw_safe_normalizes_line_splices() {
        assert_eq!(strip_line_splices("plain"), "plain");
        assert_eq!(strip_line_splices("__has_\\\ninclude(\"opt.h\")"), "__has_include(\"opt.h\")");
        assert_eq!(strip_line_splices("__has_\\\r\ninclude(\"opt.h\")"), "__has_include(\"opt.h\")");
        assert_eq!(strip_line_splices("__has_??/\ninclude(\"opt.h\")"), "__has_include(\"opt.h\")");
        assert_eq!(strip_line_splices("__has_??/\r\ninclude(\"opt.h\")"), "__has_include(\"opt.h\")");
        assert_eq!(strip_line_splices("abc\\"), "abc\\");
        assert_eq!(strip_line_splices("a\\\n\\\nb"), "ab");

        for unsafe_src in [
            b"#if __has_\\\ninclude(\"opt.h\")\n".as_slice(),
            b"#if __has_\\\r\ninclude_next(\"opt.h\")\n",
            b"#if __has_??/\nembed(\"opt.h\")\n",
            b"#if __has_??/\r\ninclude(\"opt.h\")\n",
            b"#if __has_?\\\n?/\ninclude(\"opt.h\")\n",
            b"const char *d = __DA\\\nTE__;\n",
            b"const char *t = __TI\\\r\nME__;\n",
            b"const char *ts = __TIME??/\nSTAMP__;\n",
        ] {
            assert!(!HeaderFlags::scan(unsafe_src).gcc_raw_safe, "expected unsafe for {:?}", String::from_utf8_lossy(unsafe_src));
        }
        assert!(HeaderFlags::scan(b"int x = 1;\n#include \"a.h\"\n").gcc_raw_safe);
    }
}
