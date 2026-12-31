//! Git pack files (pack v2 with index v2): the pool's packed Git objects and direct reads
//! from a source repository during import.
//!
//! The pool keeps packs in `git/pack/`, inside the same objects directory that line `.git`
//! folders list in `objects/info/alternates`, so Git reads them with no extra configuration.
//! Every object read through [`GitPackSet::read`] is hashed and compared with its ID, the same
//! check that loose reads do. Pack data is untrusted input: the index checksum and every offset
//! are checked when a pack opens, preallocation from unverified sizes is capped, one read
//! holds at most [`MAX_PACKED_OBJECT`] bytes per buffer, the delta caches of all packs share one
//! [`DELTA_CACHE_BYTES`] budget, and delta chains are resolved iteratively with a depth limit and
//! a cycle check.

use crate::fsutil::opt_io;
use crate::git_codec::{GitHasher, GitObjKind, git_digest, git_hash_with};
use crate::id::{GitHashAlgo, GitOid};
use anyhow::{Context, Result, anyhow, bail};
use flate2::{Compression, Crc, Decompress, FlushDecompress, Status, write::ZlibEncoder};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};
use std::time::SystemTime;

const IDX_MAGIC: [u8; 4] = [0xff, b't', b'O', b'c'];
const IDX_HEADER: usize = 8 + 256 * 4;
const PACK_HEADER: u64 = 12;
const OBJ_COMMIT: u8 = 1;
const OBJ_TREE: u8 = 2;
const OBJ_BLOB: u8 = 3;
const OBJ_TAG: u8 = 4;
const OBJ_OFS_DELTA: u8 = 6;
const OBJ_REF_DELTA: u8 = 7;
/// Git itself refuses chains deeper than this.
const MAX_DELTA_CHAIN: usize = 10_000;
/// One read covers the header, delta base and the start of the zlib stream of most entries.
const ENTRY_HEAD_BYTES: usize = 4096;
/// Resolved delta bases kept by all packs in the process together.
const DELTA_CACHE_BYTES: usize = 64 << 20;
static DELTA_CACHE_TOTAL: AtomicUsize = AtomicUsize::new(0);
/// Sizes come from pack bytes; larger buffers grow as real data arrives.
const MAX_PREALLOC: usize = 1 << 20;
/// The largest object, delta, or sum of buffered deltas one pack read holds in memory. An import
/// takes larger objects through `git cat-file` instead (see [`ObjectTooLarge`]).
pub const MAX_PACKED_OBJECT: usize = 64 << 20;

/// A pack read refused because it would hold more than its limit in memory. Checked against the
/// sizes in the pack before any data is inflated.
#[derive(Debug)]
pub struct ObjectTooLarge {
    pub what: String,
    pub size: u64,
    pub limit: usize,
}

impl std::fmt::Display for ObjectTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} needs {} bytes, over the {}-byte limit for packed reads", self.what, self.size, self.limit)
    }
}

impl std::error::Error for ObjectTooLarge {}

fn too_large(what: impl FnOnce() -> String, size: u64, limit: usize) -> Result<()> {
    if size > limit as u64 {
        return Err(ObjectTooLarge { what: what(), size, limit }.into());
    }
    Ok(())
}

fn kind_code(kind: GitObjKind) -> u8 {
    match kind {
        GitObjKind::Commit => OBJ_COMMIT,
        GitObjKind::Tree => OBJ_TREE,
        GitObjKind::Blob => OBJ_BLOB,
        GitObjKind::Tag => OBJ_TAG,
    }
}

fn code_kind(code: u8) -> Option<GitObjKind> {
    Some(match code {
        OBJ_COMMIT => GitObjKind::Commit,
        OBJ_TREE => GitObjKind::Tree,
        OBJ_BLOB => GitObjKind::Blob,
        OBJ_TAG => GitObjKind::Tag,
        _ => return None,
    })
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

/// A whole object read from a pack: its kind and inflated body.
pub type GitObject = (GitObjKind, Vec<u8>);

/// Where a REF_DELTA base was found outside the entry's own pack.
pub enum Located {
    Packed(Arc<GitPack>, u64),
    Whole(GitObject),
}

/// A pack that holds an object, and the object's offset in it.
type PackHit = (Arc<GitPack>, u64);

/// Finds a REF_DELTA base that is not in the pack being read.
pub type LocateBase<'a> = &'a dyn Fn(&GitOid) -> Result<Option<Located>>;

/// Charge even an empty base. Keep its reservation until the last reader drops it.
struct CachedBase(GitObjKind, Vec<u8>);

impl Drop for CachedBase {
    fn drop(&mut self) {
        DELTA_CACHE_TOTAL.fetch_sub(self.1.len().max(128), Ordering::Relaxed);
    }
}

type DeltaCache = HashMap<u64, Arc<CachedBase>>;

/// One `pack-<hash>.pack` with its `.idx`, the index held in memory and searched in place.
pub struct GitPack {
    idx_path: PathBuf,
    pack_path: PathBuf,
    algo: GitHashAlgo,
    file: File,
    idx: Vec<u8>,
    count: usize,
    pack_len: u64,
    limit: usize,
    cache: [RwLock<DeltaCache>; 16],
}

impl std::fmt::Debug for GitPack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitPack").field("pack", &self.pack_path).field("algo", &self.algo).field("count", &self.count).finish()
    }
}

/// The entries whose object ID starts with `first`, from the fanout table.
fn idx_bucket(idx: &[u8], first: u8) -> std::ops::Range<usize> {
    let end = |i: usize| be32(idx, 8 + i * 4) as usize;
    let first = first as usize;
    (if first == 0 { 0 } else { end(first - 1) })..end(first)
}

/// The object ID of entry `i`.
fn idx_oid(idx: &[u8], oid_len: usize, i: usize) -> &[u8] {
    &idx[IDX_HEADER + i * oid_len..IDX_HEADER + i * oid_len + oid_len]
}

/// The pack offset of entry `i`. Large offsets are read only from the 64-bit table, which ends
/// `2 * oid_len` bytes before the end of the index (the pack and index checksums).
fn idx_offset(idx: &[u8], oid_len: usize, count: usize, i: usize) -> Option<u64> {
    let at32 = count.checked_mul(oid_len + 4)?.checked_add(IDX_HEADER)?.checked_add(i.checked_mul(4)?)?;
    let off32 = u32::from_be_bytes(idx.get(at32..at32.checked_add(4)?)?.try_into().ok()?);
    if off32 & 0x8000_0000 == 0 {
        return Some(off32 as u64);
    }
    let at =
        ((off32 & 0x7fff_ffff) as usize).checked_mul(8)?.checked_add(count.checked_mul(oid_len + 8)?.checked_add(IDX_HEADER)?)?;
    idx.get(at..at.checked_add(8)?.min(idx.len().checked_sub(2 * oid_len)?))
        .filter(|b| b.len() == 8)
        .map(|b| u64::from_be_bytes(b.try_into().unwrap()))
}

impl GitPack {
    /// Open `<name>.idx` and its `<name>.pack` (SHA-1).
    #[cfg(test)]
    pub fn open(idx_path: &Path) -> Result<Self> {
        Self::open_with(idx_path, GitHashAlgo::Sha1, MAX_PACKED_OBJECT)
    }

    /// [`Self::open`] with a different in-memory limit for reads (SHA-1).
    #[cfg(test)]
    pub fn open_limited(idx_path: &Path, limit: usize) -> Result<Self> {
        Self::open_with(idx_path, GitHashAlgo::Sha1, limit)
    }

    /// Open `<name>.idx` and its `<name>.pack` with explicit hash algorithm and read limit.
    /// Checks the index size against the pack's object count before reading it, then the index
    /// checksum, the fanout, the order of object IDs, and that every offset points into the pack.
    pub fn open_with(idx_path: &Path, algo: GitHashAlgo, limit: usize) -> Result<Self> {
        let oid_len = algo.byte_len();
        let pack_path = idx_path.with_extension("pack");
        let file = File::open(&pack_path).with_context(|| format!("open {}", pack_path.display()))?;
        let pack_len = file.metadata()?.len();
        if pack_len < PACK_HEADER + oid_len as u64 {
            bail!("truncated Git pack {}", pack_path.display());
        }
        let mut head = [0u8; 12];
        let mut tail = [0u8; 32];
        read_at(&file, 0, &mut head)?;
        read_at(&file, pack_len - oid_len as u64, &mut tail[..oid_len])?;
        if &head[..4] != b"PACK" || be32(&head, 4) != 2 {
            bail!("unsupported Git pack {}", pack_path.display());
        }
        let count = be32(&head, 8) as usize;
        // Every entry takes at least two bytes, so the count is bounded by the pack size.
        let bad_count = || anyhow!("Git pack {} claims {count} objects", pack_path.display());
        if count as u64 > pack_len / 2 {
            return Err(bad_count());
        }
        let small = count.checked_mul(oid_len + 8).and_then(|n| n.checked_add(IDX_HEADER + 2 * oid_len)).ok_or_else(bad_count)?;
        let largest = count.checked_mul(8).and_then(|n| n.checked_add(small)).ok_or_else(bad_count)?;
        let idx_file = File::open(idx_path).with_context(|| format!("open {}", idx_path.display()))?;
        let idx_len = idx_file.metadata()?.len();
        if idx_len < small as u64 || idx_len > largest as u64 || !(idx_len - small as u64).is_multiple_of(8) {
            bail!("Git pack index {} has {idx_len} bytes, which does not fit {count} objects", idx_path.display());
        }
        let mut idx = Vec::with_capacity(MAX_PREALLOC.min(idx_len as usize));
        (&idx_file).take(idx_len + 1).read_to_end(&mut idx).with_context(|| format!("read {}", idx_path.display()))?;
        if idx.len() as u64 != idx_len || idx[..4] != IDX_MAGIC || be32(&idx, 4) != 2 {
            bail!("unsupported Git pack index {}", idx_path.display());
        }
        let (body, sum) = idx.split_at(idx.len() - oid_len);
        if git_digest(algo, body).as_bytes() != sum {
            bail!("Git pack index {} fails its checksum", idx_path.display());
        }
        let fan = |i: usize| be32(&idx, 8 + i * 4) as usize;
        // Monotonic and ending at `count`, so every bucket, used or not, stays inside the ID table.
        if (1..256).any(|i| fan(i) < fan(i - 1)) {
            bail!("corrupt fanout in {}", idx_path.display());
        }
        if fan(255) != count {
            bail!("Git pack {} does not match its index", pack_path.display());
        }
        if tail[..oid_len] != idx[idx.len() - 2 * oid_len..idx.len() - oid_len] {
            bail!("Git pack {} checksum does not match its index", pack_path.display());
        }
        for i in 0..count {
            let oid = idx_oid(&idx, oid_len, i);
            if !idx_bucket(&idx, oid[0]).contains(&i) {
                bail!("corrupt fanout in {}", idx_path.display());
            }
            if i > 0 && idx_oid(&idx, oid_len, i - 1) >= oid {
                bail!("unsorted object IDs in {}", idx_path.display());
            }
            let off =
                idx_offset(&idx, oid_len, count, i).ok_or_else(|| anyhow!("corrupt large offset in {}", idx_path.display()))?;
            if off < PACK_HEADER || off >= pack_len - oid_len as u64 {
                bail!("offset {off} outside the pack in {}", idx_path.display());
            }
        }
        Ok(Self {
            idx_path: idx_path.to_path_buf(),
            pack_path,
            algo,
            file,
            idx,
            count,
            pack_len,
            limit,
            cache: std::array::from_fn(|_| RwLock::default()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.pack_path
    }

    pub fn algo(&self) -> GitHashAlgo {
        self.algo
    }

    /// Number of objects in the pack.
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Every object ID the index lists, in index order.
    pub fn oids(&self) -> impl Iterator<Item = GitOid> + '_ {
        let oid_len = self.algo.byte_len();
        (0..self.count).map(move |i| GitOid::from_slice(idx_oid(&self.idx, oid_len, i)).expect("validated index oid"))
    }

    fn position(&self, oid: &GitOid) -> Option<usize> {
        if oid.algo() != self.algo {
            return None;
        }
        let oid_bytes = oid.as_bytes();
        let oid_len = self.algo.byte_len();
        let mut slice = idx_bucket(&self.idx, oid_bytes[0]);
        while slice.start < slice.end {
            let mid = (slice.start + slice.end) / 2;
            match idx_oid(&self.idx, oid_len, mid).cmp(oid_bytes) {
                std::cmp::Ordering::Equal => return Some(mid),
                std::cmp::Ordering::Less => slice.start = mid + 1,
                std::cmp::Ordering::Greater => slice.end = mid,
            }
        }
        None
    }

    /// The pack offset of `oid`, by binary search in the index.
    pub fn find(&self, oid: &GitOid) -> Option<u64> {
        // `open` checked every offset, so this never falls back.
        self.position(oid).map(|i| idx_offset(&self.idx, self.algo.byte_len(), self.count, i).unwrap_or(u64::MAX))
    }

    fn shard_idx(at: u64) -> usize {
        ((at >> 4) as usize) & 15
    }

    fn cached(&self, at: u64) -> Option<Arc<CachedBase>> {
        self.cache[Self::shard_idx(at)].read().unwrap_or_else(|e| e.into_inner()).get(&at).cloned()
    }

    /// Keep a resolved base. All packs share [`DELTA_CACHE_BYTES`]: when it is full this pack
    /// drops its own entries, and the base is not kept if that does not make room.
    /// Charge at least 128 bytes so even empty bases consume cache budget.
    fn remember(&self, at: u64, kind: GitObjKind, body: &[u8]) {
        let n = body.len().max(128);
        if n > DELTA_CACHE_BYTES / 8 {
            return;
        }
        let idx = Self::shard_idx(at);
        let mut cache = self.cache[idx].write().unwrap_or_else(|e| e.into_inner());
        if cache.contains_key(&at) {
            return;
        }
        let reserve = || {
            DELTA_CACHE_TOTAL
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |total| (total + n <= DELTA_CACHE_BYTES).then_some(total + n))
                .is_ok()
        };
        if !reserve() {
            *cache = DeltaCache::default();
            if !reserve() {
                drop(cache);
                for (i, sh) in self.cache.iter().enumerate() {
                    if i != idx {
                        *sh.write().unwrap_or_else(|e| e.into_inner()) = DeltaCache::default();
                    }
                }
                cache = self.cache[idx].write().unwrap_or_else(|e| e.into_inner());
                if cache.contains_key(&at) || !reserve() {
                    return;
                }
            }
        }
        cache.insert(at, Arc::new(CachedBase(kind, body.to_vec())));
    }

    /// True while both `.idx` and `.pack` still exist at their pool paths (matching dev/ino on Unix
    /// so unlinked, renamed, or externally hard-linked packs are never trusted after pack GC).
    fn is_at_path(&self) -> bool {
        if !self.idx_path.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let (Ok(fm), Ok(pm)) = (self.file.metadata(), fs::metadata(&self.pack_path)) else {
                return false;
            };
            pm.is_file() && fm.dev() == pm.dev() && fm.ino() == pm.ino()
        }
        #[cfg(not(unix))]
        {
            self.pack_path.is_file()
        }
    }

