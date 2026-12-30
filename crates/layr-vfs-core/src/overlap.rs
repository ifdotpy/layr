//! Dirty-event notification, cross-line overlap queries and native `git fsmonitor` v2 query log
//! (ADR-0005).
//!
//! `LayrFS` intercepts every mutation to every mounted `Line`'s upper layer, so each `LineVfs`
//! knows its own dirty paths. `collect_line_overlaps`, `collect_line_who_else` and `FsMonitorLog`
//! answer from those in `O(dirty)`, without scanning 400k-file trees or running OS directory
//! watchers. `OverlapRegistry` tells one listener about each dirty path as it happens.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// Callback invoked on real-time dirty-path events with `(line_name, rel_path, seq)`.
pub type DirtyEventCallback = Arc<dyn Fn(&str, &str, u64) + Send + Sync>;

/// Dirty-event hub shared across all active lines of a process or project.
#[derive(Default)]
pub struct OverlapRegistry {
    seq: AtomicU64,
    /// Whether `listener` is set, read without its lock by every write.
    listening: AtomicBool,
    listener: RwLock<Option<DirtyEventCallback>>,
}

impl std::fmt::Debug for OverlapRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverlapRegistry")
            .field("listening", &self.has_listener())
            .field("seq", &self.dirty_seq())
            .finish()
    }
}

impl OverlapRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sequence number of the last dirty event sent to a listener.
    #[inline]
    pub fn dirty_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn has_listener(&self) -> bool {
        self.listening.load(Ordering::Acquire)
    }

    /// Register or clear the real-time dirty-event callback.
    pub fn set_dirty_listener(&self, cb: Option<DirtyEventCallback>) {
        let mut listener = self.listener.write().unwrap();
        self.listening.store(cb.is_some(), Ordering::Release);
        *listener = cb;
    }

    /// Tell the listener, if any, that `rel_path` of `line_name` changed. Without a listener this
    /// is one atomic load.
    pub fn mark_dirty(&self, line_name: &str, rel_path: &str) {
        if rel_path.is_empty() || !self.has_listener() {
            return;
        }
        // The callback runs outside the lock, so it may replace the listener.
        let cb = self.listener.read().unwrap().clone();
        if let Some(cb) = cb {
            let seq = self.seq.fetch_add(1, Ordering::AcqRel).saturating_add(1);
            cb(line_name, rel_path, seq);
        }
    }
}

#[derive(Default)]
struct FsMonitorInner {
    /// `rel_path -> latest clock tick when path was created/modified/deleted/renamed`
    changes: HashMap<String, u64>,
    /// Clock tick of the last structural reset (`rollback` / `switch_base`).
    reset_clock: u64,
}

/// Per-line native `git fsmonitor` v2 change tracker (`O(dirty)` query time).
pub struct FsMonitorLog {
    generation: u64,
    clock: AtomicU64,
    inner: Mutex<FsMonitorInner>,
}

fn next_fsmonitor_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    (nanos.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (seq << 1)) | 1
}

impl std::fmt::Debug for FsMonitorLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsMonitorLog")
            .field("clock", &self.current_token())
            .finish()
    }
}

impl Default for FsMonitorLog {
    fn default() -> Self {
        Self::new()
    }
}

impl FsMonitorLog {
    pub fn new() -> Self {
        Self {
            generation: next_fsmonitor_generation(),
            clock: AtomicU64::new(1),
            inner: Mutex::default(),
        }
    }

