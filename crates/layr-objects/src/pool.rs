use crate::crypto::LayerKey;
use crate::fsutil::{ctime_marker, has_trusted_ctime, CtimeScope, FileStatKey, StatAt};
use crate::git_codec::{decode_loose_git, encode_loose_git, GitObjKind};
use crate::id::{GitOid, ObjectId};
use anyhow::{anyhow, bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Files larger than this threshold are split into fixed 1 MiB content-addressed chunks
/// so incremental changes in huge build artifacts deduplicate at chunk granularity.
const CHUNK_THRESHOLD: usize = 1024 * 1024;
const CHUNK_SIZE: usize = 1024 * 1024;
const ZSTD_LEVEL: i32 = 3;
/// Minimum byte length of a valid blob frame (`4-byte magic + 8-byte u64 len + >=4-byte zstd magic`).
const MIN_BLOB_FRAME_LEN: u64 = 16;
/// Minimum byte length of a valid zlib-compressed loose Git object (2-byte header + payload + 4-byte adler32).
const MIN_GIT_OBJECT_LEN: u64 = 8;
/// `stat_index/*.tsv`: `dev ino size mtime mtime_ns ctime ctime_ns oid path` per trusted file.
const STAT_INDEX_HEADER: &str = "#v2";

/// True only when `path` is a regular file with at least `min_len` bytes, so truncated or
/// zero-byte leftovers from a crash / read-only remount are never silently deduplicated against.
fn is_valid_existing_file(path: &Path, min_len: u64) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() >= min_len)
}

/// Optional read-through callback for transparently fetching missing objects from
/// LAN peers or S3/cloud remotes (ADR-0005, ADR-0008).
pub trait ReadThroughFetcher: Send + Sync {
    fn fetch_blob(&self, id: &ObjectId) -> Result<Option<Vec<u8>>>;
    fn fetch_git(&self, oid: &GitOid) -> Result<Option<Vec<u8>>>;
    fn prefetch_blobs(&self, _ids: &[ObjectId]) {}
    fn prefetch_git(&self, _oids: &[GitOid]) {}
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Executable,
    Symlink,
    Dir,
    /// First-class conflict entry recorded directly in a tree (ADR-0004).
    Conflict,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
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
    /// Present for `Layer("main")` public files/symlinks/dirs (canonical Git SHA-1).
    pub git_oid: Option<GitOid>,
    /// Present for encrypted layer objects, cache trees, or chunked blobs (BLAKE3).
    pub object_id: Option<ObjectId>,
    /// Present for symlinks when stored inline.
    pub symlink_target: Option<String>,
}

fn is_zero(n: &u32) -> bool { *n == 0 }

