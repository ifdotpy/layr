//! Stateful `LineVfs` + `EpochManager` + `MetadataJournal` crash-truncation model against an
//! in-memory `BTreeMap<String, Vec<u8>>` reference oracle.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use layr_objects::ObjectPool;
use layr_vfs_core::{JournalOp, LineConfig, LineVfs, MetadataJournal, TreeCache, ROOT_INO};
use proptest::prelude::*;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_tmp_dir(prefix: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()))
}

#[derive(Clone, Debug)]
enum VfsOp {
    WriteFile { slot: u8, data: Vec<u8> },
    Unlink { slot: u8 },
    Rename { from: u8, to: u8 },
    Checkpoint,
    Rollback { idx: usize },
    ReopenClean,
}

fn vfs_op_strategy() -> impl Strategy<Value = VfsOp> {
    prop_oneof![
        5 => (0u8..5, prop::collection::vec(any::<u8>(), 0..32))
            .prop_map(|(slot, data)| VfsOp::WriteFile { slot, data }),
        2 => (0u8..5).prop_map(|slot| VfsOp::Unlink { slot }),
        2 => (0u8..5, 0u8..5).prop_map(|(from, to)| VfsOp::Rename { from, to }),
        2 => Just(VfsOp::Checkpoint),
        2 => (0usize..4).prop_map(|idx| VfsOp::Rollback { idx }),
        1 => Just(VfsOp::ReopenClean),
    ]
}

struct CleanupDir(PathBuf);
impl Drop for CleanupDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open_vfs(pool: &ObjectPool, state_dir: &Path) -> LineVfs {
    let tree_cache = Arc::new(TreeCache::new());
    let cfg = LineConfig::new(
        "model-line",
        state_dir,
        pool.clone(),
        tree_cache,
        Vec::new(),
        1_700_000_000,
    );
    LineVfs::open(cfg).expect("LineVfs::open")
}

