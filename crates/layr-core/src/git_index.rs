//! Pure-Rust Git index v2/v3/v4 reader and v2/split-index writer.
//!
//! Eliminates `git read-tree --reset`, `git update-index --refresh`, `git diff-index --cached`,
//! `git ls-files -u`, and `git ls-files -s` subprocesses on the common path, and writes tiny
//! split-index `link` deltas (~200 bytes instead of ~700 KiB) for small commits/undos/lands.
//! Fails closed (returns `None` / `Ok(false)`) on unsupported extensions, sparse directories,
//! sticky index flags (`assume-unchanged` / `skip-worktree`), `.gitattributes`, or corrupt
//! checksums so callers seamlessly fall back to native `git`.

use crate::git_remotes;
use crate::repo_merge::GitTreeLeaf;
use crate::stat_cache::StatEntry;
use anyhow::{Context, Result, bail, ensure};
use layr_objects::fsutil::{open_nofollow, write_file_atomic};
use layr_objects::{GitHashAlgo, GitOid, ObjectPool};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SPLIT_MIN_ENTRIES: usize = 32;
const SPLIT_MAX_DELTA: usize = 256;
/// Matches Git's default `splitIndex.sharedIndexExpire = 2.weeks.ago`.
const SHARED_INDEX_EXPIRE_SECS: u64 = 14 * 86_400;

/// Small process-local ring of `(dot_git_dir, index_hash, head_oid)` already proven clean
/// against `head_oid`'s tree. Content-addressed by the index checksum so any external
/// index modification immediately invalidates the entry.
static VERIFIED_INDEXES: Mutex<Vec<(PathBuf, GitOid, String)>> = Mutex::new(Vec::new());
/// Content-addressed `(old_tree, new_tree) -> diff` ring so `sync_index` reuses the exact diff
/// just computed by `snap` / `undo` / `land` with zero extra `ObjectReads`.
static TREE_DIFF_CACHE: Mutex<Vec<(GitOid, GitOid, BTreeMap<Vec<u8>, Option<GitTreeLeaf>>)>> = Mutex::new(Vec::new());

fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn push_ring<T>(m: &Mutex<Vec<T>>, cap: usize, same: impl Fn(&T) -> bool, item: T) {
    let mut cache = lock_unpoison(m);
    cache.retain(|x| !same(x));
    if cache.len() >= cap {
        cache.remove(0);
    }
    cache.push(item);
}

pub(crate) fn note_tree_diff(old_tree: GitOid, new_tree: GitOid, diff: BTreeMap<Vec<u8>, Option<GitTreeLeaf>>) {
    push_ring(&TREE_DIFF_CACHE, 8, |(a, b, _)| *a == old_tree && *b == new_tree, (old_tree, new_tree, diff));
}

fn find_tree_diff(old_tree: GitOid, new_tree: GitOid) -> Option<BTreeMap<Vec<u8>, Option<GitTreeLeaf>>> {
    lock_unpoison(&TREE_DIFF_CACHE).iter().find(|(a, b, _)| *a == old_tree && *b == new_tree).map(|(_, _, d)| d.clone())
}

pub(crate) fn note_verified_index(dg: &Path, sha1: GitOid, head_oid: &str) {
    push_ring(&VERIFIED_INDEXES, 16, |(p, _, _)| p == dg, (dg.to_path_buf(), sha1, head_oid.to_owned()));
}

/// Returns `(index_hash, in_process)`: `in_process == true` means this process already verified
/// the index during the current command (mismatch => concurrent external modification => bail);
/// `in_process == false` comes from the persisted `layr-index-synced` marker (mismatch => fall
/// through cleanly to full sync, e.g. when recovering a prior interrupted command).
pub(crate) fn verified_index_for(dg: &Path, head_oid: &str) -> Option<(GitOid, bool)> {
    if let Some(sha) = lock_unpoison(&VERIFIED_INDEXES).iter().find(|(p, _, h)| p == dg && h == head_oid).map(|(_, s, _)| *s) {
        return Some((sha, true));
    }
    if crate::git::read_synced_index_head_checked(dg).ok()?.as_deref() != Some(head_oid) {
        return None;
    }
    crate::git::read_verified_index_sha(dg, head_oid).map(|sha| (sha, false))
}

#[derive(Clone, Debug)]
pub(crate) struct IndexEntry {
    pub(crate) path: Vec<u8>,
    pub(crate) mode: u32,
    pub(crate) oid: GitOid,
    pub(crate) flags: u16,
    pub(crate) ext_flags: u16,
    pub(crate) stat: [u32; 10],
}
impl IndexEntry {
    pub(crate) fn stage(&self) -> u16 {
        (self.flags >> 12) & 3
    }
    pub(crate) fn is_intent_to_add(&self) -> bool {
        (self.ext_flags & 0x2000) != 0
    }
    pub(crate) fn is_gitlink(&self) -> bool {
        (self.mode & 0o170000) == 0o160000
    }
    pub(crate) fn has_sticky_flag(&self) -> bool {
        (self.flags & 0x8000) != 0 || (self.ext_flags & 0x4000) != 0
    }
}

pub(crate) struct DecodedIndex {
    pub(crate) entries: Vec<IndexEntry>,
    pub(crate) index_sha1: GitOid,
    pub(crate) mtime_sec: u32,
    pub(crate) has_unmerged: bool,
    pub(crate) has_intent_to_add: bool,
    pub(crate) has_sticky_flags: bool,
    pub(crate) has_obj_ext: bool,
    pub(crate) shared_base: Option<(GitOid, Vec<IndexEntry>)>,
}
impl DecodedIndex {
    pub(crate) fn is_clean_verified(&self, dg: &Path, head_oid: &str) -> bool {
        if self.has_unmerged || self.has_intent_to_add || self.has_sticky_flags || self.has_obj_ext {
            return false;
        }
        let Some((sha, in_proc)) = verified_index_for(dg, head_oid) else {
            return false;
        };
        if sha != self.index_sha1 {
            return false;
        }
        if !in_proc {
            note_verified_index(dg, sha, head_oid);
        }
        true
    }
}

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn be64(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(b[o..o + 8].try_into().unwrap())
}