    fn parse_entry_header(&self, at: u64, head: &mut [u8]) -> Result<(EntryBase, u64, usize, usize)> {
        let oid_len = self.algo.byte_len();
        let end = self.pack_len - oid_len as u64;
        if at < PACK_HEADER || at >= end {
            bail!("Git pack entry offset {at} outside {}", self.pack_path.display());
        }
        let corrupt = || anyhow!("corrupt entry header at {at} in {}", self.pack_path.display());
        let len = (end - at).min(head.len() as u64) as usize;
        let head = &mut head[..len];
        read_at(&self.file, at, head)?;
        let code = (head[0] >> 4) & 7;
        let mut size = (head[0] & 0x0f) as u64;
        let (mut used, mut shift) = (1, 4);
        while head[used - 1] & 0x80 != 0 {
            if shift > 57 {
                return Err(corrupt());
            }
            size |= ((*head.get(used).ok_or_else(corrupt)? & 0x7f) as u64) << shift;
            shift += 7;
            used += 1;
        }
        let base = match code {
            OBJ_OFS_DELTA => {
                let mut back = (*head.get(used).ok_or_else(corrupt)? & 0x7f) as u64;
                used += 1;
                while head[used - 1] & 0x80 != 0 {
                    if back >= 1 << 56 {
                        return Err(corrupt());
                    }
                    back = ((back + 1) << 7) | (*head.get(used).ok_or_else(corrupt)? & 0x7f) as u64;
                    used += 1;
                }
                if back == 0 || back > at - PACK_HEADER {
                    return Err(corrupt());
                }
                EntryBase::Offset(back)
            }
            OBJ_REF_DELTA => {
                let oid = head.get(used..used + oid_len).ok_or_else(corrupt)?;
                used += oid_len;
                EntryBase::Ref(GitOid::from_slice(oid)?)
            }
            c => EntryBase::Whole(
                code_kind(c).ok_or_else(|| anyhow!("unknown Git pack entry type {c} at {at} in {}", self.pack_path.display()))?,
            ),
        };
        Ok((base, size, used, len))
    }

    /// Return the uncompressed object size at `at` without inflating whole entries or resolving delta bases.
    pub(crate) fn entry_size(&self, at: u64) -> Result<u64> {
        let end = self.pack_len - self.algo.byte_len() as u64;
        let mut head = [0u8; 128];
        let (base, size, used, len) = self.parse_entry_header(at, &mut head)?;
        too_large(|| format!("pack entry at {at} in {}", self.pack_path.display()), size, self.limit)?;
        if matches!(base, EntryBase::Whole(_)) {
            return Ok(size);
        }
        let mut dec = Decompress::new(true);
        let mut prefix = [0u8; 32];
        let mut in_off = at + used as u64;
        let mut chunk = [0u8; 512];
        let mut avail = len - used;
        chunk[..avail].copy_from_slice(&head[used..len]);
        let mut fed = 0usize;
        const MAX_HEADER_IN: usize = 4096;
        loop {
            let before_in = dec.total_in();
            let before_out = dec.total_out() as usize;
            let status = dec.decompress(&chunk[..avail], &mut prefix[before_out..], FlushDecompress::None)?;
            let out_len = dec.total_out() as usize;
            let mut pos = 0;
            if delta_size(&prefix[..out_len], &mut pos).is_ok()
                && let Ok(dst) = delta_size(&prefix[..out_len], &mut pos)
            {
                too_large(|| format!("delta target at {at} in {}", self.pack_path.display()), dst as u64, self.limit)?;
                return Ok(dst as u64);
            }
            if out_len == prefix.len() || matches!(status, Status::StreamEnd) {
                bail!("corrupt Git delta size header at {at} in {}", self.pack_path.display());
            }
            let consumed = (dec.total_in() - before_in) as usize;
            in_off += consumed as u64;
            fed += consumed;
            if fed >= MAX_HEADER_IN || in_off >= end {
                bail!("Git delta header exceeded bounded prefix at {at} in {}", self.pack_path.display());
            }
            let rem = avail - consumed;
            chunk.copy_within(consumed..avail, 0);
            let next_file_off = in_off + rem as u64;
            let file_left = end.saturating_sub(next_file_off) as usize;
            let want = (chunk.len() - rem).min(file_left).min(MAX_HEADER_IN - fed);
            if want == 0 {
                bail!("truncated Git delta header at {at} in {}", self.pack_path.display());
            }
            read_at(&self.file, next_file_off, &mut chunk[rem..rem + want])?;
            avail = rem + want;
        }
    }

    /// Read one entry from the pack, using a thread-local zlib decompressor and stack header buffer.
    fn read_entry(&self, at: u64, limit: usize) -> Result<(EntryBase, Vec<u8>)> {
        let end = self.pack_len - self.algo.byte_len() as u64;
        let mut head = [0u8; ENTRY_HEAD_BYTES];
        let (base, size, used, len) = self.parse_entry_header(at, &mut head)?;
        too_large(|| format!("pack entry at {at} in {}", self.pack_path.display()), size, limit.min(self.limit))?;
        let size = usize::try_from(size)?;
        let out = inflate_pack_entry(&self.file, at, end, &head[..len], used, size, &self.pack_path)?;
        Ok((base, out))
    }
}

enum EntryBase {
    Whole(GitObjKind),
    Offset(u64),
    Ref(GitOid),
}

/// Read the object at `offset` in `pack`, resolving its delta chain without recursion. A
/// REF_DELTA base is looked up in the entry's own pack first, then through `locate`. The whole
/// chain, across packs, is limited to [`MAX_DELTA_CHAIN`] entries and may not visit an entry
/// twice. The caller verifies the object ID.
fn read_packed(pack: &Arc<GitPack>, offset: u64, locate: LocateBase<'_>, limit: usize) -> Result<GitObject> {
    let mut deltas: Vec<(Arc<GitPack>, u64, Vec<u8>)> = Vec::new();
    let mut seen: HashSet<(usize, u64)> = HashSet::new();
    let (mut cur, mut at, mut buffered) = (pack.clone(), offset, 0u64);
    let (kind, mut body) = loop {
        if deltas.len() > MAX_DELTA_CHAIN {
            bail!("Git delta chain too deep in {}", cur.pack_path.display());
        }
        if !seen.insert((Arc::as_ptr(&cur) as usize, at)) {
            bail!("Git delta cycle at {at} in {}", cur.pack_path.display());
        }
        if let Some(hit) = cur.cached(at) {
            too_large(|| "cached delta base".to_string(), hit.1.len() as u64, limit)?;
            break (hit.0, hit.1.clone());
        }
        let (base, data) = cur.read_entry(at, limit)?;
        if !matches!(base, EntryBase::Whole(_)) {
            buffered += data.len() as u64;
            too_large(|| format!("delta chain from {offset} in {}", pack.pack_path.display()), buffered, limit)?;
        }
        match base {
            EntryBase::Whole(kind) => {
                if !deltas.is_empty() {
                    cur.remember(at, kind, &data);
                }
                break (kind, data);
            }
            EntryBase::Offset(back) => {
                deltas.push((cur.clone(), at, data));
                at -= back;
            }
            EntryBase::Ref(base) => {
                deltas.push((cur.clone(), at, data));
                let found = match cur.find(&base) {
                    Some(off) => Located::Packed(cur.clone(), off),
                    None => locate(&base)?.ok_or_else(|| anyhow!("missing Git delta base {base}"))?,
                };
                match found {
                    Located::Packed(p, off) => {
                        cur = p;
                        at = off;
                    }
                    Located::Whole(obj) => break obj,
                }
            }
        }
    };
    let last = deltas.len();
    for (i, (entry_pack, entry_at, delta)) in deltas.into_iter().rev().enumerate() {
        body = apply_delta(&body, &delta, limit)?;
        // A resolved delta that serves as a base for later reads is worth keeping.
        if i + 1 < last {
            entry_pack.remember(entry_at, kind, &body);
        }
    }
    Ok((kind, body))
}

/// Read `oid` at `hit` and verify that its content has that ID.
fn read_verified(oid: &GitOid, hit: &PackHit, locate: LocateBase<'_>, limit: usize) -> Result<GitObject> {
    let (pack, offset) = hit;
    let (kind, body) = read_packed(pack, *offset, locate, limit).with_context(|| format!("read Git object {oid}"))?;
    if git_hash_with(oid.algo(), kind, &body) != *oid {
        bail!("git object integrity failure for {oid} in {}", pack.pack_path.display());
    }
    Ok((kind, body))
}

/// The first of `packs` that holds `oid`.
fn find_in<'a>(packs: impl IntoIterator<Item = &'a Arc<GitPack>>, oid: &GitOid) -> Option<PackHit> {
    packs.into_iter().find_map(|p| p.find(oid).map(|at| (p.clone(), at)))
}

