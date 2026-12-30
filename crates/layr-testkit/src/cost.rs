use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
pub use layr_objects::cost::{Cost, CostSnapshot};

/// Upper ceiling for a bound or slack to count as non-vacuous in runtime cost audits.
const MAX_NON_VACUOUS_BOUND: u64 = 10_000;
const MAX_NON_VACUOUS_NET_REQUESTS_BOUND: u64 = 64;
const MAX_NON_VACUOUS_BYTE_BOUND: u64 = 16 << 20;

/// Process-wide unique audit ID counter so `MeasuredCost` instances sent across threads
/// can never collide with another thread's audit table entries.
static NEXT_AUDIT_ID: AtomicU64 = AtomicU64::new(1);

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::CostSnapshot {}
    impl Sealed for super::MeasuredCost {}
    impl<T: Sealed + ?Sized> Sealed for &T {}
}

/// Unforgeable measured cost snapshot returned by `Cmd::measure()` / `Cmd::measure_any()`.
/// Derefs to `CostSnapshot` for counter inspection, while carrying a private per-invocation
/// audit ID so assertions credit only the exact CLI execution that produced it.
#[derive(Debug)]
pub struct MeasuredCost {
    snap: CostSnapshot,
    net_ops: BTreeSet<String>,
    net_op_counts: BTreeMap<String, u64>,
    audit_id: Option<u64>,
}

impl MeasuredCost {
    pub fn net_ops(&self) -> &BTreeSet<String> {
        &self.net_ops
    }
    pub fn net_op_count(&self, op: &str) -> u64 {
        self.net_op_counts.get(op).copied().unwrap_or(0)
    }
}

impl Deref for MeasuredCost {
    type Target = CostSnapshot;
    fn deref(&self) -> &Self::Target {
        &self.snap
    }
}

impl AsRef<CostSnapshot> for MeasuredCost {
    fn as_ref(&self) -> &CostSnapshot {
        &self.snap
    }
}

/// Sealed trait allowing `assert_cost!` / `assert_scaling!` to accept both plain
/// `CostSnapshot` (never credited in audits) and `MeasuredCost` (credited by unique ID).
#[doc(hidden)]
pub trait CostAssertionArg: sealed::Sealed {
    fn cost_snapshot(&self) -> &CostSnapshot;
    fn cost_audit_id(&self) -> Option<u64>;
}

impl CostAssertionArg for CostSnapshot {
    fn cost_snapshot(&self) -> &CostSnapshot {
        self
    }
    fn cost_audit_id(&self) -> Option<u64> {
        None
    }
}

impl CostAssertionArg for MeasuredCost {
    fn cost_snapshot(&self) -> &CostSnapshot {
        &self.snap
    }
    fn cost_audit_id(&self) -> Option<u64> {
        self.audit_id
    }
}

impl<T: CostAssertionArg + ?Sized> CostAssertionArg for &T {
    fn cost_snapshot(&self) -> &CostSnapshot {
        (**self).cost_snapshot()
    }
    fn cost_audit_id(&self) -> Option<u64> {
        (**self).cost_audit_id()
    }
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub enum CostOp {
    Eq,
    Le,
    Ge,
    Lt,
    Gt,
}

impl CostOp {
    #[doc(hidden)]
    pub fn from_token(tok: &str) -> Self {
        match tok {
            "==" => Self::Eq,
            "<=" => Self::Le,
            ">=" => Self::Ge,
            "<" => Self::Lt,
            ">" => Self::Gt,
            other => panic!("unsupported cost comparison operator: {other}"),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "==",
            Self::Le => "<=",
            Self::Ge => ">=",
            Self::Lt => "<",
            Self::Gt => ">",
        }
    }

    fn eval(self, got: u64, want: u64) -> bool {
        match self {
            Self::Eq => got == want,
            Self::Le => got <= want,
            Self::Ge => got >= want,
            Self::Lt => got < want,
            Self::Gt => got > want,
        }
    }

