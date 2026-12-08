//! Pure-Rust, zero-dependency Linux EROFS v1 image compiler and 64/256 KiB chunked CAS publisher.
//!
//! Compiles any directory tree (e.g. Cargo `target/`, OCI rootfs, dataset) into a spec-compliant
//! Linux EROFS v1 image (`fs/erofs/erofs_fs.h`, uncompressed `FLAT_PLAIN` 4 KiB-aligned layout)
//! streamed directly into fixed-size content-addressed BLAKE3 chunks inside `ObjectPool` without
//! buffering the full image in RAM.
//!
//! Every compact inode automatically inherits the superblock's `build_time = baseline_mtime`,
//! eliminating per-file `utimensat` relocation walks on mount!

use anyhow::{anyhow, bail, Context, Result};
use layr_objects::{EntryKind, ObjectId, ObjectPool, Tree, TreeEntry};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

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
    Dir {
        children: Vec<usize>,
        dir_blocks: Vec<Vec<u8>>,
        dir_size: u64,
        subdir_count: u32,
    },
    File {
        src_path: PathBuf,
        size: u64,
    },
    Symlink {
        target: Vec<u8>,
    },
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
            NodePayload::Dir { .. } => EROFS_FT_DIR,
            NodePayload::File { .. } => EROFS_FT_REG_FILE,
            NodePayload::Symlink { .. } => EROFS_FT_SYMLINK,
        }
    }

    fn size(&self) -> u64 {
        match &self.payload {
            NodePayload::Dir { dir_size, .. } => *dir_size,
            NodePayload::File { size, .. } => *size,
            NodePayload::Symlink { target } => target.len() as u64,
        }
    }

    fn blocks_needed(&self) -> u32 {
        let sz = self.size();
        if sz == 0 {
            0
        } else {
            sz.div_ceil(EROFS_BLOCK_SIZE as u64) as u32
        }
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
    build_erofs_tree_to_pool_filtered(
        dir,
        baseline_mtime,
        default_uid,
        default_gid,
        chunk_size,
        origin_root,
        None,
        pool,
    )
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
    if !dir.is_dir() {
        bail!("EROFS source directory does not exist: {}", dir.display());
    }
    if chunk_size == 0 || chunk_size % EROFS_BLOCK_SIZE != 0 {
        bail!("chunk_size must be a positive multiple of 4096, got {chunk_size}");
    }

    // 1. Walk source directory deterministically into an in-memory metadata tree (root = index 0).
    let mut nodes: Vec<FsNode> = Vec::new();
    let mut file_count = 0u64;
    let mut dir_count = 1u64;

    nodes.push(FsNode {
        name: String::new(),
        parent: 0,
        mode: S_IFDIR | 0o755,
        uid: default_uid as u32,
        gid: default_gid as u32,
        ino: 1,
        nid: 0,
        extended: false,
        data_blkaddr: EROFS_NULL_ADDR,
        payload: NodePayload::Dir {
            children: Vec::new(),
            dir_blocks: Vec::new(),
            dir_size: 0,
            subdir_count: 0,
        },
    });

    walk_dir_recursive(
        dir,
        0,
        default_uid as u32,
        default_gid as u32,
        skip_files_at_or_before_mtime,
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
    let node_nids: Vec<u64> = nodes.iter().map(|n| n.nid).collect();
    let node_fts: Vec<u8> = nodes.iter().map(|n| n.file_type()).collect();
    let node_names: Vec<String> = nodes.iter().map(|n| n.name.clone()).collect();

    for idx in 0..nodes.len() {
        let parent_idx = nodes[idx].parent;
        let children = match &nodes[idx].payload {
            NodePayload::Dir { children, .. } => children.clone(),
            _ => continue,
        };
        let mut entries: Vec<(&[u8], u64, u8)> = Vec::with_capacity(children.len() + 2);
        entries.push((b".", node_nids[idx], EROFS_FT_DIR));
        entries.push((b"..", node_nids[parent_idx], EROFS_FT_DIR));
        for &c in &children {
            entries.push((node_names[c].as_bytes(), node_nids[c], node_fts[c]));
        }
        entries.sort_by(|a, b| a.0.cmp(b.0));

        let (dir_blocks, dir_size) = encode_erofs_dir_blocks(&entries)?;
        if let NodePayload::Dir {
            dir_blocks: ref mut db,
            dir_size: ref mut ds,
            ..
        } = nodes[idx].payload
        {
            *db = dir_blocks;
            *ds = dir_size;
        }
    }

    // Re-check extended flag for any giant directory whose dir_size >= u32::MAX (theoretical)
    // and compute exact block layout:
    //   block 0:                         superblock (at offset 1024)
    //   blocks 1 .. 1 + inode_blocks:    packed inode table (meta_blkaddr = 1)
    //   blocks meta_end .. dir_end:      all directory blocks
    //   blocks dir_end .. total_blocks:  all file & symlink data blocks (4 KiB aligned)
    let inode_table_bytes = (cur_nid as usize) * EROFS_INODE_SLOT_SIZE;
    let inode_blocks = inode_table_bytes.div_ceil(EROFS_BLOCK_SIZE) as u32;
    let mut next_blk: u32 = 1 + inode_blocks;

    // Assign block addresses to directories first (keeps all metadata contiguous at front of image!)
    for node in &mut nodes {
        if matches!(node.payload, NodePayload::Dir { .. }) {
            let blks = node.blocks_needed();
            if blks > 0 {
                node.data_blkaddr = next_blk;
                next_blk = next_blk
                    .checked_add(blks)
                    .ok_or_else(|| anyhow!("EROFS image exceeds 16 TiB (u32 4 KiB block limit)"))?;
            }
        }
    }
    let metadata_end_block = next_blk;

    // Assign block addresses to symlinks & regular files ordered by hotness tier:
    //   Tier 0: Cargo `.fingerprint/**`, `.layr-cache-meta.json`, `CACHEDIR.TAG` (scanned every run)
    //   Tier 1: `*.rmeta`, `*.d`, `build/**/output`, `build/**/root-output` (rustc incremental reads)
    //   Tier 2: `*.rlib`, `*.a`, `*.so`, `*.dylib` (linker reads)
    //   Tier 3: everything else (test/app binaries, misc)
    let mut data_indices: Vec<(u8, usize)> = Vec::new();
    for (idx, node) in nodes.iter().enumerate() {
        if !matches!(node.payload, NodePayload::Dir { .. }) {
            let tier = file_hotness_tier(&nodes, idx);
            data_indices.push((tier, idx));
        }
    }
    data_indices.sort_by_key(|&(tier, idx)| (tier, idx));

    let mut hot_end_block = metadata_end_block;
    for &(tier, idx) in &data_indices {
        let blks = nodes[idx].blocks_needed();
        if blks > 0 {
            nodes[idx].data_blkaddr = next_blk;
            next_blk = next_blk
                .checked_add(blks)
                .ok_or_else(|| anyhow!("EROFS image exceeds 16 TiB (u32 4 KiB block limit)"))?;
            if tier <= 1 {
                hot_end_block = next_blk;
            }
        } else {
            nodes[idx].data_blkaddr = EROFS_NULL_ADDR;
        }
    }

    let total_blocks = next_blk;
    let total_bytes = (total_blocks as u64) * (EROFS_BLOCK_SIZE as u64);
    let metadata_bytes = (metadata_end_block as u64) * (EROFS_BLOCK_SIZE as u64);
    let metadata_chunks = (metadata_bytes as usize).div_ceil(chunk_size);
    let hot_bytes = (hot_end_block as u64) * (EROFS_BLOCK_SIZE as u64);
    let hot_data_chunks = (hot_bytes as usize)
        .div_ceil(chunk_size)
        .min(metadata_chunks + 1024); // cap background hot prefetch (Tier 0 + Tier 1) at +256 MiB (1024 x 256 KiB)

    // 4. Stream blocks directly into `chunk_size` BLAKE3 chunks in parallel batches (~16 MiB peak RAM).
    let mut chunker = ParallelChunkWriter::new(pool, chunk_size);

    // 4a. Block 0: superblock at offset 1024
    let mut sb_block = vec![0u8; EROFS_BLOCK_SIZE];
    encode_superblock(
        &mut sb_block[EROFS_SUPER_OFFSET..EROFS_SUPER_OFFSET + 128],
        nodes.len() as u64,
        baseline_mtime.max(0) as u64,
        total_blocks,
        1,
    );
    chunker.write_aligned(&sb_block)?;

    // 4b. Inode table (blocks 1 .. 1 + inode_blocks)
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
        let rem = inode_buf.len() % EROFS_BLOCK_SIZE;
        if rem != 0 {
            inode_buf.resize(inode_buf.len() + (EROFS_BLOCK_SIZE - rem), 0);
        }
        chunker.write_aligned(&inode_buf)?;
    }

    // 4c. Directory blocks (contiguous right after inode table)
    for node in &nodes {
        if let NodePayload::Dir { ref dir_blocks, .. } = node.payload {
            for blk in dir_blocks {
                debug_assert_eq!(blk.len(), EROFS_BLOCK_SIZE);
                chunker.write_aligned(blk)?;
            }
        }
    }

    // 4d. Symlink & regular file data blocks (4 KiB aligned, in exact `data_indices` hotness order!)
    let mut copy_buf = vec![0u8; chunk_size];
    for &(_tier, idx) in &data_indices {
        let node = &nodes[idx];
        match &node.payload {
            NodePayload::Dir { .. } => {}
            NodePayload::Symlink { target } => {
                if !target.is_empty() {
                    let mut padded = target.clone();
                    let rem = padded.len() % EROFS_BLOCK_SIZE;
                    if rem != 0 {
                        padded.resize(padded.len() + (EROFS_BLOCK_SIZE - rem), 0);
                    }
                    chunker.write_aligned(&padded)?;
                }
            }
            NodePayload::File { src_path, size } => {
                if *size == 0 {
                    continue;
                }
                let mut f = File::open(src_path)
                    .with_context(|| format!("open {} for EROFS stream", src_path.display()))?;
                let mut remaining = *size;
                while remaining > 0 {
                    let to_read = (remaining as usize).min(copy_buf.len());
                    read_exact_or_zero(&mut f, &mut copy_buf[..to_read])?;
                    remaining -= to_read as u64;
                    let rem = to_read % EROFS_BLOCK_SIZE;
                    if rem == 0 {
                        chunker.write_aligned(&copy_buf[..to_read])?;
                    } else {
                        let pad = EROFS_BLOCK_SIZE - rem;
                        copy_buf[to_read..to_read + pad].fill(0);
                        chunker.write_aligned(&copy_buf[..to_read + pad])?;
                    }
                }
            }
        }
    }

    let (chunks, bytes_emitted) = chunker.finish()?;
    if bytes_emitted != total_bytes {
        bail!(
            "EROFS internal size mismatch: planned {total_bytes} bytes, emitted {bytes_emitted} bytes"
        );
    }

    let chunk_count = chunks.len();
    let image_oid = pool.put_chunked_manifest(total_bytes, chunks)?;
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
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    let manifest_oid = pool.put_blob(&manifest_bytes)?;

    let mut entries = BTreeMap::new();
    entries.insert(
        IMAGE_ENTRY_EROFS.to_string(),
        TreeEntry {
            name: IMAGE_ENTRY_EROFS.to_string(),
            kind: EntryKind::File,
            mode: 0o644,
            size: total_bytes,
            mtime: baseline_mtime,
            git_oid: None,
            object_id: Some(image_oid),
            symlink_target: None,
        },
    );
    entries.insert(
        IMAGE_ENTRY_MANIFEST.to_string(),
        TreeEntry {
            name: IMAGE_ENTRY_MANIFEST.to_string(),
            kind: EntryKind::File,
            mode: 0o644,
            size: manifest_bytes.len() as u64,
            mtime: baseline_mtime,
            git_oid: None,
            object_id: Some(manifest_oid),
            symlink_target: None,
        },
    );
    let tree = Tree { entries };
    let tree_id = pool.put_blob(&tree.encode()?)?;

    Ok(ErofsBuildReport {
        tree_id,
        image_oid,
        manifest,
        chunk_count,
        unique_chunks_written: chunk_count,
    })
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
    if chunk_size == 0 || chunk_size % EROFS_BLOCK_SIZE != 0 {
        bail!("chunk_size must be a positive multiple of 4096, got {chunk_size}");
    }
    let meta = fs::metadata(img_path)?;
    let raw_len = meta.len();
    let total_bytes = raw_len.div_ceil(EROFS_BLOCK_SIZE as u64) * (EROFS_BLOCK_SIZE as u64);

    let mut f = File::open(img_path)?;
    let mut chunker = ParallelChunkWriter::new(pool, chunk_size);
    let mut buf = vec![0u8; chunk_size];
    let mut remaining = total_bytes;
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        read_exact_or_zero(&mut f, &mut buf[..to_read])?;
        chunker.write_aligned(&buf[..to_read])?;
        remaining -= to_read as u64;
    }

    let (chunks, bytes_emitted) = chunker.finish()?;
    let chunk_count = chunks.len();
    let image_oid = pool.put_chunked_manifest(bytes_emitted, chunks)?;
    let manifest = BlockImageManifest {
        version: 1,
        kind: BlockImageKind::Ext4,
        total_bytes: bytes_emitted,
        chunk_size,
        baseline_mtime,
        file_count: 1,
        dir_count: 0,
        metadata_chunks: 16.min(chunk_count),
        hot_data_chunks: 16.min(chunk_count),
        origin_root: None,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    let manifest_oid = pool.put_blob(&manifest_bytes)?;

    let mut entries = BTreeMap::new();
    entries.insert(
        IMAGE_ENTRY_EXT4.to_string(),
        TreeEntry {
            name: IMAGE_ENTRY_EXT4.to_string(),
            kind: EntryKind::File,
            mode: 0o644,
            size: bytes_emitted,
            mtime: baseline_mtime,
            git_oid: None,
            object_id: Some(image_oid),
            symlink_target: None,
        },
    );
    entries.insert(
        IMAGE_ENTRY_MANIFEST.to_string(),
        TreeEntry {
            name: IMAGE_ENTRY_MANIFEST.to_string(),
            kind: EntryKind::File,
            mode: 0o644,
            size: manifest_bytes.len() as u64,
            mtime: baseline_mtime,
            git_oid: None,
            object_id: Some(manifest_oid),
            symlink_target: None,
        },
    );
    let tree = Tree { entries };
    let tree_id = pool.put_blob(&tree.encode()?)?;

    Ok(ErofsBuildReport {
        tree_id,
        image_oid,
        manifest,
        chunk_count,
        unique_chunks_written: chunk_count,
    })
}