/// The sorted `.idx` file names in `dir`. A missing directory has none; any other error fails closed.
fn idx_names(dir: &Path) -> Result<Vec<OsString>> {
    let list = || format!("list {}", dir.display());
    let mut names = Vec::new();
    for entry in opt_io(fs::read_dir(dir)).with_context(list)?.into_iter().flatten() {
        let name = entry.with_context(list)?.file_name();
        if Path::new(&name).extension().is_some_and(|x| x == "idx") {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

fn inflate_pack_entry(
    file: &File,
    at: u64,
    end: u64,
    head: &[u8],
    used: usize,
    size: usize,
    pack_path: &Path,
) -> Result<Vec<u8>> {
    thread_local! { static INFLATE: std::cell::RefCell<Decompress> = std::cell::RefCell::new(Decompress::new(true)); }
    INFLATE.with(|cell| {
        let mut dec = cell.borrow_mut();
        dec.reset(true);
        let (mut out, mut pos, mut chunk, mut inp, mut in_off) =
            (Vec::with_capacity(size.min(MAX_PREALLOC)), at + head.len() as u64, [0u8; 8192], &head[used..], 0usize);
        loop {
            if in_off == inp.len() && pos < end {
                let want = (end - pos).min(chunk.len() as u64) as usize;
                let n = pread(file, &mut chunk[..want], pos)?;
                if n == 0 {
                    bail!("unexpected end of Git pack {}", pack_path.display());
                }
                pos += n as u64;
                inp = &chunk[..n];
                in_off = 0;
            }
            if out.len() == out.capacity() {
                out.reserve(size.saturating_sub(out.len()).clamp(64, MAX_PREALLOC));
            }
            let (before_in, before_out) = (dec.total_in(), dec.total_out());
            let status = dec
                .decompress_vec(&inp[in_off..], &mut out, FlushDecompress::None)
                .with_context(|| format!("inflate entry at {at} in {}", pack_path.display()))?;
            in_off += (dec.total_in() - before_in) as usize;
            if out.len() > size {
                bail!("Git pack entry at {at} has the wrong size in {}", pack_path.display());
            }
            match status {
                Status::StreamEnd => break,
                Status::Ok | Status::BufError
                    if dec.total_in() == before_in && dec.total_out() == before_out && in_off == inp.len() && pos >= end =>
                {
                    bail!("inflate entry at {at} in {}: unexpected EOF", pack_path.display())
                }
                Status::Ok | Status::BufError => {}
            }
        }
        if out.len() != size {
            bail!("Git pack entry at {at} has the wrong size in {}", pack_path.display());
        }
        Ok(out)
    })
}

#[cfg(unix)]
fn pread(file: &File, buf: &mut [u8], at: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    loop {
        match file.read_at(buf, at) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            res => return res,
        }
    }
}

#[cfg(windows)]
fn pread(file: &File, buf: &mut [u8], at: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, at)
}

fn read_at(file: &File, at: u64, buf: &mut [u8]) -> Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = pread(file, &mut buf[done..], at + done as u64)?;
        if n == 0 {
            bail!("unexpected end of Git pack");
        }
        done += n;
    }
    Ok(())
}

fn delta_size(delta: &[u8], pos: &mut usize) -> Result<usize> {
    let (mut v, mut shift) = (0u64, 0);
    loop {
        let b = *delta.get(*pos).ok_or_else(|| anyhow!("truncated Git delta"))?;
        *pos += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift >= 63 {
            bail!("corrupt Git delta size");
        }
    }
    Ok(usize::try_from(v)?)
}

/// Apply a Git delta (copy/insert instructions) to `base`. A target over `limit` is refused
/// before any output is allocated.
pub fn apply_delta(base: &[u8], delta: &[u8], limit: usize) -> Result<Vec<u8>> {
    let mut pos = 0;
    if delta_size(delta, &mut pos)? != base.len() {
        bail!("Git delta base size mismatch");
    }
    let target = delta_size(delta, &mut pos)?;
    too_large(|| "Git delta target".to_string(), target as u64, limit)?;
    let mut out = Vec::with_capacity(target.min(base.len().max(MAX_PREALLOC)));
    while pos < delta.len() {
        let op = delta[pos];
        pos += 1;
        if op & 0x80 != 0 {
            let mut field = |bits: u8, shift: u32| -> Result<usize> {
                if op & bits == 0 {
                    return Ok(0);
                }
                let b = *delta.get(pos).ok_or_else(|| anyhow!("truncated Git delta copy"))?;
                pos += 1;
                Ok((b as usize) << shift)
            };
            let off = field(0x01, 0)? | field(0x02, 8)? | field(0x04, 16)? | field(0x08, 24)?;
            let mut len = field(0x10, 0)? | field(0x20, 8)? | field(0x40, 16)?;
            if len == 0 {
                len = 0x10000;
            }
            let src = base
                .get(off..off.checked_add(len).ok_or_else(|| anyhow!("Git delta overflow"))?)
                .ok_or_else(|| anyhow!("Git delta copy out of range"))?;
            if out.len() + src.len() > target {
                bail!("Git delta overruns its target size");
            }
            out.extend_from_slice(src);
        } else if op != 0 {
            let src = delta.get(pos..pos + op as usize).ok_or_else(|| anyhow!("truncated Git delta insert"))?;
            if out.len() + src.len() > target {
                bail!("Git delta overruns its target size");
            }
            out.extend_from_slice(src);
            pos += op as usize;
        } else {
            bail!("reserved Git delta opcode");
        }
    }
    if out.len() != target {
        bail!("Git delta target size mismatch");
    }
    Ok(out)
}

#[derive(Default)]
struct PackSetState {
    loaded: bool,
    dir_mtime: Option<SystemTime>,
    idx_names: Vec<OsString>,
    packs: Vec<Arc<GitPack>>,
    /// Index files that failed to open, with the reason.
    failed: Vec<String>,
}

static NEXT_PACK_SET_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// Per-thread pin depth keyed by unique `GitPackSet::id` so an unpinned thread can never
    /// borrow another thread's GC barrier and reused heap addresses can never inherit a stale pin.
    static THREAD_PINS: std::cell::RefCell<Vec<(u64, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// All packs in one `pack/` directory, loaded on first use and reloaded when the directory
/// time or its list of `.idx` files changes. A pack that fails to open is never skipped
/// silently: a read that misses every readable pack fails while any pack is unreadable.
pub struct GitPackSet {
    id: u64,
    dir: PathBuf,
    algo: GitHashAlgo,
    state: RwLock<PackSetState>,
    /// One reload at a time, so an older listing never replaces a newer one.
    reloading: Mutex<()>,
}

impl GitPackSet {
    #[cfg(test)]
    pub fn new(dir: PathBuf) -> Self {
        Self::new_with(dir, GitHashAlgo::Sha1)
    }

    pub fn new_with(dir: PathBuf, algo: GitHashAlgo) -> Self {
        Self {
            id: NEXT_PACK_SET_ID.fetch_add(1, Ordering::Relaxed),
            dir,
            algo,
            state: RwLock::default(),
            reloading: Mutex::new(()),
        }
    }

    pub fn algo(&self) -> GitHashAlgo {
        self.algo
    }

    pub(crate) fn pin_enter(&self) {
        let key = self.id;
        let first = THREAD_PINS.with(|pins| {
            let mut pins = pins.borrow_mut();
            if let Some((_, n)) = pins.iter_mut().find(|(k, _)| *k == key) {
                *n += 1;
                false
            } else {
                pins.push((key, 1));
                true
            }
        });
        if first {
            self.reload_if_changed();
        }
    }

    pub(crate) fn pin_exit(&self) {
        let key = self.id;
        THREAD_PINS.with(|pins| {
            let mut pins = pins.borrow_mut();
            if let Some(pos) = pins.iter().position(|(k, _)| *k == key) {
                if pins[pos].1 > 1 {
                    pins[pos].1 -= 1;
                } else {
                    pins.swap_remove(pos);
                }
            }
        });
    }

    fn is_pinned(&self) -> bool {
        let key = self.id;
        THREAD_PINS.with(|pins| pins.borrow().iter().any(|(k, n)| *k == key && *n > 0))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The directory time and its sorted `.idx` names. The time is read first, so a pack that
    /// arrives during the listing changes one of the two on the next check.
    /// A missing directory has no packs; any other error fails closed.
    fn scan(&self) -> Result<(Option<SystemTime>, Vec<OsString>)> {
        let meta = opt_io(fs::metadata(&self.dir)).with_context(|| format!("stat {}", self.dir.display()))?;
        Ok((meta.map(|m| m.modified()).transpose()?, idx_names(&self.dir)?))
    }

    /// Open every pack again. An index removed meanwhile (pack GC) is skipped; one that still
    /// exists but does not open is recorded, and so is a directory that cannot be listed.
    pub fn reload(&self) {
        let _one = self.reloading.lock().unwrap_or_else(|e| e.into_inner());
        let (mut packs, mut failed) = (Vec::new(), Vec::new());
        let (dir_mtime, idx_names) = match self.scan() {
            Ok(listing) => listing,
            Err(e) => {
                failed.push(format!("{e:#}"));
                (None, Vec::new())
            }
        };
        for name in &idx_names {
            let path = self.dir.join(name);
            match GitPack::open_with(&path, self.algo, MAX_PACKED_OBJECT) {
                Ok(p) => packs.push(Arc::new(p)),
                Err(e) => match path.try_exists() {
                    Ok(false) => {}
                    _ => failed.push(format!("{}: {e:#}", path.display())),
                },
            }
        }
        *self.state.write().unwrap_or_else(|e| e.into_inner()) =
            PackSetState { loaded: true, dir_mtime, idx_names, packs, failed };
    }

    fn state(&self) -> RwLockReadGuard<'_, PackSetState> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn unchanged(&self, st: &PackSetState) -> bool {
        st.loaded
            && st.failed.is_empty()
            && st.packs.iter().all(|p| p.is_at_path())
            && self.scan().is_ok_and(|(mtime, names)| st.dir_mtime == mtime && st.idx_names == names)
    }

    /// Avoid re-reading and verifying every index for each batch of a transfer.
    pub(crate) fn reload_if_changed(&self) {
        if !self.unchanged(&self.state()) {
            self.reload();
        }
    }

    /// Find `oid`, checking the directory for added packs on a miss. A hit in a pack whose index
    /// or data file was unlinked (pack GC) reloads the set first, so we never trust a deleted pack.
    pub(crate) fn lookup(&self, oid: &GitOid) -> Result<Option<PackHit>> {
        {
            let st = self.state();
            if st.loaded {
                if let Some(hit) = find_in(&st.packs, oid) {
                    if hit.0.is_at_path() {
                        return Ok(Some(hit));
                    }
                } else if self.unchanged(&st) {
                    return Ok(None);
                }
            }
        }
        self.reload();
        let st = self.state();
        let hit = find_in(&st.packs, oid);
        if hit.is_none() && !st.failed.is_empty() {
            bail!("Git object {oid} is not in a readable pack, and some packs could not be opened: {}", st.failed.join("; "));
        }
        Ok(hit)
    }

    fn read_hit(&self, oid: &GitOid, hit: &PackHit, pinned: bool) -> Result<GitObject> {
        let locate = |base: &GitOid| {
            // The read guard drops here: `lookup` may take the write lock to reload.
            let loaded = pinned.then(|| find_in(&self.state().packs, base)).flatten();
            let found = if loaded.is_some() { loaded } else { self.lookup(base)? };
            Ok(found.map(|(p, o)| Located::Packed(p, o)))
        };
        read_verified(oid, hit, &locate, hit.0.limit)
    }

    /// Find `oid` in the packs loaded now. Unless `pinned`, a hit in an unlinked pack reloads the set first.
    fn find_loaded(&self, oid: &GitOid, pinned: bool) -> Option<PackHit> {
        let st = self.state();
        if !st.loaded {
            return None;
        }
        let hit = find_in(&st.packs, oid)?;
        if pinned || hit.0.is_at_path() {
            return Some(hit);
        }
        drop(st);
        self.reload();
        find_in(&self.state().packs, oid)
    }

    pub(crate) fn read_if_loaded(&self, oid: &GitOid, pinned: bool) -> Result<Option<GitObject>> {
        let pinned = pinned || self.is_pinned();
        self.find_loaded(oid, pinned).map(|hit| self.read_hit(oid, &hit, pinned)).transpose()
    }

    /// Whether a pack holds `oid`. Fails when no readable pack holds it and a pack is unreadable.
    pub fn contains(&self, oid: &GitOid) -> Result<bool> {
        Ok(self.lookup(oid)?.is_some())
    }

    /// A snapshot for one import. The caller holds the shared GC barrier.
    pub(crate) fn loaded_packs(&self) -> Vec<Arc<GitPack>> {
        self.state().packs.clone()
    }

    /// Read and verify `oid`. `Ok(None)` only when no pack holds it and every pack opened.
    pub fn read(&self, oid: &GitOid) -> Result<Option<GitObject>> {
        self.lookup(oid)?.map(|hit| self.read_hit(oid, &hit, false)).transpose()
    }

    /// Return the uncompressed size of `oid` from already-loaded packs without inflating whole objects.
    pub(crate) fn size_if_loaded(&self, oid: &GitOid) -> Result<Option<u64>> {
        self.find_loaded(oid, false).map(|(pack, offset)| pack.entry_size(offset)).transpose()
    }

    /// Return the uncompressed size of `oid` across packs without inflating whole objects.
    pub fn size(&self, oid: &GitOid) -> Result<Option<u64>> {
        self.lookup(oid)?.map(|(pack, offset)| pack.entry_size(offset)).transpose()
    }
}

/// Encode one whole (non-delta) pack entry: type and size header, then the zlib body.
pub fn encode_pack_entry(kind: GitObjKind, body: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len() / 2 + 32);
    let mut size = body.len() as u64;
    let mut byte = (kind_code(kind) << 4) | (size & 0x0f) as u8;
    size >>= 4;
    while size != 0 {
        out.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    out.push(byte);
    let mut enc = ZlibEncoder::new(out, Compression::fast());
    enc.write_all(body)?;
    Ok(enc.finish()?)
}

/// Make a directory entry change (create, rename) durable. Windows has no directory handle to
/// flush; its rename is already durable once the call returns on NTFS.
pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir).and_then(|d| d.sync_all()).with_context(|| format!("fsync directory {}", dir.display()))?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Removes the temporary pack files unless the pack was committed or already present.
struct TempFiles {
    paths: Vec<PathBuf>,
}

