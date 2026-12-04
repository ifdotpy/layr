//! Process-wide `Arc`-shared immutable `TreeCache` (ADR-0005).
//!
//! Decodes canonical Git trees (`GitOid`), plain Layr trees (`ObjectId`), and
//! AEAD-encrypted private layer trees (`ObjectId` + `LayerKey`) on demand.
//! Shared across all mounted lines so 10+ concurrent lines share 1 in-memory
//! representation rather than duplicating 400k+ nodes per line.
//!
//! Never holds write locks across disk I/O, decompression, or AEAD decryption.

use crate::chunk_cache::{ChunkCache, ChunkCacheKey, DEFAULT_CHUNK_CACHE_BYTES};
use crate::types::{VfsError, VfsResult};
use layr_objects::{
    decode_git_tree, EntryKind, GitObjKind, GitOid, LayerKey, ObjectId, ObjectPool,
    ReadThroughFetcher, Tree, TreeEntry,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// Reference to an immutable read-only lower tree in a layer.
#[derive(Clone, Debug)]
pub enum LowerTreeRef {
    Git(GitOid),
    Plain(ObjectId),
    Encrypted {
        id: ObjectId,
        layer_name: String,
        key: LayerKey,
    },
}

/// Cache key for `TreeCache`.
///
/// For encrypted trees, includes the full 256-bit BLAKE3 hash of the `LayerKey` so a caller
/// presenting an unauthorized or wrong key can NEVER hit a cached decrypted tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TreeKey {
    Git(GitOid),
    Plain(ObjectId),
    Encrypted {
        id: ObjectId,
        layer_name: String,
        key_hash: [u8; 32],
    },
}

impl LowerTreeRef {
    pub fn cache_key(&self) -> TreeKey {
        match self {
            Self::Git(oid) => TreeKey::Git(*oid),
            Self::Plain(id) => TreeKey::Plain(*id),
            Self::Encrypted { id, layer_name, key } => TreeKey::Encrypted {
                id: *id,
                layer_name: layer_name.clone(),
                key_hash: *blake3::hash(&key.0).as_bytes(),
            },
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeCacheStats {
    pub cached_trees: usize,
    pub cached_git_blob_sizes: usize,
    pub tree_hits: u64,
    pub tree_misses: u64,
}

/// Process-wide `Arc`-shared immutable tree cache (with shared bounded LRU [`ChunkCache`]).
pub struct TreeCache {
    trees: RwLock<HashMap<TreeKey, Arc<Tree>>>,
    /// Cached canonical Git blob byte lengths (since Git tree entries do not store file sizes).
    git_blob_sizes: RwLock<HashMap<GitOid, u64>>,
    /// Process-wide bounded LRU cache of decompressed/decrypted lower-layer blobs.
    chunk_cache: Arc<ChunkCache>,
    /// Optional read-through fetcher for proactive directory-level prefetching.
    prefetcher: RwLock<Option<Arc<dyn ReadThroughFetcher>>>,
    tree_hits: AtomicU64,
    tree_misses: AtomicU64,
}

impl std::fmt::Debug for TreeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TreeCache")
            .field("stats", &self.stats())
            .finish()
    }
}

impl Default for TreeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl TreeCache {
    pub fn new() -> Self {
        Self {
            trees: RwLock::new(HashMap::new()),
            git_blob_sizes: RwLock::new(HashMap::new()),
            chunk_cache: Arc::new(ChunkCache::new(DEFAULT_CHUNK_CACHE_BYTES)),
            prefetcher: RwLock::new(None),
            tree_hits: AtomicU64::new(0),
            tree_misses: AtomicU64::new(0),
        }
    }

    pub fn with_chunk_cache(mut self, chunk_cache: Arc<ChunkCache>) -> Self {
        self.chunk_cache = chunk_cache;
        self
    }

    pub fn with_chunk_cache_bytes(mut self, max_bytes: usize) -> Self {
        self.chunk_cache = Arc::new(ChunkCache::new(max_bytes));
        self
    }