/// Decode one Git EWAH bitmap (`bit_size`, `word_count`, `words[..]`, `rlw`), bounded by `max_bits`
/// (the shared-base entry count) so malformed bitmaps cannot allocate unbounded memory.
fn decode_ewah(data: &[u8], max_bits: usize) -> Result<(Vec<usize>, usize)> {
    ensure!(data.len() >= 12, "truncated EWAH bitmap");
    let (bit_size, nwords) = (be32(data, 0) as usize, be32(data, 4) as usize);
    let total = nwords.checked_mul(8).and_then(|n| n.checked_add(12)).context("corrupt EWAH bitmap")?;
    ensure!(data.len() >= total, "truncated EWAH bitmap");
    ensure!(bit_size <= max_bits, "EWAH bitmap of {bit_size} bits for {max_bits} entries");
    let rlw_pos = be32(data, total - 4) as usize;
    ensure!((nwords == 0 && rlw_pos == 0) || (nwords > 0 && rlw_pos < nwords), "corrupt EWAH bitmap");
    let (mut bits, mut wi, mut bit_pos) = (Vec::new(), 0usize, 0usize);
    while wi < nwords {
        let rlw = be64(data, 8 + wi * 8);
        wi += 1;
        let (running_bit, running_len, lits) = ((rlw & 1) != 0, ((rlw >> 1) & 0xffff_ffff) as usize, (rlw >> 33) as usize);
        ensure!(wi.checked_add(lits).is_some_and(|e| e <= nwords), "corrupt EWAH bitmap");
        let run_bits = running_len.checked_mul(64).context("corrupt EWAH bitmap")?;
        let next_pos = bit_pos.checked_add(run_bits).context("corrupt EWAH bitmap")?;
        if running_bit {
            bits.extend(bit_pos.min(bit_size)..next_pos.min(bit_size));
        }
        bit_pos = next_pos;
        for _ in 0..lits {
            let mut w = be64(data, 8 + wi * 8);
            wi += 1;
            while w != 0 {
                let idx = bit_pos + w.trailing_zeros() as usize;
                if idx < bit_size {
                    bits.push(idx);
                }
                w &= w - 1;
            }
            bit_pos = bit_pos.checked_add(64).context("corrupt EWAH bitmap")?;
        }
    }
    Ok((bits, total))
}

pub(crate) fn evict_verified_index(dg: &Path) {
    lock_unpoison(&VERIFIED_INDEXES).retain(|(p, _, _)| p != dg);
}

fn is_gitattributes(path: &[u8]) -> bool {
    path == b".gitattributes" || path.ends_with(b"/.gitattributes")
}

/// Encode strictly ascending bit indices as a Git EWAH bitmap (canonical 20-byte form when empty).
fn encode_ewah(bits: &[usize]) -> Vec<u8> {
    let Some(&last) = bits.last() else {
        let mut z = vec![0u8; 20];
        z[7] = 1; // nwords = 1, word[0] = 0, rlw_pos = 0 (matches Git's ewah_new)
        return z;
    };
    let bit_size = last + 1;
    let mut dense = vec![0u64; bit_size.div_ceil(64)];
    for &b in bits {
        dense[b / 64] |= 1u64 << (b % 64);
    }
    let mut words: Vec<u64> = Vec::new();
    let mut last_rlw = 0u32;
    let mut i = 0usize;
    while i < dense.len() {
        let mut zeros = 0usize;
        while i < dense.len() && dense[i] == 0 {
            zeros += 1;
            i += 1;
        }
        let lit_start = i;
        while i < dense.len() && dense[i] != 0 && (i - lit_start) < 0x7fff_ffff {
            i += 1;
        }
        let lits = i - lit_start;
        last_rlw = words.len() as u32;
        words.push(((lits as u64) << 33) | ((zeros as u64) << 1));
        words.extend_from_slice(&dense[lit_start..i]);
    }
    let mut out = Vec::with_capacity(12 + words.len() * 8);
    out.extend_from_slice(&(bit_size as u32).to_be_bytes());
    out.extend_from_slice(&(words.len() as u32).to_be_bytes());
    for w in &words {
        out.extend_from_slice(&w.to_be_bytes());
    }
    out.extend_from_slice(&last_rlw.to_be_bytes());
    out
}

/// Parsed raw Git index before resolving any `link` split-index extension (returned as raw payload
/// plus `has_obj_ext` whenever any optional uppercase extension like `TREE` or `REUC` is present).
type RawIndex<'a> = (Vec<IndexEntry>, GitOid, Option<(GitOid, &'a [u8])>, bool);

fn parse_raw_index(data: &[u8], algo: GitHashAlgo, allow_link: bool, allow_skip_hash: bool) -> Result<Option<RawIndex<'_>>> {
    let oid_len = algo.byte_len();
    let entry_fixed = 40 + oid_len + 2;
    ensure!(data.len() >= 12 + oid_len && &data[..4] == b"DIRC", "not a Git index");
    let body_end = data.len() - oid_len;
    let sha = GitOid::from_slice(&data[body_end..])?;
    if !allow_skip_hash || !sha.is_zero() {
        ensure!(layr_objects::git_digest(algo, &data[..body_end]) == sha, "Git index checksum mismatch");
    }
    let (ver, count) = (be32(data, 4), be32(data, 8) as usize);
    if !(2..=4).contains(&ver) {
        return Ok(None);
    }
    let (mut pos, mut entries, mut prev_path) = (12usize, Vec::with_capacity(count.min(65536)), Vec::new());
    for _ in 0..count {
        let start = pos;
        ensure!(pos + entry_fixed <= body_end, "truncated Git index entry");
        let stat = std::array::from_fn(|i| be32(data, pos + i * 4));
        let mode = stat[6];
        // Sparse-directory entries (0o040000) can hide gitlinks or staged edits: fall back to Git.
        if (mode & 0o170000) == 0o040000 {
            return Ok(None);
        }
        let oid = GitOid::from_slice(&data[pos + 40..pos + 40 + oid_len])?;
        let flags = be16(data, pos + 40 + oid_len);
        let mut ext_flags = 0u16;
        pos += entry_fixed;
        if ver >= 3 && (flags & 0x4000) != 0 {
            ensure!(pos + 2 <= body_end, "truncated Git index entry");
            ext_flags = be16(data, pos);
            pos += 2;
        }
        let path = if ver == 4 {
            let mut strip = 0usize;
            loop {
                let c = *data.get(pos).filter(|_| pos < body_end).context("truncated Git index entry")?;
                pos += 1;
                ensure!(strip <= prev_path.len(), "corrupt Git index path prefix");
                strip = (strip << 7) | (c & 0x7f) as usize;
                if c & 0x80 == 0 {
                    break;
                }
                strip += 1;
            }
            ensure!(strip <= prev_path.len(), "corrupt Git index path prefix");
            let rel = memchr::memchr(0, &data[pos..body_end]).context("unterminated Git index path")?;
            let mut p = prev_path[..prev_path.len() - strip].to_vec();
            p.extend_from_slice(&data[pos..pos + rel]);
            pos += rel + 1;
            prev_path.clone_from(&p);
            p
        } else {
            let rel = match (flags & 0x0fff) as usize {
                0x0fff => memchr::memchr(0, &data[pos..body_end]).context("unterminated Git index path")?,
                n => {
                    ensure!(pos + n <= body_end, "truncated Git index path");
                    n
                }
            };
            let p = data[pos..pos + rel].to_vec();
            pos = start + ((pos + rel - start + 8) & !7);
            p
        };
        ensure!(pos <= body_end, "truncated Git index entry");
        entries.push(IndexEntry { path, mode, oid, flags, ext_flags, stat });
    }
    let (mut link, mut has_obj_ext) = (None, false);
    while pos + 8 <= body_end {
        let (sig, elen, payload_start) = (&data[pos..pos + 4], be32(data, pos + 4) as usize, pos + 8);
        let next = payload_start.checked_add(elen).context("corrupt Git index extension size")?;
        ensure!(next <= body_end, "truncated Git index extension");
        if sig == b"link" {
            ensure!(allow_link && link.is_none(), "shared Git index has its own link extension");
            ensure!(elen >= oid_len, "truncated link extension");
            let base_oid = GitOid::from_slice(&data[payload_start..payload_start + oid_len])?;
            if !base_oid.is_zero() {
                link = Some((base_oid, &data[payload_start + oid_len..next]));
            }
        } else if sig[0].is_ascii_uppercase() {
            has_obj_ext = true; // e.g. `TREE` / `REUC` can reference Git objects beyond `entries`.
        } else {
            return Ok(None); // Unknown mandatory/lowercase extension (e.g. `sdir`): fall back to Git.
        }
        pos = next;
    }
    ensure!(pos == body_end, "trailing bytes in Git index");
    Ok(Some((entries, sha, link, has_obj_ext)))
}

