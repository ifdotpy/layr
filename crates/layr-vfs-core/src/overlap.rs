//! `O(dirty)` live overlap radar and native `git fsmonitor` v2 query log (ADR-0005).
//!
//! Because `LayrFS` intercepts every mutation to every mounted `Line`'s upper layer,
//! `OverlapRegistry` and `FsMonitorLog` answer cross-line conflict radar queries and
//! Git fsmonitor queries in `O(dirty)` without scanning 400k-file trees or running OS
//! directory watchers.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// Callback invoked on real-time dirty-path events with `(line_name, rel_path, seq)`.
pub type DirtyEventCallback = Arc<dyn Fn(&str, &str, u64) + Send + Sync>;

struct RegistryInner {
    /// `line_name -> set of dirty relative paths`
    line_to_paths: HashMap<String, HashSet<String>>,
    /// Inverted index: `rel_path -> set of line names touching this path`
    path_to_lines: HashMap<String, HashSet<String>>,
}

/// Process-wide / project-wide `O(dirty)` overlap registry shared across all active lines.
pub struct OverlapRegistry {
    inner: RwLock<RegistryInner>,
    seq: AtomicU64,
    listener: RwLock<Option<DirtyEventCallback>>,
}

impl std::fmt::Debug for OverlapRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.read().unwrap();
        f.debug_struct("OverlapRegistry")
            .field("lines", &g.line_to_paths.len())
            .field("tracked_paths", &g.path_to_lines.len())
            .field("seq", &self.dirty_seq())
            .finish()
    }
}

impl Default for OverlapRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlapRegistry {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(RegistryInner {
                line_to_paths: HashMap::new(),
                path_to_lines: HashMap::new(),
            }),
            seq: AtomicU64::new(0),
            listener: RwLock::new(None),
        }
    }

    /// Return the current monotonic dirty-event sequence number.
    #[inline]
    pub fn dirty_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// Register or clear the real-time dirty-event callback.
    pub fn set_dirty_listener(&self, cb: Option<DirtyEventCallback>) {
        *self.listener.write().unwrap() = cb;
    }

    fn notify_dirty_listener(&self, line_name: &str, rel_path: &str, seq: u64) {
        let cb = self.listener.read().unwrap().clone();
        if let Some(cb) = cb {
            cb(line_name, rel_path, seq);
        }
    }

    /// Record a dirty relative path for `line_name` in `O(1)`.
    pub fn mark_dirty(&self, line_name: &str, rel_path: &str) {
        if rel_path.is_empty() {
            return;
        }
        let seq = {
            let mut g = self.inner.write().unwrap();
            let already_tracked = g
                .line_to_paths
                .get(line_name)
                .map(|paths| paths.contains(rel_path))
                .unwrap_or(false);
            if !already_tracked {
                g.line_to_paths
                    .entry(line_name.to_string())
                    .or_default()
                    .insert(rel_path.to_string());
                g.path_to_lines
                    .entry(rel_path.to_string())
                    .or_default()
                    .insert(line_name.to_string());
            }
            self.seq.fetch_add(1, Ordering::AcqRel).saturating_add(1)
        };
        self.notify_dirty_listener(line_name, rel_path, seq);
    }

    #[cfg(test)]
    pub fn unmark_dirty(&self, line_name: &str, rel_path: &str) {
        if rel_path.is_empty() {
            return;
        }
        let seq = {
            let mut g = self.inner.write().unwrap();
            if let Some(paths) = g.line_to_paths.get_mut(line_name) {
                if paths.remove(rel_path) {
                    if paths.is_empty() {
                        g.line_to_paths.remove(line_name);
                    }
                    if let Some(lines) = g.path_to_lines.get_mut(rel_path) {
                        lines.remove(line_name);
                        if lines.is_empty() {
                            g.path_to_lines.remove(rel_path);
                        }
                    }
                }
            }
            self.seq.fetch_add(1, Ordering::AcqRel).saturating_add(1)
        };
        self.notify_dirty_listener(line_name, rel_path, seq);
    }

    /// Replace the entire dirty path set of `line_name` (used on rollback, switch_base, fork).
    pub fn replace_line_dirty<I, S>(&self, line_name: &str, new_paths: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut g = self.inner.write().unwrap();
        if let Some(old_paths) = g.line_to_paths.remove(line_name) {
            for p in old_paths {
                if let Some(lines) = g.path_to_lines.get_mut(&p) {
                    lines.remove(line_name);
                    if lines.is_empty() {
                        g.path_to_lines.remove(&p);
                    }
                }
            }
        }
        let mut set = HashSet::new();
        for p in new_paths {
            let s = p.into();
            if s.is_empty() {
                continue;
            }
            if set.insert(s.clone()) {
                g.path_to_lines
                    .entry(s)
                    .or_default()
                    .insert(line_name.to_string());
            }
        }
        if !set.is_empty() {
            g.line_to_paths.insert(line_name.to_string(), set);
        }
        self.seq.fetch_add(1, Ordering::AcqRel);
    }

    /// Remove `line_name` completely (e.g. on line removal / unmount).
    pub fn remove_line(&self, line_name: &str) {
        self.replace_line_dirty(line_name, std::iter::empty::<String>());
    }

    #[cfg(test)]
    pub fn dirty_paths_for(&self, line_name: &str) -> Vec<String> {
        let g = self.inner.read().unwrap();
        let mut out: Vec<String> = g
            .line_to_paths
            .get(line_name)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        out.sort();
        out
    }

    /// Return sorted line names that touched `rel_path` or any ancestor directory of `rel_path`
    /// (excluding `exclude_line`): candidates, not confirmed changes (catches renamed directories).
    pub fn lines_for_path(&self, rel_path: &str, exclude_line: Option<&str>) -> Vec<String> {
        let g = self.inner.read().unwrap();
        let mut seen = HashSet::new();
        for probe in std::iter::successors(Some(rel_path), |p| p.rfind('/').map(|i| &p[..i])) {
            if let Some(lines) = g.path_to_lines.get(probe) {
                for l in lines {
                    if Some(l.as_str()) != exclude_line { seen.insert(l.clone()); }
                }
            }
        }
        let mut out: Vec<String> = seen.into_iter().collect();
        out.sort();
        out
    }
}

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
            inner: Mutex::new(FsMonitorInner {
                changes: HashMap::new(),
                reset_clock: 0,
            }),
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
        let tick = self.clock.fetch_add(1, Ordering::AcqRel).saturating_add(1);
        g.changes.insert(rel_path.to_string(), tick);
        tick
    }

    /// Record mutations to many paths at one clock tick.
    pub fn record_changes<I, S>(&self, paths: I) -> u64
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut g = self.inner.lock().unwrap();
        let tick = self.clock.fetch_add(1, Ordering::AcqRel).saturating_add(1);
        for p in paths {
            let s = p.into();
            if !s.is_empty() {
                g.changes.insert(s, tick);
            }
        }
        tick
    }

    /// Record a bulk state transition (`rollback` / `switch_base`) touching all previously
    /// dirty and newly active dirty paths.
    pub fn record_reset<I, S>(&self, affected_paths: I) -> u64
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut g = self.inner.lock().unwrap();
        let tick = self.clock.fetch_add(1, Ordering::AcqRel).saturating_add(1);
        g.reset_clock = tick;
        for p in affected_paths {
            let s = p.into();
            if !s.is_empty() {
                g.changes.insert(s, tick);
            }
        }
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
            .filter_map(|(path, &tick)| {
                if full || tick > token {
                    Some(path.clone())
                } else {
                    None
                }
            })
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
            .filter_map(|(name, v)| v.who_else_snapshot(&p).is_some_and(|(_, d)| d).then(|| name.clone()))
            .collect();
        if !sibs.is_empty() { overlaps.insert(p, sibs); }
    }
    overlaps
}