/// Classify a file node into a contiguous EROFS placement hotness tier (0 = hottest):
/// - Tier 0: Cargo `.fingerprint/**`, `.layr-cache-meta.json`, `CACHEDIR.TAG`, `.rustc_info.json`
/// - Tier 1: `*.rmeta`, `*.d`, `build/**/{output,root-output,invoked.timestamp}`
/// - Tier 2: `*.rlib`, `*.a`, `*.so`, `*.dylib`
/// - Tier 3: everything else (test/app binaries, large misc blobs)
fn file_hotness_tier(nodes: &[FsNode], idx: usize) -> u8 {
    let name = nodes[idx].name.as_str();
    if name == ".layr-cache-meta.json"
        || name == "CACHEDIR.TAG"
        || name == ".rustc_info.json"
        || name == ".cargo-lock"
    {
        return 0;
    }
    let mut cur = nodes[idx].parent;
    let mut in_fingerprint = false;
    let mut in_build = false;
    while cur != 0 {
        let dir_name = nodes[cur].name.as_str();
        if dir_name == ".fingerprint" {
            in_fingerprint = true;
            break;
        }
        if dir_name == "build" {
            in_build = true;
        }
        cur = nodes[cur].parent;
    }
    if in_fingerprint {
        return 0;
    }
    if name.ends_with(".rmeta")
        || name.ends_with(".d")
        || (in_build && (name == "output" || name == "root-output" || name == "invoked.timestamp"))
    {
        return 1;
    }
    if name.ends_with(".rlib")
        || name.ends_with(".a")
        || name.ends_with(".so")
        || name.ends_with(".dylib")
    {
        return 2;
    }
    3
}

