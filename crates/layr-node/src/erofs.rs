//! Pure-Rust, zero-dependency Linux EROFS v1 image compiler and 64/256 KiB chunked CAS publisher.
//!
//! Compiles any directory tree (e.g. Cargo `target/`, OCI rootfs, dataset) into a spec-compliant
//! Linux EROFS v1 image (`fs/erofs/erofs_fs.h`, uncompressed `FLAT_PLAIN` 4 KiB-aligned layout)
//! streamed directly into fixed-size content-addressed BLAKE3 chunks inside `ObjectPool` without
//! buffering the full image in RAM.
//!
//! Every compact inode automatically inherits the superblock's `build_time = baseline_mtime`,
//! eliminating per-file `utimensat` relocation walks on mount!

use NodePayload::*;
use anyhow::{Context, Result, anyhow, bail};
use layr_cache::adapters::{CacheAdapter, adapter_for_cache_dir, cache_hotness_tier};
use layr_objects::{ObjectId, ObjectPool, Tree, TreeEntry, fsutil::lossy};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::to_vec_pretty;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    mem,
    path::{Component, Path, PathBuf},
};

pub const EROFS_SUPER_MAGIC_V1: u32 = 0xE0F5_E1E2;
pub const EROFS_SUPER_OFFSET: usize = 1024;
pub const EROFS_BLKSZ_BITS: u8 = 12;
pub const EROFS_BLOCK_SIZE: usize = 4096;
pub const EROFS_INODE_SLOT_SIZE: usize = 32;
pub const EROFS_DIRENT_SIZE: usize = 12;
pub const EROFS_NULL_ADDR: u32 = 0xFFFF_FFFF;

pub const EROFS_FT_REG_FILE: u8 = 1;
pub const EROFS_FT_DIR: u8 = 2;
pub const EROFS_FT_SYMLINK: u8 = 7;

pub const S_IFDIR: u16 = 0o040000;
pub const S_IFREG: u16 = 0o100000;
pub const S_IFLNK: u16 = 0o120000;

/// Default chunk size for large build caches (`target/`): 256 KiB gives ~4x fewer chunks and
/// smaller manifests (~7 MiB for 27 GiB) while staying aligned with Linux NBD read-ahead.
pub const DEFAULT_CACHE_CHUNK_SIZE: usize = 256 * 1024;
/// Default chunk size for OCI container images and writable CoW `PGDATA` disks: 64 KiB.
pub const DEFAULT_IMAGE_CHUNK_SIZE: usize = 64 * 1024;

