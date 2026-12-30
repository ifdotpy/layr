//! Deterministic, zero-allocation cost counters for performance contracts.
//!
//! Disabled by default (~1 ns relaxed atomic load on hot paths). Enabled explicitly
//! by `--cost-out <path>` in `layr-cli` or `cost::enable()` in crate tests.
//! Write-only in production code: business logic must never branch on counter values.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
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
    GitPacksWritten,
    GitObjectsPacked,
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
    // Network protocol (layr-net / metered HTTP & remote subprocesses)
    NetRequests,
    NetBytesSent,
    NetBytesReceived,
    NetObjectsSent,
    NetObjectsReceived,
    // Object pool CPU (layr-objects)
    ObjectBytesHashed,
    ObjectBytesTranscoded,
    // CLI invocation sentinel (layr-cli/src/main.rs, incremented when --cost-out is active)
    CliInvocations,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static NET_OPS: OnceLock<Mutex<BTreeMap<&'static str, u64>>> = OnceLock::new();

/// Compile-time network operation tag (`"<group>/<op>"`), generated 1:1 from
/// `crates/layr-cli/tests/it/costs_net/<group>/<op>.rs` via `net_op::<group>::<OP>`.
///
/// The constructor is private so uncontracted network operations fail to compile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NetOp(&'static str);

impl NetOp {
    const fn from_ssot(tag: &'static str) -> Self {
        Self(tag)
    }
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

include!(concat!(env!("OUT_DIR"), "/net_ops.rs"));

pub fn enable() {
    ENABLED.store(true, Ordering::Release);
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

#[inline(always)]
pub fn record_net_op(op: NetOp) {
    if ENABLED.load(Ordering::Relaxed) {
        let map = NET_OPS.get_or_init(|| Mutex::new(BTreeMap::new()));
        *map.lock().unwrap_or_else(|e| e.into_inner()).entry(op.as_str()).or_insert(0) += 1;
    }
}

pub fn record_net_subprocess(op: NetOp, bytes_sent: u64, bytes_received: u64) {
    inc(Cost::NetRequests);
    add(Cost::NetBytesSent, bytes_sent);
    add(Cost::NetBytesReceived, bytes_received);
    record_net_op(op);
}

pub fn net_ops_snapshot() -> BTreeSet<String> {
    NET_OPS
        .get()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).keys().map(|s| (*s).to_owned()).collect())
        .unwrap_or_default()
}

pub fn net_op_counts_snapshot() -> BTreeMap<String, u64> {
    NET_OPS
        .get()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(&k, &v)| (k.to_owned(), v)).collect())
        .unwrap_or_default()
}

/// Deterministic snapshot of all non-zero cost counters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostSnapshot(pub BTreeMap<Cost, u64>);

impl CostSnapshot {
    pub fn get(&self, c: Cost) -> u64 {
        self.0.get(&c).copied().unwrap_or(0)
    }
}

pub fn snapshot() -> CostSnapshot {
    CostSnapshot(Cost::ALL.iter().map(|&c| (c, COUNTERS[c as usize].load(Ordering::Relaxed))).filter(|(_, n)| *n > 0).collect())
}

/// CLI cost report emitted by `--cost-out <path>`, pairing the clap-resolved
/// top-level command name with its deterministic counter snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostReport {
    pub command: String,
    pub counters: CostSnapshot,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub net_ops: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub net_op_counts: BTreeMap<String, u64>,
}

/// Write the clap-resolved top-level command name and current cost snapshot atomically.
pub fn write_report(path: &Path, command: &str) -> Result<()> {
    let report = CostReport {
        command: command.to_string(),
        counters: snapshot(),
        net_ops: net_ops_snapshot(),
        net_op_counts: net_op_counts_snapshot(),
    };
    let body = format!("{}\n", serde_json::to_string_pretty(&report)?);
    crate::fsutil::write_file_atomic(path, body.as_bytes(), "cost", None, false)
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