/// Merge a split index into its shared base, returning `None` on ambiguous path/stage clashes.
fn merge_split_entries(base: Vec<IndexEntry>, split: Vec<IndexEntry>, del: &[usize], rep: &[usize]) -> Option<Vec<IndexEntry>> {
    let mut slots: Vec<Option<IndexEntry>> = base.into_iter().map(Some).collect();
    let mut overlay = split.into_iter();
    for &i in del {
        *slots.get_mut(i)? = None;
    }
    for &i in rep {
        let slot = slots.get_mut(i)?;
        let base_e = slot.take()?;
        let mut e = overlay.next()?;
        if !e.path.is_empty() {
            return None;
        }
        e.path = base_e.path;
        *slot = Some(e);
    }
    let mut out: BTreeMap<(Vec<u8>, u16), IndexEntry> =
        slots.into_iter().flatten().map(|e| ((e.path.clone(), e.stage()), e)).collect();
    for e in overlay {
        if e.path.is_empty() {
            return None;
        }
        let mut below = e.path.clone();
        below.push(b'/');
        let has = |name: &[u8]| out.range((name.to_vec(), 0)..=(name.to_vec(), 3)).next().is_some();
        let clash = has(&e.path)
            || out.range((below.clone(), 0)..).next().is_some_and(|((n, _), _)| n.starts_with(&below))
            || e.path.iter().enumerate().any(|(i, &c)| c == b'/' && has(&e.path[..i]));
        if clash {
            return None;
        }
        out.insert((e.path.clone(), e.stage()), e);
    }
    Some(out.into_values().collect())
}

fn unix_secs(t: SystemTime) -> u32 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as u32)
}

fn read_git_index_inner(dot_git_dir: &Path, allow_skip_hash: bool) -> Result<Option<DecodedIndex>> {
    let algo = crate::git::detect_git_hash_algo_from_config(&common_git_dir(dot_git_dir))?;
    let mut f =
        fs::File::open(dot_git_dir.join("index")).with_context(|| format!("cannot read {}/index", dot_git_dir.display()))?;
    let mtime_sec = f.metadata().ok().and_then(|m| m.modified().ok()).map_or(0, unix_secs);
    let mut data = Vec::new();
    f.read_to_end(&mut data)?;
    let Some((entries, index_sha1, link, top_obj_ext)) = parse_raw_index(&data, algo, true, allow_skip_hash)? else {
        return Ok(None);
    };
    let overlay_sticky = entries.iter().any(IndexEntry::has_sticky_flag);
    let (merged, shared_base, base_sticky, base_obj_ext) = if let Some((base_oid, ewah_bytes)) = link {
        let shared = dot_git_dir.join(format!("sharedindex.{}", base_oid.to_hex()));
        let base_data = match fs::read(&shared) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", shared.display())),
        };
        let Some((base_entries, base_sha1, _, b_ext)) = parse_raw_index(&base_data, algo, false, allow_skip_hash)? else {
            return Ok(None);
        };
        if (!allow_skip_hash || !base_sha1.is_zero()) && base_sha1 != base_oid {
            return Ok(None);
        }
        let base_sticky = base_entries.iter().any(IndexEntry::has_sticky_flag);
        let (del_bits, rep_bits) = if ewah_bytes.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let (del, c1) = decode_ewah(ewah_bytes, base_entries.len())?;
            let (rep, c2) = decode_ewah(&ewah_bytes[c1..], base_entries.len())?;
            ensure!(c1 + c2 == ewah_bytes.len(), "trailing bytes in link extension");
            (del, rep)
        };
        let base_copy = (!allow_skip_hash).then(|| base_entries.clone());
        let Some(merged) = merge_split_entries(base_entries, entries, &del_bits, &rep_bits) else {
            return Ok(None);
        };
        (merged, base_copy.map(|b| (base_oid, b)), base_sticky, b_ext)
    } else {
        (entries, None, false, false)
    };
    let has_unmerged = merged.iter().any(|e| e.stage() != 0);
    let has_intent_to_add = merged.iter().any(IndexEntry::is_intent_to_add);
    let has_sticky_flags = overlay_sticky || base_sticky || merged.iter().any(IndexEntry::has_sticky_flag);
    let has_obj_ext = top_obj_ext || base_obj_ext;
    Ok(Some(DecodedIndex {
        entries: merged,
        index_sha1,
        mtime_sec,
        has_unmerged,
        has_intent_to_add,
        has_sticky_flags,
        has_obj_ext,
        shared_base,
    }))
}

/// Read and validate `<dot_git_dir>/index` (resolving and authenticating any split-index base).
/// Returns `None` on any unsupported extension, sparse-directory entry, or integrity error.
pub(crate) fn read_git_index(dot_git_dir: &Path) -> Option<DecodedIndex> {
    read_git_index_inner(dot_git_dir, false).ok().flatten()
}

/// The gitlinks (path, OID, stage) staged in `dot_git/index`, or `None` when Git must read it.
/// A damaged index returns `Err`, never an empty list.
pub(crate) fn read_gitlinks(dot_git: &Path) -> Result<Option<Vec<(String, GitOid, u8)>>> {
    let Some(dec) = read_git_index_inner(dot_git, true)? else {
        return Ok(None);
    };
    dec.entries
        .into_iter()
        .filter(IndexEntry::is_gitlink)
        .map(|e| {
            let stage = e.stage() as u8;
            let path = String::from_utf8(e.path).context("non-UTF-8 gitlink path in Git index")?;
            Ok((path, e.oid, stage))
        })
        .collect::<Result<_>>()
        .map(Some)
}

/// True iff `decoded` has no unmerged, intent-to-add, or sticky-flag entries and matches `tree`.
pub(crate) fn index_matches_tree(decoded: &DecodedIndex, tree: &BTreeMap<String, GitTreeLeaf>) -> bool {
    if decoded.has_unmerged || decoded.has_intent_to_add || decoded.has_sticky_flags || decoded.entries.len() != tree.len() {
        return false;
    }
    decoded
        .entries
        .iter()
        .zip(tree.iter())
        .all(|(e, (rel, leaf))| e.path == rel.as_bytes() && e.mode == leaf.mode && e.oid == leaf.oid)
}

fn stat_from_meta(meta: &fs::Metadata, git_mode: u32) -> [u32; 10] {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        [
            meta.ctime() as u32,
            meta.ctime_nsec() as u32,
            meta.mtime() as u32,
            meta.mtime_nsec() as u32,
            meta.dev() as u32,
            meta.ino() as u32,
            git_mode,
            meta.uid(),
            meta.gid(),
            meta.size() as u32,
        ]
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        let mut s = [0u32; 10];
        s[6] = git_mode;
        s
    }
}