impl Drop for TempFiles {
    fn drop(&mut self) {
        for p in &self.paths {
            let _ = fs::remove_file(p);
        }
    }
}

/// Streams whole objects into a new pack in a temporary file. [`GitPackWriter::finish`] writes the
/// index, makes both files durable and moves them into place, pack first and index last, so a
/// reader never sees an index without its complete pack. Dropping the writer before `finish`
/// succeeds removes its temporary files.
pub struct GitPackWriter {
    tmp_pack: PathBuf,
    algo: GitHashAlgo,
    out: std::io::BufWriter<File>,
    hasher: GitHasher,
    entries: Vec<(GitOid, u32, u64)>,
    pos: u64,
    expected: u32,
    temp: TempFiles,
}

/// What [`GitPackWriter::finish`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum PackWrite {
    /// A new pack was moved into place.
    Written(PathBuf),
    /// A complete, verified pack with the same content was already there.
    Existing(PathBuf),
}

impl GitPackWriter {
    /// `count` is the number of objects the caller expects to append (SHA-1).
    #[cfg(test)]
    pub fn create(tmp_dir: &Path, count: u32) -> Result<Self> {
        Self::create_with(tmp_dir, GitHashAlgo::Sha1, count)
    }

    /// `count` is the number of objects the caller expects to append; appending fewer costs one
    /// extra pass over the file in `finish`, appending more is an error.
    pub fn create_with(tmp_dir: &Path, algo: GitHashAlgo, count: u32) -> Result<Self> {
        fs::create_dir_all(tmp_dir)?;
        let tmp_pack = tmp_dir.join(format!("tmp-gitpack-{}-{:016x}.pack", std::process::id(), rand::random::<u64>()));
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&tmp_pack)
            .with_context(|| format!("create {}", tmp_pack.display()))?;
        let temp = TempFiles { paths: vec![tmp_pack.clone(), tmp_pack.with_extension("idx")] };
        let mut w = Self {
            tmp_pack,
            algo,
            out: std::io::BufWriter::with_capacity(1 << 20, file),
            hasher: GitHasher::new(algo),
            entries: Vec::with_capacity(count as usize),
            pos: 0,
            expected: count,
            temp,
        };
        let mut head = Vec::with_capacity(12);
        head.extend_from_slice(b"PACK");
        head.extend_from_slice(&2u32.to_be_bytes());
        head.extend_from_slice(&count.to_be_bytes());
        w.write(&head)?;
        Ok(w)
    }

    pub fn algo(&self) -> GitHashAlgo {
        self.algo
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes)?;
        self.hasher.update(bytes);
        self.pos += bytes.len() as u64;
        Ok(())
    }

    /// Append an entry produced by [`encode_pack_entry`] for an object whose ID the caller verified.
    pub fn append(&mut self, oid: GitOid, entry: &[u8]) -> Result<()> {
        if oid.algo() != self.algo {
            bail!("cannot append {} object {oid} to {} Git pack", oid.algo(), self.algo);
        }
        if self.entries.len() >= self.expected as usize {
            bail!("more objects than announced for the Git pack");
        }
        let mut crc = Crc::new();
        crc.update(entry);
        self.entries.push((oid, crc.sum(), self.pos));
        self.write(entry)
    }

    /// Finish the pack into `pack_dir`.
    pub fn finish(mut self, pack_dir: &Path) -> Result<PackWrite> {
        if self.entries.is_empty() {
            bail!("cannot write an empty Git pack");
        }
        let algo = self.algo;
        let oid_len = algo.byte_len();
        let count = u32::try_from(self.entries.len())?;
        let mut file = self.out.into_inner().map_err(|e| e.into_error())?;
        let sum = if count == self.expected {
            std::mem::replace(&mut self.hasher, GitHasher::new(algo)).finalize()
        } else {
            // Fewer objects than announced: fix the header count and hash the file again.
            use std::io::{Seek, SeekFrom};
            file.seek(SeekFrom::Start(8))?;
            file.write_all(&count.to_be_bytes())?;
            file.seek(SeekFrom::Start(0))?;
            let sum = digest_of(algo, &mut (&file).take(self.pos))?;
            file.seek(SeekFrom::End(0))?;
            sum
        };
        file.write_all(sum.as_bytes())?;
        file.sync_all()?;
        drop(file);

        let mut entries = self.entries;
        entries.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        if entries.windows(2).any(|w| w[0].0 == w[1].0) {
            bail!("duplicate object in Git pack");
        }
        let mut idx = Vec::with_capacity(IDX_HEADER + entries.len() * (oid_len + 8) + 2 * oid_len);
        idx.extend_from_slice(&IDX_MAGIC);
        idx.extend_from_slice(&2u32.to_be_bytes());
        let mut fan = [0u32; 256];
        for (oid, _, _) in &entries {
            fan[oid.as_bytes()[0] as usize] += 1;
        }
        let mut total = 0;
        for n in fan {
            total += n;
            idx.extend_from_slice(&total.to_be_bytes());
        }
        for (oid, _, _) in &entries {
            idx.extend_from_slice(oid.as_bytes());
        }
        for (_, crc, _) in &entries {
            idx.extend_from_slice(&crc.to_be_bytes());
        }
        let mut large = Vec::new();
        for (_, _, off) in &entries {
            if *off < 0x8000_0000 {
                idx.extend_from_slice(&(*off as u32).to_be_bytes());
            } else {
                idx.extend_from_slice(&(0x8000_0000 | u32::try_from(large.len())?).to_be_bytes());
                large.push(*off);
            }
        }
        for off in large {
            idx.extend_from_slice(&off.to_be_bytes());
        }
        idx.extend_from_slice(sum.as_bytes());
        let idx_sum = git_digest(algo, &idx);
        idx.extend_from_slice(idx_sum.as_bytes());
        let tmp_idx = self.tmp_pack.with_extension("idx");
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&tmp_idx)?;
        f.write_all(&idx)?;
        f.sync_all()?;
        drop(f);

        if !pack_dir.is_dir() {
            fs::create_dir_all(pack_dir)?;
            if let Some(parent) = pack_dir.parent() {
                sync_dir(parent)?;
            }
        }
        let name = format!("pack-{}", sum.to_hex());
        let (pack, index) = (pack_dir.join(format!("{name}.pack")), pack_dir.join(format!("{name}.idx")));
        let reused = || -> Result<PackWrite> {
            freshen_pack(&pack)?;
            Ok(PackWrite::Existing(pack.clone()))
        };
        // Same content gives the same name. Keep an existing pair only when it is complete;
        // otherwise replace it with the pack just written.
        if complete_pair(&pack, &index, algo, &sum) {
            return reused();
        }
        // Another import may publish the same pair at any moment, so a failed rename accepts a
        // complete pair. The final `.pack` is never removed: without its `.idx` it is never read.
        for (tmp, dst) in [(&self.tmp_pack, &pack), (&tmp_idx, &index)] {
            if let Err(e) = fs::rename(tmp, dst) {
                if complete_pair(&pack, &index, algo, &sum) {
                    return reused();
                }
                return Err(e).with_context(|| format!("move {} into place", dst.display()));
            }
            sync_dir(pack_dir)?;
        }
        self.temp.paths.clear();
        Ok(PackWrite::Written(pack))
    }
}

/// Whether `pack` and `index` exist, open, and the pack's bytes hash to `sum`, its name. Reads
/// the pack front to back (a positioned read moves the file cursor on Windows).
fn complete_pair(pack: &Path, index: &Path, algo: GitHashAlgo, sum: &GitOid) -> bool {
    use std::io::Seek;
    let oid_len = algo.byte_len();
    GitPack::open_with(index, algo, MAX_PACKED_OBJECT).ok().and_then(|opened| {
        if opened.path() != pack {
            return None;
        }
        let len = opened.pack_len;
        let mut reader = BufReader::new(opened.file);
        reader.rewind().ok()?;
        let body = digest_of(algo, &mut (&mut reader).take(len.checked_sub(oid_len as u64)?)).ok()?;
        let mut tail = [0u8; 32];
        reader.read_exact(&mut tail[..oid_len]).ok()?;
        Some(body == *sum && &tail[..oid_len] == sum.as_bytes())
    }) == Some(true)
}

