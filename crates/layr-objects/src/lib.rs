#![cfg_attr(test, allow(clippy::disallowed_methods))]
pub mod cdc;
pub mod cost;
pub mod crypto;
pub mod fsutil;
pub mod git_codec;
pub mod git_pack;
pub mod id;
pub mod lru;
pub mod mountinfo;
pub mod pack;
pub mod pool;
pub mod reflink;

pub use crypto::{LayerKey, WrappedLayerKey, decode_b64_array, is_encrypted_envelope, unwrap_layer_key, wrap_layer_key};
pub use git_codec::{
    GitCommitData, GitObjKind, GitTreeEntry, decode_git_commit, decode_git_tag, decode_git_tree_with, decode_loose_git_with,
    encode_git_commit, encode_git_tree, encode_loose_git_with, find_git_tree_entry_with, git_digest, git_hash, git_hash_with,
    git_tree_entries_with, hash_git_blob_file_with, hash_git_blob_open_with, sha1_digest, sha256_digest,
};
pub use id::{GitHashAlgo, GitOid, ObjectId};
pub use lru::StampedLru;
pub use pack::{
    DEFAULT_COMPACT_BUDGET_BYTES, DEFAULT_MIN_PACK_BLOBS, PACK_TARGET_BYTES, PackCompactReport, PackGcCandidate, PackGcReport,
    PackStore,
};
pub use pool::{
    ChunkManifest, DecodedBlobFrame, EntryKind, GcReport, GcSweepPlan, KeptGitPack, MAX_BLOB_FRAME_RAW_LEN, ObjectPool,
    PackedImport, ReadThroughFetcher, Tree, TreeEntry, decode_and_verify_blob_frame, encode_blob_frame, materialize_cache_tree,
    validate_single_segment_name, zstd_compress, zstd_decompress_bounded,
};
pub use reflink::{reflink_dir, reflink_dir_no_replace, reflink_file};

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

    /// A cache tree keeps every time exactly, directory and link times included, through a checkout
    /// and a copy that keeps times. A time before 1970 fails the checkout instead of taking the
    /// unpack clock.
    #[cfg(unix)]
    #[test]
    fn cache_trees_keep_exact_times_and_reject_ones_before_1970() {
        use std::time::UNIX_EPOCH;
        let (pool_dir, src, out, bad) = (tmp_dir("times-pool"), tmp_dir("times-src"), tmp_dir("times-out"), tmp_dir("times-bad"));
        let pool = ObjectPool::open(&pool_dir).unwrap();
        std::fs::create_dir_all(src.join("dd")).unwrap();
        let at = |p: &str, t| std::fs::File::options().write(true).open(src.join(p)).unwrap().set_modified(t).unwrap();
        for p in ["zero", "dd/file", "before"] {
            std::fs::write(src.join(p), "aaaa").unwrap();
        }
        at("zero", UNIX_EPOCH + Duration::from_nanos(5));
        at("dd/file", UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789));
        at("before", UNIX_EPOCH - Duration::from_secs(10));
        std::os::unix::fs::symlink("file", src.join("dd/link")).unwrap();
        fsutil::set_link_mtime(&src.join("dd/link"), UNIX_EPOCH + Duration::new(1_600_000_000, 7)).unwrap();
        std::fs::File::open(src.join("dd")).unwrap().set_modified(UNIX_EPOCH + Duration::new(1_650_000_000, 9)).unwrap();
        let time = |p: &std::path::Path| p.symlink_metadata().unwrap().modified().unwrap();

        let (tree, _) = pool.ingest_dir_as_cache_tree(&src).unwrap();
        let err = pool.checkout_cache_tree(&tree, &bad).unwrap_err();
        assert!(format!("{err:#}").contains("before 1970"), "{err:#}");
        std::fs::remove_file(src.join("before")).unwrap();
        let (tree, _) = pool.ingest_dir_as_cache_tree(&src).unwrap();
        pool.checkout_cache_tree(&tree, &out).unwrap();
        let copy = out.with_extension("copy");
        reflink::reflink_dir(&out, &copy, true).unwrap();
        for p in ["zero", "dd/file", "dd/link", "dd"] {
            assert_eq!(time(&out.join(p)), time(&src.join(p)), "checkout {p}");
            assert_eq!(time(&copy.join(p)), time(&src.join(p)), "copy {p}");
        }
        for d in [pool_dir, src, out, bad, copy] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A tool can rewrite a file in place and put its old time back (`touch -r`, archive
    /// extractors, `rsync -t`). Only the inode change time shows the new content.
    #[cfg(unix)]
    #[test]
    fn ingest_stat_index_rereads_an_in_place_rewrite_with_the_old_mtime() {
        use std::io::Write;
        use std::os::unix::fs::MetadataExt;
        // Leave the racy window, so each ingest relies on the stat key alone.
        let settle = || std::thread::sleep(Duration::from_millis(2100));
        let pool_dir = tmp_dir("stat-idx-rewrite-pool");
        let src_dir = tmp_dir("stat-idx-rewrite-src");
        let out_dir = tmp_dir("stat-idx-rewrite-out");
        let pool = ObjectPool::open(&pool_dir).unwrap();
        let file = src_dir.join("a.bin");
        std::fs::write(&file, b"alpha-0001").unwrap();
        // Outside the racy window, with nanoseconds.
        let past = std::time::SystemTime::now() - Duration::from_secs(10) + Duration::from_nanos(123_456_789);
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(past).unwrap();
        let before = std::fs::metadata(&file).unwrap();
        settle();
        let (first, _) = pool.ingest_dir_as_cache_tree(&src_dir).unwrap();

        let mut f = std::fs::File::options().write(true).open(&file).unwrap();
        f.write_all(b"bravo-0002").unwrap();
        f.set_modified(before.modified().unwrap()).unwrap();
        drop(f);
        let after = std::fs::metadata(&file).unwrap();
        assert_eq!((after.dev(), after.ino(), after.len()), (before.dev(), before.ino(), before.len()));
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        settle();

        let (second, _) = pool.ingest_dir_as_cache_tree(&src_dir).unwrap();
        pool.checkout_cache_tree(&second, &out_dir).unwrap();
        assert_eq!(std::fs::read(out_dir.join("a.bin")).unwrap(), b"bravo-0002");
        assert_ne!(first, second);
        let _ = std::fs::remove_dir_all(&pool_dir);
        let _ = std::fs::remove_dir_all(&src_dir);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn zero_byte_corrupt_loose_objects_are_not_deduplicated_and_recover_cleanly() {
        let dir = tmp_dir("zero-byte-guard");
        let pool = ObjectPool::open(&dir).unwrap();

        // Valid empty payload still has a >12-byte RAW1+zstd frame
        let empty_id = pool.put_blob(b"").unwrap();
        assert_eq!(pool.get_blob(&empty_id).unwrap(), b"");

        // Pre-plant a 0-byte blob file (simulating crash / RO-fs leftover, #452)
        let payload = b"important source bytes";
        let expected_id = ObjectId::hash_tagged(b"RAW1", payload);
        let blob_path = pool.blob_path(&expected_id);
        std::fs::create_dir_all(blob_path.parent().unwrap()).unwrap();
        std::fs::write(&blob_path, b"").unwrap();

        assert!(!pool.has_blob(&expected_id), "0-byte loose blob must not report present");
        assert!(pool.get_blob(&expected_id).is_err(), "reading 0-byte loose blob must error");

        // Re-putting identical content must overwrite the 0-byte file instead of deduping against it
        let stored_id = pool.put_blob(payload).unwrap();
        assert_eq!(stored_id, expected_id);
        assert!(pool.has_blob(&expected_id));
        assert_eq!(pool.get_blob(&expected_id).unwrap(), payload);

        // Same for a 0-byte loose Git object
        let git_body = b"hello git\n";
        let git_oid = git_hash(GitObjKind::Blob, git_body);
        let git_path = pool.git_path(&git_oid);
        std::fs::create_dir_all(git_path.parent().unwrap()).unwrap();
        std::fs::write(&git_path, b"").unwrap();

        assert!(!pool.has_git(&git_oid));
        let stored_git = pool.put_git_object(GitObjKind::Blob, git_body).unwrap();
        assert_eq!(stored_git, git_oid);
        assert!(pool.has_git(&git_oid));
        assert_eq!(pool.get_git_object(&git_oid).unwrap().1, git_body);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_blob_sweep_fails_closed_on_corrupt_chunk_manifest() {
        let dir = std::env::temp_dir().join(format!("layr-obj-gc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pool = ObjectPool::open(&dir).unwrap();
        // Write a >2 MiB payload so `put_chunked_blob` stores a chunk manifest + chunks.
        let big = vec![0x5au8; 3 * 1024 * 1024];
        let manifest_id = pool.put_blob(&big).unwrap();
        let mut closure = std::collections::HashSet::new();
        pool.collect_blob_closure(&manifest_id, &mut closure).unwrap();
        assert!(closure.len() > 1, "expected chunked blob with chunks");
        let chunk_id = *closure.iter().find(|id| **id != manifest_id).unwrap();

        // Corrupt the manifest file so collect_blob_closure fails; GC MUST skip blob sweep!
        let mhex = manifest_id.to_hex();
        let mpath = dir.join("blobs").join(&mhex[..2]).join(&mhex);
        let orig = std::fs::read(&mpath).unwrap();
        std::fs::write(&mpath, b"truncated").unwrap();

        let live: std::collections::HashSet<ObjectId> = [manifest_id].into_iter().collect();
        let rep = pool.sweep_unreferenced(&live, &std::collections::HashSet::new(), std::time::Duration::ZERO).unwrap();
        assert_eq!(rep.deleted_objects, 0, "corrupt manifest must disable blob sweep");

        // Restore manifest, then delete manifest completely (`NotFound`): GC MUST ALSO skip blob sweep!
        std::fs::write(&mpath, &orig).unwrap();
        assert!(pool.has_blob(&chunk_id));
        std::fs::remove_file(&mpath).unwrap();
        let rep_missing = pool.sweep_unreferenced(&live, &std::collections::HashSet::new(), std::time::Duration::ZERO).unwrap();
        assert_eq!(rep_missing.deleted_objects, 0, "missing live manifest must disable blob sweep");
        // Mismatched hash: valid CHK1 manifest stored under another ObjectId MUST fail verification!
        let other = vec![0x7bu8; 3 * 1024 * 1024];
        let other_id = pool.put_blob(&other).unwrap();
        let ohex = other_id.to_hex();
        let opath = dir.join("blobs").join(&ohex[..2]).join(&ohex);
        let other_raw = std::fs::read(&opath).unwrap();
        std::fs::write(&mpath, &other_raw).unwrap();
        let mut bad_closure = std::collections::HashSet::new();
        assert!(pool.collect_blob_closure(&manifest_id, &mut bad_closure).is_err(), "mismatched manifest hash must fail closure");
        let rep_bad = pool.sweep_unreferenced(&live, &std::collections::HashSet::new(), std::time::Duration::ZERO).unwrap();
        assert_eq!(rep_bad.deleted_objects, 0, "mismatched manifest hash must disable blob sweep");
        std::fs::write(&mpath, orig).unwrap();
        // Missing chunk referenced by intact CHK1 manifest MUST fail collect_blob_closure & disable sweep!
        let chex = chunk_id.to_hex();
        let cpath = dir.join("blobs").join(&chex[..2]).join(&chex);
        let chunk_orig = std::fs::read(&cpath).unwrap();
        std::fs::remove_file(&cpath).unwrap();
        let mut miss_closure = std::collections::HashSet::new();
        assert!(pool.collect_blob_closure(&manifest_id, &mut miss_closure).is_err(), "missing chunk must fail closure");
        let rep_miss_chunk =
            pool.sweep_unreferenced(&live, &std::collections::HashSet::new(), std::time::Duration::ZERO).unwrap();
        assert_eq!(rep_miss_chunk.deleted_objects, 0, "missing chunk must disable blob sweep");
        std::fs::write(&cpath, chunk_orig).unwrap();
        assert!(pool.has_blob(&chunk_id));
        assert_eq!(pool.get_blob(&manifest_id).unwrap().len(), big.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decode_loose_git_rejects_noncanonical_len_and_trailing_junk() {
        use flate2::Compression;
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        let z = |raw: &[u8]| {
            let mut e = ZlibEncoder::new(Vec::new(), Compression::fast());
            e.write_all(raw).unwrap();
            e.finish().unwrap()
        };
        assert!(decode_loose_git_with(GitHashAlgo::Sha1, &z(b"blob 1\0x")).is_ok());
        assert!(decode_loose_git_with(GitHashAlgo::Sha1, &z(b"blob 0\0")).is_ok());
        assert!(decode_loose_git_with(GitHashAlgo::Sha1, &z(b"blob 01\0x")).is_err(), "leading zero must fail");
        assert!(decode_loose_git_with(GitHashAlgo::Sha1, &z(b"blob +1\0x")).is_err(), "plus sign must fail");
        let mut with_junk = z(b"blob 1\0x");
        with_junk.extend_from_slice(b"trailing");
        assert!(decode_loose_git_with(GitHashAlgo::Sha1, &with_junk).is_err(), "trailing zlib junk must fail");

        let dup_tree = b"tree 1111111111111111111111111111111111111111\n\
                         tree 2222222222222222222222222222222222222222\n\
                         author A <a@b> 1 +0000\n\nmsg\n";
        assert_eq!(decode_git_commit(dup_tree).unwrap().tree, GitOid::Sha1([0x11; 20]));

        let err = GitOid::from_hex("abcd").unwrap_err().to_string();
        assert!(err.contains("40") && err.contains("4"), "expected length diagnostics, got: {err}");
    }

    #[test]
    fn gc_sweep_expands_nested_manifests_and_skips_symlink_buckets() {
        let dir = tmp_dir("nested-manifest-sym");
        let pool = ObjectPool::open(&dir).unwrap();
        let leaf = pool.put_blob(b"leaf-payload").unwrap();
        let m1 = pool.put_chunked_manifest(12, vec![leaf]).unwrap();
        let m2 = pool.put_chunked_manifest(12, vec![m1]).unwrap();
        let live: HashSet<ObjectId> = [m2].into_iter().collect();
        let _ = pool.sweep_unreferenced(&live, &HashSet::new(), Duration::ZERO).unwrap();
        assert!(pool.has_blob(&leaf), "transitive manifest chunk must survive GC");
        assert_eq!(pool.get_blob(&m2).unwrap(), b"leaf-payload");

        #[cfg(unix)]
        {
            let git_oid = pool.put_git_object(GitObjKind::Blob, b"keep-me").unwrap();
            let hex = git_oid.to_hex();
            let real_bucket = dir.join("git").join(&hex[..2]);
            let alias = if &hex[..2] == "00" { "01" } else { "00" };
            std::os::unix::fs::symlink(&real_bucket, dir.join("git").join(alias)).unwrap();
            let rep = pool.sweep_unreferenced(&live, &HashSet::from([git_oid]), Duration::ZERO).unwrap();
            assert_eq!(rep.deleted_objects, 0, "symlinked bucket must abort sweep");
            assert!(pool.has_git(&git_oid), "real live git object must not be deleted via symlinked bucket");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_raw_leaf_index_persists_and_still_fails_closed_on_missing_or_truncated_chunk() {
        let dir = tmp_dir("raw-leaf-idx");
        let pool = ObjectPool::open(&dir).unwrap();
        let c1 = pool.put_raw_chunk(b"chunk-one-payload").unwrap();
        let c2 = pool.put_raw_chunk(b"chunk-two-payload").unwrap();
        let orphan = pool.put_raw_chunk(b"orphan-payload").unwrap();
        let manifest = pool.put_chunked_manifest(34, vec![c1, c2]).unwrap();
        let live: HashSet<ObjectId> = [manifest].into_iter().collect();

        // First sweep populates `.gc-raw-index` and deletes orphan while preserving c1/c2.
        let rep1 = pool.sweep_unreferenced(&live, &HashSet::new(), Duration::ZERO).unwrap();
        assert_eq!(rep1.deleted_objects, 1);
        assert!(dir.join(".gc-raw-index").is_file(), ".gc-raw-index must be persisted");
        assert!(pool.has_blob(&c1) && pool.has_blob(&c2) && !pool.has_blob(&orphan));

        // Second sweep uses warm `.gc-raw-index`, deletes newly added orphan, preserves live chunks.
        let orphan2 = pool.put_raw_chunk(b"orphan-two-payload").unwrap();
        let rep2 = pool.sweep_unreferenced(&live, &HashSet::new(), Duration::ZERO).unwrap();
        assert_eq!(rep2.deleted_objects, 1);
        assert!(!pool.has_blob(&orphan2) && pool.has_blob(&c1) && pool.has_blob(&c2));

        // Even with warm `.gc-raw-index`, deleting a referenced chunk MUST fail closed!
        let orphan3 = pool.put_raw_chunk(b"orphan-three-payload").unwrap();
        let c2_path = pool.blob_path(&c2);
        let c2_bytes = std::fs::read(&c2_path).unwrap();
        std::fs::remove_file(&c2_path).unwrap();
        let rep3 = pool.sweep_unreferenced(&live, &HashSet::new(), Duration::ZERO).unwrap();
        assert_eq!(rep3.deleted_objects, 0, "missing indexed chunk must abort blob sweep");
        assert!(pool.has_blob(&orphan3));

        // Truncated chunk (< MIN_BLOB_FRAME_LEN) MUST ALSO fail closed!
        std::fs::write(&c2_path, b"tiny").unwrap();
        let rep4 = pool.sweep_unreferenced(&live, &HashSet::new(), Duration::ZERO).unwrap();
        assert_eq!(rep4.deleted_objects, 0, "truncated indexed chunk must abort blob sweep");
        assert!(pool.has_blob(&orphan3));

        // Restoring c2 lets GC delete orphan3 cleanly.
        std::fs::write(&c2_path, c2_bytes).unwrap();
        let rep5 = pool.sweep_unreferenced(&live, &HashSet::new(), Duration::ZERO).unwrap();
        assert_eq!(rep5.deleted_objects, 1);
        assert!(!pool.has_blob(&orphan3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pack_store_compacts_raw_blobs_preserves_private_and_gcs_dead_packs() {
        let dir = tmp_dir("pack-store");
        let pool = ObjectPool::open(&dir).unwrap();
        let reader_pool = ObjectPool::open(&dir).unwrap();

        let b1 = pool.put_raw_chunk(b"packed-blob-one-aaaaaaaa").unwrap();
        let b2 = pool.put_raw_chunk(b"packed-blob-two-bbbbbbbbbbbbbbbbbbbbbbbb").unwrap();
        let b3 = pool.put_raw_chunk(b"packed-blob-three-cccccccccccccccccccccccccccc").unwrap();
        let priv_blob = pool.put_encrypted_blob(b"secret-private-ciphertext").unwrap();
        let manifest = pool.put_chunked_manifest(100, vec![b1, b2, b3]).unwrap();

        let live: HashSet<ObjectId> = [manifest, b1, b2, b3, priv_blob].into_iter().collect();
        let compact = pool.compact_loose_raw_blobs(&live, 0, 1).unwrap();
        assert_eq!(compact.packs_written, 1);
        assert_eq!(compact.blobs_packed, 3, "only non-private RAW1 blobs must be packed");
        assert_eq!(compact.loose_removed, 3);

        // Loose copies removed for b1..b3; private blob & CHK1 manifest remain loose!
        assert!(!pool.blob_path(&b1).exists() && !pool.blob_path(&b2).exists());
        assert!(pool.blob_path(&priv_blob).exists(), "private 0600 blob must remain loose");
        assert!(pool.blob_path(&manifest).exists(), "CHK1 manifest must remain loose");

        // Second already-open ObjectPool instance discovers the new pack automatically via refresh_if_changed!
        assert!(reader_pool.has_blob(&b1));
        assert_eq!(reader_pool.get_blob(&b2).unwrap(), b"packed-blob-two-bbbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(reader_pool.get_blob(&b3).unwrap(), b"packed-blob-three-cccccccccccccccccccccccccccc");

        // GC with only b1 live (>50% dead bytes in pack) repacks b1 and frees b2+b3!
        let only_b1: HashSet<ObjectId> = [b1, priv_blob].into_iter().collect();
        let rep = pool.sweep_unreferenced(&only_b1, &HashSet::new(), Duration::ZERO).unwrap();
        assert!(rep.deleted_objects >= 2, "dead packed blobs must be reclaimed via repack: {rep:?}");
        assert!(pool.has_blob(&b1) && !pool.has_blob(&b2) && !pool.has_blob(&b3));
        assert_eq!(pool.get_blob(&b1).unwrap(), b"packed-blob-one-aaaaaaaa");

        // GC with nothing live drops the remaining packfile completely in O(1)!
        let rep2 = pool.sweep_unreferenced(&HashSet::new(), &HashSet::new(), Duration::ZERO).unwrap();
        assert!(rep2.deleted_objects >= 1);
        assert!(!pool.has_blob(&b1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_keeps_objects_written_or_deduped_after_mark_cutoff() {
        let dir = std::env::temp_dir().join(format!("layr-gc-cutoff-{}-{}", std::process::id(), rand::random::<u32>()));
        let _ = std::fs::remove_dir_all(&dir);
        let pool = ObjectPool::open(&dir).unwrap();

        let old_blob = pool.put_blob(b"old-blob-to-reuse-0001").unwrap();
        let old_git = pool.put_git_object(GitObjKind::Blob, b"old-git-to-reuse-0001").unwrap();
        let dead_blob = pool.put_blob(b"truly-dead-blob-0002").unwrap();
        let packed_blob = pool.put_blob(b"packed-blob-reused-after-mark-0003").unwrap();
        let p2 = pool.put_blob(b"packed-blob-extra-padding-0004").unwrap();
        pool.compact_loose_raw_blobs(&HashSet::from([packed_blob, p2]), 1024 * 1024, 2).unwrap();

        // Take mark cutoff BEFORE re-referencing old_blob, old_git, and packed_blob.
        let cutoff = pool.fs_clock_cutoff(Duration::ZERO).unwrap();
        let plan = pool.plan_sweep_unreferenced_at(&HashSet::new(), &HashSet::new(), cutoff, Duration::ZERO, true, true).unwrap();
        assert!(plan.dead_blobs.iter().any(|(id, _, _)| id == &old_blob));
        assert!(plan.dead_blobs.iter().any(|(id, _, _)| id == &dead_blob));
        assert!(plan.dead_git.iter().any(|(id, _, _)| id == &old_git));

        // Dedupe re-writes after mark cutoff must refresh mtime (>= cutoff) on loose AND packed objects.
        assert_eq!(pool.put_blob(b"old-blob-to-reuse-0001").unwrap(), old_blob);
        assert_eq!(pool.put_git_object(GitObjKind::Blob, b"old-git-to-reuse-0001").unwrap(), old_git);
        assert_eq!(pool.put_blob(b"packed-blob-reused-after-mark-0003").unwrap(), packed_blob);

        // Execute unlink directly against the ORIGINAL pre-reuse plan (simulating concurrent post-plan reuse).
        let threshold = cutoff.checked_sub(Duration::ZERO);
        let (d1, _, _) = pool.unlink_dead_batched(plan.dead_blobs, threshold, &HashSet::new()).unwrap();
        let (d2, _, _) = pool.unlink_dead_batched(plan.dead_git, threshold, &HashSet::new()).unwrap();
        assert_eq!((d1, d2), (1, 0), "only untouched dead_blob should be unlinked");
        let (_, pack_cands) = pool.plan_gc_packs_at(&HashSet::new(), cutoff, Duration::ZERO);
        assert!(pack_cands.is_empty(), "touched pack must not be planned as stale");

        assert!(pool.has_blob(&old_blob), "reused loose blob must survive post-mark unlink");
        assert!(pool.has_git(&old_git), "reused git object must survive post-mark unlink");
        assert!(pool.has_blob(&packed_blob), "reused packed blob must survive pack GC");
        assert!(!pool.has_blob(&dead_blob), "untouched dead blob must be removed");

        // Stale pack index: if another process removes a packfile, put_blob must reload & write a loose blob.
        let pool_stale = ObjectPool::open(&dir).unwrap();
        assert!(pool_stale.has_blob(&packed_blob));
        for e in std::fs::read_dir(dir.join("packs")).unwrap().flatten() {
            let _ = std::fs::remove_file(e.path());
        }
        assert_eq!(pool_stale.put_blob(b"packed-blob-reused-after-mark-0003").unwrap(), packed_blob);
        assert!(ObjectPool::open(&dir).unwrap().has_blob(&packed_blob), "stale pack dedupe must fall back to loose write");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checkout_many_identical_files_and_unix_backslash_names_round_trip() {
        let d = std::env::temp_dir().join(format!("layr-obj-rr5-{}", std::process::id()));
        let src = d.join("src");
        std::fs::create_dir_all(&src).unwrap();
        for i in 0..1500 {
            std::fs::write(src.join(format!("invoked-{i}.timestamp")), b"same").unwrap();
        }
        #[cfg(unix)]
        std::fs::write(src.join("a\\b"), b"backslash-ok").unwrap();
        let pool = ObjectPool::open(d.join("pool")).unwrap();
        let (t, _) = pool.ingest_dir_as_cache_tree(&src).unwrap();
        pool.checkout_cache_tree(&t, &d.join("out")).unwrap();
        #[cfg(unix)]
        assert_eq!(std::fs::read(d.join("out").join("a\\b")).unwrap(), b"backslash-ok");
        assert!(std::fs::read_dir(d.join("out")).unwrap().count() >= 1500);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn legacy_local_private_blob_over_64_mib_remains_readable_and_forged_manifest_errors() {
        let d = std::env::temp_dir().join(format!("layr-obj-rr8-{}", std::process::id()));
        let pool = ObjectPool::open(d.join("pool")).unwrap();
        // Forged manifest total_len must return Err, never OOM-abort.
        let chunk = pool.put_blob(b"x").unwrap();
        let bad_huge = pool.put_chunked_manifest(u64::MAX, vec![chunk]).unwrap();
        assert!(pool.get_blob(&bad_huge).is_err());
        let bad_mismatch = pool.put_chunked_manifest(50_000_000, vec![chunk]).unwrap();
        assert!(pool.get_blob(&bad_mismatch).is_err());
        // Pre-v2.2 unchunked local private object >64 MiB still decrypts locally while network frame validation rejects >64 MiB.
        let key = LayerKey::from_bytes([7u8; 32]);
        let big = vec![0x42u8; 65 << 20];
        let ct = key.encrypt("p", "blob", &big).unwrap();
        let legacy_id = ObjectId::hash_tagged(b"RAW1", &ct);
        let legacy_frame = encode_blob_frame(b"RAW1", &ct).unwrap();
        let legacy_path = pool.blob_path(&legacy_id);
        std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
        std::fs::write(&legacy_path, &legacy_frame).unwrap();
        assert!(decode_and_verify_blob_frame(&legacy_id, &legacy_frame).is_err(), "network decoder must reject >64 MiB");
        assert_eq!(pool.get_private_object(&key, "p", "blob", &legacy_id).unwrap().len(), big.len());
        // New >64 MiB private blobs are chunked into 1 MiB mode-0600 frames so peer push/pull succeeds cleanly.
        let chunked_id = pool.put_private_object(&key, "p", "blob", &big).unwrap();
        let root_frame = pool.get_blob_raw_frame(&chunked_id).unwrap();
        assert!(matches!(decode_and_verify_blob_frame(&chunked_id, &root_frame).unwrap(), DecodedBlobFrame::Chunked(_)));
        assert_eq!(pool.get_private_object(&key, "p", "blob", &chunked_id).unwrap().len(), big.len());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn materialize_streams_over_256_chunks_rejects_bad_manifest_and_tightens_private_mode() {
        let d = std::env::temp_dir().join(format!("layr-obj-rv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let pool = ObjectPool::open(d.join("pool")).unwrap();
        // 1. Forged chunk manifest must fail materialize_cache_tree too, not just get_blob.
        let one = pool.put_raw_chunk(b"x").unwrap();
        let bad = pool.put_chunked_manifest(50_000_000, vec![one]).unwrap();
        let mut bad_tree = Tree::default();
        bad_tree.entries.insert(
            "bad.bin".into(),
            TreeEntry {
                name: "bad.bin".into(),
                kind: EntryKind::File,
                mode: 0o644,
                size: 50_000_000,
                mtime: 1,
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(bad),
                symlink_target: None,
            },
        );
        let bad_tid = pool.put_blob(&bad_tree.encode().unwrap()).unwrap();
        assert!(pool.checkout_cache_tree(&bad_tid, &d.join("bad_out")).is_err());

        // 2. Excessively nested CHK1 manifests (> 8 levels) must be rejected by get_blob.
        let mut deep = one;
        for _ in 0..10 {
            deep = pool.put_chunked_manifest(1, vec![deep]).unwrap();
        }
        assert!(pool.get_blob(&deep).is_err());

        // 3. Single manifest with 300 chunks streams in waves <= 256 per load_frames call.
        let chunks: Vec<ObjectId> = (0..300u32).map(|i| pool.put_raw_chunk(&i.to_le_bytes()).unwrap()).collect();
        let lens = vec![4u32; 300];
        let big_id = pool.put_chunked_manifest_with_lens(1200, chunks, lens).unwrap();
        let mut tree = Tree::default();
        tree.entries.insert(
            "big.bin".into(),
            TreeEntry {
                name: "big.bin".into(),
                kind: EntryKind::File,
                mode: 0o644,
                size: 1200,
                mtime: 1,
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(big_id),
                symlink_target: None,
            },
        );
        let tid = pool.put_blob(&tree.encode().unwrap()).unwrap();
        let mut max_wave = 0usize;
        let written = materialize_cache_tree(&tid, &d.join("stream_out"), |ids| {
            max_wave = max_wave.max(ids.len());
            ids.iter().map(|&id| Ok((id, pool.get_blob_raw_frame(&id)?))).collect()
        })
        .unwrap();
        assert_eq!(written, 1200);
        assert!(max_wave <= 256, "single manifest must stream in <=256-chunk waves, saw {max_wave}");
        assert_eq!(std::fs::read(d.join("stream_out/big.bin")).unwrap().len(), 1200);

        // 3b. Swapped per-chunk lengths in >256-chunk manifest must be rejected; empty middle chunk allowed.
        let mut bad_chunks: Vec<ObjectId> = (0..298u32).map(|i| pool.put_raw_chunk(&i.to_le_bytes()).unwrap()).collect();
        bad_chunks.push(pool.put_raw_chunk(b"12345").unwrap());
        bad_chunks.push(pool.put_raw_chunk(b"123").unwrap());
        let mut swapped_lens = vec![4u32; 298];
        swapped_lens.extend([3, 5]);
        let bad_id = pool.put_chunked_manifest_with_lens(1200, bad_chunks, swapped_lens).unwrap();
        let mut bad_tree = Tree::default();
        bad_tree.entries.insert(
            "bad.bin".into(),
            TreeEntry {
                name: "bad.bin".into(),
                kind: EntryKind::File,
                mode: 0o644,
                size: 1200,
                mtime: 1,
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(bad_id),
                symlink_target: None,
            },
        );
        let bad_tid = pool.put_blob(&bad_tree.encode().unwrap()).unwrap();
        assert!(
            materialize_cache_tree(&bad_tid, &d.join("stream_bad"), |ids| {
                ids.iter().map(|&id| Ok((id, pool.get_blob_raw_frame(&id)?))).collect()
            })
            .is_err()
        );
        let mut empty_mid_chunks: Vec<ObjectId> = (0..299u32).map(|i| pool.put_raw_chunk(&i.to_le_bytes()).unwrap()).collect();
        empty_mid_chunks.insert(150, pool.put_raw_chunk(b"").unwrap());
        let mut empty_mid_lens = vec![4u32; 299];
        empty_mid_lens.insert(150, 0);
        let em_id = pool.put_chunked_manifest_with_lens(1196, empty_mid_chunks, empty_mid_lens).unwrap();
        let mut em_tree = Tree::default();
        em_tree.entries.insert(
            "em.bin".into(),
            TreeEntry {
                name: "em.bin".into(),
                kind: EntryKind::File,
                mode: 0o644,
                size: 1196,
                mtime: 1,
                mtime_nsec: 0,
                epoch_mtime: false,
                git_oid: None,
                object_id: Some(em_id),
                symlink_target: None,
            },
        );
        let em_tid = pool.put_blob(&em_tree.encode().unwrap()).unwrap();
        let em_written = materialize_cache_tree(&em_tid, &d.join("stream_em"), |ids| {
            ids.iter().map(|&id| Ok((id, pool.get_blob_raw_frame(&id)?))).collect()
        })
        .unwrap();
        assert_eq!(em_written, 1196);

        // 4. Private write reusing an existing public mode-0644 loose file must tighten mode to 0600.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let shared_bytes = b"shared-payload-0600-check";
            let pub_id = pool.put_blob(shared_bytes).unwrap();
            let p = pool.blob_path(&pub_id);
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            let priv_id = pool.put_encrypted_blob(shared_bytes).unwrap();
            assert_eq!(pub_id, priv_id);
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // 5. `verify_blob_closure` rejects CHK1 manifests with inconsistent chunk lengths / total_len.
        let c1 = pool.put_raw_chunk(b"abcd").unwrap();
        let bad_len = pool.put_chunked_manifest_with_lens(4, vec![c1], vec![5]).unwrap();
        assert!(pool.verify_blob_closure(&bad_len, &mut HashSet::new()).is_err());
        let bad_total = pool.put_chunked_manifest_with_lens(99, vec![c1], vec![4]).unwrap();
        assert!(pool.verify_blob_closure(&bad_total, &mut HashSet::new()).is_err());
        let good_dup = pool.put_chunked_manifest_with_lens(8, vec![c1, c1], vec![4, 4]).unwrap();
        pool.verify_blob_closure(&good_dup, &mut HashSet::new()).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }
}
