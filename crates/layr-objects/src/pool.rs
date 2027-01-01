use crate::{
    GitCommitData,
    cdc::fastcdc_chunks,
    cost::{Cost, add, inc},
    crypto::LayerKey,
    decode_git_commit, decode_git_tag,
    fsutil::{FileStatKey, StatAt, ctime_marker, has_trusted_ctime, time_parts},
    git_codec::{GitObjKind, decode_loose_git_with, encode_loose_git_with, git_hash_with},
    git_pack::{
        GitPackSet, GitPackWriter, MAX_PACKED_OBJECT, ObjectTooLarge, PackWrite, SourceGitObjects, encode_pack_entry,
        freshen_pack,
    },
    id::{GitHashAlgo, GitOid, ObjectId},
    pack::{PackCompactReport, PackGcCandidate, PackGcReport, PackStore},
};
use DecodedBlobFrame::*;
use GitHashAlgo::*;
use GitObjKind::*;
use anyhow::{Context, Result, anyhow, bail};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{from_slice, to_vec};
#[cfg(unix)]
use std::fs::Permissions;
use std::str::from_utf8;
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    fs::{
        self, File, OpenOptions, TryLockError, create_dir_all, metadata, read_dir, remove_file, rename, symlink_metadata, write,
    },
    io::{Cursor, ErrorKind::*, Read, Write},
    marker::PhantomData,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process, str,
    sync::{Arc, MutexGuard, OnceLock, atomic::Ordering::Relaxed},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use zstd_safe::{CCtx, DCtx, InBuffer, OutBuffer, ResetDirective, WriteBuf, compress_bound, get_error_name};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Files larger than this threshold are split into fixed 1 MiB content-addressed chunks
/// so incremental changes in huge build artifacts deduplicate at chunk granularity.
const CHUNK_THRESHOLD: usize = 1024 * 1024;
const CHUNK_SIZE: usize = 1024 * 1024;
const ZSTD_LEVEL: i32 = 3;
/// Maximum allowed decompressed frame length for a single object frame (`RAW1` / `CHK1`).
/// Bounds memory allocation before decompression to prevent OOM DoS from untrusted frames.
pub const MAX_BLOB_FRAME_RAW_LEN: u64 = 64 * 1024 * 1024;
/// Minimum byte length of a valid blob frame (`4-byte magic + 8-byte u64 len + >=4-byte zstd magic`).
pub(crate) const MIN_BLOB_FRAME_LEN: u64 = 16;
/// Minimum byte length of a valid zlib-compressed loose Git object (2-byte header + payload + 4-byte adler32).
const MIN_GIT_OBJECT_LEN: u64 = 8;
/// `stat_index/*.tsv`: `dev ino size mtime mtime_ns ctime ctime_ns oid path` per trusted file.
const STAT_INDEX_HEADER: &str = "#v3";
const RAW_LEAF_INDEX_MAGIC: &[u8; 8] = b"RAWIDX1\0";
const RAW_LEAF_INDEX_NAME: &str = ".gc-raw-index";

/// True only when `path` is a regular file with at least `min_len` bytes, so truncated or
/// zero-byte leftovers from a crash / read-only remount are never silently deduplicated against.
fn is_valid_existing_file(path: &Path, min_len: u64) -> bool {
    metadata(path).is_ok_and(|m| m.is_file() && m.len() >= min_len)
}

/// Whether the file at `path` is valid and its mtime was refreshed (`UTIME_NOW`), so concurrent GC
/// cannot collect it when it is reused without rewriting.
fn touch_existing_file(path: &Path, min_len: u64) -> bool {
    is_valid_existing_file(path, min_len) && touch_mtime(path)
}

/// Count a write that an already stored copy replaced.
fn deduped(reused: bool) -> bool {
    if reused {
        inc(Cost::ObjectsDeduped);
    }
    reused
}