pub const IMAGE_ENTRY_EROFS: &str = "image.erofs";
pub const IMAGE_ENTRY_EXT4: &str = "image.ext4";
pub const IMAGE_ENTRY_MANIFEST: &str = "manifest.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum BlockImageKind {
    Erofs,
    Ext4,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlockImageManifest {
    pub version: u32,
    pub kind: BlockImageKind,
    pub total_bytes: u64,
    pub chunk_size: usize,
    pub baseline_mtime: i64,
    pub file_count: u64,
    pub dir_count: u64,
    /// Number of leading chunks containing EROFS superblock + inodes + directory blocks
    /// (prefetched eagerly on mount so `ls`/`stat`/Cargo `.fingerprint` scan hits RAM in ~15 ms).
    pub metadata_chunks: usize,
    /// Number of leading chunks (including metadata) covering Tier-0 hot files such as Cargo
    /// `.fingerprint/**` and cache metadata, streamed asynchronously in the background right
    /// after mount so incremental fingerprint scans hit RAM with zero network RTTs.
    #[serde(default)]
    pub hot_data_chunks: usize,
    /// Optional origin workspace path (for Cargo relocation checks).
    #[serde(default)]
    pub origin_root: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ErofsBuildReport {
    pub tree_id: ObjectId,
    pub image_oid: ObjectId,
    pub manifest: BlockImageManifest,
    pub chunk_count: usize,
    pub unique_chunks_written: usize,
}

#[derive(Clone, Debug)]
enum NodePayload {
    Dir { children: Vec<usize>, dir_blocks: Vec<Vec<u8>>, dir_size: u64, subdir_count: u32 },
    File { src_path: PathBuf, size: u64 },
    Symlink { target: Vec<u8> },
}

#[derive(Clone, Debug)]
struct FsNode {
    name: String,
    parent: usize,
    mode: u16,
    uid: u32,
    gid: u32,
    ino: u32,
    nid: u64,
    extended: bool,
    data_blkaddr: u32,
    payload: NodePayload,
}

impl FsNode {
    fn file_type(&self) -> u8 {
        match self.payload {
            Dir { .. } => EROFS_FT_DIR,
            File { .. } => EROFS_FT_REG_FILE,
            Symlink { .. } => EROFS_FT_SYMLINK,
        }
    }

    fn size(&self) -> u64 {
        match &self.payload {
            Dir { dir_size, .. } => *dir_size,
            File { size, .. } => *size,
            Symlink { target } => target.len() as u64,
        }
    }

    fn blocks_needed(&self) -> u32 {
        self.size().div_ceil(EROFS_BLOCK_SIZE as u64) as u32
    }
}

/// Compile `dir` into an uncompressed EROFS v1 image streamed into fixed-size content-addressed
/// BLAKE3 chunks in `pool`, wrapped in a standard Layr `Tree` (`image.erofs` + `manifest.json`).
pub fn build_erofs_tree_to_pool(
    dir: &Path,
    baseline_mtime: i64,
    default_uid: u16,
    default_gid: u16,
    chunk_size: usize,
    origin_root: Option<String>,
    pool: &ObjectPool,
) -> Result<ErofsBuildReport> {
    build_erofs_tree_to_pool_filtered(dir, baseline_mtime, default_uid, default_gid, chunk_size, origin_root, None, pool)
}

/// Same as [`build_erofs_tree_to_pool`], with an optional `skip_files_at_or_before_mtime` cutoff
/// (Unix seconds). When set, regular files whose mtime is at or before `(cutoff, 0)` are omitted
/// from the EROFS image so untouched overlayfs copy-ups (e.g. Cargo `hard_link()` of base
/// `build-script-build` binaries) are not re-stamped with the freeze timestamp.
#[allow(clippy::too_many_arguments)]
pub fn build_erofs_tree_to_pool_filtered(
    dir: &Path,
    baseline_mtime: i64,
    default_uid: u16,
    default_gid: u16,
    chunk_size: usize,
    origin_root: Option<String>,
    skip_files_at_or_before_mtime: Option<i64>,
    pool: &ObjectPool,
) -> Result<ErofsBuildReport> {
    build_mapped_tree(
        dir,
        baseline_mtime,
        default_uid,
        default_gid,
        chunk_size,
        origin_root,
        skip_files_at_or_before_mtime,
        &BTreeMap::new(),
        pool,
    )
}

fn validate_chunk_size(chunk_size: usize) -> Result<()> {
    let max = layr_objects::MAX_BLOB_FRAME_RAW_LEN as usize;
    if chunk_size == 0 || !chunk_size.is_multiple_of(EROFS_BLOCK_SIZE) || chunk_size > max {
        bail!("chunk_size must be a positive multiple of 4096 and <= {max}, got {chunk_size}");
    }
    Ok(())
}

/// A failed run has private, ephemeral mounts. Include their outputs in the same image
/// without mutating the workspace or dereferencing arbitrary user symlinks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_mapped_tree(
    dir: &Path,
    baseline_mtime: i64,
    default_uid: u16,
    default_gid: u16,
    chunk_size: usize,
    origin_root: Option<String>,
    skip_files_at_or_before_mtime: Option<i64>,
    managed: &BTreeMap<PathBuf, (PathBuf, i64)>,
    pool: &ObjectPool,
) -> Result<ErofsBuildReport> {
    if !dir.is_dir() {
        bail!("EROFS source directory does not exist: {}", dir.display());
    }
    validate_chunk_size(chunk_size)?;

    // 1. Walk source directory deterministically into an in-memory metadata tree (root = index 0).
    let (mut file_count, mut dir_count) = (0u64, 1u64);
    let mut nodes =
        vec![FsNode::new(String::new(), 0, S_IFDIR | 0o755, default_uid as u32, default_gid as u32, NodePayload::empty_dir())];
    nodes[0].ino = 1;

    walk_dir_recursive(
        dir,
        0,
        default_uid as u32,
        default_gid as u32,
        skip_files_at_or_before_mtime,
        managed,
        &mut nodes,
        &mut file_count,
        &mut dir_count,
    )?;

    // 2. Assign `ino` (1..=N) and `nid` (root = 0, compact = 1 slot, extended = 2 slots).
    let mut cur_nid: u64 = 0;
    for (idx, node) in nodes.iter_mut().enumerate() {
        node.ino = (idx + 1) as u32;
        node.extended = node.size() >= u32::MAX as u64 || node.uid > u16::MAX as u32 || node.gid > u16::MAX as u32;
        node.nid = cur_nid;
        cur_nid += if node.extended { 2 } else { 1 };
    }

    // 3. Build sorted 4 KiB directory blocks for every directory node.
    let node_nids: Vec<_> = nodes.iter().map(|n| n.nid).collect();
    let node_fts: Vec<_> = nodes.iter().map(|n| n.file_type()).collect();
    let node_names: Vec<_> = nodes.iter().map(|n| n.name.clone()).collect();

    for idx in 0..nodes.len() {
        let parent_idx = nodes[idx].parent;
        let Dir { ref children, .. } = nodes[idx].payload else {
            continue;
        };
        let mut entries: Vec<(&[u8], u64, u8)> = Vec::with_capacity(children.len() + 2);
        entries.push((b".", node_nids[idx], EROFS_FT_DIR));
        entries.push((b"..", node_nids[parent_idx], EROFS_FT_DIR));
        entries.extend(children.iter().map(|&c| (node_names[c].as_bytes(), node_nids[c], node_fts[c])));
        entries.sort_by(|a, b| a.0.cmp(b.0));

        let (dir_blocks, dir_size) = encode_erofs_dir_blocks(&entries)?;
        if let Dir { dir_blocks: ref mut db, dir_size: ref mut ds, .. } = nodes[idx].payload {
            *db = dir_blocks;
            *ds = dir_size;
        }
    }

    let inode_blocks = ((cur_nid as usize) * EROFS_INODE_SLOT_SIZE).div_ceil(EROFS_BLOCK_SIZE) as u32;
    let mut next_blk: u32 = 1 + inode_blocks;
    let alloc_blocks = |next: &mut u32, blks: u32| -> Result<u32> {
        let addr = *next;
        *next = next.checked_add(blks).context("EROFS image exceeds 16 TiB (u32 4 KiB block limit)")?;
        Ok(addr)
    };

    // Assign block addresses to directories first (keeps all metadata contiguous at front of image!)
    for node in &mut nodes {
        if matches!(node.payload, Dir { .. })
            && let blks = node.blocks_needed()
            && blks > 0
        {
            node.data_blkaddr = alloc_blocks(&mut next_blk, blks)?;
        }
    }
    let metadata_end_block = next_blk;
    let chunk_blocks = (chunk_size / EROFS_BLOCK_SIZE) as u32;
    let align_chunk = |next: &mut u32| -> Result<()> {
        let rem = *next % chunk_blocks;
        if rem != 0 {
            *next = next.checked_add(chunk_blocks - rem).context("EROFS image exceeds 16 TiB")?;
        }
        Ok(())
    };
    align_chunk(&mut next_blk)?;

    // Assign block addresses to symlinks & regular files ordered by (tier, big_file, idx),
    // aligning metadata, tier boundaries, and files >= chunk_size to chunk boundaries so
    // growing one file never shifts subsequent big-file chunks.
    let hotness_adapter = adapter_for_cache_dir(dir);
    let mut data_indices: Vec<_> = nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| !matches!(n.payload, Dir { .. }))
        .map(|(idx, n)| (file_hotness_tier(hotness_adapter.as_ref(), &nodes, idx), n.size() >= chunk_size as u64, idx))
        .collect();
    data_indices.sort_by_key(|&(tier, big, idx)| (tier, big, idx));

    let (mut hot_end_block, mut prev_tier) = (metadata_end_block, None::<u8>);
    for &(tier, big, idx) in &data_indices {
        let blks = nodes[idx].blocks_needed();
        if blks > 0 {
            if prev_tier.is_some_and(|t| t != tier) || big {
                align_chunk(&mut next_blk)?;
            }
            prev_tier = Some(tier);
            nodes[idx].data_blkaddr = alloc_blocks(&mut next_blk, blks)?;
            if tier <= 1 {
                hot_end_block = next_blk;
            }
        } else {
            nodes[idx].data_blkaddr = EROFS_NULL_ADDR;
        }
    }

    let total_blocks = next_blk;
    let total_bytes = (total_blocks as u64) * (EROFS_BLOCK_SIZE as u64);
    let metadata_chunks = (((metadata_end_block as u64) * (EROFS_BLOCK_SIZE as u64)) as usize).div_ceil(chunk_size);
    let hot_data_chunks =
        ((((hot_end_block as u64) * (EROFS_BLOCK_SIZE as u64)) as usize).div_ceil(chunk_size)).min(metadata_chunks + 1024);

    // 4. Stream blocks directly into `chunk_size` BLAKE3 chunks in parallel batches (~16 MiB peak RAM).
    let mut chunker = ParallelChunkWriter::new(pool, chunk_size);
    let mut sb_block = vec![0u8; EROFS_BLOCK_SIZE];
    encode_superblock(
        &mut sb_block[EROFS_SUPER_OFFSET..EROFS_SUPER_OFFSET + 128],
        nodes.len() as u64,
        baseline_mtime.max(0) as u64,
        total_blocks,
        1,
    );
    chunker.write_aligned(&sb_block)?;

    let mut inode_buf = Vec::with_capacity(EROFS_BLOCK_SIZE * 16);
    for node in &nodes {
        encode_inode(node, baseline_mtime.max(0) as u64, &mut inode_buf);
        if inode_buf.len() >= EROFS_BLOCK_SIZE * 16 {
            let full = (inode_buf.len() / EROFS_BLOCK_SIZE) * EROFS_BLOCK_SIZE;
            chunker.write_aligned(&inode_buf[..full])?;
            inode_buf.drain(..full);
        }
    }
    if !inode_buf.is_empty() {
        inode_buf.resize(inode_buf.len().next_multiple_of(EROFS_BLOCK_SIZE), 0);
        chunker.write_aligned(&inode_buf)?;
    }

    for node in &nodes {
        if let Dir { ref dir_blocks, .. } = node.payload {
            for blk in dir_blocks {
                chunker.write_aligned(blk)?;
            }
        }
    }

    let (mut copy_buf, mut emitted_blk) = (vec![0u8; chunk_size], metadata_end_block);
    for &(_tier, _big, idx) in &data_indices {
        let addr = nodes[idx].data_blkaddr;
        if addr != EROFS_NULL_ADDR && addr > emitted_blk {
            chunker.write_zero_blocks(addr - emitted_blk)?;
            emitted_blk = addr;
        }
        match &nodes[idx].payload {
            Symlink { target } if !target.is_empty() => {
                let mut padded = target.clone();
                padded.resize(padded.len().next_multiple_of(EROFS_BLOCK_SIZE), 0);
                chunker.write_aligned(&padded)?;
                emitted_blk += nodes[idx].blocks_needed();
            }
            File { src_path, size } if *size > 0 => {
                let mut f = fs::File::open(src_path).with_context(|| format!("open {} for EROFS stream", src_path.display()))?;
                let mut remaining = *size;
                while remaining > 0 {
                    let to_read = (remaining as usize).min(copy_buf.len());
                    read_exact_or_zero(&mut f, &mut copy_buf[..to_read])?;
                    remaining -= to_read as u64;
                    let padded_len = to_read.next_multiple_of(EROFS_BLOCK_SIZE);
                    copy_buf[to_read..padded_len].fill(0);
                    chunker.write_aligned(&copy_buf[..padded_len])?;
                }
                emitted_blk += nodes[idx].blocks_needed();
            }
            _ => {}
        }
    }
    if total_blocks > emitted_blk {
        chunker.write_zero_blocks(total_blocks - emitted_blk)?;
    }

    let (chunks, bytes_emitted) = chunker.finish()?;
    if bytes_emitted != total_bytes {
        bail!("EROFS internal size mismatch: planned {total_bytes} bytes, emitted {bytes_emitted} bytes");
    }
    let manifest = BlockImageManifest {
        version: 1,
        kind: BlockImageKind::Erofs,
        total_bytes,
        chunk_size,
        baseline_mtime,
        file_count,
        dir_count,
        metadata_chunks,
        hot_data_chunks,
        origin_root,
    };
    finalize_block_image_tree(pool, IMAGE_ENTRY_EROFS, chunks, manifest)
}