    /// Advance the monotonic clock without adding a user-visible dirty path
    /// (used for managed-link mutations that must still invalidate close tokens).
    #[inline]
    pub fn bump_clock(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::AcqRel).saturating_add(1)
    }

    #[inline]
    pub fn current_token(&self) -> u64 {
        self.clock.load(Ordering::Acquire)
    }

    /// Record a mutation to `rel_path` and advance the monotonic fsmonitor token.
    pub fn record_change(&self, rel_path: &str) -> u64 {
        if rel_path.is_empty() {
            return self.current_token();
        }
        let mut g = self.inner.lock().unwrap();
        let tick = self.bump_clock();
        g.changes.insert(rel_path.to_string(), tick);
        tick
    }

    /// Record mutations to many paths at one clock tick.
    pub fn record_changes<I, S>(&self, paths: I) -> u64
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.record_many(paths, false)
    }

    /// Record a bulk state transition (`rollback` / `switch_base`) touching all previously
    /// dirty and newly active dirty paths.
    pub fn record_reset<I, S>(&self, affected_paths: I) -> u64
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.record_many(affected_paths, true)
    }

    fn record_many(&self, paths: impl IntoIterator<Item = impl Into<String>>, reset: bool) -> u64 {
        let mut g = self.inner.lock().unwrap();
        let tick = self.bump_clock();
        if reset {
            g.reset_clock = tick;
        }
        g.changes.extend(paths.into_iter().map(Into::into).filter(|p: &String| !p.is_empty()).map(|p| (p, tick)));
        tick
    }

    /// Query all paths modified since `token` in `O(dirty)`.
    ///
    /// Returns `(new_token, sorted_changed_paths)`.
    pub fn fsmonitor_since(&self, token: u64) -> (u64, Vec<String>) {
        let (now, out, _) = self.since(token);
        (now, out)
    }

    /// `fsmonitor_since`, and whether the answer is a full one (no token, or one before a reset).
    fn since(&self, token: u64) -> (u64, Vec<String>, bool) {
        let g = self.inner.lock().unwrap();
        let now = self.clock.load(Ordering::Acquire);
        let full = token == 0 || token < g.reset_clock || token > now;
        let mut out: Vec<String> = g
            .changes
            .iter()
            .filter(|&(_path, &tick)| full || tick > token).map(|(path, &_tick)| path.clone())
            .collect();
        out.sort();
        (now, out, full)
    }

    /// Git `fsmonitor--daemon` / hook v2 string token wrapper (`"layr:<gen>:<clock>"`).
    /// `"0"` asks for every recorded path, without `/`: only layr itself sends it (`layr git
    /// fsmonitor` gives Git `/` for any token that is not a position of this generation). Legacy `"layr:<clock>"` tokens, tokens from another mount
    /// generation and tokens older than a reset also get Git's trivial response `/` (everything may
    /// have changed), so a restarted or reset mount never answers for an interval it lost.
    pub fn fsmonitor_query_v2(&self, token: &str) -> (String, Vec<String>) {
        let parsed = fsmonitor_position(token.trim()).filter(|(g, _)| *g == self.generation).map_or(0, |(_, clock)| clock);
        let (new_tok, mut paths, full) = self.since(parsed);
        if full && token.trim() != "0" { paths.insert(0, "/".into()); }
        (format!("layr:{}:{new_tok}", self.generation), paths)
    }
}

/// A change log position `layr:<generation>:<clock>`, in decimal digits. Any other form is not
/// a position.
pub fn fsmonitor_position(token: &str) -> Option<(u64, u64)> {
    let (generation, clock) = token.strip_prefix("layr:")?.split_once(':')?;
    let number = |s: &str| s.bytes().all(|b| b.is_ascii_digit()).then(|| s.parse().ok()).flatten();
    Some((number(generation)?, number(clock)?))
}

/// Compute `path -> sibling lines` overlaps for `cur` against `siblings` (`(line_name, LineVfs)`).
pub fn collect_line_overlaps(
    cur: Option<&crate::LineVfs>,
    mut siblings: Vec<(String, Arc<crate::LineVfs>)>,
) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut overlaps = std::collections::BTreeMap::new();
    let Some(dirty) = cur.and_then(|c| c.open_dirty_paths()) else { return overlaps; };
    siblings.sort_by(|a, b| a.0.cmp(&b.0));
    for p in dirty {
        let sibs: Vec<String> = siblings.iter()
            .filter(|&(_name, v)| v.who_else_snapshot(&p).is_some_and(|(_, d)| d)).map(|(name, _v)| name.clone())
            .collect();
        if !sibs.is_empty() { overlaps.insert(p, sibs); }
    }
    overlaps
}

