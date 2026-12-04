//! Incremental test result memoization (`retest`, ADR-0006).
//!
//! Memoizes test pass/fail outcomes keyed by `(test_name, hash(input_files))` in
//! `meta.sqlite` `action_cache` under the `retest:<key>` namespace so unchanged inputs
//! yield instant `CACHED_PASS` while sharing the unified LRU cache budget.

use anyhow::{Context, Result};
use layr_core::{now_unix, ProjectDb};
use layr_objects::{ObjectId, ObjectPool};
use rayon::prelude::*;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const RETEST_KEY_PREFIX: &str = "retest:";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum TestStatus {
    Pass,
    Fail,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TestResultRecord {
    pub test_name: String,
    pub input_hash: String,
    pub status: TestStatus,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub recorded_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetestLookup {
    /// Instant cache hit: inputs match a previously recorded passing run (`CACHED_PASS`).
    CachedPass(TestResultRecord),
    /// Cache hit for a previously recorded failing run (`CACHED_FAIL`).
    CachedFail(TestResultRecord),
    /// No cached result matches current inputs; caller should execute the test.
    Miss { input_hash: String },
}

impl RetestLookup {
    pub fn is_cached_pass(&self) -> bool {
        matches!(self, Self::CachedPass(_))
    }

    pub fn is_hit(&self) -> bool {
        !matches!(self, Self::Miss { .. })
    }
}

/// Content-addressed test result cache (`retest:<key>` in `action_cache`).
pub struct TestCache;

impl TestCache {
    /// Deterministically hash all traced/dirty input files (resolving relative paths
    /// against `root`) using BLAKE3 in parallel via `rayon`.
    pub fn hash_inputs(root: &Path, input_paths: &[PathBuf]) -> Result<String> {
        Self::hash_inputs_with_salt(root, input_paths, None)
    }

    /// Deterministically hash input files plus an optional salt (e.g. test command or toolchain).
    pub fn hash_inputs_with_salt(
        root: &Path,
        input_paths: &[PathBuf],
        salt: Option<&str>,
    ) -> Result<String> {
        // Expand directories and deduplicate in sorted canonical order
        let mut expanded: BTreeSet<(String, PathBuf)> = BTreeSet::new();
        for raw_path in input_paths {
            let full = if raw_path.is_absolute() {
                raw_path.clone()
            } else {
                root.join(raw_path)
            };
            let rel_label = raw_path
                .strip_prefix(root)
                .unwrap_or(raw_path)
                .to_string_lossy()
                .replace('\\', "/");

            match fs::symlink_metadata(&full) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                    collect_dir_inputs(root, &full, &mut expanded)?;
                }
                _ => {
                    expanded.insert((rel_label, full));
                }
            }
        }

        let ordered: Vec<(String, PathBuf)> = expanded.into_iter().collect();
        let hashed_entries: Vec<(String, [u8; 32])> = ordered
            .par_iter()
            .map(|(label, full)| -> Result<(String, [u8; 32])> {
                let mut h = blake3::Hasher::new();
                h.update(label.as_bytes());
                h.update(b"\0");
                match fs::symlink_metadata(full) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        let target = fs::read_link(full)
                            .with_context(|| format!("read_link {}", full.display()))?;
                        h.update(b"SYMLINK\0");
                        h.update(target.to_string_lossy().as_bytes());
                    }
                    Ok(meta) if meta.is_file() => {
                        let bytes =
                            fs::read(full).with_context(|| format!("read {}", full.display()))?;
                        h.update(b"FILE\0");
                        h.update(&(bytes.len() as u64).to_le_bytes());
                        h.update(&bytes);
                    }
                    Ok(_) => {
                        h.update(b"OTHER\0");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        h.update(b"MISSING\0");
                    }
                    Err(e) => return Err(e).with_context(|| format!("stat {}", full.display())),
                }
                Ok((label.clone(), *h.finalize().as_bytes()))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut final_hasher = blake3::Hasher::new();
        final_hasher.update(b"layr-retest-v1\0");
        if let Some(s) = salt {
            final_hasher.update(b"SALT\0");
            final_hasher.update(s.as_bytes());
            final_hasher.update(b"\0");
        }
        for (label, digest) in hashed_entries {
            final_hasher.update(label.as_bytes());
            final_hasher.update(b"\0");
            final_hasher.update(&digest);
        }
        Ok(hex::encode(final_hasher.finalize().as_bytes()))
    }

    /// Compute the `action_cache` key (`retest:<hex>`) for `(test_name, input_hash)`.
    pub fn cache_key(test_name: &str, input_hash: &str) -> String {
        let mut h = blake3::Hasher::new();
        h.update(b"retest-key\0");
        h.update(test_name.as_bytes());
        h.update(b"\0");
        h.update(input_hash.as_bytes());
        format!("{RETEST_KEY_PREFIX}{}", hex::encode(h.finalize().as_bytes()))
    }

    /// Check if `test_name` already has a cached result for the current contents of `input_paths`.
    pub fn check(
        pool: &ObjectPool,
        db: &ProjectDb,
        test_name: &str,
        root: &Path,
        input_paths: &[PathBuf],
    ) -> Result<RetestLookup> {
        let input_hash = Self::hash_inputs(root, input_paths)?;
        Self::check_by_hash(pool, db, test_name, &input_hash)
    }

    /// Check cached test result using a precomputed `input_hash`.
    pub fn check_by_hash(
        pool: &ObjectPool,
        db: &ProjectDb,
        test_name: &str,
        input_hash: &str,
    ) -> Result<RetestLookup> {
        let key = Self::cache_key(test_name, input_hash);
        let oid_opt: Option<ObjectId> = db.read(|conn| {
            let mut stmt = conn.prepare("SELECT object_id FROM action_cache WHERE key = ?1")?;
            let mut rows = stmt.query(params![&key])?;
            if let Some(r) = rows.next()? {
                let s: String = r.get(0)?;
                Ok(ObjectId::from_hex(&s).ok())
            } else {
                Ok(None)
            }
        })?;

        if let Some(oid) = oid_opt {
            if let Ok(raw) = pool.get_blob(&oid) {
                if let Ok(rec) = serde_json::from_slice::<TestResultRecord>(&raw) {
                    if rec.test_name == test_name && rec.input_hash == input_hash {
                        let now = now_unix();
                        let _ = db.write(|tx| {
                            tx.execute(
                                "UPDATE action_cache SET last_used_at = ?1 WHERE key = ?2",
                                params![now, &key],
                            )?;
                            Ok(())
                        });
                        return Ok(match rec.status {
                            TestStatus::Pass => RetestLookup::CachedPass(rec),
                            TestStatus::Fail => RetestLookup::CachedFail(rec),
                        });
                    }
                }
            }
        }

        Ok(RetestLookup::Miss { input_hash: input_hash.to_string() })
    }

    /// Record a test execution outcome in `ObjectPool` + `action_cache` (`retest:<key>`).
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        pool: &ObjectPool,
        db: &ProjectDb,
        test_name: &str,
        root: &Path,
        input_paths: &[PathBuf],
        status: TestStatus,
        exit_code: i32,
        duration_ms: u64,
        stdout: String,
        stderr: String,
    ) -> Result<TestResultRecord> {
        let input_hash = Self::hash_inputs(root, input_paths)?;
        Self::record_with_hash(
            pool,
            db,
            test_name,
            &input_hash,
            status,
            exit_code,
            duration_ms,
            stdout,
            stderr,
        )
    }

    /// Record a test execution outcome using a precomputed `input_hash`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_with_hash(
        pool: &ObjectPool,
        db: &ProjectDb,
        test_name: &str,
        input_hash: &str,
        status: TestStatus,
        exit_code: i32,
        duration_ms: u64,
        stdout: String,
        stderr: String,
    ) -> Result<TestResultRecord> {
        let now = now_unix();
        let rec = TestResultRecord {
            test_name: test_name.to_string(),
            input_hash: input_hash.to_string(),
            status,
            exit_code,
            duration_ms,
            stdout,
            stderr,
            recorded_at: now,
        };
        let bytes = serde_json::to_vec(&rec)?;
        let oid = pool.put_blob(&bytes)?;
        let key = Self::cache_key(test_name, input_hash);

        db.write(|tx| {
            tx.execute(
                "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(key) DO UPDATE SET
                    object_id = excluded.object_id,
                    bytes = excluded.bytes,
                    last_used_at = excluded.last_used_at",
                params![&key, oid.to_hex(), bytes.len() as i64, now, now],
            )?;
            Ok(())
        })?;

        Ok(rec)
    }

    /// Remove all `retest:*` entries from `action_cache`.
    pub fn clear_all(db: &ProjectDb) -> Result<usize> {
        db.write(|tx| {
            let n = tx.execute("DELETE FROM action_cache WHERE key LIKE 'retest:%'", [])?;
            Ok(n)
        })
    }
}

fn collect_dir_inputs(
    root: &Path,
    dir: &Path,
    out: &mut BTreeSet<(String, PathBuf)>,
) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() && !ft.is_symlink() {
            collect_dir_inputs(root, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.insert((rel, path));
        }
    }
    Ok(())
}