fn is_mtime_at_or_before(meta: &fs::Metadata, cutoff_secs: i64) -> bool {
    #[cfg(unix)]
    {
        let secs = meta.mtime();
        let nsec = meta.mtime_nsec();
        secs < cutoff_secs || (secs == cutoff_secs && nsec == 0)
    }
    #[cfg(not(unix))]
    {
        match meta.modified() {
            Ok(modified) => match modified.duration_since(std::time::UNIX_EPOCH) {
                Ok(dur) => {
                    let secs = dur.as_secs() as i64;
                    secs < cutoff_secs || (secs == cutoff_secs && dur.subsec_nanos() == 0)
                }
                Err(_) => cutoff_secs >= 0,
            },
            Err(_) => false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_dir_recursive(
    dir: &Path,
    parent_idx: usize,
    default_uid: u32,
    default_gid: u32,
    skip_files_at_or_before_mtime: Option<i64>,
    nodes: &mut Vec<FsNode>,
    file_count: &mut u64,
    dir_count: &mut u64,
) -> Result<()> {
    let mut raw_entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        raw_entries.push((name, entry.path()));
    }
    raw_entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let mut child_indices = Vec::with_capacity(raw_entries.len());
    let mut subdir_count = 0u32;

    for (name, path) in raw_entries {
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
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
                .as_bytes()
                .to_vec();
            nodes.push(FsNode {
                name,
                parent: parent_idx,
                mode: S_IFLNK | 0o777,
                uid: default_uid,
                gid: default_gid,
                ino: 0,
                nid: 0,
                extended: false,
                data_blkaddr: EROFS_NULL_ADDR,
                payload: NodePayload::Symlink { target },
            });
            *file_count += 1;
            child_indices.push(idx);
        } else if ft.is_dir() {
            subdir_count += 1;
            *dir_count += 1;
            nodes.push(FsNode {
                name,
                parent: parent_idx,
                mode: S_IFDIR | (perm & 0o7777),
                uid: default_uid,
                gid: default_gid,
                ino: 0,
                nid: 0,
                extended: false,
                data_blkaddr: EROFS_NULL_ADDR,
                payload: NodePayload::Dir {
                    children: Vec::new(),
                    dir_blocks: Vec::new(),
                    dir_size: 0,
                    subdir_count: 0,
                },
            });
            child_indices.push(idx);
            walk_dir_recursive(
                &path,
                idx,
                default_uid,
                default_gid,
                skip_files_at_or_before_mtime,
                nodes,
                file_count,
                dir_count,
            )?;
        } else if ft.is_file() {
            if let Some(cutoff) = skip_files_at_or_before_mtime {
                if is_mtime_at_or_before(&meta, cutoff) {
                    continue;
                }
            }
            *file_count += 1;
            nodes.push(FsNode {
                name,
                parent: parent_idx,
                mode: S_IFREG | (perm & 0o7777),
                uid: default_uid,
                gid: default_gid,
                ino: 0,
                nid: 0,
                extended: false,
                data_blkaddr: EROFS_NULL_ADDR,
                payload: NodePayload::File {
                    src_path: path,
                    size: meta.len(),
                },
            });
            child_indices.push(idx);
        }
    }

    if let NodePayload::Dir {
        ref mut children,
        subdir_count: ref mut sc,
        ..
    } = nodes[parent_idx].payload
    {
        *children = child_indices;
        *sc = subdir_count;
    }
    Ok(())
}

fn encode_erofs_dir_blocks(entries: &[(&[u8], u64, u8)]) -> Result<(Vec<Vec<u8>>, u64)> {
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    let mut cur_entries: Vec<(&[u8], u64, u8)> = Vec::new();
    let mut cur_names_len: usize = 0;

    let flush_block = |items: &[(&[u8], u64, u8)]| -> (Vec<u8>, usize) {
        let mut blk = vec![0u8; EROFS_BLOCK_SIZE];
        let header_bytes = items.len() * EROFS_DIRENT_SIZE;
        let mut name_off = header_bytes;
        for (i, (name, nid, ftype)) in items.iter().enumerate() {
            let off = i * EROFS_DIRENT_SIZE;
            blk[off..off + 8].copy_from_slice(&nid.to_le_bytes());
            blk[off + 8..off + 10].copy_from_slice(&(name_off as u16).to_le_bytes());
            blk[off + 10] = *ftype;
            blk[off + 11] = 0;
            blk[name_off..name_off + name.len()].copy_from_slice(name);
            name_off += name.len();
        }
        (blk, name_off)
    };

    let mut last_used = 0usize;
    for &(name, nid, ftype) in entries {
        if EROFS_DIRENT_SIZE + name.len() > EROFS_BLOCK_SIZE {
            bail!("filename too long for EROFS block: {}", String::from_utf8_lossy(name));
        }
        let next_total = (cur_entries.len() + 1) * EROFS_DIRENT_SIZE + cur_names_len + name.len();
        if next_total > EROFS_BLOCK_SIZE && !cur_entries.is_empty() {
            let (blk, _) = flush_block(&cur_entries);
            blocks.push(blk);
            cur_entries.clear();
            cur_names_len = 0;
        }
        cur_entries.push((name, nid, ftype));
        cur_names_len += name.len();
    }
    if !cur_entries.is_empty() {
        let (blk, used) = flush_block(&cur_entries);
        last_used = used;
        blocks.push(blk);
    }

    let dir_size = if blocks.is_empty() {
        0
    } else {
        ((blocks.len() - 1) as u64) * (EROFS_BLOCK_SIZE as u64) + (last_used as u64)
    };
    Ok((blocks, dir_size))
}

fn encode_superblock(
    out: &mut [u8],
    inos: u64,
    build_time: u64,
    blocks: u32,
    meta_blkaddr: u32,
) {
    out.fill(0);
    out[0..4].copy_from_slice(&EROFS_SUPER_MAGIC_V1.to_le_bytes());
    // checksum = 0, feature_compat = 0
    out[12] = EROFS_BLKSZ_BITS;
    out[13] = 0; // sb_extslots
    out[14..16].copy_from_slice(&0u16.to_le_bytes()); // root_nid = 0
    out[16..24].copy_from_slice(&inos.to_le_bytes());
    out[24..32].copy_from_slice(&build_time.to_le_bytes());
    out[32..36].copy_from_slice(&0u32.to_le_bytes()); // build_time_nsec
    out[36..40].copy_from_slice(&blocks.to_le_bytes());
    out[40..44].copy_from_slice(&meta_blkaddr.to_le_bytes());
    out[44..48].copy_from_slice(&0u32.to_le_bytes()); // xattr_blkaddr
    let uuid = blake3::hash(&[inos.to_le_bytes(), build_time.to_le_bytes()].concat());
    out[48..64].copy_from_slice(&uuid.as_bytes()[..16]);
    let vol = b"layr-erofs";
    out[64..64 + vol.len()].copy_from_slice(vol);
    // feature_incompat = 0
}

fn encode_inode(node: &FsNode, baseline_mtime: u64, out: &mut Vec<u8>) {
    let nlink: u32 = match node.payload {
        NodePayload::Dir { subdir_count, .. } => 2 + subdir_count,
        _ => 1,
    };
    if !node.extended {
        let mut buf = [0u8; 32];
        // i_format = 0 (compact version 0, FLAT_PLAIN layout 0)
        buf[0..2].copy_from_slice(&0u16.to_le_bytes());
        buf[2..4].copy_from_slice(&0u16.to_le_bytes()); // i_xattr_icount
        buf[4..6].copy_from_slice(&node.mode.to_le_bytes());
        buf[6..8].copy_from_slice(&(nlink.min(u16::MAX as u32) as u16).to_le_bytes());
        buf[8..12].copy_from_slice(&(node.size() as u32).to_le_bytes());
        buf[12..16].copy_from_slice(&0u32.to_le_bytes());
        buf[16..20].copy_from_slice(&node.data_blkaddr.to_le_bytes());
        buf[20..24].copy_from_slice(&node.ino.to_le_bytes());
        buf[24..26].copy_from_slice(&(node.uid as u16).to_le_bytes());
        buf[26..28].copy_from_slice(&(node.gid as u16).to_le_bytes());
        buf[28..32].copy_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&buf);
    } else {
        let mut buf = [0u8; 64];
        // i_format = 1 (extended version 1, FLAT_PLAIN layout 0)
        buf[0..2].copy_from_slice(&1u16.to_le_bytes());
        buf[2..4].copy_from_slice(&0u16.to_le_bytes());
        buf[4..6].copy_from_slice(&node.mode.to_le_bytes());
        buf[6..8].copy_from_slice(&0u16.to_le_bytes());
        buf[8..16].copy_from_slice(&node.size().to_le_bytes());
        buf[16..20].copy_from_slice(&node.data_blkaddr.to_le_bytes());
        buf[20..24].copy_from_slice(&node.ino.to_le_bytes());
        buf[24..28].copy_from_slice(&node.uid.to_le_bytes());
        buf[28..32].copy_from_slice(&node.gid.to_le_bytes());
        buf[32..40].copy_from_slice(&baseline_mtime.to_le_bytes());
        buf[40..44].copy_from_slice(&0u32.to_le_bytes());
        buf[44..48].copy_from_slice(&nlink.to_le_bytes());
        out.extend_from_slice(&buf);
    }
}