/// Optional read-through callback for transparently fetching missing objects from
/// LAN peers or S3/cloud remotes (ADR-0005, ADR-0008).
pub trait ReadThroughFetcher: Send + Sync {
    fn fetch_blob(&self, id: &ObjectId) -> Result<Option<Vec<u8>>>;
    fn fetch_git(&self, oid: &GitOid) -> Result<Option<Vec<u8>>>;
    /// Fetch a batch of missing blob frames (single-flight deduplicated in `ReadThroughCascade`).
    fn fetch_blobs_batch(&self, ids: &[ObjectId]) -> Result<HashMap<ObjectId, Vec<u8>>> {
        let mut out = HashMap::with_capacity(ids.len());
        for &id in ids {
            if let Some(frame) = self.fetch_blob(&id)? {
                out.insert(id, frame);
            }
        }
        Ok(out)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum EntryKind {
    #[default]
    File,
    Executable,
    Symlink,
    Dir,
    /// First-class conflict entry recorded directly in a tree (ADR-0004).
    Conflict,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TreeEntry {
    pub name: String,
    pub kind: EntryKind,
    pub mode: u32,
    pub size: u64,
    pub mtime: i64,
    /// Nanoseconds of `mtime`. Build tools compare outputs written within one second, so cache
    /// trees keep them; zero is omitted, which leaves source trees and older trees unchanged.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub mtime_nsec: u32,
    /// Distinguishes an explicit 1970-01-01T00:00:00Z timestamp from absent metadata.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub epoch_mtime: bool,
    /// Present for `Layer("main")` public files/symlinks/dirs (canonical Git SHA-1).
    pub git_oid: Option<GitOid>,
    /// Present for encrypted layer objects, cache trees, or chunked blobs (BLAKE3).
    pub object_id: Option<ObjectId>,
    /// Present for symlinks when stored inline.
    pub symlink_target: Option<String>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl TreeEntry {
    /// The recorded `mtime`, or `None` when none was recorded (both parts zero). A time before
    /// 1970 or with invalid nanoseconds is an error: a restore cannot order it, so it fails
    /// rather than give the entry the time of the restore.
    pub fn modified(&self) -> Result<Option<SystemTime>> {
        if (self.mtime, self.mtime_nsec) == (0, 0) {
            return Ok(self.epoch_mtime.then_some(UNIX_EPOCH));
        }
        if self.mtime < 0 || self.mtime_nsec >= 1_000_000_000 {
            bail!("{} has a time before 1970 or an invalid one", self.name);
        }
        UNIX_EPOCH
            .checked_add(Duration::new(self.mtime as u64, self.mtime_nsec))
            .map(Some)
            .with_context(|| format!("{} has a time out of range", self.name))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Tree {
    pub entries: BTreeMap<String, TreeEntry>,
}

/// Validate a single-segment entry name (used by nested cache trees to block path traversal
/// and Windows drive-prefixed components like `C:file`, while preserving literal Unix `\`).
pub fn validate_single_segment_name(name: &str) -> Result<()> {
    use std::path::Component;
    if name.is_empty() || name.contains(['/', '\0']) || (cfg!(windows) && name.contains('\\')) {
        bail!("invalid tree entry name '{name}'");
    }
    let mut comps = Path::new(name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(seg)), None) if seg.to_str() == Some(name) => Ok(()),
        _ => bail!("invalid tree entry name '{name}'"),
    }
}

fn validate_tree_entry_path(name: &str) -> Result<()> {
    if name.is_empty() || name.starts_with('/') || name.split('/').any(|s| validate_single_segment_name(s).is_err()) {
        bail!("invalid tree entry path '{name}'");
    }
    Ok(())
}

impl Tree {
    pub fn encode(&self) -> Result<Vec<u8>> {
        Ok(to_vec(self)?)
    }

    pub fn decode(raw: &[u8]) -> Result<Self> {
        let tree: Self = from_slice(raw)?;
        for (k, e) in &tree.entries {
            if k != &e.name {
                bail!("tree entry key '{k}' does not match name '{}'", e.name);
            }
            validate_tree_entry_path(&e.name)?;
        }
        Ok(tree)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChunkManifest {
    pub total_len: u64,
    pub chunks: Vec<ObjectId>,
    /// Per-chunk byte lengths for variable-size (FastCDC) chunked files. Omitted for fixed-size chunks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunk_lens: Vec<u32>,
}

/// Decoded payload of a raw content-addressed blob frame after BLAKE3 verification.
#[derive(Clone, Debug)]
pub enum DecodedBlobFrame {
    Raw(Vec<u8>),
    Chunked(ChunkManifest),
}

/// Decompress and BLAKE3-verify a raw encoded blob frame (`RAW1` / `CHK1`) in memory without
/// writing it to the local `ObjectPool`. Enforces `MAX_BLOB_FRAME_RAW_LEN` for network/streaming use.
pub fn decode_and_verify_blob_frame(expected_id: &ObjectId, frame: &[u8]) -> Result<DecodedBlobFrame> {
    decode_and_verify_blob_frame_inner(expected_id, frame, Some(MAX_BLOB_FRAME_RAW_LEN))
}

/// Maximum decompressed size permitted for legacy local unchunked private roots.
const MAX_LEGACY_PRIVATE_RAW_LEN: usize = 1024 * 1024 * 1024;

fn decode_and_verify_blob_frame_inner(expected_id: &ObjectId, frame: &[u8], max_raw: Option<u64>) -> Result<DecodedBlobFrame> {
    if frame.len() < 12 {
        bail!("truncated object frame for {expected_id}");
    }
    let magic = &frame[..4];
    let raw_len_u64 = u64::from_le_bytes(frame[4..12].try_into()?);
    let payload = if let Some(lim) = max_raw {
        if raw_len_u64 > lim {
            bail!("object frame {expected_id} raw_len {raw_len_u64} exceeds maximum {lim}");
        }
        let raw_len = usize::try_from(raw_len_u64)?;
        zstd_decompress(&frame[12..], raw_len)?
    } else {
        // Legacy local unchunked private root: stream-decompress with a hard cap rather than
        // pre-allocating from an untrusted header length before BLAKE3 verification.
        zstd_decompress_bounded(&frame[12..], MAX_LEGACY_PRIVATE_RAW_LEN)?
    };
    if payload.len() as u64 != raw_len_u64 {
        bail!("object frame {expected_id} decompressed length mismatch: header={raw_len_u64}, actual={}", payload.len());
    }
    let actual = ObjectId::hash_tagged(magic, &payload);
    if actual != *expected_id {
        bail!("object hash mismatch: expected {expected_id}, got {actual}");
    }
    match magic {
        b"RAW1" => Ok(Raw(payload)),
        b"CHK1" => {
            let manifest: ChunkManifest = from_slice(&payload)?;
            if manifest.total_len > (manifest.chunks.len() as u64).saturating_mul(MAX_BLOB_FRAME_RAW_LEN) {
                bail!("chunk manifest {expected_id} total_len {} exceeds chunk bound", manifest.total_len);
            }
            if !manifest.chunk_lens.is_empty() {
                if manifest.chunk_lens.len() != manifest.chunks.len() {
                    bail!("chunk_lens count mismatch in {expected_id}");
                }
                let sum: u64 = manifest.chunk_lens.iter().map(|&n| u64::from(n)).sum();
                if sum != manifest.total_len {
                    bail!("chunk_lens sum {sum} != total_len {} in {expected_id}", manifest.total_len);
                }
            }
            Ok(Chunked(manifest))
        }
        _ => bail!("unknown object magic in {expected_id}"),
    }
}

fn verify_chunk_part(manifest: &ChunkManifest, idx: usize, cid: &ObjectId, part: &[u8], so_far: u64) -> Result<u64> {
    if let Some(&expected) = manifest.chunk_lens.get(idx)
        && part.len() != expected as usize
    {
        bail!("chunk {cid} length mismatch: manifest={expected}, actual={}", part.len());
    }
    let next = so_far.checked_add(part.len() as u64).context("chunked blob size overflow")?;
    if next > manifest.total_len {
        bail!("chunked blob exceeds declared total_len {} at chunk {cid}", manifest.total_len);
    }
    Ok(next)
}

/// Result of [`ObjectPool::import_git_objects_packed`].
#[derive(Debug, Default)]
pub struct PackedImport {
    /// Objects written to the new pack.
    pub packed: usize,
    /// Objects not found in the source objects directories, for the caller to import another way.
    pub absent: Vec<GitOid>,
    /// Packed objects for which `keep` returned true.
    pub kept: Vec<GitOid>,
    /// Objects over [`MAX_PACKED_OBJECT`], for the caller to import another way.
    pub large: Vec<GitOid>,
    /// The most bytes reserved at once for reads and encoded entries (see
    /// [`ObjectPool::import_git_objects_packed`]).
    pub peak_bytes: usize,
}

/// Payload budget for parallel reads and their queued entries. The writer may retry one
/// larger read after all workers have finished the batch.
pub(crate) const PACK_IMPORT_BUFFER: usize = 256 << 20;

/// Shared lock-free content-addressed object pool (`~/.layr/objects/`).
///
/// Layout:
/// - `blobs/<xx>/<blake3>`: zstd-compressed blobs, trees, chunk manifests, encrypted private objects, caches
/// - `git/<xx>/<sha1>`: canonical zlib-compressed SHA-1 Git loose objects for `Layer("main")` ONLY
///   (physically separated so `.git/objects/info/alternates` can point straight here with zero leak!)
/// - `git/pack/pack-<sha1>.{pack,idx}`: the same kind of objects in SHA-1 Git packs (bulk imports)
/// - `git-sha256/<xx>/<sha256>` & `git-sha256/pack/`: canonical SHA-256 Git objects/packs (`extensions.objectFormat = sha256`)
#[derive(Clone)]
pub struct ObjectPool {
    root: PathBuf,
    packs: Arc<PackStore>,
    git_packs: Arc<GitPackSet>,
    git_sha256_packs: Arc<GitPackSet>,
    fetcher: Option<Arc<dyn ReadThroughFetcher>>,
}

/// Holds a shared GC barrier and decrements the per-thread pin count before releasing the lock.
/// `!Send` (cannot migrate to another thread where `THREAD_PINS` would leak) yet `Sync` (can be
/// borrowed across scoped Rayon parallel reads that finish before the guard drops).
pub struct GitPackPinGuard {
    packs: Arc<GitPackSet>,
    packs_sha256: Arc<GitPackSet>,
    _lock: fs::File,
    _not_send: PhantomData<MutexGuard<'static, ()>>,
}

impl Drop for GitPackPinGuard {
    fn drop(&mut self) {
        self.packs.pin_exit();
        self.packs_sha256.pin_exit();
    }
}

impl fmt::Debug for ObjectPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectPool").field("root", &self.root).finish()
    }
}

impl ObjectPool {
    fn from_parts(root: PathBuf, packs: PackStore) -> Self {
        let git_packs = Arc::new(GitPackSet::new_with(root.join("git").join("pack"), Sha1));
        let git_sha256_packs = Arc::new(GitPackSet::new_with(root.join("git-sha256").join("pack"), Sha256));
        Self { root, packs: Arc::new(packs), git_packs, git_sha256_packs, fetcher: None }
    }

    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        create_dir_all(root.join("blobs"))?;
        create_dir_all(root.join("git"))?;
        create_dir_all(root.join("tmp"))?;
        let packs = PackStore::open(root.join("packs"), root.join("tmp"))?;
        Ok(Self::from_parts(root, packs))
    }

    /// Open an existing object pool strictly read-only without creating directories.
    pub fn open_readonly(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        let packs = PackStore::open_readonly(root.join("packs"), root.join("tmp"));
        Self::from_parts(root, packs)
    }

    /// Follow a chain of `GitObjKind::Tag` objects starting at `start`, returning all visited tag
    /// OIDs and the final non-tag `(oid, kind)` (or `Ok(None)` if `allow_missing` and an object
    /// is absent from a local-only pool). Fails closed on cycles, decode errors, and read/fetch errors.
    pub fn peel_git_tag_chain(
        &self,
        start: &GitOid,
        pinned: bool,
        allow_missing: bool,
    ) -> Result<Option<(Vec<GitOid>, GitOid, GitObjKind)>> {
        let mut cur = *start;
        let mut tags = vec![];
        let mut seen = HashSet::new();
        loop {
            if !seen.insert(cur) {
                bail!("Git tag cycle detected at {cur}");
            }
            if allow_missing && self.fetcher.is_none() && !self.git_object_exists(&cur)? {
                return Ok(None);
            }
            let res = if pinned { self.get_git_object_pinned(&cur) } else { self.get_git_object(&cur) };
            match res {
                Ok((Tag, raw)) => {
                    tags.push(cur);
                    let (next, _) = decode_git_tag(&raw).with_context(|| format!("decode Git tag {cur}"))?;
                    cur = next;
                }
                Ok((kind, _)) => return Ok(Some((tags, cur, kind))),
                Err(e) => return Err(e).with_context(|| format!("read Git object {cur} while peeling tag chain")),
            }
        }
    }

    pub fn reload_packs(&self) {
        self.packs.reload();
        self.git_packs.reload();
        self.git_sha256_packs.reload();
    }

    pub fn reload_git_packs_if_changed(&self) {
        self.git_packs.reload_if_changed();
        self.git_sha256_packs.reload_if_changed();
    }

    pub fn compact_loose_raw_blobs(
        &self,
        live_blobs: &HashSet<ObjectId>,
        budget_bytes: u64,
        min_count: usize,
    ) -> Result<PackCompactReport> {
        self.packs.compact_loose_raw_blobs(&self.root.join("blobs"), live_blobs, budget_bytes, min_count)
    }

    pub fn plan_gc_packs_at(
        &self,
        live_blobs: &HashSet<ObjectId>,
        cutoff: SystemTime,
        grace: Duration,
    ) -> (PackGcReport, Vec<PackGcCandidate>) {
        self.packs.plan_gc_packs_at(live_blobs, cutoff, grace)
    }

    pub fn snapshot_barrier(&self) -> Result<fs::File> {
        Ok(OpenOptions::new().create(true).read(true).append(true).open(self.root.join(".snapshot.lock"))?)
    }

    pub fn lock_gc_shared(&self) -> Result<fs::File> {
        let f = self.snapshot_barrier()?;
        f.lock_shared()?;
        Ok(f)
    }

    /// Pin loaded Git packs under a read-only shared GC barrier so batch reads skip per-object
    /// pack path stats. Never creates `.snapshot.lock` on read-only pools (`Ok(None)` if absent,
    /// unreadable, unsupported, or busy when `!blocking`).
    pub fn pin_git_packs(&self, blocking: bool) -> Result<Option<GitPackPinGuard>> {
        let file = match File::open(self.root.join(".snapshot.lock")) {
            Ok(f) => f,
            Err(e) if matches!(e.kind(), NotFound | PermissionDenied | Unsupported) => {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        let locked = if blocking {
            file.lock_shared()
        } else {
            match file.try_lock_shared() {
                Ok(()) => Ok(()),
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => Err(e),
            }
        };
        match locked {
            Err(e) if matches!(e.kind(), PermissionDenied | Unsupported) => return Ok(None),
            res => res?,
        }
        self.git_packs.pin_enter();
        self.git_sha256_packs.pin_enter();
        Ok(Some(GitPackPinGuard {
            packs: Arc::clone(&self.git_packs),
            packs_sha256: Arc::clone(&self.git_sha256_packs),
            _lock: file,
            _not_send: PhantomData,
        }))
    }

    /// Sample the filesystem's own mtime clock via a fresh 0-byte file in `objects/tmp/`.
    /// When `grace` is zero, waits at most one coarse filesystem timer tick so pre-mark objects are `< cutoff`.
    pub fn fs_clock_cutoff(&self, grace: Duration) -> Result<SystemTime> {
        let sample = || -> Result<SystemTime> {
            let p = self.tmp_path("gc-clock");
            let mtime = File::create(&p)?.metadata()?.modified()?;
            let _ = remove_file(&p);
            Ok(mtime)
        };
        let t0 = sample()?;
        if grace.is_zero() {
            let deadline = Instant::now() + Duration::from_millis(25);
            while Instant::now() < deadline {
                let t1 = sample()?;
                if t1 > t0 {
                    return Ok(t1);
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(t0)
    }

    pub fn write_repack_candidate(&self, cand: &PackGcCandidate) -> Result<bool> {
        self.packs.write_repack_candidate(cand)
    }

    pub fn remove_pack_if_stale(&self, name: &str, threshold: Option<SystemTime>) -> Result<bool> {
        self.packs.remove_pack_if_stale(name, threshold, &self.root.join(".snapshot.lock"))
    }

    pub fn with_fetcher(mut self, fetcher: Arc<dyn ReadThroughFetcher>) -> Self {
        self.fetcher = Some(fetcher);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Directory usable directly in `.git/objects/info/alternates` for zero-copy SHA-1 Git reads.
    pub fn git_objects_dir(&self) -> PathBuf {
        self.git_objects_dir_for(Sha1)
    }

    /// Directory usable directly in `.git/objects/info/alternates` for the given Git hash algorithm.
    pub fn git_objects_dir_for(&self, algo: GitHashAlgo) -> PathBuf {
        match algo {
            Sha1 => self.root.join("git"),
            Sha256 => self.root.join("git-sha256"),
        }
    }

    fn git_packs_for(&self, algo: GitHashAlgo) -> &GitPackSet {
        match algo {
            Sha1 => &self.git_packs,
            Sha256 => &self.git_sha256_packs,
        }
    }

    pub fn blob_path(&self, id: &ObjectId) -> PathBuf {
        self.root.join("blobs").join(id.bucket()).join(id.to_hex())
    }

    pub fn git_path(&self, oid: &GitOid) -> PathBuf {
        let hex = oid.to_hex();
        self.git_objects_dir_for(oid.algo()).join(&hex[..2]).join(&hex[2..])
    }

    pub fn has_blob(&self, id: &ObjectId) -> bool {
        self.packs.contains(id)
            || is_valid_existing_file(&self.blob_path(id), MIN_BLOB_FRAME_LEN)
            || (self.packs.refresh_if_changed() && self.packs.contains(id))
    }

    /// An unreadable pack counts as not holding `oid`: callers fetch or import it again, and a
    /// read of it fails (see [`GitPackSet`]).
    pub fn has_git(&self, oid: &GitOid) -> bool {
        is_valid_existing_file(&self.git_path(oid), MIN_GIT_OBJECT_LEN)
            || self.git_packs_for(oid.algo()).contains(oid).unwrap_or(false)
    }

    // A write can skip its loose copy only if GC will give the pack a new grace period.
    fn freshen_packed_git(&self, oid: &GitOid) -> Result<bool> {
        let algo = oid.algo();
        let git_dir = self.git_objects_dir_for(algo);
        // A linked git directory would redirect the loose fallback too.
        match symlink_metadata(&git_dir) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => bail!("{} is a symlink or not a directory", git_dir.display()),
            Err(e) if e.kind() == NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        let packs = self.git_packs_for(algo);
        if !symlink_metadata(packs.dir()).is_ok_and(|m| m.is_dir()) {
            return Ok(false);
        }
        let Ok(_pin) = self.import_pin() else { return Ok(false) };
        let Ok(Some((pack, _))) = packs.lookup(oid) else { return Ok(false) };
        Ok(freshen_pack(pack.path()).is_ok())
    }

    /// Check one transfer batch under the GC barrier. Release it before any network I/O.
    pub fn missing_git_for_transfer(&self, oids: &[GitOid]) -> Result<HashSet<GitOid>> {
        if oids.is_empty() {
            return Ok(HashSet::new());
        }
        let _pin = self.import_pin()?;
        self.git_packs.reload_if_changed();
        self.git_sha256_packs.reload_if_changed();
        Ok(oids.par_iter().copied().filter(self.needs_git_write()).collect())
    }

    /// Return objects without a freshened pack or valid loose copy, after one pack reload.
    /// Call while holding [`Self::import_pin`] and keep the pin until a ref reaches the objects.
    pub fn missing_git(&self, oids: &[GitOid]) -> Vec<GitOid> {
        self.git_packs.reload();
        self.git_sha256_packs.reload();
        oids.par_iter().copied().filter(self.needs_git_write()).collect()
    }

    fn needs_git_write(&self) -> impl Fn(&GitOid) -> bool + Sync + '_ {
        // Share one freshening result per pack across workers, without allocating a path per object.
        let packs: Vec<_> = self
            .git_packs
            .loaded_packs()
            .into_iter()
            .chain(self.git_sha256_packs.loaded_packs())
            .map(|p| (p, OnceLock::new()))
            .collect();
        move |oid| {
            let packed = packs
                .iter()
                .any(|(pack, fresh)| pack.find(oid).is_some() && *fresh.get_or_init(|| freshen_pack(pack.path()).is_ok()));
            if packed {
                return false;
            }
            !touch_existing_file(&self.git_path(oid), MIN_GIT_OBJECT_LEN)
        }
    }

    /// A shared hold on the GC snapshot barrier (`objects/.snapshot.lock`). GC marks and removes
    /// Git packs under the exclusive lock, so neither happens between an import's first
    /// [`Self::missing_git`] and the ref that makes its objects reachable.
    pub fn import_pin(&self) -> Result<fs::File> {
        self.lock_gc_shared()
    }

    /// Whether any copy of `oid` exists, even a damaged loose file that `has_git` rejects. Fails
    /// when it is in no readable pack and a pack could not be opened.
    pub fn git_object_exists(&self, oid: &GitOid) -> Result<bool> {
        Ok(self.git_path(oid).try_exists()? || self.git_packs_for(oid.algo()).contains(oid)?)
    }

    /// Copy `oids` from another repository's objects directory (and its alternates) into one new
    /// pack. Each object is read directly, its ID verified, and the pack is durable before this
    /// returns. `keep` sees every packed object while its body is in memory. Entries go into the
    /// pack in the order of `oids`, so the same input gives the same pack.
    ///
    /// Each parallel batch reserves at most 256 MiB for payloads. Each slot covers either
    /// buffered deltas, base and target, or the body and its encoded entry. A read too big
    /// for a slot is retried in order by the writer after the parallel batch finishes,
    /// using space reserved inside that same budget. Objects above the 64 MiB per-buffer
    /// limit go to `large` for the caller to handle through Git.
    /// These are payload lengths, not RSS. Allocation slack, codec state, indexes, caller
    /// memory and the process-wide 64 MiB delta cache are separate.
    pub fn import_git_objects_packed(
        &self,
        objects_dir: &Path,
        oids: &[GitOid],
        keep: &(dyn Fn(GitObjKind, &[u8]) -> bool + Sync),
    ) -> Result<PackedImport> {
        self.import_git_objects_packed_limited(objects_dir, oids, keep, MAX_PACKED_OBJECT, PACK_IMPORT_BUFFER)
    }

    fn finish_git_pack(&self, writer: GitPackWriter, count: usize) -> Result<bool> {
        let packs = self.git_packs_for(writer.algo());
        let written = matches!(writer.finish(packs.dir())?, PackWrite::Written(_));
        if written {
            inc(Cost::GitPacksWritten);
            add(Cost::GitObjectsPacked, count as u64);
        }
        packs.reload();
        Ok(written)
    }

    pub(crate) fn import_git_objects_packed_limited(
        &self,
        objects_dir: &Path,
        oids: &[GitOid],
        keep: &(dyn Fn(GitObjKind, &[u8]) -> bool + Sync),
        limit: usize,
        budget: usize,
    ) -> Result<PackedImport> {
        if oids.is_empty() {
            return Ok(PackedImport::default());
        }
        let algo = oids[0].algo();
        if oids.iter().any(|o| o.algo() != algo) {
            bail!("mixed Git hash algorithms in packed import batch");
        }
        let limit = limit.min(MAX_PACKED_OBJECT);
        let src = SourceGitObjects::open_with(objects_dir, algo, limit)?;
        let mut writer = GitPackWriter::create_with(&self.root.join("tmp"), algo, u32::try_from(oids.len())?)?;
        let mut out = PackedImport::default();
        enum Fetched {
            Packed(Vec<u8>, bool),
            Absent,
            Large,
            Retry(usize),
        }
        use Fetched::*;
        // Three buffers during delta resolution. During encoding the third covers zlib
        // expansion, with room for headers even for empty objects.
        let slot = |cap: usize| 3 * cap + 64;
        let fetch = |oid: &GitOid, cap: usize| -> Result<Fetched> {
            match src.read_limited(oid, cap) {
                Ok(Some((kind, body))) => {
                    let entry = encode_pack_entry(kind, &body)?;
                    if entry.len() + body.len() > slot(cap) {
                        bail!("encoded Git object {oid} exceeds its slot");
                    }
                    Ok(Packed(entry, keep(kind, &body)))
                }
                Ok(None) => Ok(Absent),
                Err(e) => match e.downcast_ref::<ObjectTooLarge>() {
                    Some(err) if err.size <= limit as u64 && cap < limit => {
                        Ok(Retry((err.size as usize).max(cap * 2).min(limit)))
                    }
                    Some(_) => Ok(Large),
                    None => Err(e),
                },
            }
        };
        // Leave room for one full-size read alongside all later entries. A test budget
        // smaller than one such read permits only the current object, with no lookahead.
        let remaining = budget.saturating_sub(slot(limit));
        let cap = limit.min(256 << 10).min(remaining / 3);
        let width = (1 + remaining / slot(cap)).min(4096);
        for batch in oids.chunks(width) {
            let reserved = batch.len() * slot(cap);
            out.peak_bytes = out.peak_bytes.max(reserved);
            let entries = batch.par_iter().map(|oid| fetch(oid, cap)).collect::<Result<Vec<_>>>()?;
            for (i, (oid, mut item)) in batch.iter().zip(entries).enumerate() {
                // No worker holds a read buffer or waits for space here. Every retry frees
                // its previous buffers before increasing the cap, even with a one-byte budget.
                while let Retry(next) = item {
                    out.peak_bytes = out.peak_bytes.max((batch.len() - i - 1) * slot(cap) + slot(next));
                    item = fetch(oid, next)?;
                }
                match item {
                    Packed(entry, keep) => {
                        writer.append(*oid, &entry)?;
                        add(Cost::ObjectBytesWritten, entry.len() as u64);
                        if keep {
                            out.kept.push(*oid);
                        }
                    }
                    Absent => out.absent.push(*oid),
                    Large => out.large.push(*oid),
                    Retry(_) => unreachable!(),
                }
            }
        }
        out.packed = oids.len() - out.absent.len() - out.large.len();
        if out.packed > 0 {
            self.finish_git_pack(writer, out.packed)?;
        }
        Ok(out)
    }

    /// Check whether `id` exists locally and refresh its mtime (`UTIME_NOW`) so concurrent GC
    /// cannot collect it when reused without rewriting. Returns `false` if missing or untouchable.
    pub fn touch_blob_if_present(&self, id: &ObjectId) -> bool {
        let _pin = self.lock_gc_shared().ok();
        self.packs.touch_pack_if_contains(id)
            || touch_existing_file(&self.blob_path(id), MIN_BLOB_FRAME_LEN)
            || (self.packs.refresh_if_changed() && self.packs.touch_pack_if_contains(id))
    }

    /// Check whether `id` and every chunk referenced by a `CHK1` manifest exist locally,
    /// refreshing their mtimes so concurrent GC cannot delete reused chunks.
    pub fn touch_blob_closure_if_present(&self, id: &ObjectId) -> bool {
        if !self.touch_blob_if_present(id) {
            return false;
        }
        match self.chunk_manifest_ids(id) {
            Ok(None) => true,
            Ok(Some(chunks)) => {
                let mut seen = HashSet::with_capacity(chunks.len());
                chunks.into_iter().all(|c| !seen.insert(c) || self.touch_blob_if_present(&c))
            }
            Err(_) => false,
        }
    }

    /// Refresh mtime on an existing object file (and enforce mode 0600 when `private`), marking it
    /// deduplicated if present and valid.
    fn freshen_existing(path: &Path, private: bool, min_len: u64) -> Result<bool> {
        if !touch_existing_file(path, min_len) {
            return Ok(false);
        }
        #[cfg(not(unix))]
        let _ = private;
        #[cfg(unix)]
        if private && (metadata(path)?.permissions().mode() & 0o777) != 0o600 {
            fs::set_permissions(path, Permissions::from_mode(0o600))?;
        }
        Ok(deduped(true))
    }

    /// Whether a new write of blob `id` can reuse the stored copy: a pack (never for a private
    /// blob) or the loose file at `path` (ensuring mode 0600 when `private`).
    fn reuse_blob(&self, id: &ObjectId, path: &Path, private: bool) -> Result<bool> {
        let _pin = self.lock_gc_shared()?;
        if !private && self.packs.touch_pack_if_contains(id) {
            return Ok(deduped(true));
        }
        Self::freshen_existing(path, private, MIN_BLOB_FRAME_LEN)
    }

    /// A unique path in `objects/tmp/`.
    fn tmp_path(&self, tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        self.root.join("tmp").join(format!("{tag}-{}-{nanos}-{}", process::id(), rand::random::<u32>()))
    }

    /// Lock-free atomic write (temp file + rename, born mode 0600 for private blobs).
    /// Only deduplicates when the existing file is valid AND its mtime was successfully refreshed.
    fn atomic_write(&self, dst: &Path, bytes: &[u8], private: bool, min_len: u64) -> Result<()> {
        let _gc_pin = self.lock_gc_shared()?;
        if Self::freshen_existing(dst, private, min_len)? {
            return Ok(());
        }
        if let Some(parent) = dst.parent() {
            create_dir_all(parent)?;
        }
        let tmp = self.tmp_path("tmp");
        {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            if private {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            #[cfg(unix)]
            if private {
                f.set_permissions(Permissions::from_mode(0o600))?;
            }
            f.write_all(bytes)?;
        }
        // On concurrent identical content-addressed writes, rename is atomic on POSIX.
        if let Err(e) = rename(&tmp, dst) {
            let _ = remove_file(&tmp);
            if Self::freshen_existing(dst, private, min_len)? {
                return Ok(());
            }
            return Err(e.into());
        }
        inc(Cost::ObjectsWritten);
        add(Cost::ObjectBytesWritten, bytes.len() as u64);
        Ok(())
    }

    /// Compute the exact content-addressed `ObjectId` that `put_blob(data)` produces without writing to disk.
    pub fn blob_object_id(data: &[u8]) -> Result<ObjectId> {
        if data.len() > CHUNK_THRESHOLD {
            let chunks: Vec<_> = data.chunks(CHUNK_SIZE).map(|c| ObjectId::hash_tagged(b"RAW1", c)).collect();
            return Ok(ObjectId::hash_tagged(
                b"CHK1",
                &to_vec(&ChunkManifest { total_len: data.len() as u64, chunks, chunk_lens: vec![] })?,
            ));
        }
        Ok(ObjectId::hash_tagged(b"RAW1", data))
    }

    /// Store raw bytes in `~/.layr/objects/blobs/` (zstd-compressed; chunked if > 1 MiB).
    pub fn put_blob(&self, data: &[u8]) -> Result<ObjectId> {
        self.put_blob_inner(data, false)
    }

    /// Store a bounded snapshot of a file using the same chunks as put_blob.
    pub fn put_file(&self, mut file: fs::File) -> Result<ObjectId> {
        let len = file.metadata()?.len();
        let mut buf = vec![0; len.min(CHUNK_SIZE as u64) as usize];
        if len <= CHUNK_THRESHOLD as u64 {
            file.read_exact(&mut buf)?;
            return self.put_blob(&buf);
        }
        let mut chunks = vec![];
        for offset in (0..len).step_by(CHUNK_SIZE) {
            let part = &mut buf[..(len - offset).min(CHUNK_SIZE as u64) as usize];
            file.read_exact(part)?;
            chunks.push(self.put_raw_chunk(part)?);
        }
        self.put_chunked_manifest(len, chunks)
    }

    /// Byte window of a file encoded by `put_file`, `put_blob`, or variable-size FastCDC.
    pub fn blob_window(&self, id: &ObjectId, pos: u64, limit: usize) -> Result<Vec<u8>> {
        let slice = |data: &[u8], start: usize| {
            let rest = data.get(start..).unwrap_or_default();
            rest[..rest.len().min(limit)].to_vec()
        };
        match decode_and_verify_blob_frame(id, &self.get_blob_raw_frame(id)?)? {
            Raw(data) => Ok(slice(&data, usize::try_from(pos)?)),
            Chunked(m) => {
                if pos >= m.total_len {
                    return Ok(vec![]);
                }
                if m.chunk_lens.is_empty() {
                    let part = m.chunks.get(usize::try_from(pos)? / CHUNK_SIZE).context("short chunk manifest")?;
                    let mut rem = MAX_BLOB_FRAME_RAW_LEN;
                    let data = self.get_blob_depth(part, false, 1, &mut rem)?;
                    return Ok(slice(&data, pos as usize % CHUNK_SIZE));
                }
                let mut cur = 0u64;
                for (cid, &len) in m.chunks.iter().zip(&m.chunk_lens) {
                    let end = cur.checked_add(u64::from(len)).context("chunk offset overflow")?;
                    if pos < end {
                        let mut rem = MAX_BLOB_FRAME_RAW_LEN;
                        let data = self.get_blob_depth(cid, false, 1, &mut rem)?;
                        if data.len() != len as usize {
                            bail!("chunk {cid} length mismatch: manifest={len}, actual={}", data.len());
                        }
                        return Ok(slice(&data, (pos - cur) as usize));
                    }
                    cur = end;
                }
                Ok(vec![])
            }
        }
    }

    /// Store already-encrypted envelope bytes with mode 0600 (zero-knowledge storage).
    pub fn put_encrypted_blob(&self, ciphertext: &[u8]) -> Result<ObjectId> {
        self.put_blob_inner(ciphertext, true)
    }

    /// Store a single unchunked raw blob frame (`RAW1`) — used by chunked EROFS / block stores
    /// that manage fixed-size content-addressed chunks (e.g. 64 KiB / 256 KiB) directly.
    pub fn put_raw_chunk(&self, data: &[u8]) -> Result<ObjectId> {
        self.put_raw_frame(b"RAW1", data, false)
    }

    /// Store a `CHK1` `ChunkManifest` referencing pre-stored chunk `ObjectId`s.
    /// Automatically participates in `collect_blob_closure`, peer sync, S3 push, and GC.
    pub fn put_chunked_manifest(&self, total_len: u64, chunks: Vec<ObjectId>) -> Result<ObjectId> {
        self.put_chunked_manifest_with_lens(total_len, chunks, vec![])
    }

    /// Store a variable-size `CHK1` `ChunkManifest` with explicit per-chunk byte lengths.
    pub fn put_chunked_manifest_with_lens(
        &self,
        total_len: u64,
        chunks: Vec<ObjectId>,
        chunk_lens: Vec<u32>,
    ) -> Result<ObjectId> {
        let encoded = to_vec(&ChunkManifest { total_len, chunks, chunk_lens })?;
        if encoded.len() as u64 > MAX_BLOB_FRAME_RAW_LEN {
            bail!(
                "chunk manifest size ({} bytes) exceeds maximum frame limit ({MAX_BLOB_FRAME_RAW_LEN} bytes); increase chunk_size",
                encoded.len()
            );
        }
        self.put_raw_frame(b"CHK1", &encoded, false)
    }

    /// Decode a `CHK1` `ChunkManifest` directly without reassembling all chunks into memory.
    pub fn get_chunk_manifest(&self, id: &ObjectId) -> Result<ChunkManifest> {
        let frame = self.get_blob_raw_frame(id)?;
        match decode_and_verify_blob_frame(id, &frame)? {
            Chunked(m) => Ok(m),
            Raw(_) => bail!("object {id} is RAW1, expected CHK1 chunk manifest"),
        }
    }

    fn put_blob_inner(&self, data: &[u8], private: bool) -> Result<ObjectId> {
        if data.len() > CHUNK_THRESHOLD {
            let chunks = data.chunks(CHUNK_SIZE).map(|c| self.put_raw_frame(b"RAW1", c, private)).collect::<Result<_>>()?;
            let manifest = to_vec(&ChunkManifest { total_len: data.len() as u64, chunks, chunk_lens: vec![] })?;
            return self.put_raw_frame(b"CHK1", &manifest, private);
        }
        self.put_raw_frame(b"RAW1", data, private)
    }

    fn put_raw_frame(&self, magic: &[u8; 4], payload: &[u8], private: bool) -> Result<ObjectId> {
        let id = ObjectId::hash_tagged(magic, payload);
        let path = self.blob_path(&id);
        if self.reuse_blob(&id, &path, private)? {
            return Ok(id);
        }
        self.atomic_write(&path, &encode_blob_frame(magic, payload)?, private, MIN_BLOB_FRAME_LEN)?;
        Ok(id)
    }

    /// Read raw encoded frame bytes (for zero-knowledge peer/S3 replication).
    pub fn get_blob_raw_frame(&self, id: &ObjectId) -> Result<Vec<u8>> {
        self.get_blob_raw_frame_inner(id, false)
    }

    fn get_blob_raw_frame_inner(&self, id: &ObjectId, private: bool) -> Result<Vec<u8>> {
        let loose = || {
            let path = self.blob_path(id);
            if !is_valid_existing_file(&path, MIN_BLOB_FRAME_LEN) {
                return None;
            }
            match fs::read(&path) {
                Ok(b) => Some(Ok(b)),
                Err(e) if e.kind() == NotFound => None,
                Err(e) => Some(Err(e.into())),
            }
        };
        let new_pack = || self.packs.refresh_if_changed().then(|| self.packs.read_frame(id)).flatten();
        if let Some(frame) = self.packs.read_frame(id).or_else(loose).or_else(new_pack) {
            inc(Cost::ObjectReads);
            return frame;
        }
        let path = self.blob_path(id);
        if let Some(f) = &self.fetcher
            && let Some(bytes) = f.fetch_blob(id)?
        {
            decode_and_verify_blob_frame(id, &bytes)?;
            self.atomic_write(&path, &bytes, private, MIN_BLOB_FRAME_LEN)?;
            inc(Cost::ObjectReads);
            return Ok(bytes);
        }
        if path.is_file() {
            bail!("corrupt truncated object {id}");
        }
        bail!("missing object {id}");
    }

    /// Store an already-encoded frame received from a remote peer/S3 (verifying hash!).
    pub fn put_blob_raw_frame(&self, expected_id: &ObjectId, frame: &[u8], private: bool) -> Result<()> {
        let dst = self.blob_path(expected_id);
        if self.reuse_blob(expected_id, &dst, private)? {
            return Ok(());
        }
        decode_and_verify_blob_frame(expected_id, frame)?;
        self.atomic_write(&dst, frame, private, MIN_BLOB_FRAME_LEN)
    }

    /// Read and reassemble a blob (transparently invoking `ReadThroughFetcher` on local miss).
    pub fn get_blob(&self, id: &ObjectId) -> Result<Vec<u8>> {
        self.get_blob_inner(id, false)
    }

    /// Ensure all `ids` are present in the local pool, fetching missing ones in a single batched
    /// read-through call when a `ReadThroughFetcher` is attached.
    pub fn ensure_blobs(&self, ids: &[ObjectId]) -> Result<()> {
        self.ensure_blobs_private(ids, false)
    }

    /// Like [`Self::ensure_blobs`], storing hydrated frames with `private` permissions (`0600`).
    pub fn ensure_blobs_private(&self, ids: &[ObjectId], private: bool) -> Result<()> {
        let Some(f) = &self.fetcher else {
            return Ok(());
        };
        let mut seen = HashSet::with_capacity(ids.len());
        let missing: Vec<_> = ids.iter().copied().filter(|id| seen.insert(*id) && !self.has_blob(id)).collect();
        if missing.is_empty() {
            return Ok(());
        }
        let fetched = f.fetch_blobs_batch(&missing)?;
        fetched.par_iter().try_for_each(|(id, frame)| self.put_blob_raw_frame(id, frame, private))
    }

    fn get_blob_inner(&self, id: &ObjectId, private: bool) -> Result<Vec<u8>> {
        const MAX_REASSEMBLED_BLOB_BYTES: u64 = 1 << 30;
        let mut remaining = MAX_REASSEMBLED_BLOB_BYTES;
        self.get_blob_depth(id, private, 0, &mut remaining)
    }

    fn get_blob_depth(&self, id: &ObjectId, private: bool, depth: u8, remaining: &mut u64) -> Result<Vec<u8>> {
        if depth > 8 {
            bail!("chunk manifest nesting depth exceeded at {id}");
        }
        let frame = self.get_blob_raw_frame_inner(id, private)?;
        // Only local unchunked private roots (depth == 0) may exceed MAX_BLOB_FRAME_RAW_LEN
        // (pre-v2.2 compatibility); every child chunk frame is strictly bounded.
        let lim = (!(private && depth == 0)).then_some(MAX_BLOB_FRAME_RAW_LEN);
        match decode_and_verify_blob_frame_inner(id, &frame, lim)? {
            Raw(payload) => {
                if payload.len() as u64 > *remaining {
                    bail!("reassembled blob {id} exceeds size limit");
                }
                *remaining -= payload.len() as u64;
                Ok(payload)
            }
            Chunked(manifest) => {
                if manifest.total_len > *remaining {
                    bail!("chunked blob {id} total_len {} exceeds size limit", manifest.total_len);
                }
                let _ = self.ensure_blobs_private(&manifest.chunks, private);
                let mut out = Vec::with_capacity((manifest.total_len as usize).min(4 << 20));
                let mut acc = 0u64;
                for (idx, cid) in manifest.chunks.iter().enumerate() {
                    let part = self.get_blob_depth(cid, private, depth + 1, remaining)?;
                    acc = verify_chunk_part(&manifest, idx, cid, &part, acc)?;
                    out.extend_from_slice(&part);
                }
                if acc != manifest.total_len {
                    bail!("chunked blob {id} length mismatch: manifest={}, actual={acc}", manifest.total_len);
                }
                Ok(out)
            }
        }
    }

    /// Encrypt and store a private layer object (mode 0600, AEAD bound to layer+kind).
    pub fn put_private_object(&self, key: &LayerKey, layer_name: &str, kind: &str, plaintext: &[u8]) -> Result<ObjectId> {
        let ct = key.encrypt(layer_name, kind, plaintext)?;
        self.put_encrypted_blob(&ct)
    }

    /// Fetch and decrypt a private layer object.
    pub fn get_private_object(&self, key: &LayerKey, layer_name: &str, kind: &str, id: &ObjectId) -> Result<Vec<u8>> {
        let ct = self.get_blob_inner(id, true)?;
        key.decrypt(layer_name, kind, &ct)
    }

    /// Store a canonical SHA-1 Git object (`Layer("main")` ONLY) in `objects/git/<xx>/<sha1>`.
    pub fn put_git_object(&self, kind: GitObjKind, body: &[u8]) -> Result<GitOid> {
        self.put_git_object_with(Sha1, kind, body)
    }

    /// Store a canonical Git object using `algo` in `objects/git` (SHA-1) or `objects/git-sha256` (SHA-256).
    pub fn put_git_object_with(&self, algo: GitHashAlgo, kind: GitObjKind, body: &[u8]) -> Result<GitOid> {
        // Hash first: an object already stored needs no compression.
        let oid = git_hash_with(algo, kind, body);
        let path = self.git_path(&oid);
        {
            let _gc_pin = self.lock_gc_shared()?;
            if deduped(self.freshen_packed_git(&oid)? || touch_existing_file(&path, MIN_GIT_OBJECT_LEN)) {
                return Ok(oid);
            }
        }
        let (_, compressed) = encode_loose_git_with(algo, kind, body)?;
        self.atomic_write(&path, &compressed, false, MIN_GIT_OBJECT_LEN)?;
        Ok(oid)
    }

    /// Store raw compressed Git loose bytes received from a remote peer/Git bridge (verifying digest).
    pub fn put_git_raw(&self, expected_oid: &GitOid, compressed: &[u8]) -> Result<()> {
        let (_kind, actual, _body) = decode_loose_git_with(expected_oid.algo(), compressed)?;
        if actual != *expected_oid {
            bail!("git object {} mismatch: expected {expected_oid}, got {actual}", expected_oid.algo());
        }
        if deduped(self.freshen_packed_git(expected_oid)?) {
            return Ok(());
        }
        self.atomic_write(&self.git_path(expected_oid), compressed, false, MIN_GIT_OBJECT_LEN)
    }

    pub fn put_git_objects_batch(&self, items: &[(GitOid, GitObjKind, &[u8])]) -> Result<usize> {
        let mut seen = HashSet::with_capacity(items.len());
        let unique: Vec<_> = items.iter().filter(|(o, _, _)| seen.insert(*o)).collect();
        let missing = self.missing_git_for_transfer(&unique.iter().map(|(o, _, _)| *o).collect::<Vec<_>>())?;
        let to_store: Vec<_> = unique.into_iter().filter(|(o, _, _)| missing.contains(o)).collect();
        if to_store.is_empty() {
            return Ok(0);
        }
        to_store.par_iter().try_for_each(|(exp, k, b)| {
            let act = git_hash_with(exp.algo(), *k, b);
            if act != *exp {
                bail!("git object {} mismatch: expected {exp}, got {act}", exp.algo());
            }
            Ok(())
        })?;
        let (packable, mut loose): (Vec<_>, Vec<_>) = to_store.into_iter().partition(|(_, _, b)| b.len() <= MAX_PACKED_OBJECT);
        for algo in [Sha1, Sha256] {
            let subset: Vec<_> = packable.iter().copied().filter(|(o, _, _)| o.algo() == algo).collect();
            if subset.len() < 100 {
                loose.extend(subset);
            } else {
                let encoded: Vec<_> = subset
                    .par_iter()
                    .map(|(o, k, b)| {
                        add(Cost::ObjectBytesTranscoded, b.len() as u64);
                        Ok((*o, encode_pack_entry(*k, b)?))
                    })
                    .collect::<Result<_>>()?;
                let mut w = GitPackWriter::create_with(&self.root.join("tmp"), algo, u32::try_from(encoded.len())?)?;
                let mut bytes = 0u64;
                for (o, e) in &encoded {
                    w.append(*o, e)?;
                    bytes += e.len() as u64;
                }
                if self.finish_git_pack(w, encoded.len())? {
                    add(Cost::ObjectsWritten, encoded.len() as u64);
                    add(Cost::ObjectBytesWritten, bytes);
                }
            }
        }
        loose.par_iter().try_for_each(|(o, k, b)| self.put_git_object_with(o.algo(), *k, b).map(|_| ()))?;
        Ok(missing.len())
    }

    pub fn get_git_raw(&self, oid: &GitOid) -> Result<Vec<u8>> {
        let path = self.git_path(oid);
        if let Ok(bytes) = fs::read(&path)
            && bytes.len() as u64 >= MIN_GIT_OBJECT_LEN
        {
            inc(Cost::ObjectReads);
            return Ok(bytes);
        }
        let (kind, body) = self.get_git_object_inner(oid, false)?;
        Ok(encode_loose_git_with(oid.algo(), kind, &body)?.1)
    }

    pub fn get_git_commit(&self, oid: &GitOid) -> Result<GitCommitData> {
        let (kind, raw) = self.get_git_object(oid)?;
        if kind != Commit {
            bail!("expected Git commit {oid}, got {kind:?}");
        }
        decode_git_commit(&raw).with_context(|| format!("decode Git commit {oid}"))
    }

    pub fn get_git_object(&self, oid: &GitOid) -> Result<(GitObjKind, Vec<u8>)> {
        self.get_git_object_inner(oid, false)
    }

    /// Return the uncompressed byte length of a Git object without inflating the full payload.
    pub fn git_object_size(&self, oid: &GitOid) -> Result<u64> {
        let packs = self.git_packs_for(oid.algo());
        let mut pack_err = None;
        match packs.size_if_loaded(oid) {
            Ok(Some(sz)) => return Ok(sz),
            Ok(None) => {}
            Err(e) => pack_err = Some(e),
        }
        let path = self.git_path(oid);
        match File::open(&path) {
            Ok(mut f) => {
                let mut zbuf = [0u8; 128];
                let n = f.read(&mut zbuf)?;
                if n >= MIN_GIT_OBJECT_LEN as usize {
                    let mut dec = flate2::Decompress::new(true);
                    let mut hdr = [0u8; 64];
                    if dec.decompress(&zbuf[..n], &mut hdr, flate2::FlushDecompress::None).is_ok()
                        && let Some((header, _)) = hdr[..dec.total_out() as usize].split_once(|&b| b == 0)
                        && let Ok(s) = from_utf8(header)
                        && let Some((kind_str, len_str)) = s.split_once(' ')
                        && GitObjKind::from_str(kind_str).is_ok()
                        && !len_str.is_empty()
                        && !(len_str.len() > 1 && len_str.starts_with('0'))
                        && len_str.bytes().all(|b| b.is_ascii_digit())
                        && let Ok(sz) = len_str.parse::<u64>()
                    {
                        return Ok(sz);
                    }
                }
                Ok(self.get_git_object(oid)?.1.len() as u64)
            }
            Err(e) if e.kind() == NotFound => {
                if pack_err.is_none()
                    && let Ok(Some(sz)) = packs.size(oid)
                {
                    return Ok(sz);
                }
                Ok(self.get_git_object(oid)?.1.len() as u64)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Resolve uncompressed sizes for a batch of Git objects in parallel (header-only where possible).
    pub fn git_object_sizes_batch(&self, oids: &[GitOid]) -> Vec<(GitOid, u64)> {
        use rayon::prelude::*;
        oids.par_iter().filter_map(|&oid| self.git_object_size(&oid).ok().map(|sz| (oid, sz))).collect()
    }

    /// Non-blocking background read-ahead of immutable Git blobs across Rayon workers.
    /// Worker panics are caught so background read-ahead can never abort the host process.
    pub fn spawn_git_blob_prefetch(&self, oids: Vec<GitOid>, on_loaded: impl Fn(GitOid, Vec<u8>) + Send + Sync + 'static) {
        use rayon::prelude::*;
        if oids.is_empty() {
            return;
        }
        let pool = self.clone();
        rayon::spawn(move || {
            let _ = catch_unwind(AssertUnwindSafe(move || {
                oids.into_par_iter().for_each(|oid| {
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        if let Ok((Blob, body)) = pool.get_git_object(&oid) {
                            on_loaded(oid, body);
                        }
                    }));
                });
            }));
        });
    }

    /// Read a Git object after `reload_git_packs_if_changed()` under the GC barrier (skips per-read pack path stat).
    pub fn get_git_object_pinned(&self, oid: &GitOid) -> Result<(GitObjKind, Vec<u8>)> {
        self.get_git_object_inner(oid, true)
    }

    fn get_git_object_inner(&self, oid: &GitOid, pinned: bool) -> Result<(GitObjKind, Vec<u8>)> {
        let packs = self.git_packs_for(oid.algo());
        let mut pack_err = None;
        match packs.read_if_loaded(oid, pinned) {
            Ok(Some(packed)) => {
                inc(Cost::ObjectReads);
                return Ok(packed);
            }
            Ok(None) => {}
            Err(e) => pack_err = Some(e),
        }
        let path = self.git_path(oid);
        let raw = match fs::read(&path) {
            Ok(bytes) if bytes.len() as u64 >= MIN_GIT_OBJECT_LEN => {
                inc(Cost::ObjectReads);
                bytes
            }
            other => {
                let truncated = other.is_ok();
                if let Err(ref e) = other
                    && e.kind() != NotFound
                {
                    return Err(other.unwrap_err().into());
                }
                if let Some(err) = pack_err {
                    return Err(err);
                }
                if let Some(packed) = packs.read(oid)? {
                    inc(Cost::ObjectReads);
                    return Ok(packed);
                }
                if let Some(f) = &self.fetcher
                    && let Some(bytes) = f.fetch_git(oid)?
                {
                    self.put_git_raw(oid, &bytes)?;
                    bytes
                } else if truncated {
                    bail!("corrupt truncated git object {oid}");
                } else {
                    bail!("missing git object {oid}");
                }
            }
        };
        let (kind, actual, body) = decode_loose_git_with(oid.algo(), &raw)?;
        if actual != *oid {
            bail!("git object integrity failure for {oid}");
        }
        Ok((kind, body))
    }

    /// Store a directory tree (e.g. a build `Cache` directory) content-addressed into `blobs/`.
    ///
    /// Uses a two-phase parallel pipeline (`rayon`): walks directory structure first,
    /// then reads, FastCDC-chunks, BLAKE3-hashes, and zstd-compresses all regular files
    /// across all CPU cores before encoding deterministic bottom-up `Tree` objects.
    ///
    /// See [`Self::ingest_cache`] for the stat index and the caller's contract.
    pub fn ingest_dir_as_cache_tree(&self, dir: &Path) -> Result<(ObjectId, u64)> {
        let (tree, bytes, _) = self.ingest_cache(dir, false, &|_, _| false)?;
        Ok((tree, bytes))
    }

    /// Build graphs need a baseline older than every output, including previous builds. Entries
    /// matched by `skip(path, is_dir)` are omitted (such as the root sidecar or non-relocatable
    /// adapter directories like Cargo's `incremental/`).
    ///
    /// A racy-safe per-directory stat index (`<objects>/stat_index/<hash>.tsv`) keyed by `rel_path`
    /// and the full `FileStatKey` (device, inode, size, `mtime` and `ctime`) lets unchanged files skip
    /// re-reading, re-hashing and re-compressing when their blob is present. A key stands for its
    /// content when its `ctime` is strictly older than a marker taken on `dir` itself before any stat
    /// (`FileStatKey::before`), or, without a marker, when both times are outside the racy window.
    /// The same test applies when a row is written and when it is used. Contract for callers:
    /// the producer is quiescent and has closed every writable shared mapping of a file under `dir`
    /// before the call. A write through a mapping keeps both times, so the index would return the
    /// old blob. Filesystems that never advance times for such writes (tmpfs) get no reuse.
    pub fn ingest_cache(
        &self,
        dir: &Path,
        oldest_output: bool,
        skip: &dyn Fn(&Path, bool) -> bool,
    ) -> Result<(ObjectId, u64, Option<i64>)> {
        /// A cache tree entry; `time` is `None` when the filesystem gave none.
        fn cache_entry(
            name: String,
            kind: EntryKind,
            mode: u32,
            size: u64,
            time: Option<(i64, u32)>,
            object_id: Option<ObjectId>,
            symlink_target: Option<String>,
        ) -> TreeEntry {
            let (mtime, mtime_nsec) = time.unwrap_or_default();
            TreeEntry {
                name,
                kind,
                mode,
                size,
                mtime,
                mtime_nsec,
                epoch_mtime: time == Some((0, 0)),
                git_oid: None,
                object_id,
                symlink_target,
            }
        }

        struct PendingFile {
            path: PathBuf,
            rel_path: String,
            name: String,
            mode: u32,
            stat: FileStatKey,
            /// Whether `stat` stands for the content, decided once per file.
            trusted: bool,
        }
        struct PendingDir {
            name: String,
            mode: u32,
            mtime: Option<(i64, u32)>,
            newest: Option<i64>,
            symlinks: Vec<TreeEntry>,
            files: Vec<usize>, // indices into flat `all_files`
            subdirs: Vec<PendingDir>,
        }

        fn stat_index_path(pool_root: &Path, dir: &Path) -> PathBuf {
            let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
            let key = hex::encode(&blake3::hash(canon.to_string_lossy().as_bytes()).as_bytes()[..12]);
            pool_root.join("stat_index").join(format!("{key}.tsv"))
        }

        /// Rows are only written for trusted keys. A row from an older format misses once.
        fn load_stat_index(path: &Path) -> HashMap<String, (FileStatKey, ObjectId)> {
            let mut map = HashMap::new();
            let Ok(text) = fs::read_to_string(path) else { return map };
            let mut lines = text.lines();
            if lines.next() != Some(STAT_INDEX_HEADER) {
                return map;
            }
            for line in lines {
                let mut cols = line.splitn(9, '\t');
                let row = (|| {
                    Some((
                        FileStatKey {
                            dev: cols.next()?.parse().ok()?,
                            ino: cols.next()?.parse().ok()?,
                            size: cols.next()?.parse().ok()?,
                            mtime_secs: cols.next()?.parse().ok()?,
                            mtime_nanos: cols.next()?.parse().ok()?,
                            ctime_secs: cols.next()?.parse().ok()?,
                            ctime_nanos: cols.next()?.parse().ok()?,
                        },
                        ObjectId::from_hex(cols.next()?).ok()?,
                        cols.next()?,
                    ))
                })();
                if let Some((key, oid, rel)) = row {
                    map.insert(rel.to_string(), (key, oid));
                }
            }
            map
        }

        fn save_stat_index(path: &Path, all_files: &[PendingFile], results: &[(ObjectId, u64)]) {
            if let Some(parent) = path.parent()
                && create_dir_all(parent).is_err()
            {
                return;
            }
            let mut buf = String::with_capacity(all_files.len().saturating_mul(112) + 32);
            buf.push_str(STAT_INDEX_HEADER);
            buf.push('\n');
            for (pf, (oid, _len)) in all_files.iter().zip(results.iter()) {
                if !pf.trusted || pf.rel_path.contains('\t') || pf.rel_path.contains('\n') {
                    continue;
                }
                use std::fmt::Write;
                let k = &pf.stat;
                let _ = writeln!(
                    buf,
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    k.dev,
                    k.ino,
                    k.size,
                    k.mtime_secs,
                    k.mtime_nanos,
                    k.ctime_secs,
                    k.ctime_nanos,
                    oid.to_hex(),
                    pf.rel_path
                );
            }
            let tmp = path.with_extension(format!("tmp.{}", process::id()));
            if write(&tmp, buf.as_bytes()).is_ok() {
                let _ = rename(&tmp, path);
            }
        }

        fn scan_dir(
            dir: &Path,
            rel_prefix: &str,
            name: String,
            mode: u32,
            mtime: Option<(i64, u32)>,
            all_files: &mut Vec<PendingFile>,
            skip: &dyn Fn(&Path, bool) -> bool,
            trust: &dyn Fn(&FileStatKey) -> bool,
        ) -> Result<PendingDir> {
            let mut node = PendingDir { name, mode, mtime, newest: None, symlinks: vec![], files: vec![], subdirs: vec![] };
            for entry in read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
                let entry = entry?;
                let ename = entry.file_name().to_string_lossy().to_string();
                let path = entry.path();
                let meta = symlink_metadata(&path)?;
                if skip(&path, meta.is_dir()) {
                    continue;
                }
                // Exact and signed: a time before 1970 is kept, and fails a restore that needs it.
                let emtime_opt = meta.modified().ok().map(time_parts);
                node.newest = node.newest.max(emtime_opt.map(|t| t.0));
                #[cfg(unix)]
                let emode = meta.permissions().mode() & 0o7777;
                #[cfg(not(unix))]
                let emode = 0o644u32;
                let rel = if rel_prefix.is_empty() { ename.clone() } else { format!("{rel_prefix}/{ename}") };
                if meta.file_type().is_symlink() {
                    let target = fs::read_link(&path)?.to_string_lossy().to_string();
                    node.symlinks.push(cache_entry(
                        ename,
                        EntryKind::Symlink,
                        0o120000,
                        target.len() as u64,
                        emtime_opt,
                        None,
                        Some(target),
                    ));
                } else if meta.is_dir() {
                    let child = scan_dir(&path, &rel, ename, emode | 0o040000, emtime_opt, all_files, skip, trust)?;
                    node.newest = node.newest.max(child.newest);
                    node.subdirs.push(child);
                } else if meta.is_file() {
                    let idx = all_files.len();
                    let stat = FileStatKey::of(&meta);
                    let trusted = trust(&stat);
                    all_files.push(PendingFile { path, rel_path: rel, name: ename, mode: emode, stat, trusted });
                    node.files.push(idx);
                }
            }
            Ok(node)
        }

        let idx_path = stat_index_path(&self.root, dir);
        let prev_stats = load_stat_index(&idx_path);
        // Taken before any stat, so a trusted key is outside the racy window when it is read.
        let now = time_parts(SystemTime::now()).0;
        // Without a marker, a settled key on the directory's own device, if its filesystem keeps
        // `ctime` across commands. overlayfs keeps it only for one mount, so it gets no rows.
        let opened = File::open(dir).ok();
        let marker = opened.as_ref().and_then(ctime_marker);
        let durable_dev = opened
            .filter(|d| marker.is_none() && has_trusted_ctime(StatAt::File(d)))
            .and_then(|d| Some(FileStatKey::of(&d.metadata().ok()?).dev));
        let trust = |stat: &FileStatKey| match &marker {
            Some(marker) => stat.before(marker),
            None => durable_dev == Some(stat.dev) && stat.settled(now),
        };

        let mut all_files = vec![];
        let root_node = scan_dir(dir, "", String::new(), 0o040755, None, &mut all_files, skip, &trust)?;

        // Hard links of one inode share one read in a quiescent ingest: each file names the file it
        // reuses. A link whose stat changed during the scan (or synthetic (0,0) ids) is read on its own.
        let mut first = HashMap::new();
        let source: Vec<_> = all_files
            .iter()
            .enumerate()
            .map(|(i, pf)| {
                if pf.stat.dev == 0 && pf.stat.ino == 0 {
                    return i;
                }
                let p = *first.entry((pf.stat.dev, pf.stat.ino)).or_insert(i);
                if all_files[p].stat == pf.stat { p } else { i }
            })
            .collect();

        // Phase 2: parallel file read + FastCDC chunking + zstd compression + atomic blob store,
        // skipping files whose trusted stat key matches the stat index and whose blob exists.
        let read: Vec<Option<(ObjectId, u64)>> = all_files
            .par_iter()
            .enumerate()
            .map(|(i, pf)| -> Result<Option<(ObjectId, u64)>> {
                if source[i] != i {
                    return Ok(None);
                }
                if pf.trusted
                    && let Some((key, oid)) = prev_stats.get(&pf.rel_path)
                    && *key == pf.stat
                    && self.touch_blob_closure_if_present(oid)
                {
                    return Ok(Some((*oid, pf.stat.size)));
                }
                let bytes = fs::read(&pf.path).with_context(|| format!("read {}", pf.path.display()))?;
                let len = bytes.len() as u64;
                let oid = if bytes.len() > CHUNK_THRESHOLD {
                    let slices = fastcdc_chunks(&bytes);
                    let chunks: Vec<_> = slices.iter().map(|s| self.put_raw_chunk(s)).collect::<Result<_>>()?;
                    let lens: Vec<_> = slices.iter().map(|s| s.len() as u32).collect();
                    self.put_chunked_manifest_with_lens(len, chunks, lens)?
                } else {
                    self.put_blob(&bytes)?
                };
                Ok(Some((oid, len)))
            })
            .collect::<Result<Vec<_>>>()?;
        let file_results: Vec<_> = source.iter().map(|&p| read[p].context("missing hard link source")).collect::<Result<_>>()?;

        save_stat_index(&idx_path, &all_files, &file_results);

        // Phase 3: deterministic bottom-up Tree encoding
        fn build_tree(
            pool: &ObjectPool,
            node: &PendingDir,
            all_files: &[PendingFile],
            file_results: &[(ObjectId, u64)],
        ) -> Result<(ObjectId, u64)> {
            let mut tree = Tree::default();
            let mut total_bytes = 0u64;
            for sym in &node.symlinks {
                tree.entries.insert(sym.name.clone(), sym.clone());
            }
            for &idx in &node.files {
                let (pf, &(oid, len)) = (&all_files[idx], &file_results[idx]);
                total_bytes += len;
                let kind = if pf.mode & 0o111 != 0 { EntryKind::Executable } else { EntryKind::File };
                let time = Some((pf.stat.mtime_secs, pf.stat.mtime_nanos));
                tree.entries.insert(pf.name.clone(), cache_entry(pf.name.clone(), kind, pf.mode, len, time, Some(oid), None));
            }
            let sub_results: Vec<_> = node
                .subdirs
                .par_iter()
                .map(|sub| -> Result<_> {
                    let (sub_id, sub_bytes) = build_tree(pool, sub, all_files, file_results)?;
                    Ok((cache_entry(sub.name.clone(), EntryKind::Dir, sub.mode, 0, sub.mtime, Some(sub_id), None), sub_bytes))
                })
                .collect::<Result<_>>()?;
            for (entry, sub_bytes) in sub_results {
                total_bytes += sub_bytes;
                tree.entries.insert(entry.name.clone(), entry);
            }
            Ok((pool.put_blob(&tree.encode()?)?, total_bytes))
        }

        let (tree, bytes) = build_tree(self, &root_node, &all_files, &file_results)?;
        let baseline = if oldest_output { all_files.iter().map(|f| f.stat.mtime_secs).min() } else { root_node.newest };
        Ok((tree, bytes, baseline))
    }

    /// Materialize a stored cache tree onto a native host directory in parallel (`rayon`),
    /// fetching missing tree levels, file roots, and `CHK1` chunks in batched BFS waves before
    /// writing, then restoring permissions and nanosecond `mtime`s deepest-first.
    pub fn checkout_cache_tree(&self, tree_id: &ObjectId, dst: &Path) -> Result<()> {
        materialize_cache_tree(tree_id, dst, |ids| {
            self.ensure_blobs(ids)?;
            ids.par_iter().map(|&id| Ok((id, self.get_blob_raw_frame(&id)?))).collect()
        })?;
        Ok(())
    }

    fn inspect_loose_blob_chunks(&self, id: &ObjectId) -> Result<Option<Vec<ObjectId>>> {
        let mut f = File::open(self.blob_path(id)).with_context(|| format!("open blob {id}"))?;
        let len = f.metadata()?.len();
        if len < MIN_BLOB_FRAME_LEN {
            bail!("truncated object frame for {id}");
        }
        let mut magic = [0u8; 4];
        f.read_exact(&mut magic)?;
        match &magic {
            b"RAW1" => Ok(None),
            b"CHK1" => {
                let mut frame = Vec::with_capacity(len as usize);
                frame.extend_from_slice(&magic);
                f.read_to_end(&mut frame)?;
                match decode_and_verify_blob_frame(id, &frame)? {
                    Chunked(m) => Ok(Some(m.chunks)),
                    Raw(_) => Ok(None),
                }
            }
            _ => bail!("unknown object magic in {id}"),
        }
    }

    /// Verify full BLAKE3 integrity and chunk-length consistency of `id` and any `CHK1` children
    /// (used by corrupt-cache pruning; normal GC marking uses cheap header-only `collect_blob_closure`).
    pub fn verify_blob_closure(&self, id: &ObjectId, visited: &mut HashSet<ObjectId>) -> Result<()> {
        if !visited.insert(*id) {
            return Ok(());
        }
        let frame = self.get_blob_raw_frame(id)?;
        match decode_and_verify_blob_frame(id, &frame)? {
            Raw(_) => Ok(()),
            Chunked(m) => {
                let mut chunk_lens = HashMap::<ObjectId, usize>::new();
                let mut acc = 0u64;
                for (idx, cid) in m.chunks.iter().enumerate() {
                    let part_len = match chunk_lens.get(cid) {
                        Some(&n) => n,
                        None => {
                            let cf = self.get_blob_raw_frame(cid)?;
                            let Raw(part) = decode_and_verify_blob_frame(cid, &cf)? else {
                                bail!("nested CHK1 child {cid} in {id}");
                            };
                            visited.insert(*cid);
                            let n = part.len();
                            chunk_lens.insert(*cid, n);
                            n
                        }
                    };
                    if let Some(&expected) = m.chunk_lens.get(idx)
                        && part_len != expected as usize
                    {
                        bail!("chunk {cid} length mismatch: manifest={expected}, actual={part_len}");
                    }
                    acc = acc.checked_add(part_len as u64).context("chunked blob size overflow")?;
                    if acc > m.total_len {
                        bail!("chunked blob exceeds declared total_len {} at chunk {cid}", m.total_len);
                    }
                }
                if acc != m.total_len {
                    bail!("chunked blob {id} length mismatch: manifest={}, actual={acc}", m.total_len);
                }
                Ok(())
            }
        }
    }

    /// Inspect a stored blob's 4-byte magic: returns `Ok(Some(chunks))` for `CHK1` manifests
    /// (without requiring chunks to exist locally yet) and `Ok(None)` for `RAW1` leaves without
    /// decompressing them.
    pub fn chunk_manifest_ids(&self, id: &ObjectId) -> Result<Option<Vec<ObjectId>>> {
        if self.packs.contains(id) {
            return Ok(None);
        }
        match self.inspect_loose_blob_chunks(id) {
            Ok(v) => Ok(v),
            Err(_) if self.packs.refresh_if_changed() && self.packs.contains(id) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Collect all chunk IDs referenced by a blob (including itself) for GC / sync.
    pub fn collect_blob_closure(&self, id: &ObjectId, out: &mut HashSet<ObjectId>) -> Result<()> {
        if !out.insert(*id) {
            return Ok(());
        }
        if let Some(chunks) = self.chunk_manifest_ids(id)? {
            for cid in chunks {
                if !self.has_blob(&cid) {
                    bail!("missing chunk {cid} referenced by manifest {id}");
                }
                out.insert(cid);
            }
        }
        Ok(())
    }

    /// Lock-free mark-and-sweep GC removing unreferenced blobs/git objects older than `grace`.
    #[cfg(test)]
    pub(crate) fn sweep_unreferenced(
        &self,
        live_blobs: &HashSet<ObjectId>,
        live_git: &HashSet<GitOid>,
        grace: Duration,
    ) -> Result<GcReport> {
        let cutoff = self.fs_clock_cutoff(grace).unwrap_or_else(|_| SystemTime::now());
        self.sweep_unreferenced_at(live_blobs, live_git, cutoff, grace, true, true)
    }

    /// Load the cached set of verified `RAW1` leaf blob IDs (`objects/.gc-raw-index`).
    fn load_raw_leaf_index(&self) -> HashSet<ObjectId> {
        let Ok(bytes) = fs::read(self.root.join(RAW_LEAF_INDEX_NAME)) else {
            return HashSet::new();
        };
        let Some(body) = bytes.strip_prefix(RAW_LEAF_INDEX_MAGIC) else {
            return HashSet::new();
        };
        if !body.len().is_multiple_of(ObjectId::LEN) {
            return HashSet::new();
        }
        body.as_chunks::<{ ObjectId::LEN }>().0.iter().map(|&c| ObjectId(c)).collect()
    }

    fn save_raw_leaf_index(&self, ids: &HashSet<ObjectId>) {
        let mut buf = Vec::with_capacity(RAW_LEAF_INDEX_MAGIC.len() + ids.len() * 32);
        buf.extend_from_slice(RAW_LEAF_INDEX_MAGIC);
        for id in ids {
            buf.extend_from_slice(&id.0);
        }
        let tmp = self.tmp_path("rawidx");
        if write(&tmp, &buf).is_ok() && rename(&tmp, self.root.join(RAW_LEAF_INDEX_NAME)).is_err() {
            let _ = remove_file(&tmp);
        }
    }

    /// Transitively expand `CHK1` manifests reachable from `live_blobs` without decompressing
    /// or hashing `RAW1` leaf blobs. Returns `None` (fail-closed) on any read/verify error.
    pub fn expand_live_blobs(&self, live_blobs: &HashSet<ObjectId>) -> Option<HashSet<ObjectId>> {
        self.packs.refresh_if_changed();
        let (known_raw, packed_raw) = (self.load_raw_leaf_index(), self.packs.all_ids());
        self.expand_live_blobs_with_index(live_blobs, &known_raw, &packed_raw).map(|(all, _)| all)
    }

    fn expand_live_blobs_with_index(
        &self,
        live_blobs: &HashSet<ObjectId>,
        known_raw: &HashSet<ObjectId>,
        packed_raw: &HashSet<ObjectId>,
    ) -> Option<(HashSet<ObjectId>, HashSet<ObjectId>)> {
        let mut all = live_blobs.clone();
        // Packed blobs are immutable verified RAW1 leaves; loose roots are always inspected on disk.
        let mut frontier: Vec<_> = live_blobs.iter().copied().filter(|id| !packed_raw.contains(id)).collect();
        let mut newly_raw = HashSet::new();
        while !frontier.is_empty() {
            let batch: Result<Vec<_>> = frontier.par_iter().map(|id| Ok((*id, self.inspect_loose_blob_chunks(id)?))).collect();
            let Ok(results) = batch else { return None };
            frontier.clear();
            for (id, chunks_opt) in results {
                match chunks_opt {
                    None => {
                        newly_raw.insert(id);
                    }
                    Some(chunks) => {
                        for cid in chunks {
                            if all.insert(cid) && !known_raw.contains(&cid) && !packed_raw.contains(&cid) {
                                frontier.push(cid);
                            }
                        }
                    }
                }
            }
        }
        Some((all, newly_raw))
    }

    fn scan_bucket_dir<K: Send + Eq + std::hash::Hash + Copy>(
        &self,
        subdir: &str,
        require_prefix2: bool,
        min_valid_len: u64,
        threshold: Option<SystemTime>,
        parse_key: &(dyn Fn(&str, &str) -> Option<K> + Sync),
        is_live: &(dyn Fn(&K) -> bool + Sync),
    ) -> Option<(u64, u64, Vec<K>, Vec<(K, PathBuf, u64)>)> {
        let dir = self.root.join(subdir);
        if !symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            return None;
        }
        let mut buckets = vec![];
        for entry in read_dir(&dir).ok()? {
            let b = entry.ok()?;
            let ft = b.file_type().ok()?;
            if ft.is_symlink() {
                return None;
            }
            if ft.is_dir() {
                buckets.push(b);
            }
        }
        let parts: Vec<_> = buckets
            .par_iter()
            .map(|b| {
                let prefix = b.file_name().to_string_lossy().into_owned();
                if require_prefix2 && prefix.len() != 2 {
                    return (0u64, 0u64, vec![], vec![]);
                }
                let Ok(files) = read_dir(b.path()) else {
                    return (0, 0, vec![], vec![]);
                };
                let (mut sc, mut kp, mut valid, mut dead) = (0u64, 0u64, vec![], vec![]);
                for f in files.flatten() {
                    let path = f.path();
                    let Ok(meta) = symlink_metadata(&path) else { continue };
                    if !meta.is_file() {
                        continue;
                    }
                    let fname = f.file_name().to_string_lossy().into_owned();
                    let Some(key) = parse_key(&prefix, &fname) else { continue };
                    let len = meta.len();
                    if min_valid_len > 0 && len >= min_valid_len {
                        valid.push(key);
                    }
                    sc += 1;
                    if is_live(&key) {
                        kp += len;
                        continue;
                    }
                    let old_enough = threshold.is_some_and(|t| meta.modified().ok().is_some_and(|m| m < t));
                    if old_enough {
                        dead.push((key, path, len));
                    } else {
                        kp += len;
                    }
                }
                (sc, kp, valid, dead)
            })
            .collect();
        let (mut sc, mut kp) = (0u64, 0u64);
        let mut valid = Vec::with_capacity(parts.iter().map(|p| p.2.len()).sum());
        let mut dead = vec![];
        for (b_sc, b_kp, b_v, b_d) in parts {
            sc += b_sc;
            kp += b_kp;
            valid.extend(b_v);
            dead.extend(b_d);
        }
        Some((sc, kp, valid, dead))
    }

    /// Non-destructive mark-and-scan GC planner: identifies dead blobs/git objects strictly older
    /// than `cutoff - grace` without unlinking them, so `PeerServer` can scan lock-free.
    pub fn plan_sweep_unreferenced_at(
        &self,
        live_blobs: &HashSet<ObjectId>,
        live_git: &HashSet<GitOid>,
        cutoff: SystemTime,
        grace: Duration,
        sweep_blobs: bool,
        sweep_git: bool,
    ) -> Result<GcSweepPlan> {
        let threshold = cutoff.checked_sub(grace);
        let mut plan = GcSweepPlan { cutoff, ..Default::default() };
        if sweep_blobs {
            self.packs.refresh_if_changed();
            let (known_raw, packed_raw) = (self.load_raw_leaf_index(), self.packs.all_ids());
            if let Some((expanded, newly_raw)) = self.expand_live_blobs_with_index(live_blobs, &known_raw, &packed_raw)
                && let Some((sc, kp, valid_vec, dead_blobs)) = self.scan_bucket_dir(
                    "blobs",
                    false,
                    MIN_BLOB_FRAME_LEN,
                    threshold,
                    &|_, name| ObjectId::from_hex(name).ok(),
                    &|id| expanded.contains(id) && !packed_raw.contains(id),
                )
            {
                let mut valid_on_disk: HashSet<_> = valid_vec.into_iter().collect();
                valid_on_disk.extend(packed_raw.iter().copied());
                if expanded.iter().all(|id| valid_on_disk.contains(id)) {
                    plan.scanned_objects += sc;
                    plan.kept_bytes += kp;
                    plan.dead_blobs = dead_blobs;
                    plan.expanded_live_blobs = Some(expanded);
                    let mut updated: HashSet<_> =
                        known_raw.iter().copied().filter(|id| valid_on_disk.contains(id) && !packed_raw.contains(id)).collect();
                    let before = updated.len();
                    updated.extend(newly_raw.into_iter().filter(|id| valid_on_disk.contains(id) && !packed_raw.contains(id)));
                    if updated.len() != known_raw.len() || updated.len() != before {
                        self.save_raw_leaf_index(&updated);
                    }
                }
            }
        }
        if sweep_git {
            for (subdir, rest_len) in [("git", 38usize), ("git-sha256", 62usize)] {
                if let Some((sc, kp, _, dead_git)) = self.scan_bucket_dir(
                    subdir,
                    true,
                    0,
                    threshold,
                    &|pfx, name| {
                        if pfx.len() != 2 || name.len() != rest_len {
                            return None;
                        }
                        let mut hex_buf = [0u8; 64];
                        let total = 2 + rest_len;
                        hex_buf[..2].copy_from_slice(pfx.as_bytes());
                        hex_buf[2..total].copy_from_slice(name.as_bytes());
                        from_utf8(&hex_buf[..total]).ok().and_then(|s| GitOid::from_hex(s).ok())
                    },
                    &|oid| live_git.contains(oid),
                ) {
                    plan.scanned_objects += sc;
                    plan.kept_bytes += kp;
                    plan.dead_git.extend(dead_git);
                }
            }
        }
        Ok(plan)
    }

    /// Recheck both parent directories and the complete listing before unlinking anything.
    fn git_pack_files_for(&self, algo: GitHashAlgo) -> Result<Vec<String>> {
        let dir = self.git_packs_for(algo).dir();
        let hex_len = algo.hex_len();
        for path in [self.git_objects_dir_for(algo), dir.to_owned()] {
            match symlink_metadata(&path) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => bail!("{} is a symlink or not a directory", path.display()),
                Err(e) if e.kind() == NotFound => return Ok(vec![]),
                Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
            }
        }
        let mut names = vec![];
        for entry in read_dir(dir).context("list the pack directory")? {
            let name = entry?.file_name().into_string().map_err(|n| anyhow!("file name {n:?} is not UTF-8"))?;
            if matches!(name.as_str(), "multi-pack-index" | "multi-pack-index.d") {
                bail!("{name} exists, and GC does not handle packs it may cover");
            }
            let hash = name.strip_prefix("pack-").and_then(|rest| rest.split_once('.')).map(|(hash, _)| hash);
            if !hash.is_some_and(|h| h.len() == hex_len && h.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))) {
                bail!("unknown file in the pack directory: {name}");
            }
            names.push(name);
        }
        Ok(names)
    }

    /// Plan removal of `git/pack/` and `git-sha256/pack/` packs (bulk Git imports).
    fn plan_git_pack_gc(&self, live_git: &HashSet<GitOid>, grace: Duration) -> GitPackGcPlan {
        let mut plan = GitPackGcPlan::default();
        for algo in [Sha1, Sha256] {
            self.plan_git_pack_gc_for(algo, live_git, grace, &mut plan);
        }
        plan
    }

    fn plan_git_pack_gc_for(&self, algo: GitHashAlgo, live_git: &HashSet<GitOid>, grace: Duration, plan: &mut GitPackGcPlan) {
        let keep =
            |plan: &mut GitPackGcPlan, name: &str, reason: String| plan.kept.push(KeptGitPack { name: name.to_owned(), reason });
        let dir = self.git_packs_for(algo).dir();
        let label = match algo {
            Sha1 => "git/pack",
            Sha256 => "git-sha256/pack",
        };
        let names = match self.git_pack_files_for(algo) {
            Ok(names) => names,
            Err(e) => {
                keep(plan, label, format!("{e:#}"));
                return;
            }
        };
        let mut groups: BTreeMap<String, PackGroup> = BTreeMap::new();
        for fname in names {
            let (stem, ext) = fname.split_once('.').expect("validated pack file name");
            let group = groups.entry(stem.to_owned()).or_default();
            let path = dir.join(&fname);
            let meta = match symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    group.poison.get_or_insert(format!("cannot stat {fname}: {e}"));
                    continue;
                }
            };
            group.bytes += meta.len();
            match meta.modified() {
                Ok(t) if meta.is_file() => group.files.push((ext.to_owned(), path, meta.len(), t)),
                Ok(_) => {
                    group.poison.get_or_insert(format!("{fname} is not a regular file"));
                }
                Err(e) => {
                    group.poison.get_or_insert(format!("cannot read the time of {fname}: {e}"));
                }
            }
        }
        let now = SystemTime::now();
        for (name, PackGroup { bytes, mut files, poison }) in groups {
            // The object count of a dead pack, or why the pack stays (`None`: too young, or in use).
            let verdict = (|| {
                if let Some(reason) = poison {
                    return Err(Some(reason));
                }
                let youngest = files.iter().map(|f| now.duration_since(f.3).unwrap_or_default()).min().unwrap_or_default();
                if youngest < grace {
                    return Err(None);
                }
                if let Some((ext, ..)) =
                    files.iter().find(|f| !matches!(f.0.as_str(), "pack" | "idx" | "rev" | "bitmap" | "mtimes"))
                {
                    return Err(Some(format!("has a .{ext} file")));
                }
                let file = |ext: &str| {
                    let missing = || Some(format!("no .{ext}: an unfinished write or files Layr did not create"));
                    files.iter().find(|f| f.0 == ext).map(|f| &f.1).ok_or_else(missing)
                };
                let (idx_path, _) = (file("idx")?, file("pack")?);
                let pack =
                    crate::git_pack::GitPack::open_with(idx_path, algo, MAX_PACKED_OBJECT).map_err(|e| Some(format!("{e:#}")))?;
                plan.scanned_objects += pack.len() as u64;
                if pack.oids().any(|oid| live_git.contains(&oid)) { Err(None) } else { Ok(pack.len() as u64) }
            })();
            match verdict {
                Ok(objects) => {
                    // Remove the index first, so Git and Layr stop looking into the pack before its data goes.
                    files.sort_by_key(|f| match f.0.as_str() {
                        "idx" => 0,
                        "pack" => 2,
                        _ => 1,
                    });
                    plan.dead.push(DeadGitPack {
                        name,
                        files: files.into_iter().map(|(_, p, l, t)| (p, l, t)).collect(),
                        objects,
                    });
                }
                Err(reason) => {
                    plan.kept_bytes += bytes;
                    if let Some(reason) = reason {
                        keep(plan, &name, reason);
                    }
                }
            }
        }
    }

    /// Remove packs that [`Self::plan_git_pack_gc`] found dead, under the exclusive snapshot
    /// barrier. A pack whose files changed since planning (an import freshened it) is kept, and
    /// so is the rest of a pack once one of its files fails to go.
    fn remove_git_packs(&self, dead: Vec<DeadGitPack>, rep: &mut GcReport) {
        if dead.is_empty() {
            return;
        }
        let kept = |rep: &mut GcReport, pack: &DeadGitPack, from: usize, reason: String| {
            rep.kept_bytes += pack.files[from..].iter().map(|f| f.1).sum::<u64>();
            rep.git_packs_kept.push(KeptGitPack { name: pack.name.clone(), reason });
        };
        let listed_sha1 = self.git_pack_files_for(Sha1);
        let listed_sha256 = self.git_pack_files_for(Sha256);
        for pack in dead {
            let is_sha256 = pack.name.len() == "pack-".len() + 64;
            let listed = match if is_sha256 { &listed_sha256 } else { &listed_sha1 } {
                Ok(names) => names,
                Err(e) => {
                    kept(rep, &pack, 0, format!("{e:#}"));
                    continue;
                }
            };
            let prefix = format!("{}.", pack.name);
            let unchanged = listed.iter().filter(|n| n.starts_with(&prefix)).count() == pack.files.len()
                && pack.files.iter().all(|(p, len, t)| {
                    symlink_metadata(p).is_ok_and(|m| m.is_file() && m.len() == *len && m.modified().ok() == Some(*t))
                });
            if !unchanged {
                kept(rep, &pack, 0, "its files changed after GC planned (an import reused it)".into());
                continue;
            }
            match pack.files.iter().position(|(p, ..)| remove_file(p).is_err_and(|e| e.kind() != NotFound)) {
                None => {
                    rep.git_packs_removed += 1;
                    rep.deleted_objects += pack.objects;
                    rep.freed_bytes += pack.files.iter().map(|f| f.1).sum::<u64>();
                }
                Some(i) => {
                    rep.freed_bytes += pack.files[..i].iter().map(|f| f.1).sum::<u64>();
                    kept(rep, &pack, i, format!("cannot remove {}", pack.files[i].0.display()));
                }
            }
        }
        self.git_packs.reload();
        self.git_sha256_packs.reload();
    }

    /// Hold the exclusive barrier from the first root through Git-pack deletion and cutoff capture.
    /// Loose objects and blob packs are then swept with batched exclusive re-checks against `cutoff`.
    pub fn sweep_with_mark(
        &self,
        grace: Duration,
        mark: impl FnOnce() -> Result<(HashSet<ObjectId>, HashSet<GitOid>, bool, bool)>,
    ) -> Result<GcReport> {
        let barrier = self.snapshot_barrier()?;
        barrier.lock().context("lock the snapshot barrier")?;
        let (blobs, git, sweep_blobs, sweep_git) = mark()?;
        let mut rep = GcReport::default();
        if sweep_git {
            let packs = self.plan_git_pack_gc(&git, grace);
            rep.scanned_objects = packs.scanned_objects;
            rep.kept_bytes = packs.kept_bytes;
            rep.git_packs_kept = packs.kept;
            self.remove_git_packs(packs.dead, &mut rep);
        }
        let cutoff = self.fs_clock_cutoff(grace)?;
        drop(barrier);
        let loose = self.sweep_unreferenced_at(&blobs, &git, cutoff, grace, sweep_blobs, sweep_git)?;
        rep.scanned_objects += loose.scanned_objects;
        rep.deleted_objects += loose.deleted_objects;
        rep.freed_bytes += loose.freed_bytes;
        rep.kept_bytes += loose.kept_bytes;
        Ok(rep)
    }

    /// Unlink candidate dead objects in batches under brief exclusive `snapshot_barrier` locks,
    /// re-checking each file's `mtime < threshold` so no post-mark object is ever deleted.
    pub fn unlink_dead_batched<K: Eq + std::hash::Hash>(
        &self,
        dead: Vec<(K, PathBuf, u64)>,
        threshold: Option<SystemTime>,
        skip: &HashSet<K>,
    ) -> Result<(u64, u64, u64)> {
        let (mut del, mut freed, mut kept) = (0u64, 0u64, 0u64);
        let mut iter = dead.into_iter().peekable();
        while iter.peek().is_some() {
            let barrier = self.snapshot_barrier()?;
            barrier.lock()?;
            for (id, path, len) in iter.by_ref().take(256) {
                let stale = !skip.contains(&id)
                    && threshold
                        .is_some_and(|t| symlink_metadata(&path).ok().and_then(|m| m.modified().ok()).is_some_and(|m| m < t));
                if stale && remove_file(&path).is_ok() {
                    del += 1;
                    freed += len;
                } else {
                    kept += len;
                }
            }
        }
        Ok((del, freed, kept))
    }

    pub fn sweep_unreferenced_at(
        &self,
        live_blobs: &HashSet<ObjectId>,
        live_git: &HashSet<GitOid>,
        cutoff: SystemTime,
        grace: Duration,
        sweep_blobs: bool,
        sweep_git: bool,
    ) -> Result<GcReport> {
        let plan = self.plan_sweep_unreferenced_at(live_blobs, live_git, cutoff, grace, sweep_blobs, sweep_git)?;
        let threshold = cutoff.checked_sub(grace);
        let mut rep = GcReport { scanned_objects: plan.scanned_objects, kept_bytes: plan.kept_bytes, ..Default::default() };
        let (d1, f1, k1) = self.unlink_dead_batched(plan.dead_blobs, threshold, &HashSet::new())?;
        let (d2, f2, k2) = self.unlink_dead_batched(plan.dead_git, threshold, &HashSet::new())?;
        rep.deleted_objects += d1 + d2;
        rep.freed_bytes += f1 + f2;
        rep.kept_bytes += k1 + k2;
        if let Some(ref live) = plan.expanded_live_blobs {
            let pgc = self.packs.gc_packs_at(live, cutoff, grace, &self.root.join(".snapshot.lock"))?;
            rep.scanned_objects += pgc.scanned_objects;
            rep.deleted_objects += pgc.deleted_objects;
            rep.freed_bytes += pgc.freed_bytes;
            rep.kept_bytes += pgc.kept_bytes;
        }
        Ok(rep)
    }

    pub fn subdir_stats_readonly(root: &Path, sub: &str) -> (u64, u64) {
        fn children(dir: &Path) -> impl Iterator<Item = PathBuf> {
            read_dir(dir).into_iter().flatten().flatten().map(|e| e.path())
        }
        fn sum(a: (u64, u64), b: (u64, u64)) -> (u64, u64) {
            (a.0 + b.0, a.1 + b.1)
        }
        fn walk(path: &Path) -> (u64, u64) {
            match symlink_metadata(path) {
                Ok(m) if m.is_file() => (1, m.len()),
                Ok(m) if m.is_dir() => children(path).map(|p| walk(&p)).fold((0, 0), sum),
                _ => (0, 0),
            }
        }
        let dir = root.join(sub);
        if !symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            return (0, 0);
        }
        children(&dir).collect::<Vec<_>>().par_iter().map(|p| walk(p)).reduce(|| (0, 0), sum)
    }

    pub fn disk_stats(&self) -> Result<(u64, u64)> {
        self.packs.refresh_if_changed();
        let (pc, pb) = self.packs.stats();
        let (bc, bb) = Self::subdir_stats_readonly(&self.root, "blobs");
        let (gc, gb) = Self::subdir_stats_readonly(&self.root, "git");
        Ok((pc + bc + gc, pb + bb + gb))
    }
}

#[derive(Clone, Debug)]
pub struct GcSweepPlan {
    pub scanned_objects: u64,
    pub kept_bytes: u64,
    pub dead_blobs: Vec<(ObjectId, PathBuf, u64)>,
    pub dead_git: Vec<(GitOid, PathBuf, u64)>,
    pub expanded_live_blobs: Option<HashSet<ObjectId>>,
    pub cutoff: SystemTime,
}

impl Default for GcSweepPlan {
    fn default() -> Self {
        Self {
            scanned_objects: 0,
            kept_bytes: 0,
            dead_blobs: vec![],
            dead_git: vec![],
            expanded_live_blobs: None,
            cutoff: UNIX_EPOCH,
        }
    }
}

pub(crate) fn touch_mtime(path: &Path) -> bool {
    #[cfg(unix)]
    {
        let Ok(cpath) = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str())) else {
            return false;
        };
        // SAFETY: cpath is NUL-terminated; null timespec stamps filesystem's UTIME_NOW even on 0444 owner files.
        unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), std::ptr::null(), libc::AT_SYMLINK_NOFOLLOW) == 0 }
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new().write(true).open(path).and_then(|f| f.set_modified(SystemTime::now())).is_ok()
    }
}