fn stat_for_leaf(work_tree: &Path, rel: &str, leaf: &GitTreeLeaf, stat_hint: Option<&HashMap<String, StatEntry>>) -> [u32; 10] {
    let mut zero = [0u32; 10];
    zero[6] = leaf.mode;
    if leaf.is_gitlink() || work_tree.as_os_str().is_empty() {
        return zero;
    }
    let full = work_tree.join(rel);
    let Ok(meta) = full.symlink_metadata() else {
        return zero;
    };
    if leaf.is_symlink() {
        if !meta.is_symlink() {
            return zero;
        }
        let Ok(target) = fs::read_link(&full) else {
            return zero;
        };
        let oid =
            layr_objects::git_hash_with(leaf.oid.algo(), layr_objects::GitObjKind::Blob, target.as_os_str().as_encoded_bytes());
        return if oid == leaf.oid { stat_from_meta(&meta, leaf.mode) } else { zero };
    }
    if !meta.is_file() {
        return zero;
    }
    if let Some(hint) = stat_hint.and_then(|m| m.get(rel)) {
        let cur = StatEntry::from_meta(&meta, String::new());
        if hint.matches(&cur) && hint.git_oid == leaf.oid.to_hex() && ((cur.mode() & 0o111 != 0) == (leaf.mode == 0o100755)) {
            return stat_from_meta(&meta, leaf.mode);
        }
    }
    if crate::repo::Repo::disk_matches_tree_leaf(&full, leaf) { stat_from_meta(&meta, leaf.mode) } else { zero }
}

/// Mirror Git's `ce_smudge_racily_clean_entry`: smudge carried-over (unverified) entries whose
/// whole-second mtime is at or after the previous index mtime (or if mtime was unavailable) so
/// native `git` compares content instead of trusting a stale same-second stat. Freshly verified
/// entries keep their real `sd_size` so immediate `git diff-files` stays clean while Git's own
/// `entry.mtime >= index.mtime` check still detects same-second edits.
fn smudge_racy_entry(e: &mut IndexEntry, old_index_mtime_sec: u32) {
    if e.stat[9] != 0 && (old_index_mtime_sec == 0 || e.stat[2] >= old_index_mtime_sec) {
        e.stat[9] = 0;
    }
}

fn smudge_if_tick_changed(entries: &mut [IndexEntry], start_sec: u32) {
    if unix_secs(SystemTime::now()) != start_sec {
        for e in entries {
            smudge_racy_entry(e, start_sec);
        }
    }
}

fn encode_v2_index(
    algo: GitHashAlgo,
    entries: &[IndexEntry],
    link_ext: Option<(GitOid, &[usize], &[usize])>,
) -> (Vec<u8>, GitOid) {
    let oid_len = algo.byte_len();
    let entry_fixed = 40 + oid_len + 2;
    let mut buf = Vec::with_capacity(12 + oid_len + entries.len() * (entry_fixed + 26));
    buf.extend_from_slice(b"DIRC");
    buf.extend_from_slice(&2u32.to_be_bytes());
    buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for e in entries {
        for word in e.stat {
            buf.extend_from_slice(&word.to_be_bytes());
        }
        buf.extend_from_slice(e.oid.as_bytes());
        buf.extend_from_slice(&(e.path.len().min(0x0fff) as u16).to_be_bytes());
        buf.extend_from_slice(&e.path);
        buf.resize(buf.len() + (8 - ((entry_fixed + e.path.len()) & 7)), 0);
    }
    if let Some((base_oid, del_bits, rep_bits)) = link_ext {
        let (del, rep) = (encode_ewah(del_bits), encode_ewah(rep_bits));
        buf.extend_from_slice(b"link");
        buf.extend_from_slice(&((oid_len + del.len() + rep.len()) as u32).to_be_bytes());
        buf.extend_from_slice(base_oid.as_bytes());
        buf.extend_from_slice(&del);
        buf.extend_from_slice(&rep);
    }
    let sha = layr_objects::git_digest(algo, &buf);
    buf.extend_from_slice(sha.as_bytes());
    (buf, sha)
}

struct IndexLock {
    lock_path: PathBuf,
    index_path: PathBuf,
    file: Option<fs::File>,
}
impl IndexLock {
    fn acquire(dot_git_dir: &Path) -> Result<Self> {
        let lock_path = dot_git_dir.join("index.lock");
        let file = fs::File::options()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .with_context(|| format!("lock {}", lock_path.display()))?;
        Ok(Self { lock_path, index_path: dot_git_dir.join("index"), file: Some(file) })
    }
    fn commit(mut self, bytes: &[u8]) -> Result<()> {
        let mut f = self.file.take().unwrap();
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&self.lock_path, &self.index_path).with_context(|| format!("write {}", self.index_path.display()))
    }
}
impl Drop for IndexLock {
    fn drop(&mut self) {
        self.file.take();
        let _ = fs::remove_file(&self.lock_path);
    }
}

pub(crate) fn common_git_dir(dot_git_dir: &Path) -> PathBuf {
    fs::read_to_string(dot_git_dir.join("commondir"))
        .ok()
        .map(|raw| dot_git_dir.join(raw.trim()))
        .unwrap_or_else(|| dot_git_dir.to_path_buf())
}

fn can_write_index(dot_git_dir: &Path, work_tree: &Path) -> bool {
    let common = common_git_dir(dot_git_dir);
    let has_info_attrs = git_remotes::attributes_file_has_rules(&common.join("info/attributes"));
    !git_remotes::inspect_git_index_config(dot_git_dir).1
        && !has_info_attrs
        && !dot_git_dir.join("index").symlink_metadata().is_ok_and(|m| m.is_symlink())
        && dot_git_dir.join("index.lock").symlink_metadata().is_err()
        && (work_tree == dot_git_dir || (work_tree.is_dir() && !work_tree.join(".gitattributes").exists()))
        && !dot_git_dir.join("info/sparse-checkout").exists()
        && !common.join("info/sparse-checkout").exists()
}