/// Chunk an existing raw block image file (e.g. a cleanly stopped `ext4` `PGDATA` disk image)
/// into fixed-size 64 KiB BLAKE3 CAS chunks in `pool`, wrapped in a standard Layr `Tree`.
pub fn build_raw_ext4_tree_to_pool(
    img_path: &Path,
    baseline_mtime: i64,
    chunk_size: usize,
    pool: &ObjectPool,
) -> Result<ErofsBuildReport> {
    if !img_path.is_file() {
        bail!("raw disk image does not exist: {}", img_path.display());
    }
    validate_chunk_size(chunk_size)?;
    let total_bytes = fs::metadata(img_path)?.len().div_ceil(EROFS_BLOCK_SIZE as u64) * (EROFS_BLOCK_SIZE as u64);

    let (mut f, mut chunker, mut buf, mut remaining) =
        (fs::File::open(img_path)?, ParallelChunkWriter::new(pool, chunk_size), vec![0u8; chunk_size], total_bytes);
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        read_exact_or_zero(&mut f, &mut buf[..to_read])?;
        chunker.write_aligned(&buf[..to_read])?;
        remaining -= to_read as u64;
    }

    let (chunks, bytes_emitted) = chunker.finish()?;
    let hot = 16.min(chunks.len());
    let manifest = BlockImageManifest {
        version: 1,
        kind: BlockImageKind::Ext4,
        total_bytes: bytes_emitted,
        chunk_size,
        baseline_mtime,
        file_count: 1,
        dir_count: 0,
        metadata_chunks: hot,
        hot_data_chunks: hot,
        origin_root: None,
    };
    finalize_block_image_tree(pool, IMAGE_ENTRY_EXT4, chunks, manifest)
}

