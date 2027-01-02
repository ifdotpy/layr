//! Strictly-typed, closed-vector cost & network contract engine.
//!
//! Replaces `assert_cost!`, `assert_scaling!`, `assert_cost_golden`, `exempt.toml`, and `build.rs`
//! with one uniform `Row` model verified across `N` and `2N`:
//! - Every unlisted budgeted meter MUST be `0`; validation kind belongs strictly to the meter.
//! - Compile-time `const` checks reject `X: 0`, `a => a`, superlinear growth without `debt`,
//!   duplicate meters, `Substrate` meters in rows, and empty or exit-only witnesses.
//! - Measurements come from a fresh `MAP_SHARED` `Ledger` inode per `(row, size)` with kernel
//!   `flock(LOCK_SH)`/`LOCK_EX` liveness, plus an external [`CountingRelay`].

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::Ordering::{Acquire, Release};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
pub use layr_objects::cost::{Bank, Cost, CostSnapshot, LEDGER_FILE, Ledger, NetOp};

use crate::Outcome;
use crate::relay::WireStats;

/// Validation semantics owned by each meter (never overridden per contract row).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CostKind {
    Exact,
    Tight,
    Substrate,
}

pub const fn cost_kind(c: Cost) -> CostKind {
    match c {
        Cost::BytesHashed | Cost::ObjectBytesWritten | Cost::ObjectBytesHashed | Cost::ObjectBytesTranscoded => CostKind::Tight,
        Cost::ReflinkFiles | Cost::ReflinkDirs | Cost::CopyFallbackFiles | Cost::CopyFallbackBytes => CostKind::Substrate,
        _ => CostKind::Exact,
    }
}

pub const fn is_budgeted(c: Cost) -> bool {
    !matches!(cost_kind(c), CostKind::Substrate)
}

/// Fresh per-`LAYR_HOME` shared-memory cost ledger owned by the test harness.
pub struct LedgerHandle {
    path: PathBuf,
    file: File,
    #[cfg(unix)]
    ptr: *mut Ledger,
}

impl LedgerHandle {
    /// Create a fresh `.cost-ledger` inode inside `home` (call AFTER fixture setup!).
    pub fn create(home: &Path) -> Result<Self> {
        let path = home.join(LEDGER_FILE);
        let _ = fs::remove_file(&path);
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("create ledger {}", path.display()))?;
        let init = Ledger::new_zeroed();
        // SAFETY: `Ledger` is `#[repr(C)]` plain POD + atomics initialized via `new_zeroed()`.
        let bytes = unsafe { std::slice::from_raw_parts((&init as *const Ledger).cast::<u8>(), size_of::<Ledger>()) };
        use std::io::Write;
        (&file).write_all(bytes)?;
        file.set_len(size_of::<Ledger>() as u64)?;
        #[cfg(unix)]
        let ptr = {
            use std::os::unix::io::AsRawFd;
            let raw = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    size_of::<Ledger>(),
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if raw == libc::MAP_FAILED {
                bail!("mmap ledger {} failed: {}", path.display(), std::io::Error::last_os_error());
            }
            raw.cast::<Ledger>()
        };
        Ok(Self {
            path,
            file,
            #[cfg(unix)]
            ptr,
        })
    }

    #[cfg(unix)]
    fn ledger(&self) -> &Ledger {
        // SAFETY: valid `MAP_SHARED` mapping alive until `Drop`.
        unsafe { &*self.ptr }
    }

    fn wait_until(&self, timeout: Duration, require_flock: bool) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let (flock_free, in_flight) = if !require_flock {
                (true, self.in_flight())
            } else {
                match self.file.try_lock() {
                    Ok(()) => {
                        // Hold `LOCK_EX` while checking `in_flight` so a child spawning in the
                        // parent-exit/child-attach gap cannot slip between unlock and load.
                        let inflight = self.in_flight();
                        let _ = self.file.unlock();
                        (true, inflight)
                    }
                    Err(fs::TryLockError::WouldBlock) => (false, self.in_flight()),
                    Err(e) => return Err(e.into()),
                }
            };
            if flock_free && in_flight == 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "ledger {} did not drain within {:?} (flock_free={flock_free}, in_flight={in_flight})",
                    self.path.display(),
                    timeout
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Wait until every attached Layr process releases `flock(LOCK_SH)` AND `in_flight == 0`.
    pub fn drain(&self, timeout: Duration) -> Result<()> {
        self.wait_until(timeout, true)
    }

    /// Wait ONLY for `in_flight == 0` (used while a long-lived daemon intentionally stays running).
    pub fn wait_in_flight(&self, timeout: Duration) -> Result<()> {
        self.wait_until(timeout, false)
    }

    pub fn in_flight(&self) -> u64 {
        #[cfg(unix)]
        {
            self.ledger().in_flight.load(Acquire)
        }
        #[cfg(not(unix))]
        {
            0
        }
    }

    pub fn reset_leaf(&self) {
        #[cfg(unix)]
        self.ledger().leaf.store(0, Release);
    }

    pub fn read_snapshot(&self) -> HomeSnapshot {
        #[cfg(unix)]
        {
            let l = self.ledger();
            let (mut banks, mut net_ops) = ([[0u64; Cost::COUNT]; Bank::COUNT], [[0u64; NetOp::COUNT]; Bank::COUNT]);
            for b in 0..Bank::COUNT {
                for c in 0..Cost::COUNT {
                    banks[b][c] = l.cells[b][c].load(Acquire);
                }
                for o in 0..NetOp::COUNT {
                    net_ops[b][o] = l.net_ops[b][o].load(Acquire);
                }
            }
            HomeSnapshot { leaf_hash: l.leaf.load(Acquire), banks, net_ops }
        }
        #[cfg(not(unix))]
        {
            HomeSnapshot::default()
        }
    }
}