/// `pack-<hash>.*` files of one pack; `poison` keeps the pack.
#[derive(Default)]
struct PackGroup {
    bytes: u64,
    files: Vec<(String, PathBuf, u64, SystemTime)>,
    poison: Option<String>,
}

#[derive(Default)]
struct GitPackGcPlan {
    scanned_objects: u64,
    kept_bytes: u64,
    dead: Vec<DeadGitPack>,
    kept: Vec<KeptGitPack>,
}

/// A `git/pack/` pack that GC may delete: its files in removal order, with the size and time seen.
struct DeadGitPack {
    name: String,
    files: Vec<(PathBuf, u64, SystemTime)>,
    objects: u64,
}

/// A `git/pack/` pack that GC kept, and why.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeptGitPack {
    pub name: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GcReport {
    pub scanned_objects: u64,
    pub deleted_objects: u64,
    pub freed_bytes: u64,
    pub kept_bytes: u64,
    #[serde(default)]
    pub git_packs_removed: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub git_packs_kept: Vec<KeptGitPack>,
}

/// Materialize a cache tree onto `dst` using `load_frames` in bounded BFS waves (shared by
/// `ObjectPool::checkout_cache_tree` and streaming CI `fetch-warm`). Returns logical bytes written.
pub fn materialize_cache_tree(
    tree_id: &ObjectId,
    dst: &Path,
    mut load_frames: impl FnMut(&[ObjectId]) -> Result<HashMap<ObjectId, Vec<u8>>>,
) -> Result<u64> {
    use std::sync::{Condvar, Mutex, atomic::AtomicU64};
    type Dest = (PathBuf, u32, Option<SystemTime>);
    const CHUNK_WAVE_MAX: usize = 256;
    const MAX_GLOBAL_FDS: usize = 64;

    struct FdBudget(Mutex<usize>, Condvar);
    impl FdBudget {
        fn acquire(&self, n: usize) -> impl Drop + '_ {
            let need = n.min(MAX_GLOBAL_FDS);
            let mut avail = self.0.lock().unwrap_or_else(|e| e.into_inner());
            while *avail < need {
                avail = self.1.wait(avail).unwrap_or_else(|e| e.into_inner());
            }
            *avail -= need;
            std::mem::DropGuard::new(need, |k| {
                *self.0.lock().unwrap_or_else(|e| e.into_inner()) += k;
                self.1.notify_all();
            })
        }
    }
    let fd_budget = FdBudget(Mutex::new(MAX_GLOBAL_FDS), Condvar::new());

    let create_exclusive_nofollow = |p: &Path| -> Result<fs::File> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        opts.open(p).with_context(|| format!("create destination file {} (possible case-collision)", p.display()))
    };
    let finish_dest = |(_, mode, mtime): &Dest, f: fs::File| -> Result<()> {
        #[cfg(not(unix))]
        let _ = mode;
        #[cfg(unix)]
        let _ = f.set_permissions(Permissions::from_mode(if *mode != 0 { *mode & 0o777 } else { 0o644 }));
        if let Some(t) = mtime {
            crate::fsutil::set_mtime(&f, *t)?;
        }
        Ok(())
    };
    let raw_chunk = |id: &ObjectId, m: &HashMap<ObjectId, Vec<u8>>| -> Result<Vec<u8>> {
        match decode_and_verify_blob_frame(id, m.get(id).ok_or_else(|| anyhow!("missing {id}"))?)? {
            Raw(b) => Ok(b),
            _ => bail!("nested chunk {id}"),
        }
    };
    let write_dests = |dests: &[Dest], write_body: &mut dyn FnMut(&mut [fs::File]) -> Result<()>| -> Result<()> {
        for group in dests.chunks(16) {
            let _perm = fd_budget.acquire(group.len());
            let mut files: Vec<_> = group.iter().map(|(p, _, _)| create_exclusive_nofollow(p)).collect::<Result<_>>()?;
            write_body(&mut files)?;
            for (d, f) in group.iter().zip(files) {
                finish_dest(d, f)?;
            }
        }
        Ok(())
    };

    let stream_manifest = |m: &ChunkManifest,
                           label: &str,
                           id: ObjectId,
                           load: &mut dyn FnMut(&[ObjectId]) -> Result<HashMap<ObjectId, Vec<u8>>>,
                           sink: &mut dyn FnMut(&[u8]) -> Result<()>|
     -> Result<()> {
        let mut acc = 0u64;
        for (base, chunk_slice) in m.chunks.chunks(CHUNK_WAVE_MAX).enumerate() {
            let cf = load(chunk_slice)?;
            for (off, c) in chunk_slice.iter().enumerate() {
                let part = raw_chunk(c, &cf)?;
                acc = verify_chunk_part(m, base * CHUNK_WAVE_MAX + off, c, &part, acc)?;
                sink(&part)?;
            }
        }
        if acc != m.total_len {
            bail!("{label} {id} length mismatch: manifest={}, actual={acc}", m.total_len);
        }
        Ok(())
    };

    const MAX_TREE_DEPTH: usize = 128;
    const MAX_TREE_ENTRIES: usize = 2_000_000;
    const MAX_TREE_BLOB_BYTES: u64 = 128 << 20;
    let (mut dirs, mut symlinks, mut by_id, mut wave) =
        (vec![], vec![], HashMap::<ObjectId, Vec<Dest>>::new(), vec![(*tree_id, dst.to_path_buf())]);
    let (mut depth, mut total_entries) = (0usize, 0usize);
    while !wave.is_empty() {
        depth += 1;
        if depth > MAX_TREE_DEPTH {
            bail!("cache tree exceeds maximum directory depth ({MAX_TREE_DEPTH})");
        }
        let frames = load_frames(&wave.iter().map(|(id, _)| *id).collect::<Vec<_>>())?;
        for (tid, dir) in std::mem::take(&mut wave) {
            create_dir_all(&dir)?;
            let raw = match decode_and_verify_blob_frame(&tid, frames.get(&tid).ok_or_else(|| anyhow!("missing {tid}"))?)? {
                Raw(b) => b,
                Chunked(m) => {
                    if m.total_len > MAX_TREE_BLOB_BYTES {
                        bail!("cache tree {tid} exceeds maximum encoded tree size");
                    }
                    let mut buf = Vec::with_capacity((m.total_len as usize).min(4 << 20));
                    stream_manifest(&m, "tree", tid, &mut load_frames, &mut |part| {
                        if buf.len().saturating_add(part.len()) as u64 > MAX_TREE_BLOB_BYTES {
                            bail!("cache tree {tid} exceeds maximum encoded tree size");
                        }
                        buf.extend_from_slice(part);
                        Ok(())
                    })?;
                    buf
                }
            };
            for e in Tree::decode(&raw)?.entries.into_values() {
                total_entries += 1;
                if total_entries > MAX_TREE_ENTRIES {
                    bail!("cache tree exceeds maximum entry count ({MAX_TREE_ENTRIES})");
                }
                validate_single_segment_name(&e.name)?;
                let p = dir.join(&e.name);
                match e.kind {
                    EntryKind::Dir => {
                        if let Some(s) = e.object_id {
                            if let Some(t) = e.modified()? {
                                dirs.push((p.clone(), t));
                            }
                            wave.push((s, p));
                        }
                    }
                    EntryKind::Symlink => {
                        let m = e.modified()?;
                        if let Some(t) = e.symlink_target {
                            symlinks.push((p, t, m));
                        }
                    }
                    _ => {
                        if let Some(o) = e.object_id {
                            by_id.entry(o).or_default().push((p, e.mode, e.modified()?));
                        }
                    }
                }
            }
        }
    }

    // Write regular files BEFORE symlinks with exclusive no-follow creation so case-insensitive
    // filesystems can never follow a colliding symlink and truncate an external target.
    let (written, unique) = (AtomicU64::new(0), by_id.keys().copied().collect::<Vec<_>>());
    for rw in unique.chunks(2048) {
        let rf = load_frames(rw)?;
        let chunked: Vec<_> = rw
            .par_iter()
            .map(|&id| -> Result<_> {
                match decode_and_verify_blob_frame(&id, rf.get(&id).ok_or_else(|| anyhow!("missing {id}"))?)? {
                    Raw(b) => {
                        let ds = &by_id[&id];
                        write_dests(ds, &mut |fs| fs.iter_mut().try_for_each(|f| Ok(f.write_all(&b)?)))?;
                        written.fetch_add(b.len() as u64 * ds.len() as u64, Relaxed);
                        Ok(None)
                    }
                    Chunked(m) => Ok(Some((id, m))),
                }
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        let mut i = 0;
        while i < chunked.len() {
            if chunked[i].1.chunks.len() > CHUNK_WAVE_MAX {
                // Stream single large manifests across bounded <=256-chunk waves so RAM stays bounded.
                let (fid, m) = &chunked[i];
                let ds = &by_id[fid];
                write_dests(ds, &mut |files| {
                    stream_manifest(m, "chunked file", *fid, &mut load_frames, &mut |part| {
                        files.iter_mut().try_for_each(|f| Ok(f.write_all(part)?))
                    })
                })?;
                written.fetch_add(m.total_len * ds.len() as u64, Relaxed);
                i += 1;
                continue;
            }
            let (s, mut cnt) = (i, 0);
            while i < chunked.len() && cnt + chunked[i].1.chunks.len() <= CHUNK_WAVE_MAX {
                cnt += chunked[i].1.chunks.len();
                i += 1;
            }
            let cf = load_frames(&chunked[s..i].iter().flat_map(|(_, m)| m.chunks.iter().copied()).collect::<Vec<_>>())?;
            chunked[s..i].par_iter().try_for_each(|(fid, m)| -> Result<()> {
                let ds = &by_id[fid];
                write_dests(ds, &mut |fs| {
                    let mut acc = 0u64;
                    for (idx, c) in m.chunks.iter().enumerate() {
                        let b = raw_chunk(c, &cf)?;
                        acc = verify_chunk_part(m, idx, c, &b, acc)?;
                        fs.iter_mut().try_for_each(|f| f.write_all(&b))?;
                    }
                    if acc != m.total_len {
                        bail!("chunked file {fid} length mismatch: manifest={}, actual={acc}", m.total_len);
                    }
                    Ok(())
                })?;
                written.fetch_add(m.total_len * ds.len() as u64, Relaxed);
                Ok(())
            })?;
        }
    }
    #[cfg(unix)]
    for (p, target, time) in symlinks {
        if p.symlink_metadata().is_ok() {
            bail!("destination collision creating symlink {}", p.display());
        }
        std::os::unix::fs::symlink(&target, &p)?;
        if let Some(t) = time {
            crate::fsutil::set_link_mtime(&p, t)?;
        }
    }
    #[cfg(not(unix))]
    if let Some((p, _, _)) = symlinks.into_iter().next() {
        bail!("symlinks unsupported on this OS: {}", p.display());
    }
    for (p, t) in dirs.into_iter().rev() {
        crate::fsutil::set_mtime(&File::open(&p)?, t)?;
    }
    Ok(written.load(Relaxed))
}

thread_local! {
    static ZSTD_CCTX: RefCell<CCtx<'static>> = RefCell::new(CCtx::create());
    static ZSTD_DCTX: RefCell<DCtx<'static>> = RefCell::new(DCtx::create());
    static ZSTD_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; 64 * 1024]);
}

