//! Deterministic, zero-allocation cost counters for performance contracts.
//!
//! Disabled by default (~1 ns relaxed atomic load on hot paths). Enabled explicitly
//! by `--cost-out <path>` in `layr-cli` or `cost::enable()` in crate tests.
//! Write-only in production code: business logic must never branch on counter values.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

macro_rules! define_costs {
    ($($variant:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[repr(u16)]
        pub enum Cost {
            $($variant,)+
        }

        impl Cost {
            pub const ALL: &'static [Cost] = &[$(Cost::$variant,)+];

            pub const fn name(self) -> &'static str {
                match self {
                    $(Cost::$variant => stringify!($variant),)+
                }
            }
        }

        const NUM_COSTS: usize = Cost::ALL.len();
        static COUNTERS: [AtomicU64; NUM_COSTS] = [const { AtomicU64::new(0) }; NUM_COSTS];
    };
}

define_costs! {
    // Object pool (layr-objects/src/pool.rs)
    ObjectsWritten,
    ObjectBytesWritten,
    ObjectsDeduped,
    ObjectReads,
    // Reflink / copy fallback (layr-objects/src/reflink.rs)
    ReflinkFiles,
    ReflinkDirs,
    CopyFallbackFiles,
    CopyFallbackBytes,
    // SQLite metadata (layr-core/src/db.rs)
    DbOpens,
    SqlStatements,
    SqlWriteTxns,
    // Workspace scan / stat cache / hashing (layr-core/src/repo_merge.rs)
    FilesStat,
    StatCacheHits,
    FilesHashed,
    BytesHashed,
    // LayrFS tree cache (layr-vfs-core/src/tree_cache.rs)
    TreeCacheHits,
    TreeCacheMisses,
    // Build & action caches (layr-cache/src/{store,action_cache}.rs)
    CacheHitExact,
    CacheHitAncestor,
    CacheMiss,
    ActionHits,
    ActionMisses,
    ActionPassthroughs,
    // CLI invocation sentinel (layr-cli/src/main.rs, incremented when --cost-out is active)
    CliInvocations,
}

static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enable() {
    ENABLED.store(true, Ordering::Release);
}

pub fn disable() {
    ENABLED.store(false, Ordering::Release);
}

#[inline(always)]
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

#[inline(always)]
pub fn add(c: Cost, n: u64) {
    if ENABLED.load(Ordering::Relaxed) {
        COUNTERS[c as usize].fetch_add(n, Ordering::Relaxed);
    }
}

#[inline(always)]
pub fn inc(c: Cost) {
    add(c, 1);
}

pub fn reset() {
    for slot in &COUNTERS {
        slot.store(0, Ordering::Relaxed);
    }
}

/// Deterministic snapshot of all non-zero cost counters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostSnapshot(pub BTreeMap<Cost, u64>);

impl CostSnapshot {
    pub fn get(&self, c: Cost) -> u64 {
        self.0.get(&c).copied().unwrap_or(0)
    }

    pub fn merge_from(&mut self, other: &CostSnapshot) {
        for (&k, &v) in &other.0 {
            if v > 0 {
                *self.0.entry(k).or_insert(0) += v;
            }
        }
    }
}

pub fn snapshot() -> CostSnapshot {
    let mut map = BTreeMap::new();
    for &c in Cost::ALL {
        let v = COUNTERS[c as usize].load(Ordering::Relaxed);
        if v > 0 {
            map.insert(c, v);
        }
    }
    CostSnapshot(map)
}

/// CLI cost report emitted by `--cost-out <path>`, pairing the clap-resolved
/// top-level command name with its deterministic counter snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostReport {
    pub command: String,
    pub counters: CostSnapshot,
}

fn write_json_atomic(path: &Path, body: &str) -> Result<()> {
    use std::io::Write;
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".layr-cost-{}-{seq}.tmp", std::process::id()));

    let write_res = (|| -> Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("create temp cost snapshot {}", tmp.display()))?;
        f.write_all(body.as_bytes())?;
        drop(f);
        fs::rename(&tmp, path)
            .with_context(|| format!("publish cost snapshot {}", path.display()))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Write the current cost snapshot atomically via an exclusively created unique
/// sibling temp file (never overwrites unrelated files, cleans up on any error).
pub fn write_snapshot(path: &Path) -> Result<()> {
    write_json_atomic(path, &format!("{}\n", serde_json::to_string_pretty(&snapshot())?))
}

/// Write the clap-resolved top-level command name and current cost snapshot atomically.
pub fn write_report(path: &Path, command: &str) -> Result<()> {
    let report = CostReport { command: command.to_string(), counters: snapshot() };
    write_json_atomic(path, &format!("{}\n", serde_json::to_string_pretty(&report)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_all_indices_match_discriminants_and_roundtrip_json() {
        for (idx, &c) in Cost::ALL.iter().enumerate() {
            assert_eq!(c as usize, idx, "Cost::ALL out of order at {c:?}");
            assert!(!c.name().is_empty());
        }
        let mut map = BTreeMap::new();
        map.insert(Cost::FilesHashed, 3);
        map.insert(Cost::SqlStatements, 12);
        let snap = CostSnapshot(map);
        let json = serde_json::to_string(&snap).unwrap();
        let back: CostSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(snap, back);
        assert_eq!(back.get(Cost::FilesHashed), 3);
        assert_eq!(back.get(Cost::ObjectsWritten), 0);
    }
}
