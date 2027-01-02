//! Deterministic, zero-allocation cost counters backed by a per-home `MAP_SHARED` mmap ledger.
//!
//! Disabled by default: when `<LAYR_HOME>/.cost-ledger` does not exist, `attach()` is one failed
//! `open` per process start and every `inc`/`add`/`record_net_op` is a single relaxed pointer load.
//! Write-only in production code: business logic must never branch on counter values.

use std::{
    cell::Cell,
    collections::BTreeMap,
    marker::PhantomData,
    path::Path,
    ptr::null_mut,
    sync::atomic::{AtomicPtr, AtomicU8, AtomicU64, Ordering::*},
};

#[cfg(unix)]
use std::{
    fs::{File, OpenOptions},
    os::unix::{fs::OpenOptionsExt, io::AsRawFd},
    sync::OnceLock,
};

/// Filename inside `LAYR_HOME` created by the test harness after fixture setup.
pub const LEDGER_FILE: &str = ".cost-ledger";
pub const LEDGER_MAGIC: u64 = 0x4C41_5952_434F_5354; // "LAYRCOST"
pub const LEDGER_VERSION: u32 = 1;

macro_rules! define_enum {
    ($name:ident, $repr:ident, $($variant:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[repr($repr)]
        pub enum $name { $($variant,)+ }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant,)+];
            pub const COUNT: usize = Self::ALL.len();
        }
    };
}

// Process/role attribution bank within one `LAYR_HOME` ledger.
define_enum!(Bank, u8, Cli, Host, Node, Cc);

define_enum! {
    Cost, u16,
    DbOpens, SqlStatements, SqlWriteTxns, FilesStat, FilesHashed, ObjectReads,
    ObjectsWritten, ObjectsDeduped, GitPacksWritten, GitObjectsPacked, LayrProcs,
    ExecTools, Fsyncs, Served,
    BytesHashed, ObjectBytesWritten, ObjectBytesHashed, ObjectBytesTranscoded,
    ReflinkFiles, ReflinkDirs, CopyFallbackFiles, CopyFallbackBytes,
}

define_enum! {
    NetOp, u16,
    GitFetch, GitLsRemote, GitPush,
    OciBlobHead, OciBlobUpload, OciManifestPut,
    PeerActionGet, PeerActionPut, PeerAdminGc, PeerAdminPrune, PeerAdminStatus,
    PeerBatchGet, PeerBatchPut, PeerBlobGet, PeerBlobPut, PeerGitGet, PeerGitPut,
    PeerHas, PeerHealth, PeerMeta, PeerPair, PeerPush, PeerRun,
    ReleaseDownload, ReleaseList, ReleaseUpload,
    S3AwsCli, S3Get, S3Head, S3Put,
}

/// Single-page shared-memory cost ledger mapped into every Layr process sharing a `LAYR_HOME`.
///
/// Liveness is tracked by the kernel via `flock(LOCK_SH)` on the ledger fd (released even on
/// `SIGKILL`). `in_flight` closes the narrow gap between spawning a detached child or async daemon
/// task and its completion. `leaf` is published root-only (`compare_exchange(0, leaf_hash(path))`).
#[repr(C)]
pub struct Ledger {
    pub magic: u64,
    pub version: u32,
    pub size: u32,
    /// Root-only CLI leaf identifier (`0` = unset, otherwise non-zero 64-bit FNV-1a hash of leaf path).
    pub leaf: AtomicU64,
    /// In-flight detached spawns or async daemon tasks that have not yet drained.
    pub in_flight: AtomicU64,
    pub cells: [[AtomicU64; Cost::COUNT]; Bank::COUNT],
    pub net_ops: [[AtomicU64; NetOp::COUNT]; Bank::COUNT],
}

impl Ledger {
    pub const fn new_zeroed() -> Self {
        Self {
            magic: LEDGER_MAGIC,
            version: LEDGER_VERSION,
            size: size_of::<Self>() as u32,
            leaf: AtomicU64::new(0),
            in_flight: AtomicU64::new(0),
            cells: [const { [const { AtomicU64::new(0) }; Cost::COUNT] }; Bank::COUNT],
            net_ops: [const { [const { AtomicU64::new(0) }; NetOp::COUNT] }; Bank::COUNT],
        }
    }