    pub fn chunk_cache(&self) -> &Arc<ChunkCache> {
        &self.chunk_cache
    }

    pub fn with_prefetcher(self, fetcher: Arc<dyn ReadThroughFetcher>) -> Self {
        *self.prefetcher.write().unwrap() = Some(fetcher);
        self
    }

    pub fn set_prefetcher(&self, fetcher: Option<Arc<dyn ReadThroughFetcher>>) {
        *self.prefetcher.write().unwrap() = fetcher;
    }

    /// Fetch (or decode/decrypt on miss) an immutable `Arc<Tree>` shared across all lines.
    pub fn get_tree(&self, pool: &ObjectPool, tree_ref: &LowerTreeRef) -> VfsResult<Arc<Tree>> {
        let key = tree_ref.cache_key();
        if let Some(hit) = self.trees.read().unwrap().get(&key).cloned() {
            self.tree_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(hit);
        }

        self.tree_misses.fetch_add(1, Ordering::Relaxed);
        // Perform all disk I/O, decompression, and decryption OUTSIDE the write lock.
        let decoded = match tree_ref {
            LowerTreeRef::Git(oid) => Self::decode_git_tree_from_pool(pool, oid)?,
            LowerTreeRef::Plain(id) => {
                let raw = pool.get_blob(id)?;
                Tree::decode(&raw)?
            }
            LowerTreeRef::Encrypted {
                id,
                layer_name,
                key,
            } => {
                let raw = pool.get_private_object(key, layer_name, "tree", id)?;
                Tree::decode(&raw)?
            }
        };

        let arc = Arc::new(decoded);
        let mut w = self.trees.write().unwrap();
        let entry = w.entry(key).or_insert_with(|| arc.clone());
        Ok(entry.clone())
    }

    fn decode_git_tree_from_pool(pool: &ObjectPool, oid: &GitOid) -> VfsResult<Tree> {
        let (kind, body) = pool.get_git_object(oid)?;
        if kind != GitObjKind::Tree {
            return Err(VfsError::Io(format!(
                "expected git tree for {oid}, found {}",
                kind.as_str()
            )));
        }
        let git_entries = decode_git_tree(&body)?;
        let mut entries = BTreeMap::new();
        for ge in git_entries {
            let (entry_kind, mode) = match ge.mode {
                0o040000 => (EntryKind::Dir, 0o755),
                0o100755 => (EntryKind::Executable, 0o755),
                0o120000 => (EntryKind::Symlink, 0o777),
                0o160000 => (EntryKind::Dir, 0o755),
                _ => (EntryKind::File, 0o644),
            };
            entries.insert(
                ge.name.clone(),
                TreeEntry {
                    name: ge.name,
                    kind: entry_kind,
                    mode,
                    // Git trees don't store blob sizes; resolved lazily via `git_blob_size`.
                    size: 0,
                    mtime: 0,
                    git_oid: Some(ge.oid),
                    object_id: None,
                    symlink_target: None,
                },
            );
        }
        Ok(Tree { entries })
    }

    /// Resolve exact byte length of a canonical Git blob, caching it process-wide.
    pub fn git_blob_size(&self, pool: &ObjectPool, oid: &GitOid) -> VfsResult<u64> {
        if let Some(&sz) = self.git_blob_sizes.read().unwrap().get(oid) {
            return Ok(sz);
        }
        let (_kind, body) = pool.get_git_object(oid)?;
        let sz = body.len() as u64;
        self.git_blob_sizes.write().unwrap().insert(*oid, sz);
        Ok(sz)
    }

