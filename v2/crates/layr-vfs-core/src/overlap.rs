//! `O(dirty)` live overlap radar and native `git fsmonitor` v2 query log (ADR-0005).
//!
//! Because `LayrFS` intercepts every mutation to every mounted `Line`'s upper layer,
//! `OverlapRegistry` and `FsMonitorLog` answer cross-line conflict radar queries and
//! Git fsmonitor queries in `O(dirty)` without scanning 400k-file trees or running OS
//! directory watchers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

struct RegistryInner {
    /// `line_name -> set of dirty relative paths`
    line_to_paths: HashMap<String, HashSet<String>>,
    /// Inverted index: `rel_path -> set of line names touching this path`
    path_to_lines: HashMap<String, HashSet<String>>,
}

/// Process-wide / project-wide `O(dirty)` overlap registry shared across all active lines.
pub struct OverlapRegistry {
    inner: RwLock<RegistryInner>,
}

impl std::fmt::Debug for OverlapRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.read().unwrap();
        f.debug_struct("OverlapRegistry")
            .field("lines", &g.line_to_paths.len())
            .field("tracked_paths", &g.path_to_lines.len())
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
        }
    }

    /// Record a dirty relative path for `line_name` in `O(1)`.
    pub fn mark_dirty(&self, line_name: &str, rel_path: &str) {
        if rel_path.is_empty() {
            return;
        }
        let mut g = self.inner.write().unwrap();
        let inserted = g
            .line_to_paths
            .entry(line_name.to_string())
            .or_default()
            .insert(rel_path.to_string());
        if inserted {
            g.path_to_lines
                .entry(rel_path.to_string())
                .or_default()
                .insert(line_name.to_string());
        }
    }

    /// Remove a path from `line_name`'s dirty set in `O(1)`.
    pub fn unmark_dirty(&self, line_name: &str, rel_path: &str) {
        let mut g = self.inner.write().unwrap();
        if let Some(paths) = g.line_to_paths.get_mut(line_name) {
            if paths.remove(rel_path) {
                if let Some(lines) = g.path_to_lines.get_mut(rel_path) {
                    lines.remove(line_name);
                    if lines.is_empty() {
                        g.path_to_lines.remove(rel_path);
                    }
                }
            }
        }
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
    }

    /// Remove `line_name` completely (e.g. on line removal / unmount).
    pub fn remove_line(&self, line_name: &str) {
        self.replace_line_dirty(line_name, std::iter::empty::<String>());
    }

    /// Sorted dirty paths currently tracked for `line_name`.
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

    /// Compute overlapping dirty files between `line_name` and all other active lines
    /// strictly in `O(dirty_files_in_this_line)`.
    ///
    /// Returns deterministically sorted `Vec<(other_line_name, sorted_overlapping_paths)>`.
    pub fn overlaps_for(&self, line_name: &str) -> Vec<(String, Vec<String>)> {
        let g = self.inner.read().unwrap();
        let my_paths = match g.line_to_paths.get(line_name) {
            Some(p) if !p.is_empty() => p,
            _ => return Vec::new(),
        };

        let mut by_other: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for path in my_paths {
            if let Some(lines) = g.path_to_lines.get(path) {
                for other in lines {
                    if other != line_name {
                        by_other
                            .entry(other.clone())
                            .or_default()
                            .push(path.clone());
                    }
                }
            }
        }

        by_other
            .into_iter()
            .map(|(other, mut paths)| {
                paths.sort();
                (other, paths)
            })
            .collect()
    }

    /// Return all paths currently touched by 2 or more lines (`path -> sorted line names`).
    pub fn all_overlaps(&self) -> BTreeMap<String, Vec<String>> {
        let g = self.inner.read().unwrap();
        let mut out = BTreeMap::new();
        for (path, lines) in &g.path_to_lines {
            if lines.len() >= 2 {
                let mut sorted: Vec<String> = lines.iter().cloned().collect();
                sorted.sort();
                out.insert(path.clone(), sorted);
            }
        }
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
    clock: AtomicU64,
    inner: Mutex<FsMonitorInner>,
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
            clock: AtomicU64::new(1),
            inner: Mutex::new(FsMonitorInner {
                changes: HashMap::new(),
                reset_clock: 0,
            }),
        }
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

    /// Record multiple mutated paths under one clock tick (e.g. `rename(from, to)`).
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
        let g = self.inner.lock().unwrap();
        let now = self.clock.load(Ordering::Acquire);
        let full = token == 0 || token < g.reset_clock;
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
        (now, out)
    }

    /// Git `fsmonitor--daemon` / hook v2 string token wrapper (`"layr:<u64>"`).
    pub fn fsmonitor_query_v2(&self, token: &str) -> (String, Vec<String>) {
        let parsed = token
            .trim()
            .strip_prefix("layr:")
            .unwrap_or(token.trim())
            .parse::<u64>()
            .unwrap_or(0);
        let (new_tok, paths) = self.fsmonitor_since(parsed);
        (format!("layr:{new_tok}"), paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_radar_and_fsmonitor_o_dirty() {
        let reg = OverlapRegistry::new();
        reg.mark_dirty("a", "src/main.rs");
        reg.mark_dirty("a", "src/shared.rs");
        reg.mark_dirty("b", "src/shared.rs");
        reg.mark_dirty("b", "src/only_b.rs");

        assert_eq!(
            reg.overlaps_for("a"),
            vec![("b".to_string(), vec!["src/shared.rs".to_string()])]
        );
        assert_eq!(
            reg.overlaps_for("b"),
            vec![("a".to_string(), vec!["src/shared.rs".to_string()])]
        );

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
    }
}