fn read_exact_or_zero(f: &mut File, mut dst: &mut [u8]) -> Result<()> {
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
            chunks: Vec::new(),
            total_emitted: 0,
        }
    }

    fn write_aligned(&mut self, mut data: &[u8]) -> Result<()> {
        self.total_emitted += data.len() as u64;
        while !data.is_empty() {
            let need = self.chunk_size - self.pending_buf.len();
            let take = need.min(data.len());
            self.pending_buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.pending_buf.len() == self.chunk_size {
                let full = std::mem::replace(
                    &mut self.pending_buf,
                    Vec::with_capacity(self.chunk_size),
                );
                self.batch.push(full);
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
        let batch = std::mem::take(&mut self.batch);
        let pool = self.pool;
        let ids: Vec<Result<ObjectId>> = batch
            .into_par_iter()
            .map(|chunk| pool.put_raw_chunk(&chunk))
            .collect();
        for res in ids {
            self.chunks.push(res?);
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(Vec<ObjectId>, u64)> {
        if !self.pending_buf.is_empty() {
            let tail = std::mem::take(&mut self.pending_buf);
            self.batch.push(tail);
        }
        self.flush_batch()?;
        Ok((self.chunks, self.total_emitted))
    }
}

/// Pure-Rust EROFS v1 verifier & reader for unit tests and diagnostics: reads files and listings
/// directly from any byte slice / block reader without needing root or `mount(2)`.
pub fn verify_erofs_bytes(img: &[u8], rel_path: &str) -> Result<Vec<u8>> {
    if img.len() < EROFS_BLOCK_SIZE * 2 {
        bail!("EROFS image too small: {} bytes", img.len());
    }
    let sb = &img[EROFS_SUPER_OFFSET..EROFS_SUPER_OFFSET + 128];
    let magic = u32::from_le_bytes(sb[0..4].try_into()?);
    if magic != EROFS_SUPER_MAGIC_V1 {
        bail!("invalid EROFS magic: {magic:#x}");
    }
    let blksz = 1usize << sb[12];
    if blksz != EROFS_BLOCK_SIZE {
        bail!("unexpected EROFS block size {blksz}");
    }
    let root_nid = u16::from_le_bytes(sb[14..16].try_into()?) as u64;
    let meta_blkaddr = u32::from_le_bytes(sb[40..44].try_into()?) as u64;

    let read_inode = |nid: u64| -> Result<(u16, u64, u32)> {
        let off = (meta_blkaddr as usize) * EROFS_BLOCK_SIZE + (nid as usize) * EROFS_INODE_SLOT_SIZE;
        let fmt = u16::from_le_bytes(img[off..off + 2].try_into()?);
        let mode = u16::from_le_bytes(img[off + 4..off + 6].try_into()?);
        if (fmt & 1) == 0 {
            let sz = u32::from_le_bytes(img[off + 8..off + 12].try_into()?) as u64;
            let blk = u32::from_le_bytes(img[off + 16..off + 20].try_into()?);
            Ok((mode, sz, blk))
        } else {
            let sz = u64::from_le_bytes(img[off + 8..off + 16].try_into()?);
            let blk = u32::from_le_bytes(img[off + 16..off + 20].try_into()?);
            Ok((mode, sz, blk))
        }
    };

    let mut cur_nid = root_nid;
    for part in rel_path.split('/').filter(|p| !p.is_empty()) {
        let (mode, size, blk) = read_inode(cur_nid)?;
        if (mode & 0o170000) != S_IFDIR {
            bail!("not a directory while traversing '{part}'");
        }
        let nblks = size.div_ceil(EROFS_BLOCK_SIZE as u64) as usize;
        let mut found = None;
        for b in 0..nblks {
            let boff = ((blk as usize) + b) * EROFS_BLOCK_SIZE;
            let maxsize = if b + 1 == nblks {
                let rem = (size as usize) % EROFS_BLOCK_SIZE;
                if rem == 0 { EROFS_BLOCK_SIZE } else { rem }
            } else {
                EROFS_BLOCK_SIZE
            };
            let bslice = &img[boff..boff + maxsize];
            let nameoff0 = u16::from_le_bytes(bslice[8..10].try_into()?) as usize;
            let count = nameoff0 / EROFS_DIRENT_SIZE;
            for i in 0..count {
                let eoff = i * EROFS_DIRENT_SIZE;
                let enid = u64::from_le_bytes(bslice[eoff..eoff + 8].try_into()?);
                let noff = u16::from_le_bytes(bslice[eoff + 8..eoff + 10].try_into()?) as usize;
                let nend = if i + 1 < count {
                    u16::from_le_bytes(
                        bslice[(i + 1) * EROFS_DIRENT_SIZE + 8..(i + 1) * EROFS_DIRENT_SIZE + 10]
                            .try_into()?,
                    ) as usize
                } else {
                    maxsize
                };
                let raw_name = &bslice[noff..nend];
                let trimmed = raw_name
                    .iter()
                    .position(|&c| c == 0)
                    .map(|p| &raw_name[..p])
                    .unwrap_or(raw_name);
                if trimmed == part.as_bytes() {
                    found = Some(enid);
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        cur_nid = found.ok_or_else(|| anyhow!("path component '{part}' not found in EROFS"))?;
    }

    let (_mode, size, blk) = read_inode(cur_nid)?;
    if size == 0 {
        return Ok(Vec::new());
    }
    let off = (blk as usize) * EROFS_BLOCK_SIZE;
    Ok(img[off..off + (size as usize)].to_vec())
}

/// Extract all files, directories, and symlinks from an EROFS v1 byte slice into `dst`.
/// Works on macOS and Linux with zero root privileges or kernel mount required.
pub fn extract_erofs_bytes(img: &[u8], dst: &Path) -> Result<u64> {
    if img.len() < EROFS_BLOCK_SIZE * 2 {
        bail!("EROFS image too small: {} bytes", img.len());
    }
    let sb = &img[EROFS_SUPER_OFFSET..EROFS_SUPER_OFFSET + 128];
    let magic = u32::from_le_bytes(sb[0..4].try_into()?);
    if magic != EROFS_SUPER_MAGIC_V1 {
        bail!("invalid EROFS magic: {magic:#x}");
    }
    let root_nid = u16::from_le_bytes(sb[14..16].try_into()?) as u64;
    let meta_blkaddr = u32::from_le_bytes(sb[40..44].try_into()?) as u64;

    fn read_inode_at(img: &[u8], meta_blkaddr: u64, nid: u64) -> Result<(u16, u64, u32)> {
        let off = (meta_blkaddr as usize) * EROFS_BLOCK_SIZE + (nid as usize) * EROFS_INODE_SLOT_SIZE;
        let fmt = u16::from_le_bytes(img[off..off + 2].try_into()?);
        let mode = u16::from_le_bytes(img[off + 4..off + 6].try_into()?);
        if (fmt & 1) == 0 {
            let sz = u32::from_le_bytes(img[off + 8..off + 12].try_into()?) as u64;
            let blk = u32::from_le_bytes(img[off + 16..off + 20].try_into()?);
            Ok((mode, sz, blk))
        } else {
            let sz = u64::from_le_bytes(img[off + 8..off + 16].try_into()?);
            let blk = u32::from_le_bytes(img[off + 16..off + 20].try_into()?);
            Ok((mode, sz, blk))
        }
    }

    fn walk_extract(
        img: &[u8],
        meta_blkaddr: u64,
        nid: u64,
        out_dir: &Path,
        extracted: &mut u64,
    ) -> Result<()> {
        fs::create_dir_all(out_dir)?;
        let (mode, size, blk) = read_inode_at(img, meta_blkaddr, nid)?;
        if (mode & 0o170000) != S_IFDIR {
            return Ok(());
        }
        let nblks = size.div_ceil(EROFS_BLOCK_SIZE as u64) as usize;
        for b in 0..nblks {
            let boff = ((blk as usize) + b) * EROFS_BLOCK_SIZE;
            let maxsize = if b + 1 == nblks {
                let rem = (size as usize) % EROFS_BLOCK_SIZE;
                if rem == 0 { EROFS_BLOCK_SIZE } else { rem }
            } else {
                EROFS_BLOCK_SIZE
            };
            let bslice = &img[boff..boff + maxsize];
            let nameoff0 = u16::from_le_bytes(bslice[8..10].try_into()?) as usize;
            let count = nameoff0 / EROFS_DIRENT_SIZE;
            for i in 0..count {
                let eoff = i * EROFS_DIRENT_SIZE;
                let enid = u64::from_le_bytes(bslice[eoff..eoff + 8].try_into()?);
                let noff = u16::from_le_bytes(bslice[eoff + 8..eoff + 10].try_into()?) as usize;
                let nend = if i + 1 < count {
                    u16::from_le_bytes(
                        bslice[(i + 1) * EROFS_DIRENT_SIZE + 8..(i + 1) * EROFS_DIRENT_SIZE + 10]
                            .try_into()?,
                    ) as usize
                } else {
                    maxsize
                };
                let raw_name = &bslice[noff..nend];
                let trimmed = raw_name
                    .iter()
                    .position(|&c| c == 0)
                    .map(|p| &raw_name[..p])
                    .unwrap_or(raw_name);
                let name = String::from_utf8_lossy(trimmed);
                if name == "." || name == ".." || name.is_empty() {
                    continue;
                }
                let child_path = out_dir.join(name.as_ref());
                let (cmode, csize, cblk) = read_inode_at(img, meta_blkaddr, enid)?;
                match cmode & 0o170000 {
                    S_IFDIR => {
                        walk_extract(img, meta_blkaddr, enid, &child_path, extracted)?;
                    }
                    S_IFLNK => {
                        let off = (cblk as usize) * EROFS_BLOCK_SIZE;
                        let target = String::from_utf8_lossy(&img[off..off + (csize as usize)]);
                        let _ = fs::remove_file(&child_path);
                        #[cfg(unix)]
                        std::os::unix::fs::symlink(target.as_ref(), &child_path)?;
                        *extracted += 1;
                    }
                    _ => {
                        let data: &[u8] = if csize == 0 {
                            &[]
                        } else {
                            let off = (cblk as usize) * EROFS_BLOCK_SIZE;
                            &img[off..off + (csize as usize)]
                        };
                        fs::write(&child_path, data)?;
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let _ = fs::set_permissions(
                                &child_path,
                                fs::Permissions::from_mode((cmode & 0o7777) as u32),
                            );
                        }
                        *extracted += 1;
                    }
                }
            }
        }
        Ok(())
    }

    let mut extracted = 0u64;
    walk_extract(img, meta_blkaddr, root_nid, dst, &mut extracted)?;
    Ok(extracted)
}

/// Walk ONLY the leading EROFS metadata prefix (`metadata_chunks * chunk_size` bytes — superblock,
/// packed inode table, and directory blocks) and return `(rel_path, first_chunk, last_chunk)` for
/// every non-empty regular file without reading any file data blocks.
pub fn erofs_file_chunk_ranges(
    meta_bytes: &[u8],
    chunk_size: usize,
) -> Result<Vec<(String, u32, u32)>> {
    if chunk_size == 0 || meta_bytes.len() < EROFS_BLOCK_SIZE * 2 {
        bail!("EROFS metadata buffer too small: {} bytes", meta_bytes.len());
    }
    let sb = &meta_bytes[EROFS_SUPER_OFFSET..EROFS_SUPER_OFFSET + 128];
    let magic = u32::from_le_bytes(sb[0..4].try_into()?);
    if magic != EROFS_SUPER_MAGIC_V1 {
        bail!("invalid EROFS magic: {magic:#x}");
    }
    let root_nid = u16::from_le_bytes(sb[14..16].try_into()?) as u64;
    let meta_blkaddr = u32::from_le_bytes(sb[40..44].try_into()?) as u64;

    fn read_inode_checked(img: &[u8], meta_blkaddr: u64, nid: u64) -> Option<(u16, u64, u32)> {
        let off = (meta_blkaddr as usize)
            .checked_mul(EROFS_BLOCK_SIZE)?
            .checked_add((nid as usize).checked_mul(EROFS_INODE_SLOT_SIZE)?)?;
        if off + 20 > img.len() {
            return None;
        }
        let fmt = u16::from_le_bytes(img[off..off + 2].try_into().ok()?);
        let mode = u16::from_le_bytes(img[off + 4..off + 6].try_into().ok()?);
        if (fmt & 1) == 0 {
            let sz = u32::from_le_bytes(img[off + 8..off + 12].try_into().ok()?) as u64;
            let blk = u32::from_le_bytes(img[off + 16..off + 20].try_into().ok()?);
            Some((mode, sz, blk))
        } else {
            let sz = u64::from_le_bytes(img[off + 8..off + 16].try_into().ok()?);
            let blk = u32::from_le_bytes(img[off + 16..off + 20].try_into().ok()?);
            Some((mode, sz, blk))
        }
    }

    fn walk_meta(
        img: &[u8],
        meta_blkaddr: u64,
        nid: u64,
        prefix: &str,
        chunk_size: u64,
        out: &mut Vec<(String, u32, u32)>,
    ) {
        let Some((mode, size, blk)) = read_inode_checked(img, meta_blkaddr, nid) else {
            return;
        };
        if (mode & 0o170000) != S_IFDIR || size == 0 || blk == EROFS_NULL_ADDR {
            return;
        }
        let nblks = size.div_ceil(EROFS_BLOCK_SIZE as u64) as usize;
        for b in 0..nblks {
            let Some(boff) = (blk as usize).checked_add(b).and_then(|x| x.checked_mul(EROFS_BLOCK_SIZE)) else {
                continue;
            };
            let maxsize = if b + 1 == nblks {
                let rem = (size as usize) % EROFS_BLOCK_SIZE;
                if rem == 0 { EROFS_BLOCK_SIZE } else { rem }
            } else {
                EROFS_BLOCK_SIZE
            };
            if boff + maxsize > img.len() || maxsize < EROFS_DIRENT_SIZE {
                continue;
            }
            let bslice = &img[boff..boff + maxsize];
            let nameoff0 = u16::from_le_bytes([bslice[8], bslice[9]]) as usize;
            let count = nameoff0 / EROFS_DIRENT_SIZE;
            for i in 0..count {
                let eoff = i * EROFS_DIRENT_SIZE;
                if eoff + EROFS_DIRENT_SIZE > maxsize {
                    break;
                }
                let enid = u64::from_le_bytes(bslice[eoff..eoff + 8].try_into().unwrap());
                let noff = u16::from_le_bytes([bslice[eoff + 8], bslice[eoff + 9]]) as usize;
                let nend = if i + 1 < count {
                    let next_off = (i + 1) * EROFS_DIRENT_SIZE;
                    if next_off + 10 > maxsize {
                        maxsize
                    } else {
                        u16::from_le_bytes([bslice[next_off + 8], bslice[next_off + 9]]) as usize
                    }
                } else {
                    maxsize
                };
                if noff >= nend || nend > maxsize {
                    continue;
                }
                let raw_name = &bslice[noff..nend];
                let trimmed = raw_name
                    .iter()
                    .position(|&c| c == 0)
                    .map(|p| &raw_name[..p])
                    .unwrap_or(raw_name);
                let name = String::from_utf8_lossy(trimmed);
                if name == "." || name == ".." || name.is_empty() {
                    continue;
                }
                let rel = if prefix.is_empty() {
                    name.into_owned()
                } else {
                    format!("{prefix}/{name}")
                };
                let Some((cmode, csize, cblk)) = read_inode_checked(img, meta_blkaddr, enid) else {
                    continue;
                };
                match cmode & 0o170000 {
                    S_IFDIR => {
                        walk_meta(img, meta_blkaddr, enid, &rel, chunk_size, out);
                    }
                    S_IFREG if csize > 0 && cblk != EROFS_NULL_ADDR => {
                        let start_byte = (cblk as u64) * (EROFS_BLOCK_SIZE as u64);
                        let end_byte = start_byte.saturating_add(csize - 1);
                        let first = (start_byte / chunk_size) as u32;
                        let last = (end_byte / chunk_size) as u32;
                        out.push((rel, first, last));
                    }
                    _ => {}
                }
            }
        }
    }

    let mut out = Vec::new();
    walk_meta(meta_bytes, meta_blkaddr, root_nid, "", chunk_size as u64, &mut out);
    Ok(out)
}