    pub fn header_valid(&self) -> bool {
        self.magic == LEDGER_MAGIC && self.version == LEDGER_VERSION && self.size == size_of::<Self>() as u32
    }
}

const _: () = assert!(size_of::<Ledger>() <= 4096, "Ledger must fit in one 4 KiB page");

static FALLBACK_LEDGER: Ledger = Ledger::new_zeroed();
static LEDGER: AtomicPtr<Ledger> = AtomicPtr::new(null_mut());
static DEFAULT_BANK: AtomicU8 = AtomicU8::new(Bank::Cli as u8);
#[cfg(unix)]
static LEDGER_LOCK_FILE: OnceLock<File> = OnceLock::new();

thread_local! {
    static THREAD_BANK: Cell<u8> = const { Cell::new(u8::MAX) };
}

#[inline(always)]
fn active_ledger() -> Option<&'static Ledger> {
    let ptr = LEDGER.load(Acquire);
    // SAFETY: `LEDGER` is only ever initialized to `&FALLBACK_LEDGER` or a valid process-lifetime
    // `MAP_SHARED` mapping whose header was verified before publication.
    (!ptr.is_null()).then(|| unsafe { &*ptr })
}

#[inline(always)]
fn current_bank() -> usize {
    let local = THREAD_BANK.with(Cell::get);
    if local < Bank::COUNT as u8 { local as usize } else { DEFAULT_BANK.load(Relaxed) as usize }
}

/// Enable in-process cost metering (used by crate unit tests without a ledger file).
pub fn enable() {
    let _ = LEDGER.compare_exchange(null_mut(), (&FALLBACK_LEDGER as *const Ledger).cast_mut(), AcqRel, Acquire);
}

#[inline(always)]
pub fn is_enabled() -> bool {
    !LEDGER.load(Relaxed).is_null()
}

/// Attach this process to `<home>/.cost-ledger` if present, holding `flock(LOCK_SH)` for process lifetime.
pub fn attach(home: &Path, bank: Bank) {
    #[cfg(unix)]
    {
        if !LEDGER.load(Acquire).is_null() {
            return;
        }
        let Ok(file) = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(home.join(LEDGER_FILE))
        else {
            return;
        };
        let len = size_of::<Ledger>();
        if !file.metadata().is_ok_and(|m| m.is_file() && m.len() == len as u64) || file.lock_shared().is_err() {
            return;
        }
        // SAFETY: regular file of exact `size_of::<Ledger>()` bytes opened read+write; mapping stays valid for process lifetime.
        let ptr =
            unsafe { libc::mmap(null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, file.as_raw_fd(), 0) };
        if ptr == libc::MAP_FAILED {
            return;
        }
        let ledger_ptr = ptr.cast::<Ledger>();
        // SAFETY: `mmap` succeeded for `len` bytes; verify immutable header before publishing.
        if !unsafe { (*ledger_ptr).header_valid() } {
            unsafe { libc::munmap(ptr, len) };
            return;
        }
        DEFAULT_BANK.store(bank as u8, Release);
        if LEDGER.compare_exchange(null_mut(), ledger_ptr, AcqRel, Acquire).is_ok() {
            let _ = LEDGER_LOCK_FILE.set(file);
            unsafe {
                (*ledger_ptr).cells[bank as usize][Cost::LayrProcs as usize].fetch_add(1, Relaxed);
                if std::env::var_os("LAYR_COST_HANDOFF").is_some() {
                    let mut cur = (*ledger_ptr).in_flight.load(Acquire);
                    while let Some(next) = cur.checked_sub(1) {
                        match (*ledger_ptr).in_flight.compare_exchange_weak(cur, next, Release, Acquire) {
                            Ok(_) => break,
                            Err(actual) => cur = actual,
                        }
                    }
                }
            }
        } else {
            unsafe { libc::munmap(ptr, len) };
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (home, bank);
    }
}

/// Deterministic 64-bit FNV-1a tag for a CLI leaf path (guaranteed non-zero).
pub const fn leaf_hash(path: &str) -> u64 {
    let bytes = path.as_bytes();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        h ^= bytes[i] as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    if h == 0 { 1 } else { h }
}

/// Publish the executed CLI leaf path once per ledger (root-only: detached children never overwrite it).
pub fn record_leaf(path: &str) {
    if let Some(l) = active_ledger() {
        let _ = l.leaf.compare_exchange(0, leaf_hash(path), AcqRel, Acquire);
    }
}

/// Temporarily attribute counters on the current thread to `bank` (for shared Host/Cc daemons).
/// Explicitly `!Send` because `Drop` restores thread-local state on the originating thread.
pub struct BankGuard(u8, PhantomData<*const ()>);

impl Drop for BankGuard {
    fn drop(&mut self) {
        THREAD_BANK.with(|b| b.set(self.0));
    }
}

pub fn enter_bank(bank: Bank) -> BankGuard {
    let prev = THREAD_BANK.with(|b| b.replace(bank as u8));
    BankGuard(prev, PhantomData)
}

/// RAII guard marking an async daemon job as in-flight so the test harness drains it before reading.
pub struct InFlightGuard(bool);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.0
            && let Some(l) = active_ledger()
        {
            l.in_flight.fetch_sub(1, Release);
        }
    }
}