fn read_all_files(vfs: &LineVfs) -> BTreeMap<String, Vec<u8>> {
    let mut actual = BTreeMap::new();
    let page = vfs.readdir(ROOT_INO, 0, 0, 1024).expect("readdir root");
    for e in page.entries {
        if e.name == "." || e.name == ".." {
            continue;
        }
        let attr = vfs.lookup(ROOT_INO, &e.name).expect("lookup entry");
        let bytes = vfs.read(attr.ino, 0, (attr.size as u32).saturating_add(64)).expect("read entry");
        actual.insert(e.name, bytes);
    }
    actual
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn line_vfs_matches_btreemap_oracle_across_writes_renames_checkpoints_and_reopens(
        ops in prop::collection::vec(vfs_op_strategy(), 4..24)
    ) {
        let base = unique_tmp_dir("layr-model-vfs");
        let _guard = CleanupDir(base.clone());
        let pool = ObjectPool::open(base.join("pool")).unwrap();
        let state_dir = base.join("state");

        let mut vfs = open_vfs(&pool, &state_dir);
        let mut oracle: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut checkpoints: Vec<(u64, BTreeMap<String, Vec<u8>>)> = Vec::new();

        for op in ops {
            match op {
                VfsOp::WriteFile { slot, data } => {
                    let name = format!("f_{slot}.bin");
                    let ino = match vfs.lookup(ROOT_INO, &name) {
                        Ok(attr) => {
                            let _ = vfs.setattr(
                                attr.ino,
                                layr_vfs_core::SetAttr {
                                    size: Some(0),
                                    ..Default::default()
                                },
                            );
                            attr.ino
                        }
                        Err(_) => vfs.create(ROOT_INO, &name, 0o644).unwrap().ino,
                    };
                    if !data.is_empty() {
                        vfs.write(ino, 0, &data).unwrap();
                    }
                    oracle.insert(name, data);
                }
                VfsOp::Unlink { slot } => {
                    let name = format!("f_{slot}.bin");
                    if oracle.remove(&name).is_some() {
                        vfs.unlink(ROOT_INO, &name).unwrap();
                    } else {
                        prop_assert!(vfs.unlink(ROOT_INO, &name).is_err());
                    }
                }
                VfsOp::Rename { from, to } => {
                    let src = format!("f_{from}.bin");
                    let dst = format!("f_{to}.bin");
                    if from == to {
                        continue;
                    }
                    if let Some(bytes) = oracle.remove(&src) {
                        vfs.rename(ROOT_INO, &src, ROOT_INO, &dst).unwrap();
                        oracle.insert(dst, bytes);
                    } else {
                        prop_assert!(vfs.rename(ROOT_INO, &src, ROOT_INO, &dst).is_err());
                    }
                }
                VfsOp::Checkpoint => {
                    let ep = vfs.checkpoint("cp").unwrap();
                    checkpoints.push((ep, oracle.clone()));
                }
                VfsOp::Rollback { idx } => {
                    if !checkpoints.is_empty() {
                        let pick = idx % checkpoints.len();
                        let (ep, snap) = checkpoints[pick].clone();
                        vfs.rollback(ep).unwrap();
                        checkpoints.truncate(pick + 1);
                        oracle = snap;
                    }
                }
                VfsOp::ReopenClean => {
                    drop(vfs);
                    vfs = open_vfs(&pool, &state_dir);
                }
            }
            prop_assert_eq!(read_all_files(&vfs), oracle.clone());
        }
    }

    #[test]
    fn checkpointed_epoch_journal_truncation_recovers_exact_surviving_prefix(
        writes in prop::collection::vec((0u8..4, prop::collection::vec(any::<u8>(), 1..24)), 2..8),
        raw_cut in any::<u64>(),
    ) {
        let base = unique_tmp_dir("layr-model-vfs-crash");
        let _guard = CleanupDir(base.clone());
        let pool = ObjectPool::open(base.join("pool")).unwrap();
        let state_dir = base.join("state");
        let journal_path = state_dir.join("journal.bin");

        // Record exact journal byte offset and expected filesystem state after EVERY single
        // journaled mutation (create / write / checkpoint). Checkpointing before overwrites
        // isolates each write into an immutable epoch upper file, modeling exact point-in-time
        // recovery across epoch boundaries.
        let mut checkpoints: Vec<(u64, BTreeMap<String, Vec<u8>>, Option<String>)> = Vec::new();
        let mut oracle: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        {
            let vfs = open_vfs(&pool, &state_dir);
            let init_len = fs::metadata(&journal_path).unwrap().len();
            checkpoints.push((init_len, oracle.clone(), None));

            for (slot, data) in writes {
                let name = format!("c_{slot}.bin");
                let ino = match vfs.lookup(ROOT_INO, &name) {
                    Ok(attr) => {
                        vfs.checkpoint("before-overwrite").unwrap();
                        let len = fs::metadata(&journal_path).unwrap().len();
                        checkpoints.push((len, oracle.clone(), None));
                        let _ = vfs.setattr(
                            attr.ino,
                            layr_vfs_core::SetAttr { size: Some(0), ..Default::default() },
                        );
                        oracle.insert(name.clone(), Vec::new());
                        let len = fs::metadata(&journal_path).unwrap().len();
                        checkpoints.push((len, oracle.clone(), Some(name.clone())));
                        attr.ino
                    }
                    Err(_) => {
                        let ino = vfs.create(ROOT_INO, &name, 0o644).unwrap().ino;
                        oracle.insert(name.clone(), Vec::new());
                        let len = fs::metadata(&journal_path).unwrap().len();
                        checkpoints.push((len, oracle.clone(), Some(name.clone())));
                        ino
                    }
                };
                vfs.write(ino, 0, &data).unwrap();
                oracle.insert(name, data);
                let len = fs::metadata(&journal_path).unwrap().len();
                checkpoints.push((len, oracle.clone(), None));
            }
        }

        // Guaranteed intact-journal reopen verification on EVERY case (never probabilistic).
        {
            let intact = open_vfs(&pool, &state_dir);
            prop_assert_eq!(read_all_files(&intact), oracle.clone());
        }

        // Snapshot full untruncated `JournalOp` stream and exact frame end-offsets independently
        // from the binary framing (`[magic:8][len:u32][payload:len][crc32:u32]*`).
        let full_bytes = fs::read(&journal_path).unwrap();
        let full_len = full_bytes.len() as u64;
        let full_ops: Vec<JournalOp> = {
            let probe = base.join("journal_full_probe.bin");
            fs::write(&probe, &full_bytes).unwrap();
            MetadataJournal::open_and_replay(&probe).unwrap().1
        };
        let mut frame_end_offsets: Vec<u64> = Vec::new();
        let mut pos = 8usize;
        while pos + 4 <= full_bytes.len() {
            let len = u32::from_le_bytes(full_bytes[pos..pos + 4].try_into().unwrap()) as usize;
            let end = pos + 4 + len + 4;
            if end > full_bytes.len() {
                break;
            }
            frame_end_offsets.push(end as u64);
            pos = end;
        }
        prop_assert_eq!(frame_end_offsets.len(), full_ops.len());

        // Map `raw_cut` uniformly onto exact byte offsets `[0..=full_len]`.
        let cut_len = raw_cut % (full_len + 1);
        let f = fs::OpenOptions::new().write(true).open(&journal_path).unwrap();
        f.set_len(cut_len).unwrap();
        drop(f);

        // 1. Direct `MetadataJournal::open_and_replay` MUST recover the EXACT prefix of complete
        //    frames with end-offset <= `cut_len` (zero silent loss, zero corrupt frames).
        let surviving_frame_count = frame_end_offsets.iter().filter(|&&end| end <= cut_len).count();
        let expected_ops = &full_ops[..surviving_frame_count];
        let replayed_ops = {
            let probe = base.join("journal_cut_probe.bin");
            fs::copy(&journal_path, &probe).unwrap();
            MetadataJournal::open_and_replay(&probe).unwrap().1
        };
        prop_assert_eq!(
            replayed_ops.as_slice(),
            expected_ops,
            "MetadataJournal::open_and_replay mismatch at cut_len={}/{}",
            cut_len,
            full_len
        );

        // 2. End-to-end `LineVfs` recovery must match the exact surviving checkpoint state.
        let last_idx = checkpoints
            .iter()
            .rposition(|(off, _, _)| *off <= cut_len)
            .unwrap_or(0);
        let (_, ref expected_exact, ref in_flight_file) = checkpoints[last_idx];
        let next_state = checkpoints.get(last_idx + 1).map(|(_, st, _)| st);

        let recovered = open_vfs(&pool, &state_dir);
        let recovered_files = read_all_files(&recovered);

        // Exact filename set: compare recovered and expected key sets directly.
        let recovered_keys: BTreeSet<&String> = recovered_files.keys().collect();
        let expected_keys: BTreeSet<&String> = expected_exact.keys().collect();
        prop_assert_eq!(recovered_keys, expected_keys);
        for (k, exp_v) in expected_exact {
            let attr = recovered.lookup(ROOT_INO, k).unwrap_or_else(|e| {
                panic!("crash recovery at cut_len={cut_len}/{full_len} lost committed file '{k}': {e}")
            });
            // Recovered journal metadata size MUST match the exact surviving frame prefix!
            prop_assert_eq!(
                attr.size as usize,
                exp_v.len(),
                "recovered metadata size mismatch for '{}' at cut_len={}/{}",
                k,
                cut_len,
                full_len
            );
            let got = recovered_files.get(k).unwrap();
            // On-disk bytes must match `expected_exact[k]` — except for the single file whose
            // immediately following `Write` frame straddles `cut_len` (its upper-file bytes were
            // flushed to disk before the journal frame tore).
            let allow_next = cut_len < full_len && in_flight_file.as_deref() == Some(k.as_str());
            let next_v = if allow_next {
                next_state.and_then(|st| st.get(k))
            } else {
                None
            };
            prop_assert!(
                got == exp_v || next_v.is_some_and(|nv| got == nv),
                "crash recovery at cut_len={cut_len}/{full_len} corrupted '{k}': got={got:?}, expected={exp_v:?}, next={next_v:?}"
            );
        }

        // 3. Subsequent writes after crash recovery must continue working cleanly.
        let post_ino = recovered.create(ROOT_INO, "post_crash.txt", 0o644).unwrap().ino;
        recovered.write(post_ino, 0, b"recovered-ok").unwrap();
        let post_bytes = recovered.read(post_ino, 0, 64).unwrap();
        prop_assert_eq!(post_bytes, b"recovered-ok");
    }

    #[test]
    fn same_epoch_overwrite_journal_truncation_recovers_exact_journal_frames_and_metadata(
        writes in prop::collection::vec((0u8..3, prop::collection::vec(any::<u8>(), 1..24)), 2..8),
        raw_cut in any::<u64>(),
    ) {
        // Explicit same-epoch overwrite writeback test (NO checkpoint before overwrites):
        // in-place upper-file writes within a single epoch mutate `upper/<epoch>/<file>` directly,
        // while `journal.bin` records metadata (`size`, `mtime`, directory entries). On journal
        // truncation, `MetadataJournal` MUST recover the exact surviving frame prefix and `LineVfs`
        // MUST recover the exact filename set and `attr.size` without panic or corruption.
        let base = unique_tmp_dir("layr-model-vfs-same-epoch");
        let _guard = CleanupDir(base.clone());
        let pool = ObjectPool::open(base.join("pool")).unwrap();
        let state_dir = base.join("state");
        let journal_path = state_dir.join("journal.bin");

        let mut size_checkpoints: Vec<(u64, BTreeMap<String, usize>)> = Vec::new();
        let mut expected_sizes: BTreeMap<String, usize> = BTreeMap::new();
        let mut oracle: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        {
            let vfs = open_vfs(&pool, &state_dir);
            size_checkpoints.push((fs::metadata(&journal_path).unwrap().len(), expected_sizes.clone()));

            for (slot, data) in writes {
                let name = format!("s_{slot}.bin");
                let ino = match vfs.lookup(ROOT_INO, &name) {
                    Ok(attr) => {
                        let _ = vfs.setattr(
                            attr.ino,
                            layr_vfs_core::SetAttr { size: Some(0), ..Default::default() },
                        );
                        expected_sizes.insert(name.clone(), 0);
                        size_checkpoints.push((fs::metadata(&journal_path).unwrap().len(), expected_sizes.clone()));
                        attr.ino
                    }
                    Err(_) => {
                        let ino = vfs.create(ROOT_INO, &name, 0o644).unwrap().ino;
                        expected_sizes.insert(name.clone(), 0);
                        size_checkpoints.push((fs::metadata(&journal_path).unwrap().len(), expected_sizes.clone()));
                        ino
                    }
                };
                vfs.write(ino, 0, &data).unwrap();
                expected_sizes.insert(name.clone(), data.len());
                oracle.insert(name, data);
                size_checkpoints.push((fs::metadata(&journal_path).unwrap().len(), expected_sizes.clone()));
            }
        }

        // Guaranteed intact reopen check.
        {
            let intact = open_vfs(&pool, &state_dir);
            prop_assert_eq!(read_all_files(&intact), oracle);
        }

        let full_bytes = fs::read(&journal_path).unwrap();
        let full_len = full_bytes.len() as u64;
        let full_ops: Vec<JournalOp> = {
            let probe = base.join("same_epoch_full.bin");
            fs::write(&probe, &full_bytes).unwrap();
            MetadataJournal::open_and_replay(&probe).unwrap().1
        };
        let mut frame_end_offsets = Vec::new();
        let mut pos = 8usize;
        while pos + 4 <= full_bytes.len() {
            let len = u32::from_le_bytes(full_bytes[pos..pos + 4].try_into().unwrap()) as usize;
            let end = pos + 4 + len + 4;
            if end > full_bytes.len() {
                break;
            }
            frame_end_offsets.push(end as u64);
            pos = end;
        }
        prop_assert_eq!(frame_end_offsets.len(), full_ops.len());

        let cut_len = raw_cut % (full_len + 1);
        let f = fs::OpenOptions::new().write(true).open(&journal_path).unwrap();
        f.set_len(cut_len).unwrap();
        drop(f);

        let surviving_count = frame_end_offsets.iter().filter(|&&end| end <= cut_len).count();
        let replayed = {
            let probe = base.join("same_epoch_cut.bin");
            fs::copy(&journal_path, &probe).unwrap();
            MetadataJournal::open_and_replay(&probe).unwrap().1
        };
        prop_assert_eq!(replayed.as_slice(), &full_ops[..surviving_count]);

        let expected_meta = size_checkpoints
            .iter()
            .rev()
            .find(|(off, _)| *off <= cut_len)
            .map(|(_, st)| st)
            .unwrap_or(&size_checkpoints[0].1);
        let recovered = open_vfs(&pool, &state_dir);
        let recovered_files = read_all_files(&recovered);
        let recovered_keys: BTreeSet<&String> = recovered_files.keys().collect();
        let expected_keys: BTreeSet<&String> = expected_meta.keys().collect();
        prop_assert_eq!(recovered_keys, expected_keys);
        for (name, &exp_size) in expected_meta {
            let attr = recovered.lookup(ROOT_INO, name).unwrap();
            prop_assert_eq!(attr.size as usize, exp_size);
        }

        let post_ino = recovered.create(ROOT_INO, "post_same_epoch.txt", 0o644).unwrap().ino;
        recovered.write(post_ino, 0, b"ok").unwrap();
        prop_assert_eq!(recovered.read(post_ino, 0, 16).unwrap(), b"ok");
    }
}
