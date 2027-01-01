//! Stateless directory enumeration cookies (`readdir`).
//!
//! A cookie names a position in the directory, not a slot in a server-side cursor:
//! entries are ordered by a fixed hash of their name, and the cookie after an entry is that
//! entry's hash key. Any cookie resumes from the current listing of the directory, so:
//!
//! - A continuation never fails because a cursor was evicted, restarted or never existed
//!   (fresh descriptor + `lseek`, kernel retries, a new extension process). The macOS FSKit
//!   kernel turns an invalid-cookie error into a silent end of directory, so a stateful cursor
//!   there loses entries without any error (seen with `getdirentries64` and 8 KiB buffers).
//! - An entry that stays in the directory during an enumeration is returned exactly once,
//!   whatever is created or removed around it (the ext4 / NFS hash-cookie contract).
//!
//! The listing of each directory is cached between pages so a large directory is built once
//! per enumeration, not once per page. A cache miss rebuilds the current listing; the cookie
//! still finds its place in it.

use crate::{
    chunk_cache::StampedLru,
    types::{FileType, VfsError, VfsResult},
};
use std::sync::{Arc, Mutex};

/// Cookies below this value are reserved for adapters (for example `.` = 1 and `..` = 2).
pub const FIRST_ENTRY_COOKIE: u64 = 16;
/// Bits of the name hash in a cookie. The low `RANK_BITS` hold the rank in a hash collision group.
/// 58 + 4 bits keep every cookie below `i64::MAX`, so it also fits a signed `off_t`.
const HASH_BITS: u32 = 58;
const RANK_BITS: u32 = 4;
/// Largest cookie this module produces; larger values are corrupt.
pub const MAX_VALID_COOKIE: u64 = FIRST_ENTRY_COOKIE + (1u64 << (HASH_BITS + RANK_BITS)) - 1;
/// The verifier every page reports. Cookies need no verifier: they are positions.
pub const READDIR_VERIFIER: u64 = 1;

/// Default number of directory listings held per `ReaddirCache`.
pub const DEFAULT_READDIR_CACHE_CAPACITY: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub ino: u64,
    pub kind: FileType,
    pub name: String,
    /// Cookie that resumes the enumeration immediately after this entry.
    pub cookie: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReaddirPage {
    pub verifier: u64,
    pub entries: Vec<DirEntry>,
    pub next_cookie: u64,
    pub eof: bool,
}

/// The top `HASH_BITS` of the BLAKE3 hash of the name: fixed across processes and versions, so a
/// cookie keeps its meaning when the file system process restarts.
///
/// Known limit: when two names share a hash, the second one's rank depends on the first. If an
/// enumeration stops at the first and the first is then removed, the second takes its rank and is
/// skipped. A shared 58-bit hash needs about 2^29 names in one directory by chance.
fn name_hash(name: &str) -> u64 {
    let digest = blake3::hash(name.as_bytes());
    let head = digest.as_bytes().first_chunk().expect("a digest has 32 bytes");
    u64::from_be_bytes(*head) >> (64 - HASH_BITS)
}

/// Order `entries` by name hash and give each one its cookie. Fails with `Io` only if more than
/// `2^RANK_BITS` names in one directory share a hash.
pub fn assign_cookies(entries: Vec<DirEntry>) -> VfsResult<Vec<DirEntry>> {
    assign_cookies_by(entries, name_hash)
}

/// `assign_cookies` with the hash given, so tests can build real collisions.
fn assign_cookies_by(entries: Vec<DirEntry>, hash: impl Fn(&str) -> u64) -> VfsResult<Vec<DirEntry>> {
    let mut keyed: Vec<(u64, DirEntry)> = entries.into_iter().map(|e| (hash(&e.name) & ((1u64 << HASH_BITS) - 1), e)).collect();
    keyed.sort_unstable_by(|(ha, a), (hb, b)| ha.cmp(hb).then_with(|| a.name.cmp(&b.name)));
    let mut out = Vec::with_capacity(keyed.len());
    let mut prev: Option<u64> = None;
    let mut rank = 0u64;
    for (h, mut e) in keyed {
        rank = if prev == Some(h) { rank + 1 } else { 0 };
        if rank >= (1 << RANK_BITS) {
            return Err(VfsError::Io(format!("readdir: more than {} names share one hash key", 1 << RANK_BITS)));
        }
        prev = Some(h);
        e.cookie = FIRST_ENTRY_COOKIE + ((h << RANK_BITS) | rank);
        out.push(e);
    }
    Ok(out)
}

/// Names one state of one directory: inode, inode generation and directory version. A listing
/// cached under a key is never served after the directory changes or the inode is reused, because
/// the key then changes too.
pub type ListingKey = (u64, u64, u64);