/// Fast O(changed) index sync: acquires `index.lock` BEFORE reading/validating the existing index
/// so concurrent native `git add` can never be silently overwritten.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sync_git_index_from_pool(
    dot_git_dir: &Path,
    work_tree: &Path,
    pool: &ObjectPool,
    verified_prev: Option<(&str, Option<GitOid>, GitOid, bool)>,
    new_oid: &GitOid,
    new_tree_hint: Option<GitOid>,
    stat_hint: Option<&HashMap<String, StatEntry>>,
    tree_hint: Option<&BTreeMap<String, GitTreeLeaf>>,
) -> Result<Option<GitOid>> {
    if !can_write_index(dot_git_dir, work_tree) {
        return Ok(None);
    }
    let algo = new_oid.algo();
    let _pin = pool.pin_git_packs(false)?;
    let new_tree = match new_tree_hint {
        Some(t) => t,
        None => match pool.get_git_commit(new_oid) {
            Ok(c) => c.tree,
            Err(_) => return Ok(None),
        },
    };
    let wt = if work_tree != dot_git_dir && work_tree.is_dir() { work_tree } else { Path::new("") };
    let new_oid_hex = new_oid.to_hex();

    let lock = IndexLock::acquire(dot_git_dir)?;
    let start_sec = unix_secs(SystemTime::now());
    let existing = read_git_index(dot_git_dir);
    if existing.as_ref().is_some_and(|d| d.has_sticky_flags || d.entries.iter().any(|e| is_gitattributes(&e.path))) {
        return Ok(None);
    }

    if let Some((prev_hex, prev_tree_hint, prev_sha, strict)) = verified_prev {
        let prev_tree = prev_tree_hint
            .or_else(|| GitOid::from_hex(prev_hex).ok().and_then(|id| pool.get_git_commit(&id).ok().map(|c| c.tree)));
        let use_fast = match existing.as_ref() {
            Some(dec) if dec.index_sha1 == prev_sha => true,
            other => {
                evict_verified_index(dot_git_dir);
                if strict {
                    let benign = other
                        .zip(prev_tree)
                        .and_then(|(dec, pt)| {
                            crate::repo::Repo::read_git_tree_entries_from_pool(pool, &pt)
                                .ok()
                                .map(|m| index_matches_tree(dec, &m))
                        })
                        .unwrap_or(false);
                    if !benign {
                        bail!("refusing to overwrite concurrently modified Git index in {}", dot_git_dir.display());
                    }
                    true
                } else {
                    false
                }
            }
        };
        if use_fast && let Some(dec) = existing {
            if !dec.has_unmerged
                && !dec.has_intent_to_add
                && let Some(prev_tree) = prev_tree
            {
                let diff_res: Result<BTreeMap<Vec<u8>, Option<GitTreeLeaf>>> = match find_tree_diff(prev_tree, new_tree) {
                    Some(cached) => Ok(cached),
                    None => {
                        let mut m = BTreeMap::new();
                        crate::repo::Repo::diff_git_tree_entries_from_pool(
                            pool,
                            b"",
                            Some(prev_tree),
                            Some(new_tree),
                            &mut |p, _, b| {
                                m.insert(p, b.map(|(o, mode)| GitTreeLeaf::from_git_mode(mode, o)));
                                Ok(())
                            },
                        )
                        .map(|()| m)
                    }
                };
                if let Ok(diff_changes) = diff_res {
                    if diff_changes.keys().any(|k| k.contains(&0) || is_gitattributes(k)) {
                        return Ok(None);
                    }
                    let make_entry = |path: Vec<u8>, leaf: GitTreeLeaf| {
                        let rel = std::str::from_utf8(&path).unwrap_or("");
                        let stat = if rel.is_empty() {
                            let mut z = [0u32; 10];
                            z[6] = leaf.mode;
                            z
                        } else {
                            stat_for_leaf(wt, rel, &leaf, stat_hint)
                        };
                        IndexEntry { path, mode: leaf.mode, oid: leaf.oid, flags: 0, ext_flags: 0, stat }
                    };
                    let (old_mtime, mut merged) = (dec.mtime_sec, Vec::with_capacity(dec.entries.len() + diff_changes.len()));
                    let (mut ei, mut di) = (dec.entries.into_iter().peekable(), diff_changes.into_iter().peekable());
                    while let (Some(e), Some((dp, _))) = (ei.peek(), di.peek()) {
                        match e.path.cmp(dp) {
                            Ordering::Less => {
                                let mut kept = ei.next().unwrap();
                                smudge_racy_entry(&mut kept, old_mtime);
                                merged.push(kept);
                            }
                            ord => {
                                if ord == Ordering::Equal {
                                    let _ = ei.next();
                                }
                                if let (path, Some(leaf)) = di.next().unwrap() {
                                    merged.push(make_entry(path, leaf));
                                }
                            }
                        }
                    }
                    merged.extend(ei.map(|mut kept| {
                        smudge_racy_entry(&mut kept, old_mtime);
                        kept
                    }));
                    merged.extend(di.filter_map(|(p, l)| l.map(|leaf| make_entry(p, leaf))));
                    smudge_if_tick_changed(&mut merged, start_sec);
                    if let Some(sha) = write_entries_with_base(dot_git_dir, algo, lock, &merged, dec.shared_base.as_ref())? {
                        note_verified_index(dot_git_dir, sha, &new_oid_hex);
                        return Ok(Some(sha));
                    }
                }
            }
            return Ok(None);
        }
    }

    let owned_tree;
    let tree = match tree_hint {
        Some(t) => t,
        None => match crate::repo::Repo::read_git_tree_entries_from_pool(pool, &new_tree) {
            Ok(t) => {
                owned_tree = t;
                &owned_tree
            }
            Err(_) => return Ok(None),
        },
    };
    if let Some(sha) = write_tree_locked(dot_git_dir, algo, wt, lock, start_sec, existing, tree, stat_hint)? {
        note_verified_index(dot_git_dir, sha, &new_oid_hex);
        return Ok(Some(sha));
    }
    Ok(None)
}

fn freshen_shared_index(path: &Path) {
    if let Ok(f) = open_nofollow(path, true, false)
        && f.metadata().is_ok_and(|m| m.is_file())
    {
        let _ = f.set_modified(SystemTime::now());
    }
}

fn expire_old_shared_indexes(dot_git_dir: &Path, keep_oid: GitOid, custom_expire: bool) {
    if custom_expire {
        return;
    }
    let keep_name = format!("sharedindex.{}", keep_oid.to_hex());
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(SHARED_INDEX_EXPIRE_SECS)) else {
        return;
    };
    let Ok(rd) = fs::read_dir(dot_git_dir) else {
        return;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        if name.to_str().is_none_or(|s| !s.starts_with("sharedindex.") || s == keep_name) {
            continue;
        }
        let p = ent.path();
        if p.symlink_metadata().ok().filter(|m| m.is_file()).and_then(|m| m.modified().ok()).is_some_and(|mt| mt < cutoff) {
            let _ = fs::remove_file(p);
        }
    }
}

fn verify_shared_index_file(path: &Path, expected_oid: GitOid) -> bool {
    let Ok(data) = fs::read(path) else {
        return false;
    };
    parse_raw_index(&data, expected_oid.algo(), false, false)
        .ok()
        .flatten()
        .is_some_and(|(_, sha, nested, _)| nested.is_none() && sha == expected_oid)
}

