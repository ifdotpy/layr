pub mod crypto;
pub mod git_codec;
pub mod id;
pub mod pool;
pub mod reflink;

pub use crypto::{unwrap_layer_key, wrap_layer_key, LayerKey, WrappedLayerKey};
pub use git_codec::{
    decode_git_commit, decode_git_tree, decode_loose_git, encode_git_commit, encode_git_tree,
    encode_loose_git, git_hash, GitCommitData, GitObjKind, GitTreeEntry,
};
pub use id::{GitOid, ObjectId};
pub use pool::{
    decode_and_verify_blob_frame, ChunkManifest, DecodedBlobFrame, EntryKind, GcReport, ObjectPool,
    ReadThroughFetcher, Tree, TreeEntry,
};
pub use reflink::{reflink_dir, reflink_file};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};

    fn tmp_dir(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("layr2-obj-{}-{}-{}", name, std::process::id(), rand::random::<u32>()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn canonical_git_sha_matches_git_spec() {
        // Known canonical Git SHA-1 of "hello world\n"
        let oid = git_hash(GitObjKind::Blob, b"hello world\n");
        assert_eq!(oid.to_hex(), "3b18e512dba79e4c8300dd08aeb37f8e728b8dad");
        let dir = tmp_dir("git");
        let pool = ObjectPool::open(&dir).unwrap();
        let stored = pool.put_git_object(GitObjKind::Blob, b"hello world\n").unwrap();
        assert_eq!(stored, oid);
        let (kind, body) = pool.get_git_object(&oid).unwrap();
        assert_eq!(kind, GitObjKind::Blob);
        assert_eq!(body, b"hello world\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_layer_aead_and_key_wrap_zero_leak() {
        let key = LayerKey::generate();
        let mut peer_sec = [0u8; 32];
        peer_sec[0] = 42;
        let peer_pub = *X25519Public::from(&X25519Secret::from(peer_sec)).as_bytes();
        let wrapped = wrap_layer_key(&key, "private", "peer-studio-2", &peer_pub).unwrap();
        let unwrapped = unwrap_layer_key(&wrapped, "private", &peer_sec).unwrap();
        assert_eq!(key, unwrapped);

        // Wrong layer AAD must fail decryption
        let dir = tmp_dir("crypto");
        let pool = ObjectPool::open(&dir).unwrap();
        let id = pool.put_private_object(&key, "private", "blob", b"TOP_SECRET_API_KEY=123").unwrap();
        let raw_disk = std::fs::read(pool.blob_path(&id)).unwrap();
        assert!(!raw_disk.windows(10).any(|w| w == b"TOP_SECRET"));
        assert!(pool.get_private_object(&key, "other", "blob", &id).is_err());
        let plain = pool.get_private_object(&unwrapped, "private", "blob", &id).unwrap();
        assert_eq!(plain, b"TOP_SECRET_API_KEY=123");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunked_large_blob_and_read_through_and_gc() {
        let dir_a = tmp_dir("pool-a");
        let dir_b = tmp_dir("pool-b");
        let pool_a = ObjectPool::open(&dir_a).unwrap();
        let big: Vec<u8> = (0..(2 * 1024 * 1024 + 777)).map(|i| (i % 251) as u8).collect();
        let id = pool_a.put_blob(&big).unwrap();
        assert_eq!(pool_a.get_blob(&id).unwrap(), big);

        struct MockRemote {
            src: ObjectPool,
            hits: Mutex<usize>,
        }
        impl ReadThroughFetcher for MockRemote {
            fn fetch_blob(&self, id: &ObjectId) -> anyhow::Result<Option<Vec<u8>>> {
                *self.hits.lock().unwrap() += 1;
                Ok(Some(self.src.get_blob_raw_frame(id)?))
            }
            fn fetch_git(&self, oid: &GitOid) -> anyhow::Result<Option<Vec<u8>>> {
                Ok(Some(self.src.get_git_raw(oid)?))
            }
        }
        let remote = Arc::new(MockRemote { src: pool_a.clone(), hits: Mutex::new(0) });
        let pool_b = ObjectPool::open(&dir_b).unwrap().with_fetcher(remote.clone());
        assert_eq!(pool_b.get_blob(&id).unwrap(), big);
        assert!(*remote.hits.lock().unwrap() >= 3); // manifest + chunks

        // GC keeps live chunk closure and sweeps dead blob
        let dead = pool_b.put_blob(b"dead-data").unwrap();
        let mut live = HashSet::new();
        live.insert(id);
        let report = pool_b.sweep_unreferenced(&live, &HashSet::new(), Duration::ZERO).unwrap();
        assert_eq!(report.deleted_objects, 1);
        assert!(!pool_b.has_blob(&dead));
        assert!(pool_b.has_blob(&id));
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn ingest_dir_as_cache_tree_stat_index_reuses_blobs_and_detects_edits() {
        let pool_dir = tmp_dir("stat-idx-pool");
        let src_dir = tmp_dir("stat-idx-src");
        let out_dir = tmp_dir("stat-idx-out");
        let pool = ObjectPool::open(&pool_dir).unwrap();

        let f1 = src_dir.join("a.bin");
        let f2 = src_dir.join("sub/b.bin");
        std::fs::create_dir_all(f2.parent().unwrap()).unwrap();
        std::fs::write(&f1, b"alpha-0001").unwrap();
        std::fs::write(&f2, b"bravo-0002").unwrap();

        // Age mtimes well outside the 1-second racy window so the stat-index fast path engages.
        let past = std::time::SystemTime::now() - Duration::from_secs(10);
        std::fs::OpenOptions::new().write(true).open(&f1).unwrap().set_modified(past).unwrap();
        std::fs::OpenOptions::new().write(true).open(&f2).unwrap().set_modified(past).unwrap();

        let (t1, b1) = pool.ingest_dir_as_cache_tree(&src_dir).unwrap();
        assert_eq!(b1, 20);
        assert!(pool_dir.join("stat_index").is_dir());

        // Repeat ingest with unchanged files -> identical tree_id via stat-index reuse.
        let (t2, b2) = pool.ingest_dir_as_cache_tree(&src_dir).unwrap();
        assert_eq!(t1, t2);
        assert_eq!(b1, b2);

        // Same-size edit inside the racy window (current mtime) -> racy guard MUST re-hash!
        std::fs::write(&f1, b"alpha-9999").unwrap();
        let (t3, b3) = pool.ingest_dir_as_cache_tree(&src_dir).unwrap();
        assert_ne!(t1, t3, "racy edit with identical file size must still invalidate stat-index");
        assert_eq!(b3, 20);

        pool.checkout_cache_tree(&t3, &out_dir).unwrap();
        assert_eq!(std::fs::read(out_dir.join("a.bin")).unwrap(), b"alpha-9999");
        assert_eq!(std::fs::read(out_dir.join("sub/b.bin")).unwrap(), b"bravo-0002");

        let _ = std::fs::remove_dir_all(&pool_dir);
        let _ = std::fs::remove_dir_all(&src_dir);
        let _ = std::fs::remove_dir_all(&out_dir);
    }
}