fn zstd_err(code: usize) -> anyhow::Error {
    anyhow!("zstd: {}", get_error_name(code))
}

fn zstd_compress_into<W: WriteBuf + ?Sized>(dst: &mut W, input: &[u8]) -> Result<()> {
    add(Cost::ObjectBytesTranscoded, input.len() as u64);
    ZSTD_CCTX.with_borrow_mut(|c| c.compress(dst, input, ZSTD_LEVEL)).map_err(zstd_err)?;
    Ok(())
}

/// Encode a `RAW1` or `CHK1` object frame (`magic || raw_len_le || zstd(payload)`).
pub fn encode_blob_frame(magic: &[u8; 4], payload: &[u8]) -> Result<Vec<u8>> {
    let mut frame = Vec::with_capacity(12 + compress_bound(payload.len()));
    frame.extend_from_slice(magic);
    frame.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    let mut cursor = Cursor::new(frame);
    cursor.set_position(12);
    zstd_compress_into(&mut cursor, payload)?;
    Ok(cursor.into_inner())
}

pub fn zstd_compress(input: &[u8]) -> Result<Vec<u8>> {
    let mut dst = Vec::with_capacity(compress_bound(input.len()));
    zstd_compress_into(&mut dst, input)?;
    Ok(dst)
}

fn zstd_decompress(input: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut dst = Vec::with_capacity(expected_len);
    let n = ZSTD_DCTX.with_borrow_mut(|d| d.decompress(&mut dst, input)).map_err(zstd_err)?;
    add(Cost::ObjectBytesTranscoded, n as u64);
    Ok(dst)
}