fn finalize_block_image_tree(
    pool: &ObjectPool,
    image_entry_name: &str,
    chunks: Vec<ObjectId>,
    manifest: BlockImageManifest,
) -> Result<ErofsBuildReport> {
    let chunk_count = chunks.len();
    let image_oid = pool.put_chunked_manifest(manifest.total_bytes, chunks)?;
    let manifest_bytes = to_vec_pretty(&manifest)?;
    let manifest_oid = pool.put_blob(&manifest_bytes)?;
    let make_entry = |name: &str, size: u64, oid: ObjectId| TreeEntry {
        name: name.to_string(),
        mode: 0o644,
        size,
        mtime: manifest.baseline_mtime,
        object_id: Some(oid),
        ..Default::default()
    };
    let mut entries = BTreeMap::new();
    entries.insert(image_entry_name.to_string(), make_entry(image_entry_name, manifest.total_bytes, image_oid));
    entries.insert(IMAGE_ENTRY_MANIFEST.to_string(), make_entry(IMAGE_ENTRY_MANIFEST, manifest_bytes.len() as u64, manifest_oid));
    let tree_id = pool.put_blob(&Tree { entries }.encode()?)?;
    Ok(ErofsBuildReport { tree_id, image_oid, manifest, chunk_count, unique_chunks_written: chunk_count })
}

/// Classify a file node into a contiguous EROFS placement hotness tier (0 = hottest)
/// by delegating tool-specific rules to the cache directory's `CacheAdapter`.
fn file_hotness_tier(adapter: &dyn CacheAdapter, nodes: &[FsNode], idx: usize) -> u8 {
    let mut ancestors = vec![];
    let mut cur = nodes[idx].parent;
    while cur != 0 {
        ancestors.push(nodes[cur].name.as_str());
        cur = nodes[cur].parent;
    }
    cache_hotness_tier(adapter, &ancestors, nodes[idx].name.as_str())
}

fn is_mtime_at_or_before(meta: &fs::Metadata, cutoff_secs: i64) -> bool {
    #[cfg(unix)]
    {
        (meta.mtime(), meta.mtime_nsec()) <= (cutoff_secs, 0)
    }
    #[cfg(not(unix))]
    {
        meta.modified().map(layr_objects::fsutil::time_parts).is_ok_and(|(s, ns)| (s, ns) <= (cutoff_secs, 0))
    }
}

impl FsNode {
    fn new(name: String, parent: usize, mode: u16, uid: u32, gid: u32, payload: NodePayload) -> Self {
        Self { name, parent, mode, uid, gid, ino: 0, nid: 0, extended: false, data_blkaddr: EROFS_NULL_ADDR, payload }
    }
}