pub fn enter_in_flight() -> InFlightGuard {
    if let Some(l) = active_ledger() {
        l.in_flight.fetch_add(1, AcqRel);
        InFlightGuard(true)
    } else {
        InFlightGuard(false)
    }
}

/// Adjust in-flight detached child handoff counter (`true` = increment before `spawn()`,
/// `false` = roll back on spawn failure; child decrements after `attach()`).
pub fn handoff_in_flight(begin: bool) -> bool {
    let Some(l) = active_ledger() else { return false };
    if begin {
        l.in_flight.fetch_add(1, AcqRel);
    } else {
        l.in_flight.fetch_sub(1, Release);
    }
    true
}

#[inline(always)]
pub fn add(c: Cost, n: u64) {
    if let Some(l) = active_ledger() {
        l.cells[current_bank()][c as usize].fetch_add(n, Relaxed);
    }
}

#[inline(always)]
pub fn inc(c: Cost) {
    add(c, 1);
}

#[inline(always)]
pub fn record_net_op(op: NetOp) {
    if let Some(l) = active_ledger() {
        l.net_ops[current_bank()][op as usize].fetch_add(1, Relaxed);
    }
}

/// Read the summed count of `op` across all banks in the active ledger (used by crate unit tests).
pub fn net_op_count(op: NetOp) -> u64 {
    sum_banks(|l, b| l.net_ops[b][op as usize].load(Relaxed))
}

fn sum_banks(f: impl Fn(&Ledger, usize) -> u64) -> u64 {
    active_ledger().map_or(0, |l| (0..Bank::COUNT).map(|b| f(l, b)).sum())
}

/// Deterministic snapshot of all non-zero counters (summed across banks for crate unit tests).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CostSnapshot(pub BTreeMap<Cost, u64>);

impl CostSnapshot {
    pub fn get(&self, c: Cost) -> u64 {
        self.0.get(&c).copied().unwrap_or(0)
    }
}

pub fn snapshot() -> CostSnapshot {
    CostSnapshot(
        Cost::ALL
            .iter()
            .filter_map(|&c| {
                let sum = sum_banks(|l, b| l.cells[b][c as usize].load(Relaxed));
                (sum > 0).then_some((c, sum))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_and_net_op_indices_match_discriminants_and_ledger_fits_page() {
        assert!(size_of::<Ledger>() <= 4096);
        for (idx, &c) in Cost::ALL.iter().enumerate() {
            assert_eq!(c as usize, idx, "Cost::ALL out of order at {c:?}");
        }
        for (idx, &op) in NetOp::ALL.iter().enumerate() {
            assert_eq!(op as usize, idx, "NetOp::ALL out of order at {op:?}");
        }
        enable();
        let before = snapshot().get(Cost::FilesHashed);
        add(Cost::FilesHashed, 3);
        assert_eq!(snapshot().get(Cost::FilesHashed), before + 3);
        let op_before = net_op_count(NetOp::PeerHealth);
        record_net_op(NetOp::PeerHealth);
        assert_eq!(net_op_count(NetOp::PeerHealth), op_before + 1);
    }
}