    /// Read a canonical Git blob via [`ChunkCache`] (zero-copy `Arc<Vec<u8>>` on hit).
    pub fn read_git_blob_cached(&self, pool: &ObjectPool, oid: &GitOid) -> VfsResult<Arc<Vec<u8>>> {
        let arc = self.chunk_cache.get_or_load(ChunkCacheKey::Git(*oid), || {
            let (kind, body) = pool.get_git_object(oid)?;
            if kind != GitObjKind::Blob {
                return Err(VfsError::Io(format!(
                    "expected git blob for {oid}, found {}",
                    kind.as_str()
                )));
            }
            let sz = body.len() as u64;
            let mut sizes = self.git_blob_sizes.write().unwrap();
            sizes.entry(*oid).or_insert(sz);
            Ok(body)
        })?;
        Ok(arc)
    }

    /// Read a canonical Git blob (transparently fetching on miss via `ObjectPool`) and record size.
    pub fn read_git_blob(&self, pool: &ObjectPool, oid: &GitOid) -> VfsResult<Vec<u8>> {
        Ok(self.read_git_blob_cached(pool, oid)?.as_ref().clone())
    }

    /// Read a plain Layr blob via [`ChunkCache`] (zero-copy `Arc<Vec<u8>>` on hit).
    pub fn read_plain_blob_cached(
        &self,
        pool: &ObjectPool,
        id: &ObjectId,
    ) -> VfsResult<Arc<Vec<u8>>> {
        self.chunk_cache
            .get_or_load(ChunkCacheKey::Blob(*id), || Ok(pool.get_blob(id)?))
    }

    /// Read a plain Layr blob from `ObjectPool` (with transparent read-through on miss).
    pub fn read_plain_blob(&self, pool: &ObjectPool, id: &ObjectId) -> VfsResult<Vec<u8>> {
        Ok(self.read_plain_blob_cached(pool, id)?.as_ref().clone())
    }

    /// Read and AEAD-decrypt a private layer blob via [`ChunkCache`] (keyed by full `LayerKey` hash).
    pub fn read_private_blob_cached(
        &self,
        pool: &ObjectPool,
        key: &LayerKey,
        layer_name: &str,
        id: &ObjectId,
    ) -> VfsResult<Arc<Vec<u8>>> {
        let cache_key = ChunkCacheKey::encrypted(*id, layer_name, key);
        self.chunk_cache.get_or_load(cache_key, || {
            Ok(pool.get_private_object(key, layer_name, "blob", id)?)
        })
    }

    /// Read and AEAD-decrypt a private layer blob from `ObjectPool`.
    pub fn read_private_blob(
        &self,
        pool: &ObjectPool,
        key: &LayerKey,
        layer_name: &str,
        id: &ObjectId,
    ) -> VfsResult<Vec<u8>> {
        Ok(self
            .read_private_blob_cached(pool, key, layer_name, id)?
            .as_ref()
            .clone())
    }

    /// Directory-level read-through prefetch: hints missing immediate blobs/git objects
    /// in a directory to the configured `ReadThroughFetcher` (ADR-0005).
    pub fn prefetch_directory(&self, pool: &ObjectPool, tree: &Tree) {
        let fetcher = match self.prefetcher.read().unwrap().clone() {
            Some(f) => f,
            None => return,
        };

        let mut missing_git = Vec::new();
        let mut missing_blobs = Vec::new();
        for entry in tree.entries.values() {
            if matches!(entry.kind, EntryKind::Dir) {
                continue;
            }
            if let Some(oid) = entry.git_oid {
                if !pool.has_git(&oid) {
                    missing_git.push(oid);
                }
            }
            if let Some(id) = entry.object_id {
                if !pool.has_blob(&id) {
                    missing_blobs.push(id);
                }
            }
        }
        if !missing_git.is_empty() {
            fetcher.prefetch_git(&missing_git);
        }
        if !missing_blobs.is_empty() {
            fetcher.prefetch_blobs(&missing_blobs);
        }
    }

    pub fn stats(&self) -> TreeCacheStats {
        TreeCacheStats {
            cached_trees: self.trees.read().unwrap().len(),
            cached_git_blob_sizes: self.git_blob_sizes.read().unwrap().len(),
            tree_hits: self.tree_hits.load(Ordering::Relaxed),
            tree_misses: self.tree_misses.load(Ordering::Relaxed),
        }
    }
}