fn digest_of(algo: GitHashAlgo, reader: &mut impl Read) -> Result<GitOid> {
    let mut hasher = GitHasher::new(algo);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

/// Set the modification time of `pack` and its index to now. GC removes a pack only when its
/// files still have the times it saw while planning, so a pack in use by an import survives.
pub(crate) fn freshen_pack(pack: &Path) -> Result<()> {
    let dir = pack.parent().context("missing Git pack directory")?;
    let git = dir.parent().context("missing Git objects directory")?;
    let index = pack.with_extension("idx");
    // Open both files before changing either timestamp so a symlink leaves its sibling untouched.
    #[cfg(unix)]
    let (idx, data) = {
        use rustix::fs::{Mode, OFlags, open, openat};
        // Git packs can be read-only. Pin each directory so a rename cannot redirect openat.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let git_fd = open(git, flags | OFlags::DIRECTORY, Mode::empty()).with_context(|| format!("open {}", git.display()))?;
        let name = dir.file_name().context("missing pack directory name")?;
        let dir_fd =
            openat(&git_fd, name, flags | OFlags::DIRECTORY, Mode::empty()).with_context(|| format!("open {}", dir.display()))?;
        let member = |path: &Path| -> Result<File> {
            let name = path.file_name().context("missing pack file name")?;
            Ok(openat(&dir_fd, name, flags, Mode::empty()).with_context(|| format!("open {}", path.display()))?.into())
        };
        (member(&index)?, member(pack)?)
    };
    #[cfg(not(unix))]
    let (idx, data) = {
        for path in [git, dir, &index, pack] {
            if fs::symlink_metadata(path)?.is_symlink() {
                bail!("refusing to freshen through {}", path.display());
            }
        }
        (File::options().write(true).open(&index)?, File::options().write(true).open(pack)?)
    };
    let now = SystemTime::now();
    idx.set_modified(now).with_context(|| format!("freshen {}", index.display()))?;
    data.set_modified(now).with_context(|| format!("freshen {}", pack.display()))
}

/// Read-only object access to another repository's objects directory and its alternates.
pub struct SourceGitObjects {
    dirs: Vec<(PathBuf, Vec<Arc<GitPack>>)>,
    algo: GitHashAlgo,
    limit: usize,
}

impl SourceGitObjects {
    /// Open `objects_dir` (SHA-1) and up to five levels of `info/alternates`.
    #[cfg(test)]
    pub fn open(objects_dir: &Path, limit: usize) -> Result<Self> {
        Self::open_with(objects_dir, GitHashAlgo::Sha1, limit)
    }

    /// Open `objects_dir` with explicit `algo` and, as Git does, up to five levels of `info/alternates`, in Git's
    /// search order. A pack that fails to open is an error: its objects must not be skipped.
    /// Any other read error fails too; only a missing alternate directory is skipped, as Git
    /// skips it. An alternates file over 1 MiB is refused. The per-read `limit` applies to
    /// each body, each delta target and the sum of buffered delta instructions.
    pub fn open_with(objects_dir: &Path, algo: GitHashAlgo, limit: usize) -> Result<Self> {
        let mut dirs = Vec::new();
        let mut queue = VecDeque::from([(objects_dir.to_path_buf(), 0)]);
        let mut seen = HashSet::new();
        while let Some((dir, depth)) = queue.pop_front() {
            let canon = match fs::canonicalize(&dir) {
                Ok(canon) => canon,
                Err(e) if depth > 0 && e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("open Git objects directory {}", dir.display())),
            };
            if !seen.insert(canon.clone()) {
                continue;
            }
            let pack_dir = canon.join("pack");
            let mut packs = Vec::new();
            for name in idx_names(&pack_dir)? {
                packs.push(Arc::new(GitPack::open_with(&pack_dir.join(name), algo, limit).context("open source Git pack")?));
            }
            let (alts_path, mut alts) = (canon.join("info/alternates"), String::new());
            let read_alts = || format!("read {}", alts_path.display());
            if let Some(file) = opt_io(File::open(&alts_path)).with_context(read_alts)? {
                file.take(MAX_PREALLOC as u64 + 1).read_to_string(&mut alts).with_context(read_alts)?;
                if alts.len() > MAX_PREALLOC {
                    bail!("oversized Git alternates file in {}", canon.display());
                }
            }
            if depth < 5 {
                for line in alts.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
                    let p = Path::new(line);
                    queue.push_back((if p.is_absolute() { p.to_path_buf() } else { canon.join(p) }, depth + 1));
                }
            }
            dirs.push((canon, packs));
        }
        Ok(Self { dirs, algo, limit })
    }

    fn find(&self, oid: &GitOid) -> Option<PackHit> {
        find_in(self.dirs.iter().flat_map(|(_, packs)| packs), oid)
    }

    fn read_loose(&self, oid: &GitOid, limit: usize) -> Result<Option<GitObject>> {
        let hex = oid.to_hex();
        for (dir, _) in &self.dirs {
            let path = dir.join(&hex[..2]).join(&hex[2..]);
            let Some(file) = opt_io(File::open(&path)).with_context(|| format!("read {}", path.display()))? else { continue };
            // The header names the size: refuse an oversized object before inflating its body, and
            // never inflate past the size it names.
            let bad = || anyhow!("malformed loose Git object {}", path.display());
            let mut dec = flate2::read::ZlibDecoder::new(BufReader::new(file));
            let mut first = Vec::with_capacity(64);
            (&mut dec).take(64).read_to_end(&mut first).with_context(|| format!("inflate {}", path.display()))?;
            let nul = first.iter().position(|&b| b == 0).ok_or_else(bad)?;
            let (kind, size) = std::str::from_utf8(&first[..nul])
                .ok()
                .and_then(|h| h.split_once(' '))
                .and_then(|(k, n)| Some((GitObjKind::from_str(k).ok()?, n.parse::<u64>().ok()?)))
                .ok_or_else(bad)?;
            too_large(|| format!("loose object {}", path.display()), size, limit)?;
            let mut body = Vec::with_capacity((size as usize).min(MAX_PREALLOC));
            body.extend_from_slice(&first[nul + 1..]);
            let rest = size.saturating_add(1).saturating_sub(body.len() as u64);
            dec.take(rest).read_to_end(&mut body).with_context(|| format!("inflate {}", path.display()))?;
            if body.len() as u64 != size || git_hash_with(self.algo, kind, &body) != *oid {
                bail!("git object integrity failure for {oid} in {}", path.display());
            }
            return Ok(Some((kind, body)));
        }
        Ok(None)
    }

    /// Read and verify `oid`, packs first (as Git does), then loose files. `None` when no
    /// directory holds it.
    pub fn read(&self, oid: &GitOid) -> Result<Option<GitObject>> {
        self.read_limited(oid, self.limit)
    }

    pub(crate) fn read_limited(&self, oid: &GitOid, limit: usize) -> Result<Option<GitObject>> {
        let limit = limit.min(self.limit);
        let Some(hit) = self.find(oid) else { return self.read_loose(oid, limit) };
        let locate = |base: &GitOid| -> Result<Option<Located>> {
            Ok(match self.find(base) {
                Some((p, o)) => Some(Located::Packed(p, o)),
                None => self.read_loose(base, limit)?.map(Located::Whole),
            })
        };
        read_verified(oid, &hit, &locate, limit).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ObjectPool;
    use crate::git_codec::decode_loose_git_with;
    use crate::git_codec::git_hash;
    use sha1::{Digest, Sha1};
    use std::process::Command;

    fn tmp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("layr2-gitpack-{name}-{}-{}", std::process::id(), rand::random::<u32>()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    /// A repository whose history is in one deltified pack, plus one loose commit on top.
    fn deltified_repo(gc: &[&str]) -> PathBuf {
        let src = tmp_dir("src");
        git(&src, &["init", "-q", "-b", "main"]);
        for round in 0..4 {
            for i in 0..40 {
                let body: String = (0..60)
                    .map(|l| if l == round { format!("round {round} file {i}\n") } else { format!("line {l} of file {i}\n") })
                    .collect();
                fs::create_dir_all(src.join(format!("d{}", i % 5))).unwrap();
                fs::write(src.join(format!("d{}/f{i}.txt", i % 5)), body).unwrap();
            }
            git(&src, &["add", "-A"]);
            git(&src, &["commit", "-q", "-m", &format!("round {round}")]);
        }
        git(&src, gc);
        fs::write(src.join("loose.txt"), "only loose\n").unwrap();
        git(&src, &["add", "-A"]);
        git(&src, &["commit", "-q", "-m", "loose"]);
        src
    }

    fn reachable(src: &Path) -> Vec<GitOid> {
        git(src, &["rev-list", "--objects", "HEAD"])
            .lines()
            .map(|l| GitOid::from_hex(l.split(' ').next().unwrap()).unwrap())
            .collect()
    }

    fn only_file(dir: &Path, ext: &str) -> PathBuf {
        let found: Vec<PathBuf> =
            fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == ext)).collect();
        assert_eq!(found.len(), 1, "{found:?}");
        found[0].clone()
    }

    /// A pack written from raw entries, for hand-made (possibly hostile) content.
    fn raw_pack(dir: &Path, entries: &[(GitOid, Vec<u8>)]) -> PathBuf {
        let mut w = GitPackWriter::create(&dir.join("tmp"), entries.len() as u32).unwrap();
        for (oid, e) in entries {
            w.append(*oid, e).unwrap();
        }
        match w.finish(&dir.join("pack")).unwrap() {
            PackWrite::Written(p) | PackWrite::Existing(p) => p,
        }
    }

    fn entry_header(code: u8, size: u64) -> Vec<u8> {
        let mut out = Vec::new();
        let (mut byte, mut size) = ((code << 4) | (size & 0x0f) as u8, size >> 4);
        while size != 0 {
            out.push(byte | 0x80);
            byte = (size & 0x7f) as u8;
            size >>= 7;
        }
        out.push(byte);
        out
    }

    fn zlib(body: &[u8]) -> Vec<u8> {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(body).unwrap();
        enc.finish().unwrap()
    }

    fn ref_delta(base: GitOid, delta: &[u8]) -> Vec<u8> {
        let mut e = entry_header(OBJ_REF_DELTA, delta.len() as u64);
        e.extend_from_slice(base.as_bytes());
        e.extend_from_slice(&zlib(delta));
        e
    }

    /// Rewrite an index body (everything before the two checksums) and seal it again.
    fn reseal_idx(idx_path: &Path, edit: impl FnOnce(&mut Vec<u8>, usize)) {
        let idx = fs::read(idx_path).unwrap();
        let pack_sum = idx[idx.len() - 40..idx.len() - 20].to_vec();
        let mut body = idx[..idx.len() - 40].to_vec();
        edit(&mut body, be32(&idx, 8 + 255 * 4) as usize);
        body.extend_from_slice(&pack_sum);
        let sum = Sha1::digest(&body);
        body.extend_from_slice(&sum);
        fs::write(idx_path, body).unwrap();
    }

    #[test]
    fn imported_pack_matches_git_objects_and_passes_git_verify_pack() {
        let src = deltified_repo(&["gc", "-q", "--aggressive"]);
        let verify = git(&src, &["verify-pack", "-v", only_file(&src.join(".git/objects/pack"), "idx").to_str().unwrap()]);
        assert!(verify.contains("chain length"), "fixture must contain deltas:\n{verify}");

        let oids = reachable(&src);
        let home = tmp_dir("pool");
        let pool = ObjectPool::open(&home).unwrap();
        let blobs = |kind: GitObjKind, _: &[u8]| kind == GitObjKind::Blob;
        let report = pool.import_git_objects_packed(&src.join(".git/objects"), &oids, &blobs).unwrap();
        assert_eq!((report.packed, report.absent.len()), (oids.len(), 0));
        let blob_count = git(&src, &["rev-list", "--objects", "--filter=object:type=blob", "HEAD"])
            .lines()
            .filter(|l| l.contains(' '))
            .count();
        assert_eq!(report.kept.len(), blob_count);

        // Each object reads back from the pool exactly as Git prints it.
        let mut cat = Command::new("git")
            .current_dir(&src)
            .args(["cat-file", "--batch"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let list: String = oids.iter().map(|o| format!("{o}\n")).collect();
        cat.stdin.take().unwrap().write_all(list.as_bytes()).unwrap();
        let batch = cat.wait_with_output().unwrap().stdout;
        let mut rest = &batch[..];
        for oid in &oids {
            assert!(pool.has_git(oid));
            assert!(!pool.git_path(oid).exists(), "bulk import must not write loose objects");
            let (kind, body) = pool.get_git_object(oid).unwrap();
            let nl = rest.iter().position(|&b| b == b'\n').unwrap();
            let header = std::str::from_utf8(&rest[..nl]).unwrap().to_owned();
            let size: usize = header.rsplit(' ').next().unwrap().parse().unwrap();
            assert_eq!(header, format!("{oid} {} {size}", kind.as_str()));
            assert_eq!(body, &rest[nl + 1..nl + 1 + size], "{oid}");
            rest = &rest[nl + 2 + size..];
            let (_, again, _) = decode_loose_git_with(GitHashAlgo::Sha1, &pool.get_git_raw(oid).unwrap()).unwrap();
            assert_eq!(again, *oid);
        }
        // A packed object is not written again as a loose file.
        let (kind, body) = pool.get_git_object(&oids[0]).unwrap();
        assert_eq!(pool.put_git_object(kind, &body).unwrap(), oids[0]);
        assert!(!pool.git_path(&oids[0]).exists());

        // Git accepts the pack and index we wrote.
        let idx = only_file(&home.join("git/pack"), "idx");
        let out = git(&src, &["verify-pack", "-v", idx.to_str().unwrap()]);
        assert!(out.contains(&format!("non delta: {}", oids.len())), "{out}");
        assert!(fs::read_dir(home.join("tmp")).unwrap().next().is_none(), "temporary files must be gone");

        // A Git repository that lists the pool as an alternate reads the whole history from it.
        let dst = tmp_dir("dst");
        git(&dst, &["init", "-q", "--bare"]);
        fs::write(dst.join("objects/info/alternates"), format!("{}\n", home.join("git").display())).unwrap();
        let head = git(&src, &["rev-parse", "HEAD"]);
        git(&dst, &["update-ref", "refs/heads/main", head.trim()]);
        git(&dst, &["fsck", "--full", "--strict", "--no-dangling"]);

        // The same objects again find the existing pack: no second pack, no temporary files.
        let mut w = GitPackWriter::create(&home.join("tmp"), oids.len() as u32).unwrap();
        let source = SourceGitObjects::open(&src.join(".git/objects"), MAX_PACKED_OBJECT).unwrap();
        for oid in &oids {
            let (kind, body) = source.read(oid).unwrap().unwrap();
            w.append(*oid, &encode_pack_entry(kind, &body).unwrap()).unwrap();
        }
        assert!(matches!(w.finish(&home.join("git/pack")).unwrap(), PackWrite::Existing(_)));
        assert_eq!(fs::read_dir(home.join("git/pack")).unwrap().count(), 2);
        assert!(fs::read_dir(home.join("tmp")).unwrap().next().is_none());
        for d in [src, home, dst] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn ref_delta_packs_read_back_through_source_and_pack_set() {
        let src = deltified_repo(&["-c", "repack.useDeltaBaseOffset=false", "repack", "-adfq"]);
        let pack_dir = src.join(".git/objects/pack");
        let pack = Arc::new(GitPack::open(&only_file(&pack_dir, "idx")).unwrap());
        let oids = reachable(&src);
        let refs = oids
            .iter()
            .filter_map(|o| pack.find(o))
            .filter(|off| matches!(pack.read_entry(*off, MAX_PACKED_OBJECT).unwrap().0, EntryBase::Ref(_)))
            .count();
        assert!(refs > 0, "fixture must contain REF_DELTA entries");
        let source = SourceGitObjects::open(&src.join(".git/objects"), MAX_PACKED_OBJECT).unwrap();
        let set = GitPackSet::new(pack_dir);
        for oid in &oids {
            let (kind, body) = source.read(oid).unwrap().unwrap();
            assert_eq!(git_hash(kind, &body), *oid);
            if pack.find(oid).is_some() {
                assert_eq!(set.read(oid).unwrap().unwrap().1, body);
            }
        }
        let _ = fs::remove_dir_all(src);
    }

    #[test]
    fn delta_cycles_and_self_references_fail_closed() {
        let dir = tmp_dir("cycle");
        let (a, b, c) = (GitOid::Sha1([1; 20]), GitOid::Sha1([2; 20]), GitOid::Sha1([3; 20]));
        let delta = [3, 3, 3, b'a', b'b', b'c'];
        raw_pack(&dir, &[(a, ref_delta(b, &delta)), (b, ref_delta(a, &delta)), (c, ref_delta(c, &delta))]);
        let set = GitPackSet::new(dir.join("pack"));
        for oid in [a, c] {
            let err = format!("{:#}", set.read(&oid).unwrap_err());
            assert!(err.contains("cycle"), "{err}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn hostile_entry_headers_fail_without_large_allocations() {
        let dir = tmp_dir("hostile");
        let huge = {
            let mut e = entry_header(OBJ_BLOB, 1 << 56);
            e.extend_from_slice(&zlib(b"x"));
            e
        };
        let five = {
            let mut e = entry_header(5, 1);
            e.extend_from_slice(&zlib(b"x"));
            e
        };
        let short = {
            let mut e = entry_header(OBJ_BLOB, 100);
            e.extend_from_slice(&zlib(b"x"));
            e
        };
        let (h, f, w) = (GitOid::Sha1([4; 20]), GitOid::Sha1([5; 20]), GitOid::Sha1([0x0a; 20]));
        raw_pack(&dir, &[(h, huge), (f, five), (w, short)]);
        let set = GitPackSet::new(dir.join("pack"));
        assert!(is_too_large(&set.read(&h).unwrap_err()));
        assert!(format!("{:#}", set.read(&w).unwrap_err()).contains("wrong size"));
        assert!(format!("{:#}", set.read(&f).unwrap_err()).contains("unknown Git pack entry type 5"));
        // A delta size needs at most 63 bits; a 64-bit value is rejected, not truncated.
        let mut delta = vec![0x80; 9];
        delta.push(0x01);
        assert!(format!("{:#}", apply_delta(b"", &delta, MAX_PACKED_OBJECT).unwrap_err()).contains("corrupt Git delta size"));
        // A huge target size allocates only as data arrives.
        assert!(apply_delta(b"abc", &[3, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f, 1, b'x'], MAX_PACKED_OBJECT).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn index_checksum_and_large_offsets_are_checked() {
        let dir = tmp_dir("idx");
        let bodies = [&b"one\n"[..], b"two\n"];
        let entries: Vec<(GitOid, Vec<u8>)> =
            bodies.iter().map(|b| (git_hash(GitObjKind::Blob, b), encode_pack_entry(GitObjKind::Blob, b).unwrap())).collect();
        let pack = raw_pack(&dir, &entries);
        let idx = pack.with_extension("idx");
        let original = fs::read(&idx).unwrap();

        // Entry 0 through the 64-bit table reads the same object.
        reseal_idx(&idx, |body, count| {
            let at = IDX_HEADER + count * 24;
            let real = be32(body, at) as u64;
            body[at..at + 4].copy_from_slice(&0x8000_0000u32.to_be_bytes());
            body.extend_from_slice(&real.to_be_bytes());
        });
        let set = GitPackSet::new(dir.join("pack"));
        for (oid, _) in &entries {
            assert!(set.read(oid).unwrap().is_some());
        }

        // A large-offset index past the table, or a flipped checksum byte, makes the pack
        // unreadable, and reads fail instead of reporting the object as absent.
        fs::write(&idx, &original).unwrap();
        reseal_idx(&idx, |body, count| {
            let at = IDX_HEADER + count * 24;
            body[at..at + 4].copy_from_slice(&0x8000_0005u32.to_be_bytes());
        });
        assert!(format!("{:#}", GitPack::open(&idx).unwrap_err()).contains("large offset"));
        let mut flipped = original.clone();
        *flipped.last_mut().unwrap() ^= 1;
        fs::write(&idx, &flipped).unwrap();
        assert!(format!("{:#}", GitPack::open(&idx).unwrap_err()).contains("checksum"));
        let set = GitPackSet::new(dir.join("pack"));
        assert!(set.read(&entries[0].0).is_err());
        assert!(set.contains(&GitOid::Sha1([9; 20])).is_err());

        // Writing the same objects again replaces the damaged index.
        assert!(matches!(
            GitPackWriter::create(&dir.join("tmp"), 2)
                .and_then(|mut w| {
                    for (oid, e) in &entries {
                        w.append(*oid, e)?;
                    }
                    w.finish(&dir.join("pack"))
                })
                .unwrap(),
            PackWrite::Written(_)
        ));
        assert_eq!(fs::read(&idx).unwrap(), original);
        assert!(GitPackSet::new(dir.join("pack")).read(&entries[1].0).unwrap().is_some());
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn pack_set_sees_a_new_index_even_with_an_unchanged_directory_time() {
        let dir = tmp_dir("stale");
        let blob = |b: &[u8]| (git_hash(GitObjKind::Blob, b), encode_pack_entry(GitObjKind::Blob, b).unwrap());
        let first = blob(b"first\n");
        raw_pack(&dir, std::slice::from_ref(&first));
        let set = GitPackSet::new(dir.join("pack"));
        let second = blob(b"second\n");
        assert!(set.read(&second.0).unwrap().is_none());
        let before = fs::metadata(dir.join("pack")).unwrap().modified().unwrap();
        raw_pack(&dir, std::slice::from_ref(&second));
        File::open(dir.join("pack")).unwrap().set_modified(before).unwrap();
        assert_eq!(set.read(&second.0).unwrap().unwrap().1, b"second\n");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_deleted_pack_is_not_trusted_from_the_cache() {
        let dir = tmp_dir("deleted");
        let (oid, entry) = (git_hash(GitObjKind::Blob, b"gone\n"), encode_pack_entry(GitObjKind::Blob, b"gone\n").unwrap());
        let pack = raw_pack(&dir, &[(oid, entry)]);
        let set = GitPackSet::new(dir.join("pack"));
        assert!(set.contains(&oid).unwrap());
        fs::remove_file(pack.with_extension("idx")).unwrap();
        fs::remove_file(&pack).unwrap();
        assert!(!set.contains(&oid).unwrap());
        assert!(set.read(&oid).unwrap().is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cached_read_rejects_a_missing_pack_even_with_its_index() {
        let dir = tmp_dir("missing-data");
        let obj = blob_entry(b"missing data\n");
        let pack = raw_pack(&dir, std::slice::from_ref(&obj));
        let set = GitPackSet::new(dir.join("pack"));
        assert!(set.read(&obj.0).unwrap().is_some());
        fs::remove_file(pack).unwrap();
        assert!(set.read(&obj.0).is_err());
        assert!(set.contains(&obj.0).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_pack_bytes_fail_closed() {
        let src = deltified_repo(&["gc", "-q", "--aggressive"]);
        let oids = reachable(&src);
        let home = tmp_dir("corrupt");
        let pool = ObjectPool::open(&home).unwrap();
        pool.import_git_objects_packed(&src.join(".git/objects"), &oids, &|_, _| false).unwrap();
        let pack = only_file(&home.join("git/pack"), "pack");
        let mut bytes = fs::read(&pack).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        fs::write(&pack, bytes).unwrap();
        let fresh = ObjectPool::open(&home).unwrap();
        let failures = oids.iter().filter(|oid| fresh.get_git_object(oid).is_err()).count();
        assert!(failures >= 1, "a flipped byte must fail a read, never return wrong content");
        for oid in &oids {
            if let Ok((kind, body)) = fresh.get_git_object(oid) {
                assert_eq!(git_hash(kind, &body), *oid);
            }
        }
        // A damaged index makes every pool lookup that misses the readable objects fail.
        let idx = pack.with_extension("idx");
        let mut idx_bytes = fs::read(&idx).unwrap();
        *idx_bytes.last_mut().unwrap() ^= 1;
        fs::write(&idx, idx_bytes).unwrap();
        let fresh = ObjectPool::open(&home).unwrap();
        assert!(fresh.get_git_object(&oids[0]).is_err());
        assert!(fresh.git_object_exists(&oids[0]).is_err());
        // A source with a damaged pack is refused, not partly read.
        let src_idx = only_file(&src.join(".git/objects/pack"), "idx");
        let mut perms = fs::metadata(&src_idx).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(&src_idx, perms).unwrap();
        let mut src_bytes = fs::read(&src_idx).unwrap();
        *src_bytes.last_mut().unwrap() ^= 1;
        fs::write(&src_idx, src_bytes).unwrap();
        assert!(SourceGitObjects::open(&src.join(".git/objects"), MAX_PACKED_OBJECT).is_err());
        for d in [src, home] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn objects_missing_from_the_source_are_reported_absent() {
        let src = deltified_repo(&["gc", "-q"]);
        let mut oids = reachable(&src);
        let ghost = GitOid::Sha1([7; 20]);
        oids.push(ghost);
        let home = tmp_dir("absent");
        let pool = ObjectPool::open(&home).unwrap();
        let report = pool.import_git_objects_packed(&src.join(".git/objects"), &oids, &|_, _| false).unwrap();
        assert_eq!((report.packed, report.absent), (oids.len() - 1, vec![ghost]));
        let out = git(&src, &["verify-pack", "-v", only_file(&home.join("git/pack"), "idx").to_str().unwrap()]);
        assert!(out.contains(&format!("non delta: {}", oids.len() - 1)), "{out}");
        for d in [src, home] {
            let _ = fs::remove_dir_all(d);
        }
    }

    fn blob_entry(body: &[u8]) -> (GitOid, Vec<u8>) {
        (git_hash(GitObjKind::Blob, body), encode_pack_entry(GitObjKind::Blob, body).unwrap())
    }

    fn is_too_large(e: &anyhow::Error) -> bool {
        e.downcast_ref::<ObjectTooLarge>().is_some()
    }

    #[test]
    fn memory_limits_are_checked_before_data_is_inflated() {
        let dir = tmp_dir("limits");
        // A zlib bomb: the header claims more than the limit; nothing is inflated.
        let bomb = {
            let mut e = entry_header(OBJ_BLOB, MAX_PACKED_OBJECT as u64 + 1);
            e.extend_from_slice(&zlib(&[0u8; 4096]));
            e
        };
        let (b, small) = (GitOid::Sha1([6; 20]), blob_entry(&[b'x'; 300]));
        // Two REF deltas of 200 bytes each on top of a 300-byte base.
        let d1: Vec<u8> = [&[0xac, 0x02, 0xac, 0x02, 0x90, 0xac, 0x02][..], &[0u8; 193]].concat();
        let (r1, r2) = (GitOid::Sha1([0x11; 20]), GitOid::Sha1([0x12; 20]));
        raw_pack(&dir, &[(b, bomb), small.clone(), (r1, ref_delta(small.0, &d1)), (r2, ref_delta(r1, &d1))]);
        let set = GitPackSet::new(dir.join("pack"));
        let err = set.read(&b).unwrap_err();
        assert!(is_too_large(&err) && format!("{err:#}").contains(&b.to_string()), "{err:#}");
        // The sum of buffered deltas counts against the limit too.
        let pack = Arc::new(GitPack::open_limited(&only_file(&dir.join("pack"), "idx"), 350).unwrap());
        let none = |_: &GitOid| -> Result<Option<Located>> { Ok(None) };
        assert!(is_too_large(&read_packed(&pack, pack.find(&r2).unwrap(), &none, pack.limit).unwrap_err()));
        // A delta target over the limit is refused before any output exists.
        assert!(is_too_large(&apply_delta(b"abc", &[3, 0x80, 0x80, 0x80, 0x40, 1, b'x'], 1 << 20).unwrap_err()));
        // An index far larger than its pack allows is refused from its size, without reading it.
        let idx = only_file(&dir.join("pack"), "idx");
        File::options().write(true).open(&idx).unwrap().set_len(1 << 40).unwrap();
        assert!(format!("{:#}", GitPack::open(&idx).unwrap_err()).contains("does not fit"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn imports_list_objects_over_the_limit_instead_of_reading_them() {
        let src = deltified_repo(&["gc", "-q"]);
        let big = git(&src, &["rev-parse", "HEAD~1:d0/f0.txt"]);
        let big = GitOid::from_hex(big.trim()).unwrap();
        let oids = reachable(&src);
        let home = tmp_dir("large");
        let pool = ObjectPool::open(&home).unwrap();
        let report = pool
            .import_git_objects_packed_limited(
                &src.join(".git/objects"),
                &oids,
                &|_, _| false,
                1000,
                crate::pool::PACK_IMPORT_BUFFER,
            )
            .unwrap();
        assert!(report.large.contains(&big), "{:?}", report.large);
        assert_eq!(report.packed + report.large.len(), oids.len());
        assert!(report.absent.is_empty());
        for d in [src, home] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_index_removed_during_reload_is_not_a_failure() {
        let dir = tmp_dir("vanished");
        let live = blob_entry(b"live\n");
        raw_pack(&dir, std::slice::from_ref(&live));
        // A listed index that is gone by the time it is opened.
        std::os::unix::fs::symlink(dir.join("nowhere.idx"), dir.join("pack/pack-gone.idx")).unwrap();
        let set = GitPackSet::new(dir.join("pack"));
        assert!(set.read(&live.0).unwrap().is_some());
        assert!(set.read(&GitOid::Sha1([8; 20])).unwrap().is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_repaired_index_is_read_again_in_the_same_time_tick() {
        let dir = tmp_dir("repaired");
        let obj = blob_entry(b"repaired\n");
        let idx = raw_pack(&dir, std::slice::from_ref(&obj)).with_extension("idx");
        let good = fs::read(&idx).unwrap();
        let mut bad = good.clone();
        *bad.last_mut().unwrap() ^= 1;
        let before = fs::metadata(dir.join("pack")).unwrap().modified().unwrap();
        fs::write(&idx, &bad).unwrap();
        let set = GitPackSet::new(dir.join("pack"));
        assert!(set.read(&obj.0).is_err());
        fs::write(&idx, &good).unwrap();
        File::open(dir.join("pack")).unwrap().set_modified(before).unwrap();
        assert!(set.read(&obj.0).unwrap().is_some());
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn an_unlistable_pack_directory_fails_closed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp_dir("eacces");
        let obj = blob_entry(b"hidden\n");
        raw_pack(&dir, std::slice::from_ref(&obj));
        let pack_dir = dir.join("pack");
        fs::set_permissions(&pack_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let listable = fs::read_dir(&pack_dir).is_ok();
        let set = GitPackSet::new(pack_dir.clone());
        let res = set.read(&obj.0);
        fs::set_permissions(&pack_dir, fs::Permissions::from_mode(0o755)).unwrap();
        if !listable {
            assert!(res.is_err(), "an unreadable directory must not look empty");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_index_rename_keeps_a_pack_another_import_published() {
        let dir = tmp_dir("rename");
        let obj = blob_entry(b"published\n");
        let mut w = GitPackWriter::create(&dir.join("tmp"), 1).unwrap();
        w.append(obj.0, &obj.1).unwrap();
        let name = format!(
            "pack-{}",
            hex::encode({
                let mut h = Sha1::new();
                h.update(b"PACK");
                h.update(2u32.to_be_bytes());
                h.update(1u32.to_be_bytes());
                h.update(&obj.1);
                <[u8; 20]>::from(h.finalize())
            })
        );
        // Something already holds the index name, so the rename fails.
        fs::create_dir_all(dir.join("pack").join(format!("{name}.idx/held"))).unwrap();
        assert!(w.finish(&dir.join("pack")).is_err());
        assert!(dir.join("pack").join(format!("{name}.pack")).is_file(), "a pack whose index exists must stay");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn delta_rejects_out_of_range_copy() {
        // base size 3, target size 4, copy offset 0 length 4 (past the base).
        assert!(apply_delta(b"abc", &[3, 4, 0x90, 4], MAX_PACKED_OBJECT).is_err());
        assert_eq!(apply_delta(b"abc", &[3, 4, 0x90, 3, 1, b'd'], MAX_PACKED_OBJECT).unwrap(), b"abcd");
    }

    #[test]
    fn a_corrupt_unused_fanout_bucket_is_refused_even_in_an_empty_pack() {
        let dir = tmp_dir("fanout");
        let mut pack = b"PACK".to_vec();
        pack.extend_from_slice(&2u32.to_be_bytes());
        pack.extend_from_slice(&0u32.to_be_bytes());
        let sum = Sha1::digest(&pack);
        pack.extend_from_slice(&sum);
        fs::write(dir.join("pack-empty.pack"), &pack).unwrap();
        let idx = |bucket: u32| {
            let mut idx = IDX_MAGIC.to_vec();
            idx.extend_from_slice(&2u32.to_be_bytes());
            for i in 0..256 {
                idx.extend_from_slice(&(if i == 0x10 { bucket } else { 0 }).to_be_bytes());
            }
            idx.extend_from_slice(&sum);
            let idx_sum = Sha1::digest(&idx);
            idx.extend_from_slice(&idx_sum);
            fs::write(dir.join("pack-empty.idx"), idx).unwrap();
        };
        idx(0);
        assert!(GitPack::open(&dir.join("pack-empty.idx")).is_ok(), "an empty pack with a clean index opens");
        // Bucket 0x10 claims five objects, but the count, and so the last bucket, is zero. No
        // object starts with 0x10, so only a fanout check catches it before a lookup would read
        // past the ID table.
        idx(5);
        let err = GitPack::open(&dir.join("pack-empty.idx")).unwrap_err();
        assert!(format!("{err:#}").contains("corrupt fanout"), "{err:#}");
        assert!(GitPackSet::new(dir.clone()).read(&GitOid::Sha1([0x10; 20])).is_err());
        // A nonempty pack can also have a bad bucket far from every real ID.
        let obj = blob_entry(b"one");
        let index = raw_pack(&dir, std::slice::from_ref(&obj)).with_extension("idx");
        let unused = if obj.0.as_bytes()[0] < 128 { 200 } else { 10 };
        reseal_idx(&index, |bytes, _| bytes[8 + unused * 4..12 + unused * 4].copy_from_slice(&5u32.to_be_bytes()));
        assert!(format!("{:#}", GitPack::open(&index).unwrap_err()).contains("corrupt fanout"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn delta_caches_of_all_packs_share_one_budget() {
        let dir = tmp_dir("cache");
        let open = |name: &str, body: &[u8]| {
            GitPack::open(&raw_pack(&dir.join(name), &[blob_entry(body)]).with_extension("idx")).unwrap()
        };
        let (a, b) = (open("a", b"a\n"), open("b", b"b\n"));
        let base = vec![0u8; DELTA_CACHE_BYTES / 8];
        for at in 0..7 {
            a.remember(at, GitObjKind::Blob, &base);
            b.remember(at, GitObjKind::Blob, &base);
        }
        let held = |p: &GitPack| {
            p.cache.iter().map(|s| s.read().unwrap().values().map(|base| base.1.len()).sum::<usize>()).sum::<usize>()
        };
        let total = held(&a) + held(&b);
        assert!((1..=DELTA_CACHE_BYTES).contains(&total), "{total} bytes cached");
        drop((a, b));
        // Releasing both packs makes room for a new cache. Duplicate inserts reuse its entry.
        let small = open("small", b"small");
        small.remember(0, GitObjKind::Blob, b"");
        let first = small.cached(0).unwrap();
        small.remember(0, GitObjKind::Blob, b"");
        assert!(Arc::ptr_eq(&first, &small.cached(0).unwrap()));
        assert_eq!(small.cache.iter().map(|s| s.read().unwrap().len()).sum::<usize>(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn unreadable_source_metadata_fails_closed() {
        let src = tmp_dir("srcmeta");
        let objects = src.join("objects");
        // A directory where the alternates file belongs cannot be read.
        fs::create_dir_all(objects.join("info/alternates")).unwrap();
        assert!(SourceGitObjects::open(&objects, MAX_PACKED_OBJECT).is_err());
        fs::remove_dir(objects.join("info/alternates")).unwrap();
        fs::write(objects.join("info/alternates"), vec![b'#'; MAX_PREALLOC + 1]).unwrap();
        assert!(SourceGitObjects::open(&objects, MAX_PACKED_OBJECT).is_err());
        fs::remove_file(objects.join("info/alternates")).unwrap();
        // A file where the pack directory belongs cannot be listed.
        fs::write(objects.join("pack"), b"not a directory").unwrap();
        assert!(SourceGitObjects::open(&objects, MAX_PACKED_OBJECT).is_err());
        fs::remove_file(objects.join("pack")).unwrap();
        // Git skips a missing alternate; a missing objects directory is an error.
        fs::write(objects.join("info/alternates"), format!("{}\n", src.join("gone").display())).unwrap();
        assert!(SourceGitObjects::open(&objects, MAX_PACKED_OBJECT).is_ok());
        assert!(SourceGitObjects::open(&src.join("gone"), MAX_PACKED_OBJECT).is_err());
        let _ = fs::remove_dir_all(src);
    }

    #[test]
    fn small_delta_with_a_large_ancestor_retries_within_the_same_budget() {
        let objects = tmp_dir("deep-budget");
        let home = tmp_dir("deep-pool");
        let base = blob_entry(&vec![b'a'; 1 << 20]);
        let middle = git_hash(GitObjKind::Blob, b"a");
        let tip = git_hash(GitObjKind::Blob, b"b");
        let shrink = ref_delta(base.0, &[0x80, 0x80, 0x40, 1, 0x90, 1]);
        let change = ref_delta(middle, &[1, 1, 1, b'b']);
        let base_id = base.0;
        raw_pack(&objects, &[base, (middle, shrink), (tip, change)]);
        let src = SourceGitObjects::open(&objects, MAX_PACKED_OBJECT).unwrap();
        assert!(is_too_large(&src.read_limited(&tip, 256 << 10).unwrap_err()));
        assert_eq!(src.read(&tip).unwrap().unwrap().1, b"b");
        // A warmed cache must check the same limit before cloning a base.
        assert!(is_too_large(&src.read_limited(&base_id, 256 << 10).unwrap_err()));
        let pool = ObjectPool::open(&home).unwrap();
        let other = GitOid::Sha1([0xff; 20]);
        let mut ids = vec![other; 90];
        ids[0] = tip;
        let report = pool.import_git_objects_packed(&objects, &ids, &|_, _| false).unwrap();
        assert_eq!(report.packed, 1);
        assert_eq!(report.absent, ids[1..]);
        assert!(report.peak_bytes > 66 << 20 && report.peak_bytes <= crate::pool::PACK_IMPORT_BUFFER);
        assert_eq!(pool.get_git_object(&tip).unwrap().1, b"b");
        for d in [objects, home] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn a_packed_import_stays_within_its_byte_budget() {
        const SIZE: usize = 3000;
        let src = tmp_dir("budget");
        git(&src, &["init", "-q", "-b", "main"]);
        // Incompressible bodies, so Git stores them whole and their entries stay near `SIZE`.
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..48 {
            let body: Vec<u8> = (0..SIZE)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            fs::write(src.join(format!("f{i}.bin")), body).unwrap();
        }
        git(&src, &["add", "-A"]);
        git(&src, &["commit", "-q", "-m", "random"]);
        git(&src, &["gc", "-q"]);
        let oids = reachable(&src);
        let objects = src.join(".git/objects");
        let calls = AtomicUsize::new(0);
        let count = |_: GitObjKind, _: &[u8]| {
            calls.fetch_add(1, Ordering::Relaxed);
            false
        };
        let threads = rayon::ThreadPoolBuilder::new().num_threads(8).build().unwrap();
        let budget = 8 << 10;
        let home = tmp_dir("budget-pool");
        let pool = ObjectPool::open(&home).unwrap();
        let report = threads
            .install(|| pool.import_git_objects_packed_limited(&objects, &oids, &count, MAX_PACKED_OBJECT, budget))
            .unwrap();
        assert_eq!(report.packed, oids.len());
        assert_eq!(calls.load(Ordering::Relaxed), oids.len());
        // Only the object the writer needs next may go past a tiny test budget.
        let one_object = 2 * SIZE + SIZE / 1024 + 64;
        assert!(report.peak_bytes > 0 && report.peak_bytes <= budget + one_object, "peak {} bytes", report.peak_bytes);
        // A budget below every object still finishes, one object at a time, into the same pack.
        let tiny = tmp_dir("budget-tiny");
        let tiny_pool = ObjectPool::open(&tiny).unwrap();
        threads
            .install(|| tiny_pool.import_git_objects_packed_limited(&objects, &oids, &|_, _| false, MAX_PACKED_OBJECT, 1))
            .unwrap();
        assert_eq!(only_file(&home.join("git/pack"), "pack").file_name(), only_file(&tiny.join("git/pack"), "pack").file_name());
        let parallel = tmp_dir("budget-parallel");
        let parallel_pool = ObjectPool::open(&parallel).unwrap();
        let normal = threads.install(|| parallel_pool.import_git_objects_packed(&objects, &oids, &count)).unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2 * oids.len());
        assert!(normal.peak_bytes <= crate::pool::PACK_IMPORT_BUFFER);
        assert_eq!(
            only_file(&home.join("git/pack"), "pack").file_name(),
            only_file(&parallel.join("git/pack"), "pack").file_name()
        );
        for d in [src, home, tiny, parallel] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn git_object_size_reads_loose_whole_and_delta_packs_and_batch() {
        let src = deltified_repo(&["gc", "-q", "--aggressive"]);
        let oids = reachable(&src);
        // 1. Direct GitPackSet::size on Git's own deltified pack (covers OFS_DELTA + whole).
        let pack_set = GitPackSet::new(src.join(".git/objects/pack"));
        let source = SourceGitObjects::open(&src.join(".git/objects"), MAX_PACKED_OBJECT).unwrap();
        let mut checked_packed = 0usize;
        for oid in &oids {
            let (_, body) = source.read(oid).unwrap().unwrap();
            if let Some(sz) = pack_set.size(oid).unwrap() {
                assert_eq!(sz, body.len() as u64, "pack_set.size mismatch for {oid}");
                checked_packed += 1;
            }
        }
        assert!(checked_packed > 10);

        // 2. ObjectPool::git_object_size and git_object_sizes_batch across packed + loose + missing.
        let home = tmp_dir("size-pool");
        let pool = ObjectPool::open(&home).unwrap();
        pool.import_git_objects_packed(&src.join(".git/objects"), &oids, &|_, _| false).unwrap();
        let loose_body = b"loose object payload for header-only size check\n";
        let loose_oid = pool.put_git_object(GitObjKind::Blob, loose_body).unwrap();
        let missing_oid = GitOid::Sha1([0xab; 20]);

        assert_eq!(pool.git_object_size(&loose_oid).unwrap(), loose_body.len() as u64);
        assert!(pool.git_object_size(&missing_oid).is_err());

        let mut query = oids.clone();
        query.push(loose_oid);
        query.push(missing_oid);
        let batch: std::collections::HashMap<_, _> = pool.git_object_sizes_batch(&query).into_iter().collect();
        assert_eq!(batch.get(&loose_oid), Some(&(loose_body.len() as u64)));
        assert!(!batch.contains_key(&missing_oid));
        for oid in &oids {
            let (_, body) = source.read(oid).unwrap().unwrap();
            assert_eq!(pool.git_object_size(oid).unwrap(), body.len() as u64);
            assert_eq!(batch.get(oid), Some(&(body.len() as u64)));
        }

        // 3. REF_DELTA pack size check.
        let ref_src = deltified_repo(&["-c", "repack.useDeltaBaseOffset=false", "repack", "-adfq"]);
        let ref_set = GitPackSet::new(ref_src.join(".git/objects/pack"));
        let ref_source = SourceGitObjects::open(&ref_src.join(".git/objects"), MAX_PACKED_OBJECT).unwrap();
        for oid in reachable(&ref_src) {
            if let Some(sz) = ref_set.size(&oid).unwrap() {
                let (_, body) = ref_source.read(&oid).unwrap().unwrap();
                assert_eq!(sz, body.len() as u64, "ref-delta size mismatch for {oid}");
            }
        }

        // 4. Streaming delta header > 128 compressed bytes before emitting first output byte
        //    (empty stored deflate blocks prefix a valid REF_DELTA stream) + over-limit refusal.
        let stream_dir = tmp_dir("delta-stream");
        let base_oid = git_hash(GitObjKind::Blob, b"abc");
        let delta_payload = [3u8, 5, 5, b'h', b'e', b'l', b'l', b'o'];
        // Build a valid zlib stream with 32 empty non-final stored blocks (5 bytes each = 160 bytes)
        // before the final stored block carrying `delta_payload`.
        let mut z = vec![0x78u8, 0x01];
        for _ in 0..32 {
            z.extend_from_slice(&[0x00, 0x00, 0x00, 0xff, 0xff]);
        }
        z.push(0x01); // final stored block
        let dlen = delta_payload.len() as u16;
        z.extend_from_slice(&dlen.to_le_bytes());
        z.extend_from_slice(&(!dlen).to_le_bytes());
        z.extend_from_slice(&delta_payload);
        // Adler-32 of delta_payload
        let (mut s1, mut s2) = (1u32, 0u32);
        for &b in &delta_payload {
            s1 = (s1 + b as u32) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        z.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());
        let mut delta_entry = entry_header(OBJ_REF_DELTA, delta_payload.len() as u64);
        delta_entry.extend_from_slice(base_oid.as_bytes());
        delta_entry.extend_from_slice(&z);
        let target_oid = git_hash(GitObjKind::Blob, b"hello");
        let huge_oid = GitOid::Sha1([0xee; 20]);
        let mut huge_entry = entry_header(OBJ_BLOB, MAX_PACKED_OBJECT as u64 + 1);
        huge_entry.extend_from_slice(&zlib(b"x"));
        raw_pack(&stream_dir, &[(target_oid, delta_entry), (huge_oid, huge_entry)]);
        let stream_set = GitPackSet::new(stream_dir.join("pack"));
        assert_eq!(stream_set.size(&target_oid).unwrap(), Some(5));
        assert!(stream_set.size(&huge_oid).is_err(), "over-limit pack entry size must be refused");

        for d in [src, home, ref_src, stream_dir] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn sha256_ref_delta_pack_read_and_size() {
        let src = tmp_dir("sha256-ref-delta");
        git(&src, &["init", "-q", "--object-format=sha256", "-b", "main"]);
        git(&src, &["config", "user.name", "T"]);
        git(&src, &["config", "user.email", "t@e"]);
        for r in 0..5 {
            for i in 0..10 {
                let body: String = (0..40).map(|l| format!("r{r}-f{i}-line-{l}\n")).collect();
                fs::write(src.join(format!("f_{i}.txt")), body).unwrap();
            }
            git(&src, &["add", "-A"]);
            git(&src, &["commit", "-q", "-m", &format!("sha256 delta {r}")]);
        }
        git(&src, &["-c", "repack.useDeltaBaseOffset=false", "repack", "-adfq"]);
        let oids = reachable(&src);
        assert!(oids.iter().all(|o| o.algo() == GitHashAlgo::Sha256));
        let set = GitPackSet::new_with(src.join(".git/objects/pack"), GitHashAlgo::Sha256);
        let source = SourceGitObjects::open_with(&src.join(".git/objects"), GitHashAlgo::Sha256, MAX_PACKED_OBJECT).unwrap();
        let home = tmp_dir("sha256-ref-delta-pool");
        let pool = ObjectPool::open(&home).unwrap();
        pool.import_git_objects_packed(&src.join(".git/objects"), &oids, &|_, _| false).unwrap();
        let mut checked = 0usize;
        for oid in &oids {
            let (kind, body) = source.read(oid).unwrap().unwrap();
            assert_eq!(git_hash_with(GitHashAlgo::Sha256, kind, &body), *oid);
            assert_eq!(set.size(oid).unwrap(), Some(body.len() as u64));
            assert_eq!(pool.get_git_object(oid).unwrap(), (kind, body.clone()));
            assert_eq!(pool.git_object_size(oid).unwrap(), body.len() as u64);
            checked += 1;
        }
        assert!(checked > 20);
        for d in [src, home] {
            let _ = fs::remove_dir_all(d);
        }
    }
}