impl TreeEntry {
    /// The recorded `mtime`, or `None` when none was recorded (both parts zero). A time before
    /// 1970 or with invalid nanoseconds is an error: a restore cannot order it, so it fails
    /// rather than give the entry the time of the restore.
    pub fn modified(&self) -> Result<Option<SystemTime>> {
        if (self.mtime, self.mtime_nsec) == (0, 0) { return Ok(None); }
        if self.mtime < 0 || self.mtime_nsec >= 1_000_000_000 { bail!("{} has a time before 1970 or an invalid one", self.name); }
        UNIX_EPOCH.checked_add(Duration::new(self.mtime as u64, self.mtime_nsec)).map(Some).with_context(|| format!("{} has a time out of range", self.name))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Tree {
    pub entries: BTreeMap<String, TreeEntry>,
}

impl Tree {
    pub fn encode(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    pub fn decode(raw: &[u8]) -> Result<Self> {
        Ok(serde_json::from_slice(raw)?)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChunkManifest {
    pub total_len: u64,
    pub chunks: Vec<ObjectId>,
}

/// Decoded payload of a raw content-addressed blob frame after BLAKE3 verification.
#[derive(Clone, Debug)]
pub enum DecodedBlobFrame {
    Raw(Vec<u8>),
    Chunked(ChunkManifest),
}

/// Decompress and BLAKE3-verify a raw encoded blob frame (`RAW1` / `CHK1`) in memory without
/// writing it to the local `ObjectPool`. Used by single-pass streaming cache materialization.
pub fn decode_and_verify_blob_frame(expected_id: &ObjectId, frame: &[u8]) -> Result<DecodedBlobFrame> {
    if frame.len() < 12 {
        bail!("truncated object frame for {expected_id}");
    }
    let magic = &frame[..4];
    let raw_len = u64::from_le_bytes(frame[4..12].try_into()?) as usize;
    let payload = zstd_decompress(&frame[12..], raw_len)?;
    let actual = ObjectId::hash_tagged(magic, &payload);
    if actual != *expected_id {
        bail!("object hash mismatch: expected {expected_id}, got {actual}");
    }
    match magic {
        b"RAW1" => Ok(DecodedBlobFrame::Raw(payload)),
        b"CHK1" => {
            let manifest: ChunkManifest = serde_json::from_slice(&payload)?;
            Ok(DecodedBlobFrame::Chunked(manifest))
        }
        _ => bail!("unknown object magic in {expected_id}"),
    }
}

/// Shared lock-free content-addressed object pool (`~/.layr/objects/`).
///
/// Layout:
/// - `blobs/<xx>/<blake3>`: zstd-compressed blobs, trees, chunk manifests, encrypted private objects, caches
/// - `git/<xx>/<sha1>`: canonical zlib-compressed Git loose objects for `Layer("main")` ONLY
///   (physically separated so `.git/objects/info/alternates` can point straight here with zero leak!)
#[derive(Clone)]
pub struct ObjectPool {
    root: PathBuf,
    fetcher: Option<Arc<dyn ReadThroughFetcher>>,
}

impl std::fmt::Debug for ObjectPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectPool").field("root", &self.root).finish()
    }
}

impl ObjectPool {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("blobs"))?;
        fs::create_dir_all(root.join("git"))?;
        fs::create_dir_all(root.join("tmp"))?;
        Ok(Self { root, fetcher: None })
    }

    pub fn with_fetcher(mut self, fetcher: Arc<dyn ReadThroughFetcher>) -> Self {
        self.fetcher = Some(fetcher);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Directory usable directly in `.git/objects/info/alternates` for zero-copy Git reads.
    pub fn git_objects_dir(&self) -> PathBuf {
        self.root.join("git")
    }

    pub fn blob_path(&self, id: &ObjectId) -> PathBuf {
        self.root.join("blobs").join(id.bucket()).join(id.to_hex())
    }

    pub fn git_path(&self, oid: &GitOid) -> PathBuf {
        let hex = oid.to_hex();
        self.root.join("git").join(&hex[..2]).join(&hex[2..])
    }

    pub fn has_blob(&self, id: &ObjectId) -> bool {
        is_valid_existing_file(&self.blob_path(id), MIN_BLOB_FRAME_LEN)
    }

    pub fn has_git(&self, oid: &GitOid) -> bool {
        is_valid_existing_file(&self.git_path(oid), MIN_GIT_OBJECT_LEN)
    }

    /// Lock-free atomic write (temp file + rename, optional mode 0600 for private blobs).
    /// Treats truncated / zero-byte pre-existing files (smaller than `min_len`, e.g. left
    /// behind by a crash or read-only filesystem remount) as absent so deduplication never
    /// silently reuses a damaged loose object.
    fn atomic_write(&self, dst: &Path, bytes: &[u8], private: bool, min_len: u64) -> Result<()> {
        if is_valid_existing_file(dst, min_len) {
            crate::cost::inc(crate::cost::Cost::ObjectsDeduped);
            return Ok(());
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp_name = format!(
            "tmp-{}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos(),
            rand::random::<u32>()
        );
        let tmp = self.root.join("tmp").join(tmp_name);
        {
            let mut f = fs::File::create(&tmp)?;
            #[cfg(unix)]
            if private {
                let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
            }
            f.write_all(bytes)?;
            // Content-addressed immutable loose objects rely on atomic write+rename + hash verification
            // on read, while SQLite WAL provides commit-boundary durability (matching Git's default
            // `core.fsyncObjectFiles = false` and avoiding ~4ms/object APFS/NVMe barrier stalls).
        }
        // On concurrent identical content-addressed writes, rename is atomic on POSIX.
        match fs::rename(&tmp, dst) {
            Ok(()) => {
                crate::cost::inc(crate::cost::Cost::ObjectsWritten);
                crate::cost::add(crate::cost::Cost::ObjectBytesWritten, bytes.len() as u64);
                Ok(())
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                if is_valid_existing_file(dst, min_len) {
                    crate::cost::inc(crate::cost::Cost::ObjectsDeduped);
                    Ok(())
                } else {
                    Err(e.into())
                }
            }
        }
    }

    /// Store raw bytes in `~/.layr/objects/blobs/` (zstd-compressed; chunked if > 1 MiB).
    pub fn put_blob(&self, data: &[u8]) -> Result<ObjectId> {
        self.put_blob_inner(data, false)
    }

    /// Store a bounded snapshot of a file using the same chunks as put_blob.
    pub fn put_file(&self, mut file: fs::File) -> Result<ObjectId> {
        use std::io::Read;
        let len = file.metadata()?.len();
        let mut buf = vec![0; len.min(CHUNK_SIZE as u64) as usize];
        if len <= CHUNK_THRESHOLD as u64 {
            file.read_exact(&mut buf)?;
            return self.put_blob(&buf);
        }
        let mut chunks = Vec::new();
        for offset in (0..len).step_by(CHUNK_SIZE) {
            let part = &mut buf[..(len - offset).min(CHUNK_SIZE as u64) as usize];
            file.read_exact(part)?;
            chunks.push(self.put_raw_chunk(part)?);
        }
        self.put_chunked_manifest(len, chunks)
    }

    /// Byte window of a file encoded by put_file or put_blob (fixed-size chunks).
    pub fn blob_window(&self, id: &ObjectId, pos: u64, limit: usize) -> Result<Vec<u8>> {
        let slice = |data: &[u8], start: usize| {
            let rest = data.get(start..).unwrap_or_default();
            rest[..rest.len().min(limit)].to_vec()
        };
        match decode_and_verify_blob_frame(id, &self.get_blob_raw_frame(id)?)? {
            DecodedBlobFrame::Raw(data) => Ok(slice(&data, usize::try_from(pos)?)),
            DecodedBlobFrame::Chunked(m) => {
                if pos >= m.total_len { return Ok(Vec::new()); }
                let part = m.chunks.get(usize::try_from(pos)? / CHUNK_SIZE).context("short chunk manifest")?;
                Ok(slice(&self.get_blob(part)?, pos as usize % CHUNK_SIZE))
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
        let manifest = ChunkManifest { total_len, chunks };
        let mbytes = serde_json::to_vec(&manifest)?;
        self.put_raw_frame(b"CHK1", &mbytes, false)
    }

    /// Decode a `CHK1` `ChunkManifest` directly without reassembling all chunks into memory.
    pub fn get_chunk_manifest(&self, id: &ObjectId) -> Result<ChunkManifest> {
        let frame = self.get_blob_raw_frame(id)?;
        match decode_and_verify_blob_frame(id, &frame)? {
            DecodedBlobFrame::Chunked(m) => Ok(m),
            DecodedBlobFrame::Raw(_) => bail!("object {id} is RAW1, expected CHK1 chunk manifest"),
        }
    }

    fn put_blob_inner(&self, data: &[u8], private: bool) -> Result<ObjectId> {
        if !private && data.len() > CHUNK_THRESHOLD {
            let mut chunks = Vec::new();
            for chunk in data.chunks(CHUNK_SIZE) {
                let cid = self.put_raw_frame(b"RAW1", chunk, false)?;
                chunks.push(cid);
            }
            let manifest = ChunkManifest { total_len: data.len() as u64, chunks };
            let mbytes = serde_json::to_vec(&manifest)?;
            return self.put_raw_frame(b"CHK1", &mbytes, false);
        }
        self.put_raw_frame(b"RAW1", data, private)
    }

    fn put_raw_frame(&self, magic: &[u8; 4], payload: &[u8], private: bool) -> Result<ObjectId> {
        let id = ObjectId::hash_tagged(magic, payload);
        let path = self.blob_path(&id);
        if is_valid_existing_file(&path, MIN_BLOB_FRAME_LEN) {
            crate::cost::inc(crate::cost::Cost::ObjectsDeduped);
            return Ok(id);
        }
        let compressed = zstd_compress(payload)?;
        let mut frame = Vec::with_capacity(4 + 8 + compressed.len());
        frame.extend_from_slice(magic);
        frame.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        frame.extend_from_slice(&compressed);
        self.atomic_write(&path, &frame, private, MIN_BLOB_FRAME_LEN)?;
        Ok(id)
    }

    /// Read raw encoded frame bytes (for zero-knowledge peer/S3 replication).
    pub fn get_blob_raw_frame(&self, id: &ObjectId) -> Result<Vec<u8>> {
        let path = self.blob_path(id);
        if !is_valid_existing_file(&path, MIN_BLOB_FRAME_LEN) {
            if let Some(f) = &self.fetcher {
                if let Some(bytes) = f.fetch_blob(id)? {
                    self.atomic_write(&path, &bytes, false, MIN_BLOB_FRAME_LEN)?;
                    return Ok(bytes);
                }
            }
            if path.is_file() {
                bail!("corrupt truncated object {id}");
            }
            bail!("missing object {id}");
        }
        crate::cost::inc(crate::cost::Cost::ObjectReads);
        Ok(fs::read(&path)?)
    }

    /// Store an already-encoded frame received from a remote peer/S3 (verifying hash!).
    pub fn put_blob_raw_frame(&self, expected_id: &ObjectId, frame: &[u8], private: bool) -> Result<()> {
        let dst = self.blob_path(expected_id);
        if is_valid_existing_file(&dst, MIN_BLOB_FRAME_LEN) {
            crate::cost::inc(crate::cost::Cost::ObjectsDeduped);
            return Ok(());
        }
        decode_and_verify_blob_frame(expected_id, frame)?;
        self.atomic_write(&dst, frame, private, MIN_BLOB_FRAME_LEN)
    }

    /// Read and reassemble a blob (transparently invoking `ReadThroughFetcher` on local miss).
    pub fn get_blob(&self, id: &ObjectId) -> Result<Vec<u8>> {
        let frame = self.get_blob_raw_frame(id)?;
        match decode_and_verify_blob_frame(id, &frame)? {
            DecodedBlobFrame::Raw(payload) => Ok(payload),
            DecodedBlobFrame::Chunked(manifest) => {
                if let Some(f) = &self.fetcher {
                    let missing: Vec<ObjectId> =
                        manifest.chunks.iter().copied().filter(|c| !self.has_blob(c)).collect();
                    if !missing.is_empty() {
                        f.prefetch_blobs(&missing);
                    }
                }
                let mut out = Vec::with_capacity(manifest.total_len as usize);
                for cid in &manifest.chunks {
                    let part = self.get_blob(cid)?;
                    out.extend_from_slice(&part);
                }
                Ok(out)
            }
        }
    }

    /// Encrypt and store a private layer object (mode 0600, AEAD bound to layer+kind).
    pub fn put_private_object(
        &self,
        key: &LayerKey,
        layer_name: &str,
        kind: &str,
        plaintext: &[u8],
    ) -> Result<ObjectId> {
        let ct = key.encrypt(layer_name, kind, plaintext)?;
        self.put_encrypted_blob(&ct)
    }

    /// Fetch and decrypt a private layer object.
    pub fn get_private_object(
        &self,
        key: &LayerKey,
        layer_name: &str,
        kind: &str,
        id: &ObjectId,
    ) -> Result<Vec<u8>> {
        let ct = self.get_blob(id)?;
        key.decrypt(layer_name, kind, &ct)
    }

    /// Store a canonical Git object (`Layer("main")` ONLY) in `objects/git/<xx>/<sha1>`.
    pub fn put_git_object(&self, kind: GitObjKind, body: &[u8]) -> Result<GitOid> {
        let (oid, compressed) = encode_loose_git(kind, body)?;
        let path = self.git_path(&oid);
        self.atomic_write(&path, &compressed, false, MIN_GIT_OBJECT_LEN)?;
        Ok(oid)
    }

    /// Store raw compressed Git loose bytes received from a remote peer/Git bridge (verifying SHA-1).
    pub fn put_git_raw(&self, expected_oid: &GitOid, compressed: &[u8]) -> Result<()> {
        let (_kind, actual, _body) = decode_loose_git(compressed)?;
        if actual != *expected_oid {
            bail!("git object SHA-1 mismatch: expected {expected_oid}, got {actual}");
        }
        self.atomic_write(&self.git_path(expected_oid), compressed, false, MIN_GIT_OBJECT_LEN)
    }

    pub fn get_git_raw(&self, oid: &GitOid) -> Result<Vec<u8>> {
        let path = self.git_path(oid);
        if !is_valid_existing_file(&path, MIN_GIT_OBJECT_LEN) {
            if let Some(f) = &self.fetcher {
                if let Some(bytes) = f.fetch_git(oid)? {
                    self.put_git_raw(oid, &bytes)?;
                    return Ok(bytes);
                }
            }
            if path.is_file() {
                bail!("corrupt truncated git object {oid}");
            }
            bail!("missing git object {oid}");
        }
        crate::cost::inc(crate::cost::Cost::ObjectReads);
        Ok(fs::read(&path)?)
    }

    pub fn get_git_commit(&self, oid: &GitOid) -> Result<crate::GitCommitData> {
        let (kind, raw) = self.get_git_object(oid)?;
        if kind != GitObjKind::Commit { bail!("expected Git commit {oid}, got {kind:?}"); }
        crate::decode_git_commit(&raw).with_context(|| format!("decode Git commit {oid}"))
    }

    pub fn get_git_object(&self, oid: &GitOid) -> Result<(GitObjKind, Vec<u8>)> {
        let raw = self.get_git_raw(oid)?;
        let (kind, actual, body) = decode_loose_git(&raw)?;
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
        let (tree, bytes, _) = self.ingest_cache_with_mtime(dir, "")?;
        Ok((tree, bytes))
    }

    /// Compute the newest output timestamp in the same scan, ignoring adapter metadata.
    pub fn ingest_cache_with_mtime(&self, dir: &Path, metadata_name: &str) -> Result<(ObjectId, u64, Option<i64>)> {
        self.ingest_cache(dir, metadata_name, false)
    }

    /// Build graphs need a baseline older than every output, including previous builds. The root
    /// file `metadata_name` is left out: the caller attaches its own.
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
    pub fn ingest_cache(&self, dir: &Path, metadata_name: &str, oldest_output: bool) -> Result<(ObjectId, u64, Option<i64>)> {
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
            mtime: (i64, u32),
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
            if lines.next() != Some(STAT_INDEX_HEADER) { return map; }
            for line in lines {
                let mut cols = line.splitn(9, '\t');
                let row = (|| Some((FileStatKey {
                    dev: cols.next()?.parse().ok()?, ino: cols.next()?.parse().ok()?, size: cols.next()?.parse().ok()?,
                    mtime_secs: cols.next()?.parse().ok()?, mtime_nanos: cols.next()?.parse().ok()?,
                    ctime_secs: cols.next()?.parse().ok()?, ctime_nanos: cols.next()?.parse().ok()?,
                }, ObjectId::from_hex(cols.next()?).ok()?, cols.next()?)))();
                if let Some((key, oid, rel)) = row {
                    map.insert(rel.to_string(), (key, oid));
                }
            }
            map
        }

        fn save_stat_index(path: &Path, all_files: &[PendingFile], results: &[(ObjectId, u64)]) {
            if let Some(parent) = path.parent()
                && fs::create_dir_all(parent).is_err()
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
                    k.dev, k.ino, k.size, k.mtime_secs, k.mtime_nanos, k.ctime_secs, k.ctime_nanos, oid.to_hex(), pf.rel_path
                );
            }
            let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
            if fs::write(&tmp, buf.as_bytes()).is_ok() {
                let _ = fs::rename(&tmp, path);
            }
        }

        fn scan_dir(
            dir: &Path,
            rel_prefix: &str,
            name: String,
            mode: u32,
            mtime: (i64, u32),
            all_files: &mut Vec<PendingFile>,
            metadata_name: &str,
            trust: &dyn Fn(&FileStatKey) -> bool,
        ) -> Result<PendingDir> {
            let mut node = PendingDir {
                name,
                mode,
                mtime,
                newest: None,
                symlinks: Vec::new(),
                files: Vec::new(),
                subdirs: Vec::new(),
            };
            for entry in fs::read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
                let entry = entry?;
                let ename = entry.file_name().to_string_lossy().to_string();
                let path = entry.path();
                let meta = fs::symlink_metadata(&path)?;
                // Only the root sidecar is metadata. A nested file of that name is an output.
                if rel_prefix.is_empty() && ename == metadata_name { continue; }
                // Exact and signed: a time before 1970 is kept, and fails a restore that needs it.
                let emtime = meta.modified().ok().map(crate::fsutil::time_parts);
                node.newest = node.newest.max(emtime.map(|t| t.0));
                let emtime = emtime.unwrap_or_default();
                #[cfg(unix)]
                let emode = meta.permissions().mode() & 0o7777;
                #[cfg(not(unix))]
                let emode = 0o644u32;

                let rel = if rel_prefix.is_empty() {
                    ename.clone()
                } else {
                    format!("{rel_prefix}/{ename}")
                };

                if meta.file_type().is_symlink() {
                    let target = fs::read_link(&path)?.to_string_lossy().to_string();
                    node.symlinks.push(TreeEntry {
                        name: ename,
                        kind: EntryKind::Symlink,
                        mode: 0o120000,
                        size: target.len() as u64,
                        mtime: emtime.0, mtime_nsec: emtime.1,
                        git_oid: None,
                        object_id: None,
                        symlink_target: Some(target),
                    });
                } else if meta.is_dir() {
                    let child = scan_dir(&path, &rel, ename, emode | 0o040000, emtime, all_files, metadata_name, trust)?;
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
        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        // Without a marker, a settled key on the directory's own device, if its filesystem keeps
        // `ctime` across commands. overlayfs keeps it only for one mount, so it gets no rows.
        let opened = fs::File::open(dir).ok();
        let marker = opened.as_ref().and_then(|d| ctime_marker(d, CtimeScope::Durable));
        let durable_dev = opened.filter(|d| marker.is_none() && has_trusted_ctime(StatAt::File(d))).and_then(|d| Some(FileStatKey::of(&d.metadata().ok()?).dev));
        let trust = |stat: &FileStatKey| match &marker {
            Some(marker) => stat.before(marker),
            None => durable_dev == Some(stat.dev) && stat.settled(now),
        };

        let mut all_files = Vec::new();
        let root_node = scan_dir(dir, "", String::new(), 0o040755, (0, 0), &mut all_files, metadata_name, &trust)?;

        // Hard links of one inode share one read in a quiescent ingest: each file names the file it
        // reuses. A link whose stat changed during the scan is read on its own.
        let mut first = HashMap::new();
        let source: Vec<usize> = all_files.iter().enumerate().map(|(i, pf)| {
            let p = *first.entry((pf.stat.dev, pf.stat.ino)).or_insert(i);
            if all_files[p].stat == pf.stat { p } else { i }
        }).collect();

        // Phase 2: parallel file read + FastCDC chunking + zstd compression + atomic blob store,
        // skipping files whose trusted stat key matches the stat index and whose blob exists.
        let read: Vec<Option<(ObjectId, u64)>> = all_files
            .par_iter()
            .enumerate()
            .map(|(i, pf)| -> Result<Option<(ObjectId, u64)>> {
                if source[i] != i { return Ok(None); }
                if pf.trusted
                    && let Some((key, oid)) = prev_stats.get(&pf.rel_path)
                    && *key == pf.stat
                    && self.has_blob(oid)
                {
                    return Ok(Some((*oid, pf.stat.size)));
                }
                let bytes = fs::read(&pf.path)
                    .with_context(|| format!("read {}", pf.path.display()))?;
                let len = bytes.len() as u64;
                let oid = self.put_blob(&bytes)?;
                Ok(Some((oid, len)))
            })
            .collect::<Result<Vec<_>>>()?;
        let file_results: Vec<(ObjectId, u64)> = source.iter().map(|&p| read[p].context("missing hard link source")).collect::<Result<_>>()?;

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
                let pf = &all_files[idx];
                let (oid, len) = file_results[idx];
                total_bytes += len;
                let kind = if pf.mode & 0o111 != 0 {
                    EntryKind::Executable
                } else {
                    EntryKind::File
                };
                tree.entries.insert(
                    pf.name.clone(),
                    TreeEntry {
                        name: pf.name.clone(),
                        kind,
                        mode: pf.mode,
                        size: len,
                        mtime: pf.stat.mtime_secs, mtime_nsec: pf.stat.mtime_nanos,
                        git_oid: None,
                        object_id: Some(oid),
                        symlink_target: None,
                    },
                );
            }
            let sub_results: Vec<(String, u32, (i64, u32), ObjectId, u64)> = node
                .subdirs
                .par_iter()
                .map(|sub| -> Result<(String, u32, (i64, u32), ObjectId, u64)> {
                    let (sub_id, sub_bytes) = build_tree(pool, sub, all_files, file_results)?;
                    Ok((sub.name.clone(), sub.mode, sub.mtime, sub_id, sub_bytes))
                })
                .collect::<Result<Vec<_>>>()?;

            for (sname, smode, smtime, sub_id, sub_bytes) in sub_results {
                total_bytes += sub_bytes;
                tree.entries.insert(
                    sname.clone(),
                    TreeEntry {
                        name: sname,
                        kind: EntryKind::Dir,
                        mode: smode,
                        size: 0,
                        mtime: smtime.0, mtime_nsec: smtime.1,
                        git_oid: None,
                        object_id: Some(sub_id),
                        symlink_target: None,
                    },
                );
            }

            let encoded = tree.encode()?;
            let tree_id = pool.put_blob(&encoded)?;
            Ok((tree_id, total_bytes))
        }

        let (tree, bytes) = build_tree(self, &root_node, &all_files, &file_results)?;
        let baseline = if oldest_output {
            all_files.iter().filter(|f| f.name != metadata_name).map(|f| f.stat.mtime_secs).min()
        } else { root_node.newest };
        Ok((tree, bytes, baseline))
    }

    /// Materialize a stored cache tree onto a native host directory in parallel (`rayon`),
    /// restoring permissions and the recorded nanosecond `mtime` of every file, then of every
    /// directory, deepest first, so writing a child never moves its parent's time again
    /// (required for Cargo/Ninja incremental build soundness).
    pub fn checkout_cache_tree(&self, tree_id: &ObjectId, dst: &Path) -> Result<()> {
        fn collect_checkout_plan(
            pool: &ObjectPool,
            tree_id: &ObjectId,
            dst: &Path,
            files: &mut Vec<(PathBuf, TreeEntry)>,
            dirs: &mut Vec<(PathBuf, SystemTime)>,
        ) -> Result<()> {
            fs::create_dir_all(dst)?;
            let tree = Tree::decode(&pool.get_blob(tree_id)?)?;
            for entry in tree.entries.into_values() {
                let p = dst.join(&entry.name);
                match entry.kind {
                    EntryKind::Dir => {
                        if let Some(sub) = entry.object_id {
                            collect_checkout_plan(pool, &sub, &p, files, dirs)?;
                            if let Some(time) = entry.modified()? { dirs.push((p, time)); }
                        }
                    }
                    EntryKind::Symlink => {
                        if let Some(target) = &entry.symlink_target {
                            if p.symlink_metadata().is_ok() {
                                let _ = fs::remove_file(&p);
                            }
                            #[cfg(unix)]
                            std::os::unix::fs::symlink(target, &p)?;
                            if let Some(time) = entry.modified()? {
                                crate::fsutil::set_link_mtime(&p, time).with_context(|| format!("set mtime of {}", p.display()))?;
                            }
                        }
                    }
                    EntryKind::File | EntryKind::Executable | EntryKind::Conflict => {
                        if entry.object_id.is_some() { files.push((p, entry)); }
                    }
                }
            }
            Ok(())
        }

        let (mut files, mut dirs) = (Vec::new(), Vec::new());
        collect_checkout_plan(self, tree_id, dst, &mut files, &mut dirs)?;

        files.par_iter().try_for_each(|(path, entry)| -> Result<()> {
            let bytes = self.get_blob(&entry.object_id.context("file without object")?)?;
            let mut f = fs::File::create(path)
                .with_context(|| format!("create {}", path.display()))?;
            f.write_all(&bytes)
                .with_context(|| format!("write {}", path.display()))?;
            #[cfg(unix)]
            {
                let perm = if entry.mode != 0 { entry.mode & 0o777 } else { 0o644 };
                let _ = f.set_permissions(fs::Permissions::from_mode(perm));
            }
            if let Some(time) = entry.modified()? {
                crate::fsutil::set_mtime(&f, time).with_context(|| format!("set mtime of {}", path.display()))?;
            }
            Ok(())
        })?;
        // Children were pushed before their parent.
        for (path, time) in dirs {
            crate::fsutil::set_mtime(&fs::File::open(&path)?, time).with_context(|| format!("set mtime of {}", path.display()))?;
        }
        Ok(())
    }

    /// Collect all chunk IDs referenced by a blob (including itself) for GC / sync.
    pub fn collect_blob_closure(&self, id: &ObjectId, out: &mut HashSet<ObjectId>) -> Result<()> {
        if !out.insert(*id) {
            return Ok(());
        }
        let frame = fs::read(self.blob_path(id))?;
        if let DecodedBlobFrame::Chunked(manifest) = decode_and_verify_blob_frame(id, &frame)? {
            for cid in manifest.chunks {
                if !self.blob_path(&cid).exists() {
                    bail!("missing chunk {cid} referenced by manifest {id}");
                }
                out.insert(cid);
            }
        }
        Ok(())
    }

    /// Lock-free mark-and-sweep GC removing unreferenced blobs/git objects older than `grace`.
    pub fn sweep_unreferenced(
        &self,
        live_blobs: &HashSet<ObjectId>,
        live_git: &HashSet<GitOid>,
        grace: Duration,
    ) -> Result<GcReport> {
        self.sweep_unreferenced_opts(live_blobs, live_git, grace, true, true)
    }

    /// Lock-free mark-and-sweep GC with optional blob/git sweep gates (disabled when any
    /// reachable private or Git tree could not be enumerated cleanly).
    pub fn sweep_unreferenced_opts(
        &self,
        live_blobs: &HashSet<ObjectId>,
        live_git: &HashSet<GitOid>,
        grace: Duration,
        sweep_blobs: bool,
        sweep_git: bool,
    ) -> Result<GcReport> {
        let now = SystemTime::now();
        let mut report = GcReport::default();

        // Expand chunk manifests transitively for all live blobs in parallel (fail-closed on any read/verify error).
        let expanded: Option<HashSet<ObjectId>> = if sweep_blobs {
            let mut all: HashSet<ObjectId> = live_blobs.iter().copied().collect();
            let mut frontier: Vec<ObjectId> = live_blobs.iter().copied().collect();
            let mut ok = true;
            while !frontier.is_empty() && ok {
                let batch: Result<Vec<Vec<ObjectId>>> = frontier
                    .par_iter()
                    .map(|id| {
                        let frame = fs::read(self.blob_path(id))?;
                        match decode_and_verify_blob_frame(id, &frame)? {
                            DecodedBlobFrame::Raw(_) => Ok(Vec::new()),
                            DecodedBlobFrame::Chunked(m) => {
                                for cid in &m.chunks {
                                    if !self.blob_path(cid).exists() {
                                        bail!("missing chunk {cid} referenced by manifest {id}");
                                    }
                                }
                                Ok(m.chunks)
                            }
                        }
                    })
                    .collect();
                match batch {
                    Ok(chunks) => {
                        frontier.clear();
                        for list in chunks {
                            for cid in list {
                                if all.insert(cid) { frontier.push(cid); }
                            }
                        }
                    }
                    Err(_) => { ok = false; }
                }
            }
            ok.then_some(all)
        } else {
            None
        };

        let mut sweep_bucket_dir = |subdir: &str, require_prefix2: bool, is_live: &(dyn Fn(&str, &str) -> Option<bool> + Sync)| {
            let dir = self.root.join(subdir);
            if !fs::symlink_metadata(&dir).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) { return; }
            let Ok(rd) = fs::read_dir(&dir) else { return };
            let mut buckets = Vec::new();
            for entry in rd {
                let Ok(b) = entry else { return };
                let Ok(ft) = b.file_type() else { return };
                // Fail closed if any bucket entry is a symlink (prevents aliased bucket deletion).
                if ft.is_symlink() { return; }
                if ft.is_dir() { buckets.push(b); }
            }
            let (scanned, deleted, freed, kept) = buckets
                .par_iter()
                .map(|b| {
                    let prefix = b.file_name().to_string_lossy().into_owned();
                    if require_prefix2 && prefix.len() != 2 { return (0u64, 0u64, 0u64, 0u64); }
                    let Ok(files) = fs::read_dir(b.path()) else { return (0, 0, 0, 0) };
                    let (mut sc, mut del, mut fr, mut kp) = (0u64, 0u64, 0u64, 0u64);
                    for f in files.flatten() {
                        let Ok(meta) = fs::symlink_metadata(f.path()) else { continue };
                        if meta.file_type().is_symlink() || !meta.is_file() { continue; }
                        let fname = f.file_name().to_string_lossy().into_owned();
                        let Some(live) = is_live(&prefix, &fname) else { continue };
                        sc += 1;
                        if live { kp += meta.len(); continue; }
                        let age = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).unwrap_or_default();
                        if age >= grace && fs::remove_file(f.path()).is_ok() {
                            del += 1;
                            fr += meta.len();
                        } else {
                            kp += meta.len();
                        }
                    }
                    (sc, del, fr, kp)
                })
                .reduce(|| (0, 0, 0, 0), |a, b| (a.0 + b.0, a.1 + b.1, a.2 + b.2, a.3 + b.3));
            report.scanned_objects += scanned;
            report.deleted_objects += deleted;
            report.freed_bytes += freed;
            report.kept_bytes += kept;
        };
        if let Some(ref expanded) = expanded {
            sweep_bucket_dir("blobs", false, &|_, name| ObjectId::from_hex(name).ok().map(|id| expanded.contains(&id)));
        }
        if sweep_git {
            sweep_bucket_dir("git", true, &|pfx, name| {
                let mut hex_buf = [0u8; 40];
                if pfx.len() != 2 || name.len() != 38 { return None; }
                hex_buf[..2].copy_from_slice(pfx.as_bytes());
                hex_buf[2..].copy_from_slice(name.as_bytes());
                let s = std::str::from_utf8(&hex_buf).ok()?;
                GitOid::from_hex(s).ok().map(|oid| live_git.contains(&oid))
            });
        }
        Ok(report)
    }