/// Collect `(covered_lines, dirty_lines, lower_by_line)` for `rel_path` across mounted lines.
pub fn collect_line_who_else<'a>(
    lines: impl IntoIterator<Item = (String, Arc<crate::LineVfs>)>,
    rel_path: &'a str,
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
    fn overlap_radar_and_fsmonitor_o_dirty() {
        let reg = OverlapRegistry::new();
        reg.mark_dirty("a", "src/main.rs");
        reg.mark_dirty("a", "src/shared.rs");
        reg.mark_dirty("b", "src/shared.rs");
        reg.mark_dirty("b", "src/only_b.rs");

        assert_eq!(reg.lines_for_path("src/shared.rs", Some("a")), vec!["b"]);
        assert_eq!(reg.lines_for_path("src/shared.rs", Some("b")), vec!["a"]);
        assert!(reg.lines_for_path("src/main.rs", Some("a")).is_empty());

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
    fn dirty_listener_receives_monotonic_seq_and_queries_registry_without_deadlock() {
        let reg = Arc::new(OverlapRegistry::new());
        assert_eq!(reg.dirty_seq(), 0);

        let observed: Arc<Mutex<Vec<(String, String, u64, Vec<String>, Vec<String>)>>> =
            Arc::new(Mutex::new(Vec::new()));

        let reg_cb = reg.clone();
        let obs_cb = observed.clone();
        reg.set_dirty_listener(Some(Arc::new(move |line, path, seq| {
            let dirty = reg_cb.dirty_paths_for(line);
            let overlaps = reg_cb.lines_for_path(path, Some(line));
            obs_cb
                .lock()
                .unwrap()
                .push((line.to_string(), path.to_string(), seq, dirty, overlaps));
        })));

        reg.mark_dirty("line-a", "src/lib.rs");
        reg.mark_dirty("line-b", "src/lib.rs");
        reg.unmark_dirty("line-a", "src/lib.rs");
        assert_eq!(reg.dirty_seq(), 3);

        // replace_line_dirty also advances seq cleanly.
        reg.replace_line_dirty("line-b", ["src/new.rs"]);
        assert_eq!(reg.dirty_seq(), 4);

        // Clearing listener stops further callbacks while still advancing seq.
        reg.set_dirty_listener(None);
        reg.mark_dirty("line-a", "src/after.rs");
        assert_eq!(reg.dirty_seq(), 5);

        let events = observed.lock().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].0, "line-a");
        assert_eq!(events[0].1, "src/lib.rs");
        assert_eq!(events[0].2, 1);
        assert_eq!(events[0].3, vec!["src/lib.rs".to_string()]);
        assert!(events[0].4.is_empty());

        assert_eq!(events[1].0, "line-b");
        assert_eq!(events[1].1, "src/lib.rs");
        assert_eq!(events[1].2, 2);
        assert_eq!(events[1].3, vec!["src/lib.rs".to_string()]);
        assert_eq!(events[1].4, vec!["line-a".to_string()]);

        assert_eq!(events[2].0, "line-a");
        assert_eq!(events[2].1, "src/lib.rs");
        assert_eq!(events[2].2, 3);
        assert!(events[2].3.is_empty());
        assert_eq!(events[2].4, vec!["line-b".to_string()]);
    }
}