fn write_entries_with_base(
    dot_git_dir: &Path,
    algo: GitHashAlgo,
    lock: IndexLock,
    entries: &[IndexEntry],
    shared_base: Option<&(GitOid, Vec<IndexEntry>)>,
) -> Result<Option<GitOid>> {
    let (split_enabled, _, custom_expire) = git_remotes::inspect_git_index_config(dot_git_dir);
    if split_enabled
        && let Some((base_oid, base)) = shared_base
        && base_oid.algo() == algo
        && base.len() >= SPLIT_MIN_ENTRIES
    {
        let (mut del_bits, mut rep_bits, mut rep_entries, mut add_entries) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut bi, mut ei) = (base.iter().enumerate().peekable(), entries.iter().peekable());
        while let (Some(&(idx, be)), Some(&e)) = (bi.peek(), ei.peek()) {
            match be.path.cmp(&e.path) {
                Ordering::Less => {
                    del_bits.push(idx);
                    bi.next();
                }
                Ordering::Greater => {
                    add_entries.push(e.clone());
                    ei.next();
                }
                Ordering::Equal => {
                    if be.mode != e.mode || be.oid != e.oid || be.stat != e.stat || be.stage() != 0 || be.is_intent_to_add() {
                        let mut rep = e.clone();
                        rep.path.clear();
                        rep_bits.push(idx);
                        rep_entries.push(rep);
                    }
                    bi.next();
                    ei.next();
                }
            }
        }
        for (idx, _) in bi {
            del_bits.push(idx);
        }
        for e in ei {
            add_entries.push(e.clone());
        }
        let limit = (base.len() / 8).clamp(SPLIT_MIN_ENTRIES, SPLIT_MAX_DELTA);
        if del_bits.len() + rep_entries.len() + add_entries.len() <= limit {
            rep_entries.extend(add_entries);
            let (bytes, sha) = encode_v2_index(algo, &rep_entries, Some((*base_oid, &del_bits, &rep_bits)));
            freshen_shared_index(&dot_git_dir.join(format!("sharedindex.{}", base_oid.to_hex())));
            lock.commit(&bytes)?;
            return Ok(Some(sha));
        }
    }
    let (full_bytes, full_oid) = encode_v2_index(algo, entries, None);
    if !split_enabled || entries.len() < SPLIT_MIN_ENTRIES {
        lock.commit(&full_bytes)?;
        return Ok(Some(full_oid));
    }
    let shared_path = dot_git_dir.join(format!("sharedindex.{}", full_oid.to_hex()));
    if verify_shared_index_file(&shared_path, full_oid) {
        freshen_shared_index(&shared_path);
    } else {
        write_file_atomic(&shared_path, &full_bytes, "sharedindex", None, true)?;
    }
    let (split_bytes, split_oid) = encode_v2_index(algo, &[], Some((full_oid, &[], &[])));
    lock.commit(&split_bytes)?;
    expire_old_shared_indexes(dot_git_dir, full_oid, custom_expire);
    Ok(Some(split_oid))
}

fn write_tree_locked(
    dot_git_dir: &Path,
    algo: GitHashAlgo,
    wt: &Path,
    lock: IndexLock,
    start_sec: u32,
    existing: Option<DecodedIndex>,
    tree: &BTreeMap<String, GitTreeLeaf>,
    stat_hint: Option<&HashMap<String, StatEntry>>,
) -> Result<Option<GitOid>> {
    if tree.keys().any(|k| k.as_bytes().contains(&0) || is_gitattributes(k.as_bytes())) {
        return Ok(None);
    }
    let existing_map: HashMap<&[u8], &IndexEntry> =
        existing.as_ref().map(|d| d.entries.iter().map(|e| (e.path.as_slice(), e)).collect()).unwrap_or_default();
    let old_mtime = existing.as_ref().map(|d| d.mtime_sec);
    let mut entries: Vec<IndexEntry> = tree
        .iter()
        .map(|(rel, leaf)| {
            if let Some(prev) = existing_map.get(rel.as_bytes())
                && prev.mode == leaf.mode
                && prev.oid == leaf.oid
                && prev.stage() == 0
                && !prev.is_intent_to_add()
                && !wt.as_os_str().is_empty()
                && wt.join(rel).symlink_metadata().ok().is_some_and(|m| stat_from_meta(&m, leaf.mode) == prev.stat)
            {
                let mut kept = (*prev).clone();
                if let Some(om) = old_mtime {
                    smudge_racy_entry(&mut kept, om);
                }
                return kept;
            }
            let stat = stat_for_leaf(wt, rel, leaf, stat_hint);
            IndexEntry { path: rel.as_bytes().to_vec(), mode: leaf.mode, oid: leaf.oid, flags: 0, ext_flags: 0, stat }
        })
        .collect();
    smudge_if_tick_changed(&mut entries, start_sec);
    write_entries_with_base(dot_git_dir, algo, lock, &entries, existing.as_ref().and_then(|d| d.shared_base.as_ref()))
}