    pub fn subdir_stats_readonly(root: &Path, sub: &str) -> (u64, u64) {
        fn walk(dir: &Path) -> (u64, u64) {
            let Ok(rd) = fs::read_dir(dir) else { return (0, 0) };
            let (mut c, mut sz) = (0u64, 0u64);
            for f in rd.flatten() {
                let Ok(m) = fs::symlink_metadata(f.path()) else { continue };
                if m.file_type().is_symlink() { continue; }
                if m.is_dir() {
                    let (dc, dsz) = walk(&f.path());
                    c += dc;
                    sz += dsz;
                } else if m.is_file() {
                    c += 1;
                    sz += m.len();
                }
            }
            (c, sz)
        }
        let dir = root.join(sub);
        if !fs::symlink_metadata(&dir).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
            return (0, 0);
        }
        let Ok(rd) = fs::read_dir(&dir) else { return (0, 0) };
        let entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries
            .par_iter()
            .map(|p| {
                let Ok(m) = fs::symlink_metadata(p) else { return (0u64, 0u64) };
                if m.file_type().is_symlink() { (0, 0) }
                else if m.is_dir() { walk(p) }
                else if m.is_file() { (1, m.len()) }
                else { (0, 0) }
            })
            .reduce(|| (0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    }

    pub fn subdir_stats(&self, sub: &str) -> (u64, u64) {
        Self::subdir_stats_readonly(&self.root, sub)
    }

    pub fn disk_stats(&self) -> Result<(u64, u64)> {
        let (bc, bb) = self.subdir_stats("blobs");
        let (gc, gb) = self.subdir_stats("git");
        Ok((bc + gc, bb + gb))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GcReport {
    pub scanned_objects: u64,
    pub deleted_objects: u64,
    pub freed_bytes: u64,
    pub kept_bytes: u64,
}

fn zstd_compress(input: &[u8]) -> Result<Vec<u8>> {
    let bound = zstd_safe::compress_bound(input.len());
    let mut dst = vec![0u8; bound];
    let n = zstd_safe::compress(&mut dst[..], input, ZSTD_LEVEL)
        .map_err(|code| anyhow!("zstd compress failed: {}", zstd_safe::get_error_name(code)))?;
    dst.truncate(n);
    Ok(dst)
}

fn zstd_decompress(input: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut dst = vec![0u8; expected_len];
    let n = zstd_safe::decompress(&mut dst[..], input)
        .map_err(|code| anyhow!("zstd decompress failed: {}", zstd_safe::get_error_name(code)))?;
    dst.truncate(n);
    Ok(dst)
}
