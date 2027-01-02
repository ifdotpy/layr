//! Deterministic `mtime` invariant (ADR-0005).
//!
//! - Unmodified files served from read-only lower `Layer`s report
//!   `min(entry_mtime, baseline_mtime)` (strictly `<= cache_baseline_mtime`).
//! - Files created or modified in the `Line`'s upper dirty layer receive real
//!   wall-clock `mtime` (and strictly `> baseline_mtime` when wall-clock time
//!   equals or lags the baseline so build tools never miss a dirty edit).

use std::{
    sync::atomic::{
        AtomicI64,
        Ordering::{Acquire, Release},
    },
    time::{SystemTime, UNIX_EPOCH},
};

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
        Self { baseline_mtime: AtomicI64::new(baseline_mtime), default_lower_mtime: AtomicI64::new(baseline_mtime) }
    }

    #[inline]
    pub fn baseline_mtime(&self) -> i64 {
        self.baseline_mtime.load(Acquire)
    }

    /// Update the baseline mtime (e.g., when a newer warm `Cache` is attached).
    #[inline]
    pub fn set_baseline_mtime(&self, baseline: i64) {
        self.baseline_mtime.store(baseline, Release);
        self.default_lower_mtime.store(baseline, Release);
    }

    /// Compute deterministic `(secs, nsec)` for an unmodified read-only lower-layer entry.
    ///
    /// Always at or below `(baseline_mtime, 0)`; an older entry keeps its nanoseconds.
    #[inline]
    pub fn lower_mtime(&self, entry: (i64, u32)) -> (i64, u32) {
        let baseline = self.baseline_mtime.load(Acquire);
        let effective = if entry > (0, 0) { entry } else { (self.default_lower_mtime.load(Acquire), 0) };
        effective.min((baseline, 0))
    }

    /// Compute real wall-clock `mtime` `(secs, nsec)` for a newly dirtied upper file.
    ///
    /// Every lower entry reports at most `(baseline, 0)`, so the wall clock is strictly newer
    /// whenever it is past that instant (the baseline is normally seconds in the past). Only a
    /// baseline at or ahead of the clock gets the next representable tick after it, so a dirty
    /// edit is never older than the warm cache and never more than that tick in the future.
    #[inline]
    pub fn upper_mtime(&self) -> (i64, u32) {
        let now = wall_clock_now();
        now.max((self.baseline_mtime.load(Acquire), 1))
    }
}

/// Current wall-clock time in nanoseconds since the Unix epoch.
#[inline]
pub fn wall_clock_ns() -> u64 {
    time_ns(wall_clock_now())
}

/// `(secs, nsec)` as nanoseconds since the Unix epoch (0 before it).
pub fn time_ns((secs, nsec): (i64, u32)) -> u64 {
    u64::try_from(secs).map_or(0, |s| s.saturating_mul(1_000_000_000).saturating_add(u64::from(nsec)))
}

/// Nanoseconds since the Unix epoch as `(secs, nsec)`.
pub fn ns_time(ns: u64) -> (i64, u32) {
    ((ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as u32)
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

        // Older lower file keeps its own timestamp, nanoseconds included (<= baseline)
        assert_eq!(policy.lower_mtime((1_600_000_000, 7)), (1_600_000_000, 7));
        // Newer lower file is clamped to baseline
        assert_eq!(policy.lower_mtime((1_800_000_000, 5)), (baseline, 0));
        assert_eq!(policy.lower_mtime((baseline, 5)), (baseline, 0));
        // Zero lower mtime uses default (<= baseline)
        assert!(policy.lower_mtime((0, 0)) <= (baseline, 0));
        // 1970 + 5 ns is a time of its own, not a missing one.
        assert_eq!(policy.lower_mtime((0, 5)), (0, 5));

        // Dirty upper file reports real wall-clock time > baseline
        assert!(policy.upper_mtime() > (baseline, 0));
    }

    /// A baseline in the current second never pushes a write into the next second: the write is
    /// newer than every lower entry and not newer than the clock read after it.
    #[test]
    fn upper_is_newer_than_lower_and_never_in_the_future() {
        let (now, _) = wall_clock_now();
        let policy = MtimePolicy::new(now);
        let upper = policy.upper_mtime();
        assert!(upper > policy.lower_mtime((now + 5, 0)));
        assert!(upper <= wall_clock_now().max((now, 1)));
        // A baseline ahead of the clock gets only the next tick after it.
        assert_eq!(MtimePolicy::new(now + 100).upper_mtime(), (now + 100, 1));
    }
}