impl Drop for LedgerHandle {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            let _ = libc::munmap(self.ptr.cast(), size_of::<Ledger>());
        }
        let _ = fs::remove_file(&self.path);
    }
}

/// Complete snapshot of one `LAYR_HOME`'s mmap ledger (all 4 role banks + `NetOp` counts + root leaf).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeSnapshot {
    pub leaf_hash: u64,
    pub banks: [[u64; Cost::COUNT]; Bank::COUNT],
    pub net_ops: [[u64; NetOp::COUNT]; Bank::COUNT],
}

impl Default for HomeSnapshot {
    fn default() -> Self {
        Self { leaf_hash: 0, banks: [[0u64; Cost::COUNT]; Bank::COUNT], net_ops: [[0u64; NetOp::COUNT]; Bank::COUNT] }
    }
}

impl HomeSnapshot {
    pub fn get(&self, bank: Bank, c: Cost) -> u64 {
        self.banks[bank as usize][c as usize]
    }
    pub fn get_total(&self, c: Cost) -> u64 {
        (0..Bank::COUNT).map(|b| self.banks[b][c as usize]).sum()
    }
    pub fn net_op_total(&self, op: NetOp) -> u64 {
        (0..Bank::COUNT).map(|b| self.net_ops[b][op as usize]).sum()
    }
    pub fn total_cost_snapshot(&self) -> CostSnapshot {
        CostSnapshot(
            Cost::ALL
                .iter()
                .filter_map(|&c| {
                    let v = self.get_total(c);
                    (v > 0).then_some((c, v))
                })
                .collect(),
        )
    }

    /// Checked monotonic delta `self - earlier` (fails loudly if any counter moved backwards).
    pub fn checked_delta(&self, earlier: &Self) -> Result<Self> {
        let mut out = Self { leaf_hash: self.leaf_hash, ..Default::default() };
        for b in 0..Bank::COUNT {
            for c in 0..Cost::COUNT {
                out.banks[b][c] = self.banks[b][c]
                    .checked_sub(earlier.banks[b][c])
                    .with_context(|| format!("ledger counter reset on bank {b} cost {:?}", Cost::ALL[c]))?;
            }
            for o in 0..NetOp::COUNT {
                out.net_ops[b][o] = self.net_ops[b][o]
                    .checked_sub(earlier.net_ops[b][o])
                    .with_context(|| format!("ledger NetOp reset on bank {b} op {:?}", NetOp::ALL[o]))?;
            }
        }
        Ok(out)
    }
}