    fn is_non_vacuous(self, cost: Cost, want: u64) -> bool {
        if cost == Cost::CliInvocations {
            return false;
        }
        let max_bound = if cost == Cost::NetRequests {
            MAX_NON_VACUOUS_NET_REQUESTS_BOUND
        } else if matches!(
            cost,
            Cost::NetBytesSent
                | Cost::NetBytesReceived
                | Cost::ObjectBytesWritten
                | Cost::ObjectBytesHashed
                | Cost::ObjectBytesTranscoded
                | Cost::BytesHashed
                | Cost::CopyFallbackBytes
        ) {
            MAX_NON_VACUOUS_BYTE_BOUND
        } else {
            MAX_NON_VACUOUS_BOUND
        };
        match self {
            Self::Eq | Self::Gt => true,
            Self::Le | Self::Lt => want < max_bound,
            Self::Ge => want >= 1,
        }
    }
}

#[derive(Default)]
struct CostAuditState {
    active: bool,
    measured: HashMap<u64, (String, CostSnapshot, BTreeSet<String>)>,
    verified: BTreeSet<String>,
    verified_net_ops: BTreeSet<String>,
}

thread_local! {
    static COST_AUDIT: RefCell<CostAuditState> = RefCell::new(CostAuditState::default());
}

/// Begin recording real runtime-verified CLI cost contracts on this thread.
pub fn begin_cost_audit() {
    COST_AUDIT.with(|a| {
        let mut s = a.borrow_mut();
        s.active = true;
        s.measured.clear();
        s.verified.clear();
        s.verified_net_ops.clear();
    });
}

/// Finish the active cost audit and return the set of CLI leaf command paths that actually
/// executed via `layr` and passed at least one non-vacuous `assert_cost!` or `assert_scaling!`.
pub fn finish_cost_audit() -> BTreeSet<String> {
    COST_AUDIT.with(|a| {
        let mut s = a.borrow_mut();
        s.active = false;
        s.measured.clear();
        s.verified_net_ops.clear();
        std::mem::take(&mut s.verified)
    })
}

fn finish_net_cost_audit() -> BTreeSet<String> {
    COST_AUDIT.with(|a| {
        let mut s = a.borrow_mut();
        s.active = false;
        s.measured.clear();
        s.verified.clear();
        std::mem::take(&mut s.verified_net_ops)
    })
}

/// Derive the exact network operation tag (`"<group>/<op>"`) from `tests/it/costs_net/<group>/<op>.rs`.
pub fn net_op_from_cost_file(file: &str) -> String {
    let norm = file.replace('\\', "/");
    let rel = norm
        .split_once("/costs_net/")
        .map(|(_, rest)| rest)
        .unwrap_or_else(|| panic!("cost::net_contract must be called from tests/it/costs_net/**, got {file}"));
    let stem = rel.strip_suffix(".rs").unwrap_or_else(|| panic!("net contract caller must be a .rs file, got {file}"));
    assert!(stem.split('/').count() == 2, "costs_net file must be <group>/<op>.rs, got {stem}");
    stem.to_string()
}

/// Execute one network operation's contract. Derives `"<group>/<op>"` from `Location::caller().file()`,
/// runs `f` in a fresh `Sandbox`, and asserts that the real `layr` binary executed that exact `NetOp`
/// over the network (`NetRequests >= 1`, `NetBytesSent + NetBytesReceived >= 1`) and passed
/// non-vacuous `assert_cost!` bounds on `NetRequests` and `NetBytes*`/`NetObjects*`.
#[track_caller]
pub fn net_contract(f: impl FnOnce(&crate::Sandbox)) {
    let loc = std::panic::Location::caller();
    let expected = net_op_from_cost_file(loc.file());
    let sb = crate::Sandbox::new(&format!("net-{}", expected.replace('/', "-"))).expect("create net contract sandbox");
    begin_cost_audit();
    f(&sb);
    let verified = finish_net_cost_audit();
    assert!(
        verified.contains(&expected),
        "net contract at {} did not execute and assert non-vacuous NetRequests + NetBytes*/NetObjects* bounds for exact NetOp `{expected}`; verified={verified:?}",
        loc.file()
    );
}

/// Derive the exact CLI leaf path from a `tests/it/costs/<cmd>[/<subcmd>].rs` caller path.
/// `_self.rs` maps to its parent command (for executable non-leaf commands like `layr review <id>`).
pub fn leaf_from_cost_file(file: &str) -> String {
    let norm = file.replace('\\', "/");
    let rel = norm
        .split_once("/costs/")
        .map(|(_, rest)| rest)
        .unwrap_or_else(|| panic!("cost::contract must be called from tests/it/costs/**, got {file}"));
    let stem = rel.strip_suffix(".rs").unwrap_or_else(|| panic!("cost contract caller must be a .rs file, got {file}"));
    let mut parts: Vec<String> = stem.split('/').map(|seg| seg.replace('_', "-")).collect();
    if parts.last().map(String::as_str) == Some("-self") {
        parts.pop();
    }
    assert!(!parts.is_empty(), "empty leaf path derived from {file}");
    parts.join(" ")
}

/// Execute one leaf command's cost contract. Uses `#[track_caller]` to derive the exact leaf path
/// from the file's location in `tests/it/costs/`, runs `f` inside a fresh `Sandbox` with runtime
/// cost auditing active, and asserts that the exact leaf executed through the real `layr` binary
/// and passed at least one non-vacuous `assert_cost!` or `assert_scaling!` bound.
#[track_caller]
pub fn contract(f: impl FnOnce(&crate::Sandbox)) {
    let loc = std::panic::Location::caller();
    let expected = leaf_from_cost_file(loc.file());
    let sb = crate::Sandbox::new(&format!("cost-{}", expected.replace(' ', "-"))).expect("create cost contract sandbox");
    begin_cost_audit();
    f(&sb);
    let verified = finish_cost_audit();
    assert!(
        verified.contains(&expected),
        "cost contract at {} did not execute and assert a non-vacuous cost bound for exact leaf `{expected}`; verified={verified:?}",
        loc.file()
    );
}

pub(crate) fn record_measured(
    snap: CostSnapshot,
    net_ops: BTreeSet<String>,
    net_op_counts: BTreeMap<String, u64>,
    top_cmd: &str,
    eligible: bool,
) -> MeasuredCost {
    let audit_id = if eligible && snap.get(Cost::CliInvocations) >= 1 && !top_cmd.is_empty() {
        COST_AUDIT.with(|a| {
            let mut s = a.borrow_mut();
            if !s.active {
                return None;
            }
            let id = NEXT_AUDIT_ID.fetch_add(1, Ordering::Relaxed);
            s.measured.insert(id, (top_cmd.to_string(), snap.clone(), net_ops.clone()));
            Some(id)
        })
    } else {
        None
    };
    MeasuredCost { snap, net_ops, net_op_counts, audit_id }
}

/// Validate all cost bounds (panicking on violation) and, when at least one bound is
/// non-vacuous and `arg` is a real `MeasuredCost` from the active audit, credit its command.
#[doc(hidden)]
pub fn check_and_record_cost<T: CostAssertionArg>(arg: &T, checks: &[(Cost, CostOp, u64)]) {
    let s = arg.cost_snapshot();
    let mut fails = Vec::new();
    let (mut has_real_bound, mut has_net_req, mut has_net_volume) = (false, false, false);
    for &(cost, op, want) in checks {
        if op.is_non_vacuous(cost, want) {
            has_real_bound = true;
            if cost == Cost::NetRequests && matches!(op, CostOp::Eq | CostOp::Le | CostOp::Lt) {
                has_net_req = true;
            }
            if matches!(cost, Cost::NetBytesSent | Cost::NetBytesReceived | Cost::NetObjectsSent | Cost::NetObjectsReceived) {
                has_net_volume = true;
            }
        }
        let got = s.get(cost);
        if !op.eval(got, want) {
            fails.push(format!("{cost:?}: got {got}, expected {} {want}", op.as_str()));
        }
    }
    if !fails.is_empty() {
        panic!("cost contract broken:\n  {}\nfull snapshot:\n{:#?}", fails.join("\n  "), s);
    }
    if !has_real_bound || s.get(Cost::CliInvocations) == 0 {
        return;
    }
    if let Some(id) = arg.cost_audit_id() {
        COST_AUDIT.with(|a| {
            let mut st = a.borrow_mut();
            if st.active
                && let Some((cmd, stored, ops)) = st.measured.get(&id)
                && stored == s
            {
                let (cmd, ops) = (cmd.clone(), ops.clone());
                st.verified.insert(cmd);
                if has_net_req
                    && has_net_volume
                    && s.get(Cost::NetRequests) >= 1
                    && s.get(Cost::NetBytesSent).saturating_add(s.get(Cost::NetBytesReceived)) >= 1
                {
                    st.verified_net_ops.extend(ops);
                }
            }
        });
    }
}

/// Validate all scaling rules (panicking on violation) and, when at least one rule is
/// non-vacuous and `a`/`b` are two distinct `MeasuredCost`s of the same command, credit it.
#[doc(hidden)]
pub fn check_and_record_scaling<A: CostAssertionArg, B: CostAssertionArg>(a: &A, b: &B, checks: &[(Cost, Scaling)]) {
    let (sa, sb) = (a.cost_snapshot(), b.cost_snapshot());
    let mut fails = Vec::new();
    let mut has_real_scaling = false;
    for &(cost, rule) in checks {
        if cost != Cost::CliInvocations && rule.is_non_vacuous() {
            has_real_scaling = true;
        }
        if let Err(msg) = rule.check(cost, sa.get(cost), sb.get(cost)) {
            fails.push(msg);
        }
    }
    if !fails.is_empty() {
        panic!("scaling contract broken:\n  {}\nsnapshot(N):\n{:#?}\nsnapshot(2N):\n{:#?}", fails.join("\n  "), sa, sb);
    }
    if !has_real_scaling || sa.get(Cost::CliInvocations) == 0 || sb.get(Cost::CliInvocations) == 0 {
        return;
    }
    if let (Some(ia), Some(ib)) = (a.cost_audit_id(), b.cost_audit_id())
        && ia != ib
    {
        COST_AUDIT.with(|audit| {
            let mut st = audit.borrow_mut();
            if st.active
                && let (Some((ca, sta, _)), Some((cb, stb, _))) = (st.measured.get(&ia), st.measured.get(&ib))
                && ca == cb
                && sta == sa
                && stb == sb
            {
                let cmd = ca.clone();
                st.verified.insert(cmd);
            }
        });
    }
}

/// Scaling rule comparing cost counters between input sizes `N` and `2N`.
#[derive(Clone, Copy, Debug)]
pub enum Scaling {
    /// Must remain identical (`b == a`), proving O(1) independent of N.
    Const,
    /// Delta bounded by `max_delta` (`b <= a + max_delta`), e.g. O(log N) tree path.
    Sublinear { max_delta: u64 },
    /// At most proportional to 2x input (`b <= 2 * a + slack`), proving <= O(N).
    Linear { slack: u64 },
}

impl Scaling {
    #[doc(hidden)]
    pub fn is_non_vacuous(self) -> bool {
        match self {
            Self::Const => true,
            Self::Sublinear { max_delta } => max_delta < MAX_NON_VACUOUS_BOUND,
            Self::Linear { slack } => slack < MAX_NON_VACUOUS_BOUND,
        }
    }