/// Decompress a zstd stream enforcing a hard upper bound on output bytes without trusting
/// frame content-size headers (protects HTTP endpoints against decompression bombs).
pub fn zstd_decompress_bounded(input: &[u8], max_len: usize) -> Result<Vec<u8>> {
    let out = ZSTD_DCTX.with_borrow_mut(|dctx| {
        let res = ZSTD_BUF.with_borrow_mut(|buf| -> Result<Vec<u8>> {
            let _ = dctx.reset(ResetDirective::SessionOnly);
            let (mut ib, mut out) = (InBuffer::around(input), vec![]);
            loop {
                let mut ob = OutBuffer::around(buf.as_mut_slice());
                let hint = dctx.decompress_stream(&mut ob, &mut ib).map_err(zstd_err)?;
                let p = ob.as_slice();
                if out.len().saturating_add(p.len()) > max_len {
                    bail!("zstd body exceeds {max_len} bytes");
                }
                out.extend_from_slice(p);
                if hint == 0 && ib.pos() == input.len() {
                    break;
                }
                if ib.pos() == input.len() && p.is_empty() {
                    bail!("truncated zstd frame");
                }
            }
            Ok(out)
        });
        if dctx.sizeof() > 4 << 20 {
            *dctx = DCtx::create();
        }
        res
    })?;
    add(Cost::ObjectBytesTranscoded, out.len() as u64);
    Ok(out)
}