// =============================================================================
// Compile-Time Validated Closed Cost Vector Types (Zero Comparison DSL)
// =============================================================================

/// One budgeted meter entry in a contract row (zero is implied; Substrate meters are forbidden).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cell {
    Flat { cost: Cost, val: u64 },
    Grows { cost: Cost, n: u64, n2: u64 },
    Debt { cost: Cost, n: u64, n2: u64, issue: &'static str },
}

impl Cell {
    pub const fn flat(cost: Cost, val: u64) -> Self {
        assert!(is_budgeted(cost), "Substrate meter cannot appear in a contract row");
        assert!(val > 0, "zero is implied in a closed vector; omit zero meters");
        Self::Flat { cost, val }
    }
    pub const fn grows(cost: Cost, n: u64, n2: u64) -> Self {
        assert!(is_budgeted(cost), "Substrate meter cannot appear in a contract row");
        assert!(n > 0 && n < n2, "grows(n, n2) requires 0 < n < n2; use flat for constant cost");
        assert!(n2 <= n * 2, "n2 > 2*n is superlinear; use debt(n, n2, \"#issue\")");
        Self::Grows { cost, n, n2 }
    }
    pub const fn debt(cost: Cost, n: u64, n2: u64, issue: &'static str) -> Self {
        assert!(is_budgeted(cost), "Substrate meter cannot appear in a contract row");
        assert!(n > 0 && n2 > n * 2, "debt is only for superlinear n2 > 2*n with n > 0");
        assert!(!issue.is_empty(), "debt requires a non-empty tracking issue ID");
        Self::Debt { cost, n, n2, issue }
    }
    pub const fn cost(self) -> Cost {
        match self {
            Self::Flat { cost, .. } | Self::Grows { cost, .. } | Self::Debt { cost, .. } => cost,
        }
    }
    pub const fn expected(self, doubled: bool) -> u64 {
        match self {
            Self::Flat { val, .. } => val,
            Self::Grows { n, n2, .. } | Self::Debt { n, n2, .. } => {
                if doubled {
                    n2
                } else {
                    n
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireMetric {
    Sent,
    Received,
}

macro_rules! simple_cell {
    ($name:ident, $key:ident, $ty:ty, $validate:ident, $dup_msg:literal) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name {
            Flat { $key: $ty, val: u64 },
            Grows { $key: $ty, n: u64, n2: u64 },
        }
        impl $name {
            pub const fn flat($key: $ty, val: u64) -> Self {
                assert!(val > 0, "zero is implied; omit it");
                Self::Flat { $key, val }
            }
            pub const fn grows($key: $ty, n: u64, n2: u64) -> Self {
                assert!(n > 0 && n < n2 && n2 <= n * 2, "grows requires 0 < n < n2 <= 2*n");
                Self::Grows { $key, n, n2 }
            }
            pub const fn $key(self) -> $ty {
                match self {
                    Self::Flat { $key, .. } | Self::Grows { $key, .. } => $key,
                }
            }
            pub const fn expected(self, doubled: bool) -> u64 {
                match self {
                    Self::Flat { val, .. } => val,
                    Self::Grows { n, n2, .. } => {
                        if doubled {
                            n2
                        } else {
                            n
                        }
                    }
                }
            }
        }
        pub const fn $validate(xs: &[$name]) {
            let mut i = 0;
            while i < xs.len() {
                let mut j = i + 1;
                while j < xs.len() {
                    assert!(xs[i].$key() as u16 != xs[j].$key() as u16, $dup_msg);
                    j += 1;
                }
                i += 1;
            }
        }
    };
}

simple_cell!(NetOpCell, op, NetOp, validate_net_ops, "duplicate NetOp in contract row");
simple_cell!(WireCell, metric, WireMetric, validate_wire, "duplicate WireMetric in contract row");

pub const fn validate_cells(cells: &[Cell]) {
    let mut i = 0;
    while i < cells.len() {
        let mut j = i + 1;
        while j < cells.len() {
            assert!(cells[i].cost() as u16 != cells[j].cost() as u16, "duplicate Cost meter in contract row");
            j += 1;
        }
        i += 1;
    }
}

/// Declarative, non-bypassable functional witness (compile-time const data, never a closure).
#[derive(Clone, Copy, Debug)]
pub enum Want {
    Exact(&'static str),
    Contains(&'static str),
    Int(i64),
    Bool(bool),
    NonEmpty,
    WorldN,
    WorldNPlus(i64),
    LenEqN,
    LenAtLeastN,
    LenEq(usize),
    LenAtLeast(usize),
}

#[derive(Clone, Copy, Debug)]
pub enum Witness {
    Exit(i32),
    Json(&'static str, Want),
    Stdout(Want),
    Stderr(Want),
    FileExists(&'static str),
    FileAbsent(&'static str),
    FileContains(&'static str, &'static str),
}

/// Host capability required by a contract row (zero exemptions — every row runs in its lane).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Requires {
    Any,
    TrustedCtime,
    UntrustedCtime,
    Fuse,
    LinuxOnly,
    LinuxNodeRoot,
}

const fn validate_want(w: Want) {
    match w {
        Want::Exact(s) | Want::Contains(s) => assert!(!s.is_empty(), "Want::Exact/Contains cannot match an empty string"),
        Want::LenAtLeast(k) => assert!(k > 0, "Want::LenAtLeast(0) is vacuous; require k >= 1"),
        _ => {}
    }
}

pub const fn validate_witnesses(ws: &[Witness]) {
    assert!(!ws.is_empty(), "contract row must declare at least one non-Exit Witness");
    let (mut has_functional, mut i) = (false, 0);
    while i < ws.len() {
        match ws[i] {
            Witness::Exit(_) => {}
            Witness::Json(_, want) | Witness::Stdout(want) | Witness::Stderr(want) => {
                validate_want(want);
                has_functional = true;
            }
            Witness::FileExists(rel) | Witness::FileAbsent(rel) => {
                assert!(!rel.is_empty(), "FileExists/FileAbsent path must be non-empty");
                has_functional = true;
            }
            Witness::FileContains(rel, needle) => {
                assert!(!rel.is_empty() && !needle.is_empty(), "FileContains path and needle must be non-empty");
                has_functional = true;
            }
        }
        i += 1;
    }
    assert!(has_functional, "contract row cannot rely solely on Witness::Exit; assert a real outcome");
}

// =============================================================================
// Runtime Closed-Vector & Witness Evaluation
// =============================================================================

/// Validate one `Tight` byte metric: `0 < measured <= budget <= measured * 9/8 + 64`.
pub fn check_tight(label: &str, measured: u64, budget: u64, errors: &mut Vec<String>) {
    if measured == 0 {
        errors.push(format!("{label}: Tight budget={budget} requires measured > 0, got 0"));
        return;
    }
    let max_budget = measured.saturating_add(measured / 8).saturating_add(64);
    if measured > budget {
        errors.push(format!("{label}: regression measured={measured} > budget={budget}"));
    } else if budget > max_budget {
        errors.push(format!("{label}: loose budget={budget} > allowed max {max_budget} (measured={measured})"));
    }
}

/// Validate a closed cost vector for one role bank (`default_procs` is `1` for primary bank, `0` elsewhere).
pub fn check_bank(
    label: &str,
    snap: &HomeSnapshot,
    bank: Bank,
    cells: &[Cell],
    doubled: bool,
    default_procs: u64,
    errors: &mut Vec<String>,
) {
    for &c in Cost::ALL {
        if !is_budgeted(c) {
            continue;
        }
        let measured = snap.get(bank, c);
        match cells.iter().find(|cell| cell.cost() == c) {
            None => {
                let want = if c == Cost::LayrProcs { default_procs } else { 0 };
                if measured != want {
                    errors.push(format!("{label}.{c:?}: unlisted (expected {want}), got {measured}"));
                }
            }
            Some(cell) => {
                let budget = cell.expected(doubled);
                match cost_kind(c) {
                    CostKind::Exact if measured != budget => {
                        errors.push(format!("{label}.{c:?}: exact mismatch measured={measured} != expected={budget}"));
                    }
                    CostKind::Tight => check_tight(&format!("{label}.{c:?}"), measured, budget, errors),
                    _ => {}
                }
            }
        }
    }
}

/// Global CoW substrate invariant: on CoW filesystems, ZERO bytes may fall back to copy.
pub fn check_substrate_global(label: &str, snap: &HomeSnapshot, cow_fs: bool, errors: &mut Vec<String>) {
    if cow_fs && snap.get_total(Cost::CopyFallbackBytes) > 0 {
        errors.push(format!(
            "{label}: CoW filesystem fell back to copying {} bytes (ReflinkFiles={})",
            snap.get_total(Cost::CopyFallbackBytes),
            snap.get_total(Cost::ReflinkFiles)
        ));
    }
}

pub fn check_net_ops(label: &str, snap: &HomeSnapshot, ops: &[NetOpCell], doubled: bool, errors: &mut Vec<String>) {
    for &op in NetOp::ALL {
        let measured = snap.net_op_total(op);
        let expected = ops.iter().find(|c| c.op() == op).map_or(0, |c| c.expected(doubled));
        if measured != expected {
            errors.push(format!("{label}.ops.{op:?}: measured={measured} != expected={expected}"));
        }
    }
}

pub fn check_wire(label: &str, stats: WireStats, wire: &[WireCell], total_ops: u64, doubled: bool, errors: &mut Vec<String>) {
    let cap = total_ops.saturating_mul(3).saturating_add(8).max(16);
    if stats.connects > cap {
        errors.push(format!("{label}.wire.Connects: {} > cap {cap} (total_ops={total_ops})", stats.connects));
    }
    for (metric, measured) in [(WireMetric::Sent, stats.sent), (WireMetric::Received, stats.received)] {
        match wire.iter().find(|c| c.metric() == metric) {
            None if measured != 0 => errors.push(format!("{label}.wire.{metric:?}: unlisted (expected 0), got {measured}")),
            Some(cell) => check_tight(&format!("{label}.wire.{metric:?}"), measured, cell.expected(doubled), errors),
            None => {}
        }
    }
}

fn check_want_str(label: &str, actual: &str, want: Want, errors: &mut Vec<String>) {
    match want {
        Want::Exact(s) if actual.trim() != s => errors.push(format!("{label}: expected exact {s:?}, got {actual:?}")),
        Want::Contains(s) if !actual.contains(s) => errors.push(format!("{label}: expected to contain {s:?}, got {actual:?}")),
        Want::NonEmpty if actual.trim().is_empty() => errors.push(format!("{label}: expected non-empty output")),
        Want::Exact(_) | Want::Contains(_) | Want::NonEmpty => {}
        other => errors.push(format!("{label}: unsupported Want::{other:?} for string witness")),
    }
}

fn check_want_json(label: &str, val: &serde_json::Value, want: Want, world_n: usize, errors: &mut Vec<String>) {
    let n = world_n as i64;
    let len_of = |v: &serde_json::Value| v.as_array().map(Vec::len).or_else(|| v.as_object().map(serde_json::Map::len));
    match want {
        Want::Exact(s) if val.as_str() != Some(s) => errors.push(format!("{label}: expected {s:?}, got {val}")),
        Want::Contains(s) if !val.as_str().is_some_and(|a| a.contains(s)) => {
            errors.push(format!("{label}: missing {s:?} in {val}"))
        }
        Want::Int(x) if val.as_i64() != Some(x) => errors.push(format!("{label}: expected {x}, got {val}")),
        Want::Bool(b) if val.as_bool() != Some(b) => errors.push(format!("{label}: expected {b}, got {val}")),
        Want::NonEmpty
            if val.is_null()
                || val.as_bool() == Some(false)
                || val.as_str().is_some_and(|s| s.trim().is_empty())
                || len_of(val) == Some(0) =>
        {
            errors.push(format!("{label}: expected non-empty JSON value, got {val}"));
        }
        Want::WorldN if val.as_i64() != Some(n) => errors.push(format!("{label}: expected WorldN={n}, got {val}")),
        Want::WorldNPlus(off) if val.as_i64() != Some(n + off) => {
            errors.push(format!("{label}: expected WorldN+{off}={}, got {val}", n + off))
        }
        Want::LenEqN if len_of(val) != Some(world_n) => errors.push(format!("{label}: expected len=={world_n}, got {val}")),
        Want::LenAtLeastN if !len_of(val).is_some_and(|l| l >= world_n) => {
            errors.push(format!("{label}: expected len>={world_n}, got {val}"))
        }
        Want::LenEq(k) if len_of(val) != Some(k) => errors.push(format!("{label}: expected len=={k}, got {val}")),
        Want::LenAtLeast(k) if !len_of(val).is_some_and(|l| l >= k) => {
            errors.push(format!("{label}: expected len>={k}, got {val}"))
        }
        _ => {}
    }
}

fn resolve_witness_path(work_dir: &Path, rel: &str) -> PathBuf {
    let mut out = work_dir.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Evaluate all declarative `Witness` entries against the command outcome and workspace root.
pub fn check_witnesses(out: &Outcome, work_dir: &Path, ws: &[Witness], world_n: usize, errors: &mut Vec<String>) {
    let want_exit = ws
        .iter()
        .find_map(|w| match *w {
            Witness::Exit(c) => Some(c),
            _ => None,
        })
        .unwrap_or(0);
    if out.status_code != Some(want_exit) {
        errors.push(format!(
            "exit code: expected {want_exit}, got {:?}\nstdout: {}\nstderr: {}",
            out.status_code, out.stdout, out.stderr
        ));
    }
    let parsed_json = ws.iter().any(|w| matches!(w, Witness::Json(..))).then(|| out.json_value());
    for w in ws {
        match *w {
            Witness::Exit(_) => {}
            Witness::Stdout(want) => check_want_str("stdout", &out.stdout, want, errors),
            Witness::Stderr(want) => check_want_str("stderr", &out.stderr, want, errors),
            Witness::FileExists(rel) if !resolve_witness_path(work_dir, rel).exists() => {
                errors.push(format!("expected file '{rel}' to exist"))
            }
            Witness::FileAbsent(rel) if resolve_witness_path(work_dir, rel).exists() => {
                errors.push(format!("expected file '{rel}' to be absent"))
            }
            Witness::FileContains(rel, needle) => match fs::read_to_string(resolve_witness_path(work_dir, rel)) {
                Ok(t) if t.contains(needle) => {}
                Ok(t) => errors.push(format!("file '{rel}' missing {needle:?}, got {t:?}")),
                Err(e) => errors.push(format!("read witness file '{rel}': {e}")),
            },
            Witness::Json(ptr, want) => match parsed_json.as_ref().unwrap() {
                Ok(root) => match root.pointer(ptr) {
                    Some(v) => check_want_json(&format!("json({ptr})"), v, want, world_n, errors),
                    None => errors.push(format!("json pointer {ptr:?} missing in {root}")),
                },
                Err(e) => errors.push(format!("witness JSON parse failed: {e:#}")),
            },
            Witness::FileExists(_) | Witness::FileAbsent(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tight_band_rejects_zero_under_budget_and_loose_ceilings() {
        let mut errs = Vec::new();
        check_tight("ok", 1000, 1100, &mut errs);
        assert!(errs.is_empty(), "{errs:?}");
        for (label, m, b) in [("zero", 0, 50), ("regress", 1000, 999), ("loose", 1000, 2000)] {
            errs.clear();
            check_tight(label, m, b, &mut errs);
            assert_eq!(errs.len(), 1, "{label} must fail");
        }
        let d = Cell::debt(Cost::ObjectReads, 4, 16, "#999");
        assert_eq!((d.cost(), d.expected(false), d.expected(true)), (Cost::ObjectReads, 4, 16));
    }

    #[test]
    fn ledger_roundtrip_flock_and_delta_checks() {
        let sb = crate::Sandbox::new("ledger-unit").unwrap();
        let h = LedgerHandle::create(sb.home()).unwrap();
        h.drain(Duration::from_secs(1)).unwrap();
        let s0 = h.read_snapshot();
        assert_eq!((s0.leaf_hash, s0.get(Bank::Cli, Cost::DbOpens)), (0, 0));
    }
}