/// Collect `(covered_lines, dirty_lines, lower_by_line)` for `rel_path` across mounted lines.
pub fn collect_line_who_else(
    lines: impl IntoIterator<Item = (String, Arc<crate::LineVfs>)>,
    rel_path: &str,
) -> (Vec<String>, Vec<String>, std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>) {
    let (mut covered, mut dirty, mut lower_by_line) = (Vec::new(), Vec::new(), std::collections::BTreeMap::new());
    for (name, vfs) in lines {
        if let Some((lower, is_dirty)) = vfs.who_else_snapshot(rel_path) {
            covered.push(name.clone());
            if is_dirty { dirty.push(name.clone()); }
            lower_by_line.insert(name, lower);
        }
    }
    (covered, dirty, lower_by_line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_well_formed_token_is_a_change_log_position() {
        assert_eq!(fsmonitor_position("layr:3:17"), Some((3, 17)));
        for bad in ["0", "layr:3", "layr:3:", "layr:+3:1", "layr:3:1:2", "layr:-1:2", "git:3:1", " layr:3:1"] {
            assert_eq!(fsmonitor_position(bad), None, "{bad}");
        }
    }

    #[test]
    fn fsmonitor_o_dirty() {
        let log = FsMonitorLog::new();
        let t0 = log.current_token();
        log.record_change("src/main.rs");
        let (t1, changed1) = log.fsmonitor_since(t0);
        assert_eq!(changed1, vec!["src/main.rs"]);

        let (t2, changed2) = log.fsmonitor_since(t1);
        assert!(changed2.is_empty());
        assert_eq!(t1, t2);

        log.record_changes(["src/a.rs", "src/b.rs"]);
        let (_t3, changed3) = log.fsmonitor_since(t2);
        assert_eq!(changed3, vec!["src/a.rs", "src/b.rs"]);

        // Consecutive FsMonitorLogs get distinct non-zero generations even within the same nanosecond.
        let other = FsMonitorLog::new();
        assert_ne!(log.generation, other.generation);
        let (tok, _) = other.fsmonitor_query_v2(&format!("layr:{}:0", log.generation));
        assert!(tok.starts_with(&format!("layr:{}:", other.generation)));
    }

    /// Only a position this log issued, after its last reset, answers for an interval. Anything
    /// else gets Git's trivial response `/`, and `0` gets every recorded path.
    #[test]
    fn fsmonitor_answers_only_for_its_own_positions() {
        let log = FsMonitorLog::new();
        log.record_change("a");
        let (token, _) = log.fsmonitor_query_v2("0");
        assert_eq!(log.fsmonitor_query_v2("0").1, ["a"]);
        log.record_change("b");
        assert_eq!(log.fsmonitor_query_v2(&token).1, ["b"]);
        let generation = log.generation;
        for stale in ["layr:1", "layr:x:1", &format!("layr:{}:1", generation + 1), &format!("layr:{generation}:999")] {
            assert_eq!(log.fsmonitor_query_v2(stale).1[0], "/", "{stale}");
        }
        log.record_reset(["c"]);
        assert_eq!(log.fsmonitor_query_v2(&token).1, ["/", "a", "b", "c"]);
    }

    #[test]
    fn dirty_listener_receives_monotonic_seq_until_it_is_cleared() {
        let reg = Arc::new(OverlapRegistry::new());
        // Without a listener nothing is sent or counted.
        reg.mark_dirty("line-a", "src/before.rs");
        assert_eq!(reg.dirty_seq(), 0);

        let observed: Arc<Mutex<Vec<(String, String, u64)>>> = Arc::default();
        let (reg_cb, obs_cb) = (reg.clone(), observed.clone());
        reg.set_dirty_listener(Some(Arc::new(move |line, path, seq| {
            obs_cb.lock().unwrap().push((line.to_string(), path.to_string(), seq));
            // The callback may use the registry, even to clear itself, without a deadlock.
            assert_eq!(reg_cb.dirty_seq(), seq);
            if seq == 3 { reg_cb.set_dirty_listener(None); }
        })));

        reg.mark_dirty("line-a", "src/lib.rs");
        reg.mark_dirty("line-a", "");
        reg.mark_dirty("line-b", "src/lib.rs");
        reg.mark_dirty("line-a", "src/lib.rs");
        reg.mark_dirty("line-a", "src/after.rs");

        assert_eq!(reg.dirty_seq(), 3);
        let event = |line: &str, seq| (line.to_string(), "src/lib.rs".to_string(), seq);
        assert_eq!(*observed.lock().unwrap(), [event("line-a", 1), event("line-b", 2), event("line-a", 3)]);
    }
}
