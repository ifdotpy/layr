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
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

const MAX_PREFETCH_IN_FLIGHT: usize = 4;
const MAX_PREFETCH_PENDING: usize = 512;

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
    prefetcher: Option<Arc<dyn ReadThroughFetcher>>,
    /// Global admission bound and deduplication for background local Git blob prefetch.
    prefetch_in_flight: Arc<AtomicUsize>,
    prefetch_pending: Arc<Mutex<HashSet<GitOid>>>,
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
            prefetcher: None,
            prefetch_in_flight: Arc::new(AtomicUsize::new(0)),
            prefetch_pending: Arc::new(Mutex::new(HashSet::new())),
            tree_hits: AtomicU64::new(0),
            tree_misses: AtomicU64::new(0),
        }
    }

    pub fn with_chunk_cache_bytes(mut self, max_bytes: usize) -> Self {
        self.chunk_cache = Arc::new(ChunkCache::new(max_bytes));
        self
    }

    pub fn chunk_cache(&self) -> &Arc<ChunkCache> {
        &self.chunk_cache
    }

    pub fn with_prefetcher(mut self, fetcher: Arc<dyn ReadThroughFetcher>) -> Self {
        self.prefetcher = Some(fetcher);
        self
    }

    /// Fetch (or decode/decrypt on miss) an immutable `Arc<Tree>` shared across all lines.
    pub fn get_tree(&self, pool: &ObjectPool, tree_ref: &LowerTreeRef) -> VfsResult<Arc<Tree>> {
        let key = tree_ref.cache_key();
        if let Some(hit) = self.trees.read().unwrap().get(&key).cloned() {
            self.tree_hits.fetch_add(1, Ordering::Relaxed);
            layr_objects::cost::inc(layr_objects::cost::Cost::TreeCacheHits);
            return Ok(hit);
        }

        self.tree_misses.fetch_add(1, Ordering::Relaxed);
        layr_objects::cost::inc(layr_objects::cost::Cost::TreeCacheMisses);
        // Perform all disk I/O, decompression, and decryption OUTSIDE the write lock.
        let (decoded, virtual_subtrees) = match tree_ref {
            LowerTreeRef::Git(oid) => (Self::decode_git_tree_from_pool(pool, oid)?, Vec::new()),
            LowerTreeRef::Plain(id) => {
                let raw = pool.get_blob(id)?;
                Self::expand_flat_layr_tree(Tree::decode(&raw)?, *id, None)
            }
            LowerTreeRef::Encrypted { id, layer_name, key } => {
                let raw = pool.get_private_object(key, layer_name, "tree", id)?;
                Self::expand_flat_layr_tree(Tree::decode(&raw)?, *id, Some((layer_name, key)))
            }
        };

        let arc = Arc::new(decoded);
        let mut w = self.trees.write().unwrap();
        for (sub_key, sub_tree) in virtual_subtrees {
            w.entry(sub_key).or_insert(sub_tree);
        }
        let entry = w.entry(key).or_insert_with(|| arc.clone());
        Ok(entry.clone())
    }

    fn expand_flat_layr_tree(
        tree: Tree, root_id: ObjectId, enc: Option<(&String, &layr_objects::LayerKey)>,
    ) -> (Tree, Vec<(TreeKey, Arc<Tree>)>) {
        if !tree.entries.keys().any(|k| k.contains('/')) { return (tree, Vec::new()); }
        let dir_id = |rel: &str| ObjectId::hash_tagged(b"layr-vdir", format!("{root_id}:{rel}").as_bytes());
        let mut dirs: BTreeMap<String, BTreeMap<String, TreeEntry>> = BTreeMap::from([(String::new(), BTreeMap::new())]);
        for (full, mut te) in tree.entries {
            let parts: Vec<&str> = full.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
            let Some((&leaf, parents)) = parts.split_last() else { continue; };
            let mut prefix = String::new();
            for seg in parents {
                let child_rel = if prefix.is_empty() { (*seg).to_string() } else { format!("{prefix}/{seg}") };
                dirs.entry(prefix.clone()).or_default().entry((*seg).to_string()).or_insert_with(|| TreeEntry {
                    name: (*seg).to_string(), kind: EntryKind::Dir, mode: 0o755, size: 0, mtime: te.mtime, mtime_nsec: 0, epoch_mtime: false,
                    git_oid: None, object_id: Some(dir_id(&child_rel)), symlink_target: None,
                });
                dirs.entry(child_rel.clone()).or_default();
                prefix = child_rel;
            }
            te.name = leaf.to_string();
            dirs.entry(prefix).or_default().insert(leaf.to_string(), te);
        }
        let root_entries = dirs.remove("").unwrap_or_default();
        let subtrees = dirs.into_iter().map(|(rel, entries)| {
            let id = dir_id(&rel);
            let sub_ref = match enc {
                Some((layer_name, key)) => LowerTreeRef::Encrypted { id, layer_name: layer_name.clone(), key: key.clone() },
                None => LowerTreeRef::Plain(id),
            };
            (sub_ref.cache_key(), Arc::new(Tree { entries }))
        }).collect();
        (Tree { entries: root_entries }, subtrees)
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
                    // Submodule gitlinks (`0o160000`) point to commits, not trees: expose as empty dir.
                    size: 0,
                    mtime: 0, mtime_nsec: 0, epoch_mtime: false,
                    git_oid: (ge.mode != 0o160000).then_some(ge.oid),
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
        let sz = pool.git_object_size(oid)?;
        self.git_blob_sizes.write().unwrap().insert(*oid, sz);
        Ok(sz)
    }

    /// Warm `git_blob_sizes` in parallel for uncached OIDs in a directory listing.
    pub fn warm_git_blob_sizes(&self, pool: &ObjectPool, oids: &[GitOid]) {
        if oids.len() < 8 { return; }
        let missing: Vec<GitOid> = {
            let sizes = self.git_blob_sizes.read().unwrap();
            oids.iter().copied().filter(|oid| !sizes.contains_key(oid)).collect()
        };
        if missing.len() < 8 { return; }
        let resolved = pool.git_object_sizes_batch(&missing);
        if resolved.is_empty() { return; }
        let mut sizes = self.git_blob_sizes.write().unwrap();
        for (oid, sz) in resolved {
            sizes.entry(oid).or_insert(sz);
        }
    }

    /// Non-blocking sibling blob read-ahead into `ChunkCache` when a directory sees its first cold read.
    /// Globally bounded (`MAX_PREFETCH_IN_FLIGHT` batches, `MAX_PREFETCH_PENDING` OIDs) and deduplicated.
    pub fn prefetch_local_git_blobs(&self, pool: &ObjectPool, oids: Vec<GitOid>) {
        if !self.chunk_cache.is_enabled() { return; }
        let mut cur = self.prefetch_in_flight.load(Ordering::Acquire);
        loop {
            if cur >= MAX_PREFETCH_IN_FLIGHT { return; }
            match self.prefetch_in_flight.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        let missing: Vec<GitOid> = {
            let mut pending = self.prefetch_pending.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for oid in oids {
                if out.len() >= 64 || pending.len() >= MAX_PREFETCH_PENDING { break; }
                if !self.chunk_cache.contains_key(&ChunkCacheKey::Git(oid)) && pending.insert(oid) {
                    out.push(oid);
                }
            }
            out
        };
        if missing.is_empty() {
            self.prefetch_in_flight.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        struct PrefetchGuard {
            in_flight: Arc<AtomicUsize>,
            pending: Arc<Mutex<HashSet<GitOid>>>,
            oids: Vec<GitOid>,
        }
        impl Drop for PrefetchGuard {
            fn drop(&mut self) {
                let mut g = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                for oid in &self.oids { g.remove(oid); }
                self.in_flight.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let guard = PrefetchGuard {
            in_flight: self.prefetch_in_flight.clone(),
            pending: self.prefetch_pending.clone(),
            oids: missing.clone(),
        };
        let cache = self.chunk_cache.clone();
        pool.spawn_git_blob_prefetch(missing, move |oid, body| {
            let _keep = &guard;
            cache.insert(ChunkCacheKey::Git(oid), Arc::new(body));
        });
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
            Ok(body)
        })?;
        let sz = arc.len() as u64;
        if self.git_blob_sizes.read().unwrap().get(oid).copied() != Some(sz) {
            self.git_blob_sizes.write().unwrap().insert(*oid, sz);
        }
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

    /// Directory-level read-through prefetch: hints missing immediate blobs/git objects
    /// in a directory to the configured `ReadThroughFetcher` (ADR-0005).
    pub fn prefetch_directory(&self, pool: &ObjectPool, tree: &Tree) {
        let Some(fetcher) = self.prefetcher.as_ref() else { return; };

        let mut missing_git = Vec::new();
        let mut missing_blobs = Vec::new();
        for entry in tree.entries.values() {
            if matches!(entry.kind, EntryKind::Dir) {
                continue;
            }
            if let Some(oid) = entry.git_oid
                && !pool.has_git(&oid) {
                    missing_git.push(oid);
                }
            if let Some(id) = entry.object_id
                && !pool.has_blob(&id) {
                    missing_blobs.push(id);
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

#[cfg(test)]
mod cost_contract_tests {
    use super::*;
    use layr_objects::cost::{self, Cost};
    use layr_objects::{encode_git_tree, GitTreeEntry};

    #[test]
    fn tree_cache_hits_and_misses_cost_contract() {
        let dir = std::env::temp_dir().join(format!(
            "layr-tree-cache-cost-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = ObjectPool::open(&dir).unwrap();
        let blob_oid = pool.put_git_object(GitObjKind::Blob, b"hello").unwrap();
        let tree_raw = encode_git_tree(&[GitTreeEntry {
            mode: 0o100644,
            name: "a.txt".into(),
            oid: blob_oid,
        }]);
        let tree_oid = pool.put_git_object(GitObjKind::Tree, &tree_raw).unwrap();

        cost::enable();
        let before = cost::snapshot();
        let cache = TreeCache::new();
        let tref = LowerTreeRef::Git(tree_oid);
        let t1 = cache.get_tree(&pool, &tref).unwrap();
        let t2 = cache.get_tree(&pool, &tref).unwrap();
        let t3 = cache.get_tree(&pool, &tref).unwrap();
        assert!(Arc::ptr_eq(&t1, &t2) && Arc::ptr_eq(&t2, &t3));

        let st = cache.stats();
        assert_eq!(st.tree_misses, 1, "cold lookup must miss once");
        assert_eq!(st.tree_hits, 2, "warm lookups must hit without re-decoding");
        let after = cost::snapshot();
        assert!(after.get(Cost::TreeCacheMisses) >= before.get(Cost::TreeCacheMisses) + 1);
        assert!(after.get(Cost::TreeCacheHits) >= before.get(Cost::TreeCacheHits) + 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_chunk_cache_skips_background_prefetch_and_copy_up_uses_verified_size() {
        use crate::{LayerSpec, LineConfig, LineVfs, ROOT_INO};
        let dir = std::env::temp_dir().join(format!(
            "layr-tree-cache-verify-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let obj_dir = dir.join("objects");
        let line_dir = dir.join("line");
        std::fs::create_dir_all(&line_dir).unwrap();
        let pool = ObjectPool::open(&obj_dir).unwrap();
        let blob_oid = pool.put_git_object(GitObjKind::Blob, b"hello").unwrap();
        let tree_raw = encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "a.txt".into(), oid: blob_oid }]);
        let tree_oid = pool.put_git_object(GitObjKind::Tree, &tree_raw).unwrap();

        // 1. Disabled ChunkCache skips background prefetch immediately.
        let disabled = TreeCache::new().with_chunk_cache_bytes(0);
        disabled.prefetch_local_git_blobs(&pool, vec![blob_oid]);
        assert_eq!(disabled.prefetch_in_flight.load(Ordering::Acquire), 0);
        assert!(disabled.prefetch_pending.lock().unwrap().is_empty());

        // 2. Poison cached git_blob_sizes with a bogus smaller size (2 bytes vs verified 5 bytes),
        //    then copy-up via write at offset 3: verified bytes 0..3 must NOT be truncated!
        let cache = Arc::new(TreeCache::new());
        cache.git_blob_sizes.write().unwrap().insert(blob_oid, 2);
        let cfg = LineConfig::new(
            "main", &line_dir, pool.clone(), cache.clone(),
            vec![LayerSpec::git("main", tree_oid, 1_700_000_000)], 1_700_000_000,
        );
        let vfs = LineVfs::open(cfg).unwrap();
        let attr = vfs.lookup(ROOT_INO, "a.txt").unwrap();
        assert_eq!(attr.size, 2);
        let (written, after) = vfs.write_with_attr(attr.ino, 3, b"p!").unwrap();
        assert_eq!((written, after.size), (2, 5));
        assert_eq!(vfs.read(attr.ino, 0, 16).unwrap(), b"help!");
        assert_eq!(cache.git_blob_sizes.read().unwrap().get(&blob_oid), Some(&5));

        // 3. Prefetched chunk-cache hit also repairs a poisoned git_blob_sizes entry.
        let blob2 = pool.put_git_object(GitObjKind::Blob, b"prefetched").unwrap();
        cache.chunk_cache.insert(ChunkCacheKey::Git(blob2), Arc::new(b"prefetched".to_vec()));
        cache.git_blob_sizes.write().unwrap().insert(blob2, 2);
        let got = cache.read_git_blob_cached(&pool, &blob2).unwrap();
        assert_eq!(got.as_slice(), b"prefetched");
        assert_eq!(cache.git_blob_sizes.read().unwrap().get(&blob2), Some(&10));

        // 4. Concurrent lower read with poisoned size racing copy-up + extend never shrinks upper size.
        for round in 0..32u8 {
            let b_data = format!("base-{round:02}");
            let b_oid = pool.put_git_object(GitObjKind::Blob, b_data.as_bytes()).unwrap();
            let t_raw = encode_git_tree(&[GitTreeEntry { mode: 0o100644, name: "r.txt".into(), oid: b_oid }]);
            let t_oid = pool.put_git_object(GitObjKind::Tree, &t_raw).unwrap();
            let c2 = Arc::new(TreeCache::new());
            c2.git_blob_sizes.write().unwrap().insert(b_oid, 2);
            let ldir = dir.join(format!("race-{round}"));
            std::fs::create_dir_all(&ldir).unwrap();
            let v = Arc::new(LineVfs::open(LineConfig::new(
                "main", &ldir, pool.clone(), c2,
                vec![LayerSpec::git("main", t_oid, 1_700_000_000)], 1_700_000_000,
            )).unwrap());
            let a = v.lookup(ROOT_INO, "r.txt").unwrap();
            let vr = v.clone();
            let reader = std::thread::spawn(move || { let _ = vr.read(a.ino, 0, 32); });
            v.write_with_attr(a.ino, 5, b"-extended").unwrap();
            reader.join().unwrap();
            assert_eq!(v.getattr(a.ino).unwrap().size, 14);
            v.write_with_attr(a.ino, 14, b"!").unwrap();
            assert_eq!(v.read(a.ino, 0, 32).unwrap(), b"base--extended!");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