/// Bounded LRU of directory listings, ordered by cookie, keyed by `ListingKey`.
pub struct ReaddirCache {
    capacity: usize,
    inner: Mutex<StampedLru<ListingKey, Arc<Vec<DirEntry>>>>,
}

impl std::fmt::Debug for ReaddirCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReaddirCache").field("capacity", &self.capacity).field("cached_dirs", &self.cached_dirs()).finish()
    }
}

impl ReaddirCache {
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(8);
        Self { capacity, inner: Mutex::new(StampedLru::with_capacity(capacity.min(64))) }
    }

    pub fn cached_dirs(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    /// Drop every cached listing (for example on unmount or rollback).
    pub fn clear(&self) {
        let drained = self.inner.lock().unwrap().drain_values();
        drop(drained);
    }

    /// Drop the listings of every state of directory `dir_ino` (for example when its inode is freed).
    pub fn evict_dir(&self, dir_ino: u64) {
        let drained = self.inner.lock().unwrap().remove_where(|k| k.0 == dir_ino);
        drop(drained);
    }

    /// Return up to `max_entries` (0 = all) entries of the directory state `key` after `cookie`.
    ///
    /// `cookie == 0` starts an enumeration: `build` lists the directory now. A later cookie reads
    /// the cached listing of the same directory state, or builds it again when it is gone. The
    /// caller reads `key` before `build` runs, so a change during the build gives a newer listing
    /// under an older key, never an older listing under a newer key.
    pub fn page(
        &self,
        key: ListingKey,
        cookie: u64,
        max_entries: usize,
        build: impl FnOnce() -> VfsResult<Vec<DirEntry>>,
    ) -> VfsResult<ReaddirPage> {
        if cookie != 0 && !(FIRST_ENTRY_COOKIE..=MAX_VALID_COOKIE).contains(&cookie) {
            return Err(VfsError::InvalidCookie);
        }
        let cached = if cookie == 0 { None } else { self.inner.lock().unwrap().touch(&key).cloned() };
        let listing = match cached {
            Some(l) => l,
            None => {
                let l = Arc::new(assign_cookies(build()?)?);
                let evicted = {
                    let mut g = self.inner.lock().unwrap();
                    (g.insert(key, Arc::clone(&l)), g.evict_to_len(self.capacity))
                };
                drop(evicted);
                l
            }
        };
        let start = listing.partition_point(|e| e.cookie <= cookie);
        let limit = if max_entries == 0 { listing.len() } else { max_entries };
        let end = start.saturating_add(limit).min(listing.len());
        let entries = listing[start..end].to_vec();
        let next_cookie = entries.last().map_or(cookie, |e| e.cookie);
        Ok(ReaddirPage { verifier: READDIR_VERIFIER, entries, next_cookie, eof: end >= listing.len() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn entries(names: &[String]) -> Vec<DirEntry> {
        names
            .iter()
            .enumerate()
            .map(|(i, n)| DirEntry { ino: i as u64 + 10, kind: FileType::Regular, name: n.clone(), cookie: 0 })
            .collect()
    }

    /// 297 names, many 150 to 243 bytes long, like the directory where the stateful cursor lost 13.
    fn long_names() -> Vec<String> {
        (0..297)
            .map(|i| {
                if i % 3 == 0 {
                    format!("cat-{i:03}-{}", "forest-machine-can-load-trucks-process-logs-".repeat(1 + i % 5))
                } else {
                    format!("cat-{i:03}.webp")
                }
            })
            .map(|n| n.chars().take(243).collect())
            .collect()
    }

    fn drain(cache: &ReaddirCache, names: &[String], from: u64, page: usize) -> Vec<String> {
        let mut out = Vec::new();
        let mut cookie = from;
        loop {
            let p = cache.page((1, 0, 0), cookie, page, || Ok(entries(names))).unwrap();
            out.extend(p.entries.iter().map(|e| e.name.clone()));
            cookie = p.next_cookie;
            if p.eof {
                return out;
            }
        }
    }

    #[test]
    fn every_page_size_returns_every_entry_once() {
        let names = long_names();
        let want: BTreeSet<_> = names.iter().cloned().collect();
        for page in 1..=names.len() + 1 {
            let got = drain(&ReaddirCache::new(8), &names, 0, page);
            assert_eq!(got.len(), names.len(), "page size {page}");
            assert_eq!(got.into_iter().collect::<BTreeSet<_>>(), want, "page size {page}");
        }
    }

    #[test]
    fn any_cookie_resumes_without_cursor_state() {
        let names = long_names();
        let full = assign_cookies(entries(&names)).unwrap();
        for (i, e) in full.iter().enumerate() {
            // A fresh cache, as after an eviction, a fresh descriptor + lseek, or a restart.
            let rest = drain(&ReaddirCache::new(8), &names, e.cookie, 7);
            let want: Vec<_> = full[i + 1..].iter().map(|e| e.name.clone()).collect();
            assert_eq!(rest, want, "resume after entry {i}");
        }
    }

    #[test]
    fn survivors_are_returned_once_while_other_entries_change() {
        let names = long_names();
        let cache = ReaddirCache::new(8);
        let mut live: Vec<String> = names.clone();
        let mut seen = Vec::new();
        let mut cookie = 0;
        let mut round = 0;
        loop {
            let p = cache.page((1, 0, 0), cookie, 11, || Ok(entries(&live))).unwrap();
            seen.extend(p.entries.iter().map(|e| e.name.clone()));
            // Remove some unseen names, add new ones, and force a rebuild from the changed directory.
            live.retain(|n| !n.ends_with(&format!("{:01}.webp", round % 10)) || seen.contains(n));
            live.push(format!("new-{round}"));
            cache.clear();
            round += 1;
            cookie = p.next_cookie;
            if p.eof {
                break;
            }
        }
        let survivors: BTreeSet<_> = live.iter().filter(|n| names.contains(n)).cloned().collect();
        let seen_set: BTreeSet<_> = seen.iter().cloned().collect();
        assert_eq!(seen.len(), seen_set.len(), "no entry twice");
        assert!(survivors.is_subset(&seen_set), "missing: {:?}", survivors.difference(&seen_set).collect::<Vec<_>>());
    }

    #[test]
    fn corrupt_cookies_are_rejected() {
        let cache = ReaddirCache::new(8);
        for bad in [1, FIRST_ENTRY_COOKIE - 1, MAX_VALID_COOKIE + 1, u64::MAX, 1 << 63] {
            assert_eq!(cache.page((1, 0, 0), bad, 4, || Ok(Vec::new())), Err(VfsError::InvalidCookie), "{bad}");
        }
        let end = cache.page((1, 0, 0), MAX_VALID_COOKIE, 4, || Ok(entries(&long_names()))).unwrap();
        assert!(end.eof && end.entries.is_empty());
    }

    /// A hash that puts every name starting with "c-" in one collision group.
    fn colliding(name: &str) -> u64 {
        if name.starts_with("c-") { 42 } else { name_hash(name) }
    }

    #[test]
    fn hash_collisions_get_ranked_cookies_and_resume_inside_the_group() {
        let names: Vec<String> = (0..16).map(|i| format!("c-{i:02}")).chain(["x".into(), "y".into()]).collect();
        let full = assign_cookies_by(entries(&names), colliding).unwrap();
        let group: Vec<_> = full.iter().filter(|e| e.name.starts_with("c-")).collect();
        assert_eq!(group.len(), 16);
        for (rank, e) in group.iter().enumerate() {
            assert_eq!(e.cookie, FIRST_ENTRY_COOKIE + ((42 << RANK_BITS) | rank as u64), "{}", e.name);
        }
        // Resume from every cookie inside the group: the rest comes back once, in order.
        for (i, e) in full.iter().enumerate() {
            let start = full.partition_point(|x| x.cookie <= e.cookie);
            assert_eq!(start, i + 1, "resume after {}", e.name);
        }
    }

    #[test]
    fn too_many_names_in_one_hash_group_fail_visibly() {
        let names: Vec<String> = (0..17).map(|i| format!("c-{i:02}")).collect();
        assert!(matches!(assign_cookies_by(entries(&names), colliding), Err(VfsError::Io(_))));
    }

    #[test]
    fn a_changed_directory_state_never_reads_the_old_listing() {
        let cache = ReaddirCache::new(8);
        let old: Vec<String> = vec!["gone".into(), "kept".into()];
        let first = cache.page((1, 0, 0), 0, 1, || Ok(entries(&old))).unwrap();
        // Same inode, new version (an unlink) or new generation (inode reused): rebuilt.
        for key in [(1, 0, 1), (1, 1, 0)] {
            let rest = cache.page(key, first.next_cookie, 0, || Ok(entries(&["kept".to_string()]))).unwrap();
            assert!(rest.entries.iter().all(|e| e.name == "kept"), "{key:?}");
        }
        cache.evict_dir(1);
        assert_eq!(cache.cached_dirs(), 0);
    }

    #[test]
    fn cookies_fit_a_signed_offset() {
        assert!(MAX_VALID_COOKIE < i64::MAX as u64);
    }
}