#[cfg(test)]
pub(crate) fn write_git_index(
    dot_git_dir: &Path,
    work_tree: &Path,
    tree: &BTreeMap<String, GitTreeLeaf>,
    stat_hint: Option<&HashMap<String, StatEntry>>,
) -> Result<bool> {
    if !can_write_index(dot_git_dir, work_tree) {
        return Ok(false);
    }
    let algo = match tree.values().next().map(|l| l.oid.algo()) {
        Some(a) => a,
        None => crate::git::detect_git_hash_algo_from_config(&common_git_dir(dot_git_dir))?,
    };
    let wt = if work_tree != dot_git_dir && work_tree.is_dir() { work_tree } else { Path::new("") };
    let lock = IndexLock::acquire(dot_git_dir)?;
    let start_sec = unix_secs(SystemTime::now());
    let existing = read_git_index(dot_git_dir);
    if existing.as_ref().is_some_and(|d| d.has_sticky_flags) {
        return Ok(false);
    }
    Ok(write_tree_locked(dot_git_dir, algo, wt, lock, start_sec, existing, tree, stat_hint)?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const GITLINK: u32 = 0o160000;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn git_gitlinks(dir: &Path) -> Vec<(String, GitOid, u8)> {
        git(dir, &["ls-files", "-s", "-z"])
            .split('\0')
            .filter_map(|row| row.strip_prefix("160000 "))
            .map(|row| {
                let (meta, path) = row.split_once('\t').unwrap();
                let (oid, stage) = meta.split_once(' ').unwrap();
                (path.to_owned(), GitOid::from_hex(oid).unwrap(), stage.parse().unwrap())
            })
            .collect()
    }

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("layr-git-index-{}", uuid::Uuid::now_v7().simple()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn link(dir: &Path, path: &str, n: u8) {
        let oid = format!("{n:02x}").repeat(20);
        git(dir, &["update-index", "--add", "--cacheinfo", &format!("160000,{oid},{path}")]);
    }

    #[cfg(unix)]
    #[test]
    fn shared_gitfile_and_volume_symlink_keep_separate_indexes_and_monitors() -> Result<()> {
        use crate::{CommitOptions, Repo, git as lgit, resolve_line_git_dir};
        let tmp = Scratch::new();
        let repo = Repo::init(tmp.path(), "app")?;
        let main = repo.project_dir.join("lines/main");
        fs::write(main.join("seed"), "base")?;
        repo.commit("main", CommitOptions { message: "base".into(), ..Default::default() })?;
        let native = repo.get_line("main")?.unwrap();
        let root = tmp.path().join("volume");
        fs::create_dir(&root)?;
        fs::copy(main.join("seed"), root.join("seed"))?;
        let mut live = native.clone();
        live.name = "live".into();
        live.attached_ref = Some("refs/heads/live".into());
        live.storage_id = Some(Repo::new_line_storage_id());
        live.mount_kind = "fuse".into();
        live.path = root.display().to_string();
        live.is_attached = true;
        let dir = repo.prepare_fuse_git(&live)?;
        let hook = r"printf 'layr:7:1\0' #";
        fs::write(dir.join("config.worktree"), lgit::live_worktree_config(hook))?;
        std::os::unix::fs::symlink(&dir, root.join(".git"))?;
        repo.register_fuse_line(&live)?;
        assert_eq!(lgit::mark_index_fsmonitor_valid(&root, &dir, hook, || Ok(vec![]))?, None);
        assert_eq!(git(&root, &["ls-files", "-f"]), "h seed\n");
        assert_eq!(git(&root, &["config", "--worktree", "core.fsmonitor"]).trim(), hook);
        assert_eq!(git(&main, &["config", "core.fsmonitor"]).trim(), "false");
        assert!(!fs::read_to_string(repo.common_git().join("config"))?.contains("fsmonitor"));
        for (line, id) in [(&native, 1), (&live, 2)] {
            let path = Path::new(&line.path);
            let dg = resolve_line_git_dir(path)?;
            assert_eq!(dg, repo.line_git_dir(line).canonicalize()?);
            assert_eq!(fs::read_to_string(dg.join("layr-index-synced"))?.trim(), line.layer_heads["main"]);
            link(path, "sub", id);
            git(path, &["update-index", "--split-index"]);
            assert_eq!(read_gitlinks(&dg)?, Some(git_gitlinks(path)));
            let staged = repo.read_synced_staged_gitlinks(line, Some(&line.layer_heads["main"]))?.unwrap();
            assert_eq!(staged["sub"].as_bytes(), &[id; 20]);
        }
        Ok(())
    }

    #[test]
    fn gitlinks_match_git_for_every_index_format() {
        for (version, split) in [("2", false), ("3", false), ("4", false), ("2", true), ("4", true)] {
            let tmp = Scratch::new();
            let dir = tmp.path();
            git(dir, &["init", "-q"]);
            git(dir, &["config", "core.splitIndex", if split { "true" } else { "false" }]);
            git(dir, &["config", "splitIndex.maxPercentChange", "100"]);
            for i in 0..40 {
                fs::write(dir.join(format!("f{i:02}-{}", "x".repeat(i * 3))), format!("{i}")).unwrap();
            }
            git(dir, &["add", "."]);
            for i in 0..6 {
                link(dir, &format!("deps/mod{i}"), i + 1);
            }
            git(dir, &["update-index", "--index-version", version]);
            if split {
                git(dir, &["update-index", "--split-index"]);
            }
            git(dir, &["commit", "-qm", "base"]);
            link(dir, "deps/mod1", 0x41);
            link(dir, "deps/new", 0x42);
            git(dir, &["update-index", "--force-remove", "deps/mod3"]);
            git(dir, &["update-index", "--force-remove", "f05-xxxxxxxxxxxxxxx"]);
            git(dir, &["update-index", "--assume-unchanged", "f07-xxxxxxxxxxxxxxxxxxxxx"]);
            let ours = read_gitlinks(&dir.join(".git")).unwrap().expect("format is supported");
            assert_eq!(ours, git_gitlinks(dir), "index version {version}, split {split}");
            if split {
                let idx = fs::read(dir.join(".git/index")).unwrap();
                assert!(
                    parse_raw_index(&idx, GitHashAlgo::Sha1, true, true).unwrap().unwrap().2.is_some(),
                    "the test must exercise a split index"
                );
            }
        }
    }

    #[test]
    fn a_missing_shared_index_hands_the_read_to_git() {
        let tmp = Scratch::new();
        let dir = tmp.path();
        git(dir, &["init", "-q"]);
        git(dir, &["config", "core.splitIndex", "true"]);
        link(dir, "deps/a", 1);
        git(dir, &["update-index", "--split-index"]);
        for e in fs::read_dir(dir.join(".git")).unwrap().flatten() {
            if e.file_name().to_string_lossy().starts_with("sharedindex.") {
                fs::remove_file(e.path()).unwrap();
            }
        }
        assert!(read_gitlinks(&dir.join(".git")).unwrap().is_none());
    }

    fn ewah(bit_size: u32, words: &[u64]) -> Vec<u8> {
        let mut b = bit_size.to_be_bytes().to_vec();
        b.extend((words.len() as u32).to_be_bytes());
        for w in words {
            b.extend(w.to_be_bytes());
        }
        b.extend(0u32.to_be_bytes());
        b
    }

    #[test]
    fn ewah_bitmaps_are_bounded() {
        assert_eq!(decode_ewah(&ewah(10, &[1 | (1 << 1)]), 10).unwrap().0, (0..10).collect::<Vec<_>>());
        assert_eq!(decode_ewah(&ewah(70, &[1 << 33, 0b101]), 70).unwrap().0, vec![0, 2]);
        assert!(decode_ewah(&ewah(11, &[0]), 10).is_err());
        assert!(decode_ewah(&ewah(1, &[0])[..15], 10).is_err());
        assert!(decode_ewah(&ewah(64, &[5 << 33]), 64).is_err());
        let mut huge = ewah(1, &[]);
        huge[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(decode_ewah(&huge, 10).is_err());
    }

    fn mk_entry(name: &str) -> IndexEntry {
        IndexEntry { path: name.as_bytes().to_vec(), mode: GITLINK, oid: GitOid::ZERO, flags: 0, ext_flags: 0, stat: [0; 10] }
    }

    #[test]
    fn a_split_entry_that_clashes_with_a_path_hands_the_read_to_git() {
        let list = |names: &[&str]| names.iter().map(|n| mk_entry(n)).collect::<Vec<_>>();
        for (base, added) in [(&["a"][..], "a/b"), (&["a/b"][..], "a"), (&["a"][..], "a"), (&["x/y/z"][..], "x/y")] {
            assert!(merge_split_entries(list(base), list(&[added]), &[], &[]).is_none(), "{base:?} + {added}");
        }
        let merged = merge_split_entries(list(&["a", "ab/c"]), list(&["a.b", "b"]), &[], &[]).unwrap();
        assert_eq!(
            merged.iter().map(|e| String::from_utf8_lossy(&e.path).into_owned()).collect::<Vec<_>>(),
            ["a", "a.b", "ab/c", "b"]
        );
    }

    fn v4_index(varint: &[u8]) -> Vec<u8> {
        let mut b = b"DIRC".to_vec();
        b.extend(4u32.to_be_bytes());
        b.extend(1u32.to_be_bytes());
        let mut fixed = [0u8; 62];
        fixed[24..28].copy_from_slice(&GITLINK.to_be_bytes());
        fixed[60..62].copy_from_slice(&1u16.to_be_bytes());
        b.extend(fixed);
        b.extend(varint);
        b.extend(b"a\0");
        b.extend([0u8; 20]);
        b
    }

    #[test]
    fn malformed_v4_path_prefixes_are_errors() {
        assert!(parse_raw_index(&v4_index(&[0]), GitHashAlgo::Sha1, true, true).unwrap().is_some());
        assert!(parse_raw_index(&v4_index(&[1]), GitHashAlgo::Sha1, true, true).is_err());
        assert!(parse_raw_index(&v4_index(&[0xff; 12]), GitHashAlgo::Sha1, true, true).is_err());
    }

    #[test]
    fn an_added_split_entry_without_a_name_hands_the_read_to_git() {
        let list = |names: &[&str]| names.iter().map(|n| mk_entry(n)).collect::<Vec<_>>();
        assert!(merge_split_entries(list(&["a"]), list(&[""]), &[], &[]).is_none());
    }

    #[test]
    fn a_damaged_index_is_an_error() {
        let tmp = Scratch::new();
        git(tmp.path(), &["init", "-q"]);
        fs::write(tmp.path().join("a"), "a").unwrap();
        git(tmp.path(), &["add", "a"]);
        let path = tmp.path().join(".git/index");
        let mut bytes = fs::read(&path).unwrap();
        bytes[20] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert!(read_gitlinks(&tmp.path().join(".git")).is_err());
    }

    #[test]
    fn pure_rust_index_full_and_split_delta_match_native_git() {
        let tmp = Scratch::new();
        let dir = tmp.path();
        git(dir, &["init", "-q"]);
        git(dir, &["config", "core.checkStat", "minimal"]);
        git(dir, &["config", "core.splitIndex", "true"]);
        let mut tree = BTreeMap::new();
        for i in 0..80 {
            let name = format!("f_{i:03}.txt");
            let body = format!("content {i:03}\n");
            fs::write(dir.join(&name), &body).unwrap();
            let oid = layr_objects::git_hash(layr_objects::GitObjKind::Blob, body.as_bytes());
            tree.insert(name, GitTreeLeaf::from_git_mode(0o100644, oid));
        }
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "init"]);
        let dg = dir.join(".git");

        let dec = read_git_index(&dg).expect("decode native git index");
        assert!(index_matches_tree(&dec, &tree));

        fs::remove_file(dg.join("index")).unwrap();
        assert!(write_git_index(&dg, dir, &tree, None).unwrap());
        assert_eq!(git(dir, &["diff-files", "--name-only"]).trim(), "");
        assert_eq!(git(dir, &["status", "--porcelain"]).trim(), "");
        assert_eq!(git(dir, &["diff-index", "--cached", "--name-only", "HEAD"]).trim(), "");
        let dec2 = read_git_index(&dg).expect("decode rust split index");
        assert!(dec2.shared_base.is_some());
        assert!(index_matches_tree(&dec2, &tree));

        fs::write(dir.join("f_020.txt"), "CONTENT 020\n").unwrap();
        fs::write(dir.join("f_010.txt"), "modified 10\n").unwrap();
        tree.insert(
            "f_010.txt".into(),
            GitTreeLeaf::from_git_mode(0o100644, layr_objects::git_hash(layr_objects::GitObjKind::Blob, b"modified 10\n")),
        );
        fs::write(dir.join("f_099.txt"), "added 99\n").unwrap();
        tree.insert(
            "f_099.txt".into(),
            GitTreeLeaf::from_git_mode(0o100644, layr_objects::git_hash(layr_objects::GitObjKind::Blob, b"added 99\n")),
        );
        fs::remove_file(dir.join("f_050.txt")).unwrap();
        tree.remove("f_050.txt");
        assert!(write_git_index(&dg, dir, &tree, None).unwrap());
        assert!(
            git(dir, &["diff-files", "--name-only"]).lines().any(|l| l.trim() == "f_020.txt"),
            "same-second same-size edit must NOT be hidden from git"
        );
        let staged = git(dir, &["diff-index", "--cached", "--name-status", "HEAD"]);
        assert!(staged.contains("M\tf_010.txt"), "{staged}");
        assert!(staged.contains("A\tf_099.txt"), "{staged}");
        assert!(staged.contains("D\tf_050.txt"), "{staged}");
        assert!(read_git_index(&dg).is_some_and(|d| index_matches_tree(&d, &tree)));

        git(dir, &["update-index", "--skip-worktree", "f_001.txt"]);
        assert!(!write_git_index(&dg, dir, &tree, None).unwrap(), "must fall back to Git when skip-worktree is set");
        git(dir, &["update-index", "--no-skip-worktree", "f_001.txt"]);
        git(dir, &["update-index", "--assume-unchanged", "f_002.txt"]);
        assert!(!write_git_index(&dg, dir, &tree, None).unwrap(), "must fall back to Git when assume-unchanged is set");
        git(dir, &["update-index", "--no-assume-unchanged", "f_002.txt"]);

        git(dir, &["config", "core.splitIndex", "false"]);
        assert!(write_git_index(&dg, dir, &tree, None).unwrap());
        assert!(read_git_index(&dg).unwrap().shared_base.is_none());

        let bad_ewah = [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 1, 0, 0, 0, 0, 0x7f, 0xff, 0xff, 0xff, 0, 0, 0, 0];
        assert!(decode_ewah(&bad_ewah, 80).is_err());
    }

    #[test]
    fn pure_rust_sha256_index_v3_v4_and_split_match_native_git() {
        for version in [2, 3, 4] {
            let tmp = Scratch::new();
            let dir = tmp.path();
            git(dir, &["init", "-q", "--object-format=sha256", "-b", "main"]);
            git(dir, &["config", "core.checkStat", "minimal"]);
            git(dir, &["config", "index.version", &version.to_string()]);
            let mut tree = BTreeMap::new();
            for i in 0..24 {
                let name = format!("dir_{}/file_{i:02}.txt", i % 3);
                let path = dir.join(&name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let body = format!("sha256-v{version}-body-{i}\n");
                fs::write(&path, &body).unwrap();
                let oid = layr_objects::git_hash_with(GitHashAlgo::Sha256, layr_objects::GitObjKind::Blob, body.as_bytes());
                tree.insert(name, GitTreeLeaf::from_git_mode(0o100644, oid));
            }
            git(dir, &["add", "."]);
            git(dir, &["commit", "-q", "-m", &format!("v{version}")]);
            let dg = dir.join(".git");
            let dec = read_git_index(&dg).expect("decode native SHA-256 index");
            assert!(index_matches_tree(&dec, &tree), "native SHA-256 index v{version} mismatch");

            if version == 2 {
                git(dir, &["config", "core.splitIndex", "true"]);
                fs::remove_file(dg.join("index")).unwrap();
                assert!(write_git_index(&dg, dir, &tree, None).unwrap());
                assert_eq!(git(dir, &["status", "--porcelain"]).trim(), "");
                assert_eq!(git(dir, &["diff-index", "--cached", "--name-only", "HEAD"]).trim(), "");
                let dec_split = read_git_index(&dg).expect("decode pure-Rust SHA-256 split index");
                assert!(dec_split.shared_base.is_some());
                assert!(index_matches_tree(&dec_split, &tree));
                // Overlay delta on top of SHA-256 shared base.
                fs::write(dir.join("dir_0/file_00.txt"), "sha256-updated\n").unwrap();
                let oid2 = layr_objects::git_hash_with(GitHashAlgo::Sha256, layr_objects::GitObjKind::Blob, b"sha256-updated\n");
                tree.insert("dir_0/file_00.txt".into(), GitTreeLeaf::from_git_mode(0o100644, oid2));
                assert!(write_git_index(&dg, dir, &tree, None).unwrap());
                assert_eq!(git(dir, &["diff", "--name-only"]).trim(), "");
                let staged = git(dir, &["diff-index", "--cached", "--name-status", "HEAD"]);
                assert!(staged.contains("M\tdir_0/file_00.txt"), "{staged}");
                assert!(read_git_index(&dg).is_some_and(|d| index_matches_tree(&d, &tree)));
            }
        }
    }
}