impl NodePayload {
    fn empty_dir() -> Self {
        Self::Dir { children: vec![], dir_blocks: vec![], dir_size: 0, subdir_count: 0 }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_dir_recursive(
    dir: &Path,
    parent_idx: usize,
    default_uid: u32,
    default_gid: u32,
    skip_files_at_or_before_mtime: Option<i64>,
    managed: &BTreeMap<PathBuf, (PathBuf, i64)>,
    nodes: &mut Vec<FsNode>,
    file_count: &mut u64,
    dir_count: &mut u64,
) -> Result<()> {
    let mut raw_entries: Vec<(String, PathBuf)> = fs::read_dir(dir)
        .with_context(|| format!("read_dir {}", dir.display()))?
        .map(|e| {
            let e = e?;
            Ok((e.file_name().to_string_lossy().into_owned(), e.path()))
        })
        .collect::<Result<_>>()?;
    raw_entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let mut child_indices = Vec::with_capacity(raw_entries.len());
    let mut subdir_count = 0u32;

    for (name, mut path) in raw_entries {
        let mut cutoff = skip_files_at_or_before_mtime;
        if let Some((target, since)) = managed.get(&path)
            && fs::read_link(&path).as_ref().ok() == Some(target)
        {
            if fs::canonicalize(target).as_ref().ok() != Some(target) {
                continue;
            }
            path.clone_from(target);
            cutoff = Some(*since);
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        #[cfg(unix)]
        let perm = (meta.permissions().mode() & 0o7777) as u16;
        #[cfg(not(unix))]
        let perm = if ft.is_dir() { 0o755 } else { 0o644 };

        let idx = nodes.len();
        if ft.is_symlink() {
            let target = fs::read_link(&path)
                .with_context(|| format!("read_link {}", path.display()))?
                .to_string_lossy()
                .into_owned()
                .into_bytes();
            nodes.push(FsNode::new(name, parent_idx, S_IFLNK | 0o777, default_uid, default_gid, Symlink { target }));
            *file_count += 1;
            child_indices.push(idx);
        } else if ft.is_dir() {
            subdir_count += 1;
            *dir_count += 1;
            nodes.push(FsNode::new(name, parent_idx, S_IFDIR | perm, default_uid, default_gid, NodePayload::empty_dir()));
            child_indices.push(idx);
            walk_dir_recursive(&path, idx, default_uid, default_gid, cutoff, managed, nodes, file_count, dir_count)?;
        } else if ft.is_file() {
            if skip_files_at_or_before_mtime.is_some_and(|c| is_mtime_at_or_before(&meta, c)) {
                continue;
            }
            *file_count += 1;
            nodes.push(FsNode::new(
                name,
                parent_idx,
                S_IFREG | perm,
                default_uid,
                default_gid,
                File { src_path: path, size: meta.len() },
            ));
            child_indices.push(idx);
        }
    }

    if let Dir { ref mut children, subdir_count: ref mut sc, .. } = nodes[parent_idx].payload {
        *children = child_indices;
        *sc = subdir_count;
    }
    Ok(())
}

fn encode_erofs_dir_blocks(entries: &[(&[u8], u64, u8)]) -> Result<(Vec<Vec<u8>>, u64)> {
    let mut blocks: Vec<Vec<u8>> = vec![];
    let mut cur_entries = vec![];
    let mut cur_names_len: usize = 0;

    let encode_block = |items: &[(&[u8], u64, u8)]| -> (Vec<u8>, usize) {
        let mut blk = vec![0u8; EROFS_BLOCK_SIZE];
        let mut name_off = items.len() * EROFS_DIRENT_SIZE;
        for (dirent, (name, nid, ftype)) in items.iter().enumerate() {
            let off = dirent * EROFS_DIRENT_SIZE;
            blk[off..off + 8].copy_from_slice(&nid.to_le_bytes());
            blk[off + 8..off + 10].copy_from_slice(&(name_off as u16).to_le_bytes());
            blk[off + 10] = *ftype;
            blk[name_off..name_off + name.len()].copy_from_slice(name);
            name_off += name.len();
        }
        (blk, name_off)
    };

    for &(name, nid, ftype) in entries {
        if EROFS_DIRENT_SIZE + name.len() > EROFS_BLOCK_SIZE {
            bail!("filename too long for EROFS block: {}", lossy(name));
        }
        let next_total = (cur_entries.len() + 1) * EROFS_DIRENT_SIZE + cur_names_len + name.len();
        if next_total > EROFS_BLOCK_SIZE && !cur_entries.is_empty() {
            blocks.push(encode_block(&cur_entries).0);
            cur_entries.clear();
            cur_names_len = 0;
        }
        cur_entries.push((name, nid, ftype));
        cur_names_len += name.len();
    }
    if cur_entries.is_empty() {
        return Ok((blocks, 0));
    }
    let (last_block, last_used) = encode_block(&cur_entries);
    let dir_size = (blocks.len() * EROFS_BLOCK_SIZE + last_used) as u64;
    blocks.push(last_block);
    Ok((blocks, dir_size))
}

fn encode_superblock(out: &mut [u8], inos: u64, build_time: u64, blocks: u32, meta_blkaddr: u32) {
    // Every field not written below is zero: checksum, feature_compat, sb_extslots, root_nid,
    // build_time_nsec, xattr_blkaddr and feature_incompat.
    out.fill(0);
    out[0..4].copy_from_slice(&EROFS_SUPER_MAGIC_V1.to_le_bytes());
    out[12] = EROFS_BLKSZ_BITS;
    out[16..24].copy_from_slice(&inos.to_le_bytes());
    out[24..32].copy_from_slice(&build_time.to_le_bytes());
    out[36..40].copy_from_slice(&blocks.to_le_bytes());
    out[40..44].copy_from_slice(&meta_blkaddr.to_le_bytes());
    let uuid = blake3::hash(&[inos.to_le_bytes(), build_time.to_le_bytes()].concat());
    out[48..64].copy_from_slice(&uuid.as_bytes()[..16]);
    let vol = b"layr-erofs";
    out[64..64 + vol.len()].copy_from_slice(vol);
}

fn encode_inode(node: &FsNode, baseline_mtime: u64, out: &mut Vec<u8>) {
    let nlink: u32 = match node.payload {
        Dir { subdir_count, .. } => 2 + subdir_count,
        _ => 1,
    };
    // Fields shared by both layouts; i_xattr_icount and the FLAT_PLAIN layout bits of i_format stay zero.
    let mut buf = [0u8; 64];
    buf[4..6].copy_from_slice(&node.mode.to_le_bytes());
    buf[16..20].copy_from_slice(&node.data_blkaddr.to_le_bytes());
    buf[20..24].copy_from_slice(&node.ino.to_le_bytes());
    if node.extended {
        buf[0..2].copy_from_slice(&1u16.to_le_bytes()); // i_format = extended version 1
        buf[8..16].copy_from_slice(&node.size().to_le_bytes());
        buf[24..28].copy_from_slice(&node.uid.to_le_bytes());
        buf[28..32].copy_from_slice(&node.gid.to_le_bytes());
        buf[32..40].copy_from_slice(&baseline_mtime.to_le_bytes());
        buf[44..48].copy_from_slice(&nlink.to_le_bytes());
        out.extend_from_slice(&buf);
    } else {
        buf[6..8].copy_from_slice(&(nlink.min(u16::MAX as u32) as u16).to_le_bytes());
        buf[8..12].copy_from_slice(&(node.size() as u32).to_le_bytes());
        buf[24..26].copy_from_slice(&(node.uid as u16).to_le_bytes());
        buf[26..28].copy_from_slice(&(node.gid as u16).to_le_bytes());
        out.extend_from_slice(&buf[..32]);
    }
}

fn read_exact_or_zero(f: &mut fs::File, mut dst: &mut [u8]) -> Result<()> {
    while !dst.is_empty() {
        let n = f.read(dst)?;
        if n == 0 {
            dst.fill(0);
            break;
        }
        dst = &mut dst[n..];
    }
    Ok(())
}

/// Streams aligned bytes into fixed `chunk_size` chunks, compressing & hashing them in parallel
/// batches of 64 chunks (~16 MiB RAM peak) via `rayon`.
struct ParallelChunkWriter<'a> {
    pool: &'a ObjectPool,
    chunk_size: usize,
    pending_buf: Vec<u8>,
    batch: Vec<Vec<u8>>,
    chunks: Vec<ObjectId>,
    total_emitted: u64,
}

impl<'a> ParallelChunkWriter<'a> {
    fn new(pool: &'a ObjectPool, chunk_size: usize) -> Self {
        Self {
            pool,
            chunk_size,
            pending_buf: Vec::with_capacity(chunk_size),
            batch: Vec::with_capacity(64),
            chunks: vec![],
            total_emitted: 0,
        }
    }

    fn write_zero_blocks(&mut self, blocks: u32) -> Result<()> {
        static ZERO: [u8; EROFS_BLOCK_SIZE] = [0u8; EROFS_BLOCK_SIZE];
        for _ in 0..blocks {
            self.write_aligned(&ZERO)?;
        }
        Ok(())
    }

    fn write_aligned(&mut self, mut data: &[u8]) -> Result<()> {
        self.total_emitted += data.len() as u64;
        while !data.is_empty() {
            let need = self.chunk_size - self.pending_buf.len();
            let take = need.min(data.len());
            self.pending_buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.pending_buf.len() == self.chunk_size {
                self.batch.push(mem::replace(&mut self.pending_buf, Vec::with_capacity(self.chunk_size)));
                if self.batch.len() >= 64 {
                    self.flush_batch()?;
                }
            }
        }
        Ok(())
    }

    fn flush_batch(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let pool = self.pool;
        let ids: Vec<Result<ObjectId>> = mem::take(&mut self.batch).into_par_iter().map(|c| pool.put_raw_chunk(&c)).collect();
        for res in ids {
            self.chunks.push(res?);
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(Vec<ObjectId>, u64)> {
        if !self.pending_buf.is_empty() {
            self.batch.push(mem::take(&mut self.pending_buf));
        }
        self.flush_batch()?;
        Ok((self.chunks, self.total_emitted))
    }
}

struct ErofsReader<'a> {
    img: &'a [u8],
    root_nid: u64,
    meta_blkaddr: u64,
}

impl<'a> ErofsReader<'a> {
    fn parse(img: &'a [u8], check_blksz: bool) -> Result<Self> {
        if img.len() < EROFS_BLOCK_SIZE * 2 {
            bail!("EROFS image too small: {} bytes", img.len());
        }
        let sb = &img[EROFS_SUPER_OFFSET..EROFS_SUPER_OFFSET + 128];
        let magic = u32::from_le_bytes(sb[0..4].try_into()?);
        if magic != EROFS_SUPER_MAGIC_V1 {
            bail!("invalid EROFS magic: {magic:#x}");
        }
        if check_blksz && (1usize << sb[12]) != EROFS_BLOCK_SIZE {
            bail!("unexpected EROFS block size {}", 1usize << sb[12]);
        }
        Ok(Self {
            img,
            root_nid: u16::from_le_bytes(sb[14..16].try_into()?) as u64,
            meta_blkaddr: u32::from_le_bytes(sb[40..44].try_into()?) as u64,
        })
    }

    fn read_inode(&self, nid: u64) -> Option<(u16, u64, u32)> {
        let off = (self.meta_blkaddr as usize)
            .checked_mul(EROFS_BLOCK_SIZE)?
            .checked_add((nid as usize).checked_mul(EROFS_INODE_SLOT_SIZE)?)?;
        if off.checked_add(20).is_none_or(|e| e > self.img.len()) {
            return None;
        }
        let fmt = u16::from_le_bytes(self.img[off..off + 2].try_into().ok()?);
        let mode = u16::from_le_bytes(self.img[off + 4..off + 6].try_into().ok()?);
        let sz = if (fmt & 1) == 0 {
            u32::from_le_bytes(self.img[off + 8..off + 12].try_into().ok()?) as u64
        } else {
            u64::from_le_bytes(self.img[off + 8..off + 16].try_into().ok()?)
        };
        Some((mode, sz, u32::from_le_bytes(self.img[off + 16..off + 20].try_into().ok()?)))
    }

    fn checked_slice(&self, blk: u32, size: u64) -> Result<&'a [u8]> {
        if size == 0 {
            return Ok(&[]);
        }
        if blk == EROFS_NULL_ADDR {
            bail!("EROFS extent has null block address for non-empty size {size}");
        }
        let off = (blk as usize).checked_mul(EROFS_BLOCK_SIZE).context("EROFS block offset overflow")?;
        let len = usize::try_from(size).map_err(|_| anyhow!("EROFS extent size overflow"))?;
        let end = off.checked_add(len).context("EROFS extent end overflow")?;
        if end > self.img.len() {
            bail!("EROFS extent {off}..{end} exceeds image size {}", self.img.len());
        }
        Ok(&self.img[off..end])
    }

    /// Inode `nid`, or an error naming it when it lies outside the image.
    fn inode(&self, nid: u64) -> Result<(u16, u64, u32)> {
        self.read_inode(nid).ok_or_else(|| anyhow!("inode {nid} out of bounds"))
    }

    /// Visit `(name, nid)` of every dirent until `f` returns `false`. `strict` rejects a malformed
    /// directory; otherwise a truncated or damaged one yields the entries that are still readable.
    fn for_each_dirent(&self, size: u64, blk: u32, strict: bool, mut f: impl FnMut(&[u8], u64) -> Result<bool>) -> Result<()> {
        if strict {
            self.checked_slice(blk, size)?;
        }
        if blk == EROFS_NULL_ADDR {
            return Ok(());
        }
        let mut boff = (blk as usize).checked_mul(EROFS_BLOCK_SIZE);
        let mut remaining = size;
        while remaining > 0 {
            let maxsize = remaining.min(EROFS_BLOCK_SIZE as u64) as usize;
            let range = boff.and_then(|start| Some(start..start.checked_add(maxsize)?));
            let Some(bslice) = range.clone().and_then(|r| self.img.get(r)).filter(|b| b.len() >= EROFS_DIRENT_SIZE) else {
                if strict {
                    bail!("truncated EROFS directory block at {range:?} (image size {})", self.img.len());
                }
                break;
            };
            // The first name offset doubles as the size of the dirent table.
            let table_len = u16::from_le_bytes([bslice[8], bslice[9]]) as usize;
            if strict && (table_len < EROFS_DIRENT_SIZE || table_len > maxsize || !table_len.is_multiple_of(EROFS_DIRENT_SIZE)) {
                bail!("malformed EROFS directory block nameoff0={table_len} (maxsize={maxsize})");
            }
            let count = table_len / EROFS_DIRENT_SIZE;
            for (i, dirent) in bslice.as_chunks::<EROFS_DIRENT_SIZE>().0.iter().take(count).enumerate() {
                let enid = u64::from_le_bytes(dirent[..8].try_into()?);
                let noff = u16::from_le_bytes([dirent[8], dirent[9]]) as usize;
                let next_noff = (i + 1) * EROFS_DIRENT_SIZE + 8;
                let nend = match bslice.get(next_noff..next_noff + 2) {
                    Some(b) if i + 1 < count => u16::from_le_bytes([b[0], b[1]]) as usize,
                    _ => maxsize,
                };
                if noff >= nend || nend > maxsize {
                    if strict {
                        bail!("malformed EROFS dirent name slice {noff}..{nend} (maxsize={maxsize})");
                    }
                    continue;
                }
                let raw_name = &bslice[noff..nend];
                let name = raw_name.split_once(|&c| c == 0).map_or(raw_name, |p| p.0);
                if !f(name, enid)? {
                    return Ok(());
                }
            }
            boff = boff.and_then(|start| start.checked_add(EROFS_BLOCK_SIZE));
            remaining -= maxsize as u64;
        }
        Ok(())
    }
}

fn validate_erofs_entry_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('/') || (cfg!(windows) && name.contains('\\')) || name.contains('\0') {
        bail!("unsafe EROFS entry name: '{name}'");
    }
    let mut comps = Path::new(name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => bail!("unsafe EROFS entry name: '{name}'"),
    }
}

/// Read one file from an EROFS v1 image, with strict checks and without a mount.
#[cfg(test)]
pub(crate) fn verify_erofs_bytes(img: &[u8], rel_path: &str) -> Result<Vec<u8>> {
    let r = ErofsReader::parse(img, true)?;
    let mut cur_nid = r.root_nid;
    for part in rel_path.split('/').filter(|p| !p.is_empty()) {
        let (mode, size, blk) = r.inode(cur_nid)?;
        if (mode & 0o170000) != S_IFDIR {
            bail!("not a directory while traversing '{part}'");
        }
        let mut found = None;
        r.for_each_dirent(size, blk, true, |name, enid| {
            if name == part.as_bytes() {
                found = Some(enid);
            }
            Ok(found.is_none())
        })?;
        cur_nid = found.ok_or_else(|| anyhow!("path component '{part}' not found in EROFS"))?;
    }
    let (_mode, size, blk) = r.inode(cur_nid)?;
    Ok(r.checked_slice(blk, size)?.to_vec())
}

/// Extract all files, directories, and symlinks from an EROFS v1 byte slice into `dst`.
/// Works on macOS and Linux with zero root privileges or kernel mount required.
pub(crate) fn validate_block_image_manifest(
    manifest: &BlockImageManifest,
    chunk_count: usize,
    max_extract_bytes: Option<u64>,
) -> Result<()> {
    if manifest.chunk_size == 0 || manifest.chunk_size > (64 << 20) {
        bail!("invalid block image chunk_size {}", manifest.chunk_size);
    }
    let cap = (chunk_count as u64).saturating_mul(manifest.chunk_size as u64);
    if manifest.total_bytes > cap {
        bail!("block image total_bytes {} exceeds chunk capacity {cap}", manifest.total_bytes);
    }
    if let Some(limit) = max_extract_bytes
        && manifest.total_bytes > limit
    {
        bail!("block image total_bytes {} exceeds extraction limit {limit}", manifest.total_bytes);
    }
    Ok(())
}

pub fn extract_erofs_bytes(img: &[u8], dst: &Path) -> Result<u64> {
    const MAX_DEPTH: usize = 64;
    let r = ErofsReader::parse(img, false)?;
    fn walk_extract(
        r: &ErofsReader<'_>,
        nid: u64,
        out_dir: &Path,
        depth: usize,
        visited: &mut std::collections::HashSet<u64>,
        extracted: &mut u64,
    ) -> Result<()> {
        if depth > MAX_DEPTH || !visited.insert(nid) {
            bail!("EROFS directory cycle or max depth exceeded at nid {nid}");
        }
        if out_dir.is_symlink() {
            bail!("refusing to extract EROFS through symlink directory {}", out_dir.display());
        }
        fs::create_dir_all(out_dir)?;
        let (mode, size, blk) = r.inode(nid)?;
        if (mode & 0o170000) != S_IFDIR {
            return Ok(());
        }
        r.for_each_dirent(size, blk, true, |trimmed, enid| {
            let name = lossy(trimmed);
            if name == "." || name == ".." || name.is_empty() {
                return Ok(true);
            }
            validate_erofs_entry_name(name.as_ref())?;
            let child_path = out_dir.join(name.as_ref());
            let (cmode, csize, cblk) = r.inode(enid)?;
            match cmode & 0o170000 {
                S_IFDIR => walk_extract(r, enid, &child_path, depth + 1, visited, extracted)?,
                S_IFLNK => {
                    let target = lossy(r.checked_slice(cblk, csize)?);
                    let _ = fs::remove_file(&child_path);
                    #[cfg(unix)]
                    {
                        symlink(target.as_ref(), &child_path)?;
                        *extracted += 1;
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = target;
                        bail!("EROFS symlink extraction is unsupported on this OS");
                    }
                }
                _ => {
                    let data = r.checked_slice(cblk, csize)?;
                    if child_path.is_symlink() {
                        fs::remove_file(&child_path)?;
                    }
                    fs::write(&child_path, data)?;
<<<<<<< ours
                    #[cfg(unix)]
                    let _ = fs::set_permissions(&child_path, fs::Permissions::from_mode((cmode & 0o7777) as u32));
                    #[cfg(not(unix))]
                    let _ = cmode;
||||||| base
                    let _ = fs::set_permissions(&child_path, fs::Permissions::from_mode((cmode & 0o7777) as u32));
=======
                    let _ = fs::set_permissions(&child_path, fs::Permissions::from_mode((cmode & 0o0777) as u32));
>>>>>>> theirs
                    *extracted += 1;
                }
            }
            Ok(true)
        })
    }

    let mut extracted = 0u64;
    let mut visited = std::collections::HashSet::new();
    walk_extract(&r, r.root_nid, dst, 0, &mut visited, &mut extracted)?;
    Ok(extracted)
}

/// Walk ONLY the leading EROFS metadata prefix (`metadata_chunks * chunk_size` bytes — superblock,
/// packed inode table, and directory blocks) and return `(rel_path, first_chunk, last_chunk)` for
/// every non-empty regular file without reading any file data blocks.
pub fn erofs_file_chunk_ranges(meta_bytes: &[u8], chunk_size: usize) -> Result<Vec<(String, u32, u32)>> {
    if chunk_size == 0 {
        bail!("EROFS chunk_size must be positive");
    }
    let r = ErofsReader::parse(meta_bytes, false)?;
    fn walk_meta(
        r: &ErofsReader<'_>,
        nid: u64,
        prefix: &str,
        chunk_size: u64,
        depth: usize,
        visited: &mut std::collections::HashSet<u64>,
        out: &mut Vec<(String, u32, u32)>,
    ) -> Result<()> {
        const MAX_DEPTH: usize = 64;
        if depth > MAX_DEPTH {
            bail!("erofs metadata exceeds max directory depth ({MAX_DEPTH})");
        }
        if !visited.insert(nid) {
            bail!("erofs metadata contains cyclic directory inode {nid}");
        }
        let Some((mode, size, blk)) = r.read_inode(nid) else {
            return Ok(());
        };
        if (mode & 0o170000) != S_IFDIR {
            return Ok(());
        }
        r.for_each_dirent(size, blk, false, |trimmed, enid| {
            let name = lossy(trimmed);
            if name == "." || name == ".." || name.is_empty() {
                return Ok(true);
            }
            let rel = if prefix.is_empty() { name.into_owned() } else { format!("{prefix}/{name}") };
            let Some((cmode, csize, cblk)) = r.read_inode(enid) else {
                return Ok(true);
            };
            match cmode & 0o170000 {
                S_IFDIR => walk_meta(r, enid, &rel, chunk_size, depth + 1, visited, out)?,
                S_IFREG if csize > 0 && cblk != EROFS_NULL_ADDR => {
                    let start_byte = (cblk as u64) * (EROFS_BLOCK_SIZE as u64);
                    let end_byte = start_byte.saturating_add(csize - 1);
                    out.push((rel, (start_byte / chunk_size) as u32, (end_byte / chunk_size) as u32));
                }
                _ => {}
            }
            Ok(true)
        })
    }

    let mut out = vec![];
    let mut visited = std::collections::HashSet::new();
    walk_meta(&r, r.root_nid, "", chunk_size as u64, 0, &mut visited, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod alignment_tests {
    use super::*;

    #[test]
    fn growing_small_file_does_not_shift_big_file_chunks() {
        let dir = std::env::temp_dir().join(format!("layr-erofs-align-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (src, pool) = (dir.join("src"), ObjectPool::open(dir.join("pool")).unwrap());
        fs::create_dir_all(&src).unwrap();
        let mut big = vec![0u8; DEFAULT_CACHE_CHUNK_SIZE * 2 + 12345];
        blake3::Hasher::new().update(b"big-rlib").finalize_xof().fill(&mut big);
        fs::write(src.join("a_small.txt"), vec![b'x'; 2000]).unwrap();
        fs::write(src.join("b_big.rlib"), &big).unwrap();
        let r1 = build_erofs_tree_to_pool(&src, 1_700_000_000, 1000, 1000, DEFAULT_CACHE_CHUNK_SIZE, None, &pool).unwrap();
        let m1 = pool.get_chunk_manifest(&r1.image_oid).unwrap();

        // Grow small file by 20 KiB and rebuild EROFS; all chunks of `b_big.rlib` must be identical!
        fs::write(src.join("a_small.txt"), vec![b'y'; 22_000]).unwrap();
        let r2 = build_erofs_tree_to_pool(&src, 1_700_000_000, 1000, 1000, DEFAULT_CACHE_CHUNK_SIZE, None, &pool).unwrap();
        let m2 = pool.get_chunk_manifest(&r2.image_oid).unwrap();
        let set1: std::collections::HashSet<ObjectId> = m1.chunks.iter().copied().collect();
        let shared = m2.chunks.iter().filter(|c| set1.contains(c)).count();
        assert!(shared >= 3, "expected all 3 chunks of big file reused, got {shared}/{}", m2.chunks.len());
        let out = dir.join("out");
        extract_erofs_bytes(&pool.get_blob(&r2.image_oid).unwrap(), &out).unwrap();
        assert_eq!(fs::read(out.join("b_big.rlib")).unwrap(), big);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_bounds_and_erofs_extract_strip_suid_and_reject_cycles() {
        let mk = |total_bytes, chunk_size| BlockImageManifest {
            version: 1,
            kind: BlockImageKind::Erofs,
            total_bytes,
            chunk_size,
            baseline_mtime: 0,
            file_count: 1,
            dir_count: 1,
            metadata_chunks: 1,
            hot_data_chunks: 0,
            origin_root: None,
        };
        assert!(validate_block_image_manifest(&mk(4096, 0), 1, None).is_err());
        assert!(validate_block_image_manifest(&mk(8192, 4096), 1, None).is_err());
        assert!(validate_block_image_manifest(&mk(8192, 4096), 2, Some(4096)).is_err());
        assert!(validate_block_image_manifest(&mk(4096, 4096), 1, Some(4096)).is_ok());

        // Build a minimal EROFS image, flip SUID/SGID bits on its file inode, and verify extraction strips them.
        let dir = std::env::temp_dir().join(format!("layr-erofs-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (src, pool) = (dir.join("src"), ObjectPool::open(dir.join("pool")).unwrap());
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("bin.sh"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("bin.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        let rep = build_erofs_tree_to_pool(&src, 1_700_000_000, 1000, 1000, DEFAULT_CACHE_CHUNK_SIZE, None, &pool).unwrap();
        let mut img = pool.get_blob(&rep.image_oid).unwrap();
        let (root_nid, meta_blkaddr, rblk, cnid) = {
            let r = ErofsReader::parse(&img, true).unwrap();
            let (_, rsz, rblk) = r.inode(r.root_nid).unwrap();
            let mut child_nid = None;
            r.for_each_dirent(rsz, rblk, true, |name, enid| {
                if name == b"bin.sh" {
                    child_nid = Some(enid);
                }
                Ok(true)
            })
            .unwrap();
            (r.root_nid, r.meta_blkaddr, rblk, child_nid.unwrap())
        };
        let off = (meta_blkaddr as usize) * EROFS_BLOCK_SIZE + (cnid as usize) * EROFS_INODE_SLOT_SIZE;
        let orig_mode = u16::from_le_bytes(img[off + 4..off + 6].try_into().unwrap());
        img[off + 4..off + 6].copy_from_slice(&(orig_mode | 0o6000).to_le_bytes());

        let out = dir.join("out");
        extract_erofs_bytes(&img, &out).unwrap();
        let mode = fs::metadata(out.join("bin.sh")).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o0755, "SUID/SGID bits must be stripped on extract, got {mode:#o}");

        // Point a directory entry back to root_nid to create a directory cycle -> must error cleanly.
        let mut cyc = img.clone();
        let dir_off = (rblk as usize) * EROFS_BLOCK_SIZE;
        let table_len = u16::from_le_bytes([cyc[dir_off + 8], cyc[dir_off + 9]]) as usize;
        for i in 0..(table_len / EROFS_DIRENT_SIZE) {
            let d = dir_off + i * EROFS_DIRENT_SIZE;
            if u64::from_le_bytes(cyc[d..d + 8].try_into().unwrap()) == cnid {
                cyc[d..d + 8].copy_from_slice(&root_nid.to_le_bytes());
            }
        }
        assert!(extract_erofs_bytes(&cyc, &dir.join("out-cyc")).is_err(), "cyclic directory must be rejected");
        let _ = fs::remove_dir_all(&dir);
    }
}