#[cfg(test)]
mod git_pack_gc_tests {
    use super::*;
    use std::process::Command;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("layr-pack-gc-{tag}-{}-{:x}", std::process::id(), rand::random::<u64>()));
        create_dir_all(&p).unwrap();
        p
    }

    /// A pool holding one imported pack of a small repository, with every pack file two hours old.
    fn pool_with_old_pack() -> (PathBuf, ObjectPool, Vec<GitOid>, PathBuf) {
        let base = tmp("src");
        let src = base.join("src");
        create_dir_all(&src).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(&src)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &base)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap()
        };
        git(&["init", "-q", "-b", "main"]);
        for i in 0..10 {
            write(src.join(format!("f{i}")), format!("file {i}\n")).unwrap();
        }
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "c"]);
        let oids: Vec<GitOid> = git(&["rev-list", "--objects", "HEAD"])
            .lines()
            .map(|l| GitOid::from_hex(l.split(' ').next().unwrap()).unwrap())
            .collect();
        let pool = ObjectPool::open(base.join("objects")).unwrap();
        pool.import_git_objects_packed(&src.join(".git/objects"), &oids, &|_, _| false).unwrap();
        let pack = read_dir(pool.git_packs.dir())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "pack"))
            .unwrap();
        age(&pack);
        (base, pool, oids, pack)
    }

    fn age(pack: &Path) {
        let old = SystemTime::now() - Duration::from_secs(7200);
        for p in [pack.with_extension("idx"), pack.to_path_buf()] {
            File::options().write(true).open(p).unwrap().set_modified(old).unwrap();
        }
    }

    use std::fs::File;
    const GRACE: Duration = Duration::from_secs(3600);

    fn check_pack_reuse(write: impl FnOnce(&ObjectPool, GitOid, GitObjKind, &[u8])) {
        let (base, pool, oids, _) = pool_with_old_pack();
        let oid = oids[0];
        let (kind, body) = pool.get_git_object(&oid).unwrap();
        assert_eq!(pool.plan_git_pack_gc(&HashSet::new(), GRACE).dead.len(), 1);
        write(&pool, oid, kind, &body);
        assert!(!pool.git_path(&oid).exists());
        let rep = pool.sweep_with_mark(GRACE, || Ok((HashSet::new(), HashSet::new(), true, true))).unwrap();
        assert_eq!(rep.git_packs_removed, 0, "{rep:?}");
        assert_eq!(pool.get_git_object(&oid).unwrap(), (kind, body));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn put_git_object_refreshes_old_pack() {
        check_pack_reuse(|pool, oid, kind, body| assert_eq!(pool.put_git_object(kind, body).unwrap(), oid));
    }

    #[test]
    fn put_git_raw_refreshes_old_pack() {
        check_pack_reuse(|pool, oid, kind, body| {
            pool.put_git_raw(&oid, &crate::encode_loose_git_with(GitHashAlgo::Sha1, kind, body).unwrap().1).unwrap()
        });
    }

    #[cfg(unix)]
    #[test]
    fn freshen_read_only_pack() {
        use std::os::unix::fs::PermissionsExt;
        let (base, _, _, pack) = pool_with_old_pack();
        let files = [pack.with_extension("idx"), pack];
        for path in &files {
            fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
        }
        crate::git_pack::freshen_pack(&files[1]).unwrap();
        for path in files {
            let meta = metadata(path).unwrap();
            assert!(meta.modified().unwrap().elapsed().unwrap() < GRACE);
            assert_eq!(meta.permissions().mode() & 0o777, 0o444);
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_pack_requires_a_loose_copy() {
        let (base, pool, oids, pack) = pool_with_old_pack();
        let before = pack_times(&pack);
        redirect(&pack, &base.join("outside.pack"));
        let raw = pool.get_git_raw(&oids[0]).unwrap();
        assert_eq!(pool.missing_git_for_transfer(&oids).unwrap(), oids.iter().copied().collect());
        pool.put_git_raw(&oids[0], &raw).unwrap();
        assert_eq!(pack_times(&pack), before);
        assert_eq!(fs::read(pool.git_path(&oids[0])).unwrap(), raw);
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    fn redirect(path: &Path, target: &Path) {
        rename(path, target).unwrap();
        std::os::unix::fs::symlink(target, path).unwrap();
    }

    #[cfg(unix)]
    fn pack_times(pack: &Path) -> [SystemTime; 2] {
        [pack.with_extension("idx"), pack.to_owned()].map(|p| metadata(p).unwrap().modified().unwrap())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_pack_directory_requires_a_loose_copy() {
        let (base, pool, oids, pack) = pool_with_old_pack();
        let raw = pool.get_git_raw(&oids[0]).unwrap();
        let before = pack_times(&pack);
        redirect(pool.git_packs.dir(), &base.join("outside"));
        assert_eq!(pool.missing_git_for_transfer(&oids).unwrap().len(), oids.len());
        pool.put_git_raw(&oids[0], &raw).unwrap();
        assert_eq!(pack_times(&pack), before);
        assert_eq!(fs::read(pool.git_path(&oids[0])).unwrap(), raw);
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_git_directory_cannot_be_freshened() {
        let (base, pool, oids, pack) = pool_with_old_pack();
        let before = pack_times(&pack);
        let raw = pool.get_git_raw(&oids[0]).unwrap();
        redirect(&pool.git_objects_dir(), &base.join("outside"));
        assert_eq!(pool.missing_git_for_transfer(&oids).unwrap().len(), oids.len());
        assert!(pool.put_git_raw(&oids[0], &raw).is_err());
        assert!(!pool.git_path(&oids[0]).exists());
        assert_eq!(pack_times(&pack), before);
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn failed_refresh_reuses_loose_fallback() {
        let (base, pool, oids, pack) = pool_with_old_pack();
        let raw = pool.get_git_raw(&oids[0]).unwrap();
        redirect(&pack, &base.join("outside.pack"));
        pool.put_git_raw(&oids[0], &raw).unwrap();
        assert!(pool.git_path(&oids[0]).is_file());
        assert!(pool.missing_git_for_transfer(&oids[..1]).unwrap().is_empty());
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn failed_refresh_tries_next_matching_pack() {
        let (base, pool, oids, _) = pool_with_old_pack();
        pool.import_git_objects_packed(&base.join("src/.git/objects"), &oids[..1], &|_, _| false).unwrap();
        let packs = pool.git_packs.loaded_packs();
        assert_eq!(packs.len(), 2);
        let second = packs[1].path();
        age(second);
        redirect(packs[0].path(), &base.join("outside.pack"));
        assert!(pool.missing_git_for_transfer(&oids[..1]).unwrap().is_empty());
        assert!(pack_times(second).iter().all(|t| t.elapsed().unwrap() < GRACE));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn zero_grace_pack_gc_and_imports_exclude_each_other() {
        let (base, pool, _, pack) = pool_with_old_pack();
        let pin = pool.import_pin().unwrap();
        let barrier = pool.snapshot_barrier().unwrap();
        assert!(matches!(barrier.try_lock(), Err(TryLockError::WouldBlock)));
        drop(pin);
        let rep = pool
            .sweep_with_mark(Duration::ZERO, || {
                assert!(matches!(barrier.try_lock_shared(), Err(TryLockError::WouldBlock)));
                Ok((HashSet::new(), HashSet::new(), true, true))
            })
            .unwrap();
        assert_eq!(rep.git_packs_removed, 1);
        assert!(!pack.exists());
        barrier.try_lock_shared().unwrap();
        let _ = fs::remove_dir_all(&base);
    }

    /// An import that reuses a pack between GC planning and removal keeps the pack: it freshens
    /// the pack, and removal rechecks the files under the exclusive snapshot barrier.
    #[test]
    fn pack_reused_by_an_import_after_planning_is_kept() {
        let (base, pool, oids, pack) = pool_with_old_pack();
        let plan = pool.plan_git_pack_gc(&HashSet::new(), GRACE);
        assert_eq!(plan.dead.len(), 1);
        {
            let _pin = pool.import_pin().unwrap();
            assert!(pool.missing_git(&oids).is_empty(), "every object is in the pack");
        }
        let mut rep = GcReport::default();
        pool.remove_git_packs(plan.dead, &mut rep);
        assert_eq!(rep.git_packs_removed, 0, "{rep:?}");
        assert!(rep.git_packs_kept.iter().any(|k| k.reason.contains("changed")), "{rep:?}");
        assert!(pack.is_file() && pack.with_extension("idx").is_file());
        assert!(pool.plan_git_pack_gc(&HashSet::new(), GRACE).dead.is_empty(), "a freshened pack is young");

        // Writing the same pack again reuses the existing pair and freshens it too.
        age(&pack);
        let src_objects = base.join("src/.git/objects");
        pool.import_git_objects_packed(&src_objects, &oids, &|_, _| false).unwrap();
        assert!(pool.plan_git_pack_gc(&HashSet::new(), GRACE).dead.is_empty(), "a reused pack is young");

        // Nobody reuses it: it goes, index first, and this pool stops reporting its objects.
        age(&pack);
        let plan = pool.plan_git_pack_gc(&HashSet::new(), GRACE);
        let mut rep = GcReport::default();
        pool.remove_git_packs(plan.dead, &mut rep);
        assert_eq!(rep.git_packs_removed, 1, "{rep:?}");
        assert!(!pack.exists() && !pack.with_extension("idx").exists());
        assert!(!pool.has_git(&oids[0]));
        let _ = fs::remove_dir_all(&base);
    }

    /// Another pool that loaded the pack before GC removed it stops reporting its objects.
    #[test]
    fn an_open_pool_sees_a_removed_pack_as_gone() {
        let (base, pool, oids, pack) = pool_with_old_pack();
        let other = ObjectPool::open(base.join("objects")).unwrap();
        assert!(other.has_git(&oids[0]));
        let plan = pool.plan_git_pack_gc(&HashSet::new(), GRACE);
        let mut rep = GcReport::default();
        pool.remove_git_packs(plan.dead, &mut rep);
        assert_eq!(rep.git_packs_removed, 1, "{rep:?}");
        assert!(!pack.exists());
        assert!(other.get_git_object(&oids[0]).is_err(), "a cached read must not serve an unlinked pack");
        assert!(!other.has_git(&oids[0]), "a cached pack must not count after its index is gone");
        assert_eq!(other.missing_git(&oids).len(), oids.len());
        let _ = fs::remove_dir_all(&base);
    }

    /// Layouts GC does not handle keep every pack, with a reason.
    #[test]
    fn pack_gc_keeps_packs_in_layouts_it_does_not_handle() {
        let (base, pool, _, pack) = pool_with_old_pack();
        let dir = pool.git_packs.dir().to_path_buf();
        let kept = |want: &str| {
            let plan = pool.plan_git_pack_gc(&HashSet::new(), GRACE);
            assert!(plan.dead.is_empty() && plan.kept.iter().any(|k| k.reason.contains(want)), "{want}: {:?}", plan.kept);
        };
        let hash = pack.file_stem().unwrap().to_str().unwrap().strip_prefix("pack-").unwrap();
        let upper = dir.join(format!("pack-{}.keep", hash.to_ascii_uppercase()));
        write(&upper, b"").unwrap();
        kept("unknown file");
        remove_file(upper).unwrap();
        write(dir.join("unknown-layout"), b"").unwrap();
        kept("unknown file");
        remove_file(dir.join("unknown-layout")).unwrap();
        write(dir.join("multi-pack-index"), b"").unwrap();
        kept("multi-pack-index");
        remove_file(dir.join("multi-pack-index")).unwrap();
        fs::create_dir(dir.join("multi-pack-index.d")).unwrap();
        kept("multi-pack-index.d");
        fs::remove_dir(dir.join("multi-pack-index.d")).unwrap();
        for ext in ["promisor", "keep.lock", "keep"] {
            let extra = pack.with_extension(ext);
            write(&extra, b"").unwrap();
            File::options()
                .write(true)
                .open(&extra)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(7200))
                .unwrap();
            kept(&format!(".{ext} file"));
            remove_file(&extra).unwrap();
        }
        let idx = pack.with_extension("idx");
        let moved = base.join("held.idx");
        rename(&idx, &moved).unwrap();
        kept("no .idx");
        rename(&moved, &idx).unwrap();

        // Layout changes after the scan must also stop deletion.
        let before = pool.plan_git_pack_gc(&HashSet::new(), GRACE);
        assert_eq!(before.dead.len(), 1);
        write(dir.join("multi-pack-index"), b"").unwrap();
        let mut rep = GcReport::default();
        pool.remove_git_packs(before.dead, &mut rep);
        assert!(rep.git_packs_kept.iter().any(|k| k.reason.contains("multi-pack-index")));
        assert!(pack.is_file() && idx.is_file());
        remove_file(dir.join("multi-pack-index")).unwrap();

        // A symlinked pack directory: GC never deletes in the link target.
        #[cfg(unix)]
        {
            let before = pool.plan_git_pack_gc(&HashSet::new(), GRACE);
            let outside = base.join("outside");
            fs::rename(&dir, &outside).unwrap();
            std::os::unix::fs::symlink(&outside, &dir).unwrap();
            let mut rep = GcReport::default();
            let plan = pool.plan_git_pack_gc(&HashSet::new(), GRACE);
            assert!(plan.kept.iter().any(|k| k.reason.contains("symlink")), "{:?}", plan.kept);
            pool.remove_git_packs(plan.dead, &mut rep);
            assert_eq!(rep.git_packs_removed, 0);
            assert_eq!(before.dead.len(), 1);
            pool.remove_git_packs(before.dead, &mut rep);
            assert!(rep.git_packs_kept.iter().any(|k| k.reason.contains("symlink")));
            assert!(outside.join(pack.file_name().unwrap()).is_file());
            assert!(outside.join(idx.file_name().unwrap()).is_file());
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn zstd_thread_local_reuse_and_error_recovery() {
        let large: Vec<u8> = (0..200_000).map(|i| ((i * 31) ^ (i >> 3)) as u8).collect();
        for payload in [&b""[..], b"hello world", large.as_slice()] {
            let comp = zstd_compress(payload).unwrap();
            assert_eq!(zstd_decompress(&comp, payload.len()).unwrap(), payload);
            assert_eq!(zstd_decompress_bounded(&comp, payload.len()).unwrap(), payload);

            let frame = encode_blob_frame(b"RAW1", payload).unwrap();
            let id = ObjectId::hash_tagged(b"RAW1", payload);
            let DecodedBlobFrame::Raw(decoded) = decode_and_verify_blob_frame(&id, &frame).unwrap() else {
                panic!("expected raw frame");
            };
            assert_eq!(decoded, payload);
        }

        // Error recovery: oversized, truncated, and corrupt inputs must not poison thread-local DCtx.
        let large_comp = zstd_compress(&large).unwrap();
        assert!(zstd_decompress(&large_comp, 0).is_err());
        assert!(zstd_decompress_bounded(&large_comp, 1024).is_err());
        assert!(zstd_decompress_bounded(&large_comp[..large_comp.len() / 2], large.len()).is_err());
        assert!(zstd_decompress_bounded(b"not-zstd", 64).is_err());
        assert!(zstd_decompress(b"not-zstd", 16).is_err());
        assert_eq!(zstd_decompress(&large_comp, large.len()).unwrap(), large);
        assert_eq!(zstd_decompress_bounded(&large_comp, large.len()).unwrap(), large);
    }
}