    pub fn check(self, cost: Cost, a: u64, b: u64) -> std::result::Result<(), String> {
        match self {
            Self::Const if b == a => Ok(()),
            Self::Const => Err(format!("{cost:?}: expected Const (b == a), got a={a}, b={b}")),
            Self::Sublinear { max_delta } if b <= a.saturating_add(max_delta) => Ok(()),
            Self::Sublinear { max_delta } => {
                Err(format!("{cost:?}: expected Sublinear (b <= a + {max_delta}), got a={a}, b={b}"))
            }
            Self::Linear { slack } if b <= a.saturating_mul(2).saturating_add(slack) => Ok(()),
            Self::Linear { slack } => Err(format!("{cost:?}: expected Linear (b <= 2*a + {slack}), got a={a}, b={b}")),
        }
    }
}

/// Compare `actual` against a golden `.cost.json` file stored next to the scenario.
/// Zero-valued entries are stripped when normalizing both snapshots so hand-written
/// `"X": 0` matches omitted zeros. When `UPDATE_EXPECT=1`, writes atomically via
/// temp file + rename.
pub fn assert_cost_golden(golden_path: &Path, actual: &CostSnapshot) -> Result<()> {
    assert_cost_golden_with_update(golden_path, actual, crate::TestConfig::current().update_expect)
}

pub fn assert_cost_golden_with_update(golden_path: &Path, actual: &CostSnapshot, update: bool) -> Result<()> {
    let norm_actual = normalize_snapshot(actual);
    if update {
        let json = format!("{}\n", serde_json::to_string_pretty(&norm_actual)?);
        crate::atomic_write_text(golden_path, &json).with_context(|| format!("write golden cost {}", golden_path.display()))?;
        return Ok(());
    }
    let raw = fs::read_to_string(golden_path)
        .with_context(|| format!("missing golden cost file {} (run with UPDATE_EXPECT=1 to create)", golden_path.display()))?;
    let parsed: CostSnapshot =
        serde_json::from_str(&raw).with_context(|| format!("parse golden cost {}", golden_path.display()))?;
    let expected = normalize_snapshot(&parsed);
    if expected != norm_actual {
        bail!(
            "cost golden mismatch at {}\nexpected: {:#?}\nactual:   {:#?}\n(run with UPDATE_EXPECT=1 if intentional)",
            golden_path.display(),
            expected,
            norm_actual
        );
    }
    Ok(())
}

fn normalize_snapshot(s: &CostSnapshot) -> CostSnapshot {
    CostSnapshot(s.0.iter().filter(|&(_, &v)| v > 0).map(|(&k, &v)| (k, v)).collect())
}

/// Assert deterministic bounds on one or more `Cost` counters from a `CostSnapshot` or `MeasuredCost`.
///
/// Example:
/// ```ignore
/// assert_cost!(cost, {
///     FilesHashed == 0,
///     ObjectsWritten == 0,
///     SqlStatements <= 30,
/// });
/// ```
#[macro_export]
macro_rules! assert_cost {
    ($snap:expr, { $($c:ident $op:tt $v:expr),* $(,)? }) => {{
        $crate::cost::check_and_record_cost(
            &$snap,
            &[$(($crate::Cost::$c, $crate::cost::CostOp::from_token(stringify!($op)), $v as u64)),*],
        );
    }};
}

/// Assert algorithmic scaling between snapshots measured at sizes `N` and `2N`.
#[macro_export]
macro_rules! assert_scaling {
    ($a:expr, $b:expr, { $($c:ident : $rule:expr),* $(,)? }) => {{
        $crate::cost::check_and_record_scaling(
            &$a,
            &$b,
            &[$(($crate::Cost::$c, $rule)),*],
        );
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn assert_cost_and_scaling_work_deterministically() {
        let mut a = BTreeMap::new();
        a.insert(Cost::FilesHashed, 1);
        a.insert(Cost::SqlStatements, 10);
        a.insert(Cost::ObjectsWritten, 3);
        let sa = CostSnapshot(a);

        let mut b = BTreeMap::new();
        b.insert(Cost::FilesHashed, 1);
        b.insert(Cost::SqlStatements, 10);
        b.insert(Cost::ObjectsWritten, 4);
        let sb = CostSnapshot(b);

        assert_cost!(sa, { FilesHashed == 1, SqlStatements <= 10, CopyFallbackFiles == 0 });
        assert_scaling!(sa, sb, {
            FilesHashed: Scaling::Const,
            SqlStatements: Scaling::Const,
            ObjectsWritten: Scaling::Sublinear { max_delta: 2 },
        });
    }

    #[test]
    #[should_panic(expected = "cost contract broken")]
    fn assert_cost_panics_on_violation() {
        let mut a = BTreeMap::new();
        a.insert(Cost::FilesHashed, 2);
        let sa = CostSnapshot(a);
        assert_cost!(sa, { FilesHashed == 0 });
    }

    #[test]
    #[should_panic(expected = "scaling contract broken")]
    fn assert_scaling_panics_on_violation() {
        let mut a = BTreeMap::new();
        a.insert(Cost::SqlStatements, 10);
        let mut b = BTreeMap::new();
        b.insert(Cost::SqlStatements, 25);
        assert_scaling!(CostSnapshot(a), CostSnapshot(b), { SqlStatements: Scaling::Const });
    }

    #[test]
    fn golden_handles_zero_normalization_mismatch_and_atomic_update() {
        let sb = crate::Sandbox::new("cost-golden").unwrap();
        let golden = sb.dir().join("sample.cost.json");
        let mut map = BTreeMap::new();
        map.insert(Cost::FilesHashed, 1);
        let snap = CostSnapshot(map);

        // Missing golden fails loudly.
        assert!(assert_cost_golden_with_update(&golden, &snap, false).is_err());

        // Atomic update writes golden, then check passes.
        assert_cost_golden_with_update(&golden, &snap, true).unwrap();
        assert_cost_golden_with_update(&golden, &snap, false).unwrap();

        // Explicit zero in hand-written golden normalizes identically to omitted zero.
        fs::write(&golden, "{\"FilesHashed\": 1, \"ObjectsWritten\": 0}\n").unwrap();
        assert_cost_golden_with_update(&golden, &snap, false).unwrap();

        // Mismatch fails loudly.
        let mut diff = BTreeMap::new();
        diff.insert(Cost::FilesHashed, 2);
        assert!(assert_cost_golden_with_update(&golden, &CostSnapshot(diff), false).is_err());
    }

    #[test]
    fn runtime_cost_audit_rejects_vacuous_forged_and_colliding_bypasses() {
        let mut raw_map = BTreeMap::new();
        raw_map.insert(Cost::CliInvocations, 1);
        raw_map.insert(Cost::DbOpens, 4);
        let fabricated_identical = CostSnapshot(raw_map.clone());
        let zero_const: u64 = 0;

        begin_cost_audit();
        let m_trust = record_measured(CostSnapshot(raw_map.clone()), BTreeSet::new(), BTreeMap::new(), "trust", true);
        let m_sys = record_measured(CostSnapshot(raw_map.clone()), BTreeSet::new(), BTreeMap::new(), "sys", true);
        let m_trust2 = record_measured(CostSnapshot(raw_map.clone()), BTreeSet::new(), BTreeMap::new(), "trust", true);

        // 1. Default and fabricated-identical CostSnapshots have no audit ID -> NOT credited
        let fake = CostSnapshot::default();
        assert_cost!(fake, { DbOpens == 0 });
        assert_cost!(fabricated_identical, { DbOpens <= 10 });
        assert_scaling!(fabricated_identical, m_trust, { DbOpens: Scaling::Const });
        // 2. Vacuous >= 0 (including computed 0 + 0), absurd <= 10_000 / u64::MAX, sentinel CliInvocations -> NOT credited
        assert_cost!(m_trust, { DbOpens >= zero_const });
        assert_cost!(m_trust, { DbOpens <= 10_000 });
        assert_cost!(m_trust, { DbOpens <= u64::MAX });
        assert_cost!(m_trust, { CliInvocations == 1 });
        // 3. Self-scaling (same audit ID), cross-command scaling, absurd slack, sentinel scaling -> NOT credited
        assert_scaling!(m_trust, m_trust, { DbOpens: Scaling::Const });
        assert_scaling!(m_trust, m_sys, { DbOpens: Scaling::Const });
        assert_scaling!(m_trust, m_trust2, { DbOpens: Scaling::Linear { slack: 10_000 } });
        assert_scaling!(m_trust, m_trust2, { CliInvocations: Scaling::Const });
        assert!(finish_cost_audit().is_empty(), "vacuous/forged/mismatched assertions must never credit a command");

        // 4. Unique measurement identity: identical counters for `trust` and `sys` credit ONLY `trust` when asserting `m_trust`!
        begin_cost_audit();
        let m_trust = record_measured(CostSnapshot(raw_map.clone()), BTreeSet::new(), BTreeMap::new(), "trust", true);
        let _m_sys_identical = record_measured(CostSnapshot(raw_map.clone()), BTreeSet::new(), BTreeMap::new(), "sys", true);
        assert_cost!(m_trust, { DbOpens <= 10 });
        let verified = finish_cost_audit();
        assert!(verified.contains("trust"));
        assert!(!verified.contains("sys"), "asserting on `trust` must NEVER credit `sys` with identical counters");

        // 5. Cross-thread MeasuredCost uses process-wide unique IDs and never collides with another thread's audit!
        let foreign_map = raw_map.clone();
        let foreign = std::thread::spawn(move || {
            begin_cost_audit();
            let m = record_measured(CostSnapshot(foreign_map), BTreeSet::new(), BTreeMap::new(), "why", true);
            let _ = finish_cost_audit();
            m
        })
        .join()
        .unwrap();
        begin_cost_audit();
        let _local = record_measured(CostSnapshot(raw_map), BTreeSet::new(), BTreeMap::new(), "trust", true);
        assert_cost!(foreign, { DbOpens <= 10 });
        assert!(finish_cost_audit().is_empty(), "cross-thread MeasuredCost must never collide with local audit IDs");

        // 6. Net contract requires an upper bound (==, <=, <) on NetRequests; >= 1 alone must not credit.
        let mut net_map = BTreeMap::new();
        net_map.insert(Cost::CliInvocations, 1);
        net_map.insert(Cost::NetRequests, 2);
        net_map.insert(Cost::NetBytesSent, 64);
        let ops: BTreeSet<String> = ["git/fetch".to_string()].into_iter().collect();
        begin_cost_audit();
        let m_net = record_measured(CostSnapshot(net_map), ops, BTreeMap::new(), "pull", true);
        assert_cost!(m_net, { NetRequests >= 1, NetBytesSent >= 1 });
        assert!(finish_net_cost_audit().is_empty(), "unbounded NetRequests >= 1 must not satisfy net_contract");
    }
}
