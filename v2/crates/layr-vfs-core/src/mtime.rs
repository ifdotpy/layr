//! Deterministic `mtime` invariant (ADR-0005).
//!
//! - Unmodified files served from read-only lower `Layer`s report
//!   `min(entry_mtime, baseline_mtime)` (strictly `<= cache_baseline_mtime`).
//! - Files created or modified in the `Line`'s upper dirty layer receive real
//!   wall-clock `mtime` (and strictly `> baseline_mtime` when wall-clock time
//!   equals or lags the baseline so build tools never miss a dirty edit).

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Per-line deterministic `mtime` policy.
#[derive(Debug)]
pub struct MtimePolicy {
    /// Timestamp (Unix seconds) recorded when the attached warm `Cache` was produced.
    baseline_mtime: AtomicI64,
    /// Fallback mtime for lower entries that carry `mtime == 0`.
    default_lower_mtime: AtomicI64,
}

impl MtimePolicy {
    /// Create a new policy with the given warm-cache `baseline_mtime` (Unix seconds).
    pub fn new(baseline_mtime: i64) -> Self {
        Self {
            baseline_mtime: AtomicI64::new(baseline_mtime),
            default_lower_mtime: AtomicI64::new(baseline_mtime),
        }
    }

    pub fn with_default_lower(baseline_mtime: i64, default_lower_mtime: i64) -> Self {
        Self {
            baseline_mtime: AtomicI64::new(baseline_mtime),
            default_lower_mtime: AtomicI64::new(default_lower_mtime.min(baseline_mtime)),
        }
    }

    #[inline]
    pub fn baseline_mtime(&self) -> i64 {
        self.baseline_mtime.load(Ordering::Acquire)
    }

    /// Update the baseline mtime (e.g., when a newer warm `Cache` is attached).
    #[inline]
    pub fn set_baseline_mtime(&self, baseline: i64) {
        self.baseline_mtime.store(baseline, Ordering::Release);
    }

    /// Compute deterministic `mtime` for an unmodified read-only lower-layer entry.
    ///
    /// Always satisfies `result <= self.baseline_mtime()`.
    #[inline]
    pub fn lower_mtime(&self, entry_mtime: i64) -> i64 {
        let baseline = self.baseline_mtime.load(Ordering::Acquire);
        let effective = if entry_mtime > 0 {
            entry_mtime
        } else {
            self.default_lower_mtime.load(Ordering::Acquire)
        };
        effective.min(baseline)
    }

    /// Compute real wall-clock `mtime` `(secs, nsec)` for a newly dirtied upper file.
    ///
    /// When `baseline_mtime` is in the past (the standard warm-cache case), this returns
    /// exact wall-clock time (`secs > baseline`). If the wall clock is within the same
    /// second as or behind `baseline_mtime`, `secs` is clamped to `baseline.saturating_add(1)`
    /// so incremental build tools (`ninja`, `cargo`, `make`) always observe dirty edits as
    /// strictly newer than the warm cache baseline.
    #[inline]
    pub fn upper_mtime(&self) -> (i64, u32) {
        let (now_secs, now_nsec) = wall_clock_now();
        let baseline = self.baseline_mtime.load(Ordering::Acquire);
        if now_secs > baseline {
            (now_secs, now_nsec)
        } else {
            (baseline.saturating_add(1), 0)
        }
    }
}

/// Current wall-clock time as `(unix_secs, subsec_nanos)`.
#[inline]
pub fn wall_clock_now() -> (i64, u32) {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(dur) => (dur.as_secs().min(i64::MAX as u64) as i64, dur.subsec_nanos()),
        Err(_) => (0, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lower_clamped_to_baseline_and_upper_exceeds_baseline() {
        let baseline = 1_700_000_000i64;
        let policy = MtimePolicy::new(baseline);

        // Older lower file keeps its own timestamp (<= baseline)
        assert_eq!(policy.lower_mtime(1_600_000_000), 1_600_000_000);
        // Newer lower file is clamped to baseline
        assert_eq!(policy.lower_mtime(1_800_000_000), baseline);
        // Zero lower mtime uses default (<= baseline)
        assert!(policy.lower_mtime(0) <= baseline);

        // Dirty upper file reports real wall-clock time > baseline
        let (upper_secs, _) = policy.upper_mtime();
        assert!(upper_secs > baseline);
    }

    #[test]
    fn upper_still_strictly_greater_when_baseline_equals_now() {
        let (now, _) = wall_clock_now();
        let policy = MtimePolicy::new(now);
        let (upper_secs, _) = policy.upper_mtime();
        assert!(upper_secs > now);
    }
}
