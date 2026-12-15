use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
pub use layr_objects::cost::{Cost, CostSnapshot};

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
    pub fn check(self, cost: Cost, a: u64, b: u64) -> std::result::Result<(), String> {
        match self {
            Self::Const if b == a => Ok(()),
            Self::Const => Err(format!("{cost:?}: expected Const (b == a), got a={a}, b={b}")),
            Self::Sublinear { max_delta } if b <= a.saturating_add(max_delta) => Ok(()),
            Self::Sublinear { max_delta } => Err(format!(
                "{cost:?}: expected Sublinear (b <= a + {max_delta}), got a={a}, b={b}"
            )),
            Self::Linear { slack } if b <= a.saturating_mul(2).saturating_add(slack) => Ok(()),
            Self::Linear { slack } => Err(format!(
                "{cost:?}: expected Linear (b <= 2*a + {slack}), got a={a}, b={b}"
            )),
        }
    }
}

/// Compare `actual` against a golden `.cost.json` file stored next to the scenario.
/// Zero-valued entries are stripped when normalizing both snapshots so hand-written
/// `"X": 0` matches omitted zeros. When `UPDATE_EXPECT=1`, writes atomically via
/// temp file + rename.
pub fn assert_cost_golden(golden_path: &Path, actual: &CostSnapshot) -> Result<()> {
    assert_cost_golden_with_update(
        golden_path,
        actual,
        crate::TestConfig::current().update_expect,
    )
}

pub fn assert_cost_golden_with_update(
    golden_path: &Path,
    actual: &CostSnapshot,
    update: bool,
) -> Result<()> {
    use std::io::Write;
    let norm_actual = normalize_snapshot(actual);
    if update {
        let parent = golden_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let json = format!("{}\n", serde_json::to_string_pretty(&norm_actual)?);
        let tmp = parent.join(format!(
            ".golden-{}-{}.tmp",
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        ));
        let res = (|| -> Result<()> {
            let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            f.write_all(json.as_bytes())?;
            drop(f);
            fs::rename(&tmp, golden_path)?;
            Ok(())
        })();
        if let Err(err) = res {
            let _ = fs::remove_file(&tmp);
            return Err(err)
                .with_context(|| format!("write golden cost {}", golden_path.display()));
        }
        return Ok(());
    }
    let raw = fs::read_to_string(golden_path).with_context(|| {
        format!(
            "missing golden cost file {} (run with UPDATE_EXPECT=1 to create)",
            golden_path.display()
        )
    })?;
    let parsed: CostSnapshot = serde_json::from_str(&raw)
        .with_context(|| format!("parse golden cost {}", golden_path.display()))?;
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

/// Assert deterministic bounds on one or more `Cost` counters from a `CostSnapshot`.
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
        let s: &$crate::CostSnapshot = &$snap;
        let mut fails: ::std::vec::Vec<::std::string::String> = ::std::vec::Vec::new();
        $(
            let got: u64 = s.get($crate::Cost::$c);
            let want: u64 = $v;
            if !(got $op want) {
                fails.push(format!(
                    "{:?}: got {got}, expected {} {want}",
                    $crate::Cost::$c,
                    stringify!($op),
                ));
            }
        )*
        if !fails.is_empty() {
            panic!(
                "cost contract broken:\n  {}\nfull snapshot:\n{:#?}",
                fails.join("\n  "),
                s
            );
        }
    }};
}

/// Assert algorithmic scaling between snapshots measured at sizes `N` and `2N`.
#[macro_export]
macro_rules! assert_scaling {
    ($a:expr, $b:expr, { $($c:ident : $rule:expr),* $(,)? }) => {{
        let sa: &$crate::CostSnapshot = &$a;
        let sb: &$crate::CostSnapshot = &$b;
        let mut fails: ::std::vec::Vec<::std::string::String> = ::std::vec::Vec::new();
        $(
            let rule: $crate::Scaling = $rule;
            if let Err(msg) = rule.check(
                $crate::Cost::$c,
                sa.get($crate::Cost::$c),
                sb.get($crate::Cost::$c),
            ) {
                fails.push(msg);
            }
        )*
        if !fails.is_empty() {
            panic!(
                "scaling contract broken:\n  {}\nsnapshot(N):\n{:#?}\nsnapshot(2N):\n{:#?}",
                fails.join("\n  "),
                sa,
                sb
            );
        }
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
}
