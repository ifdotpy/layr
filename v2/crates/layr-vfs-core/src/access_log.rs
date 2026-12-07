//! VFS-native access recording (`VfsAccessRecorder` / `VfsAccessTrace`).
//!
//! Captures exact positive regular-file reads, negative `ENOENT` lookups, and
//! `readdir` listings directly inside [`crate::LineVfs`] / [`crate::ProjectVfs`]
//! with zero `seccomp-ptrace` overhead on both Linux FUSE3 and macOS FSKit.
//!
//! When no recording session is active, [`VfsAccessRecorder::is_active`] executes
//! a single relaxed atomic load (~0 ns overhead, zero locks, zero allocations).

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

/// Exact filesystem access trace captured natively inside `LineVfs` / `ProjectVfs`
/// during a recording session (e.g. `layr run --memo`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VfsAccessTrace {
    /// Workspace-relative regular file paths read during the session (e.g. `"src/lib.rs"`).
    pub read_files: BTreeSet<String>,
    /// Workspace-relative paths whose `lookup` returned `ENOENT` (negative lookup soundness).
    pub enoent_paths: BTreeSet<String>,
    /// Workspace-relative directories enumerated via `readdir` (`""` represents the root dir).
    pub read_dirs: BTreeSet<String>,
}

/// Lock-free-when-idle VFS access recorder supporting concurrent overlapping sessions.
#[derive(Debug)]
pub struct VfsAccessRecorder {
    active: AtomicBool,
    next_session_id: AtomicU64,
    sessions: Mutex<Vec<(u64, VfsAccessTrace)>>,
}

impl Default for VfsAccessRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl VfsAccessRecorder {
    /// Create a new idle [`VfsAccessRecorder`].
    pub fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            next_session_id: AtomicU64::new(1),
            sessions: Mutex::new(Vec::new()),
        }
    }

    /// Fast-path check whether any recording session is currently active.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Begin a new recording session and return its unique monotonic session ID.
    ///
    /// Multiple sessions may overlap concurrently; each session receives all events
    /// recorded between its `begin_session` and `end_session` calls independently.
    pub fn begin_session(&self) -> u64 {
        let id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let mut sessions = self.sessions.lock().unwrap();
        sessions.push((id, VfsAccessTrace::default()));
        self.active.store(true, Ordering::Release);
        id
    }

    /// End recording session `id`, removing it and returning its captured [`VfsAccessTrace`].
    ///
    /// Returns `None` if `id` is unknown or was already ended. Clears `active` once the
    /// last active session ends.
    pub fn end_session(&self, id: u64) -> Option<VfsAccessTrace> {
        let mut sessions = self.sessions.lock().unwrap();
        let pos = sessions.iter().position(|(sid, _)| *sid == id)?;
        let (_, trace) = sessions.swap_remove(pos);
        if sessions.is_empty() {
            self.active.store(false, Ordering::Release);
        }
        Some(trace)
    }

    /// Record a regular-file read for `rel_path` in all active sessions.
    pub fn record_read(&self, rel_path: &str) {
        if !self.is_active() {
            return;
        }
        let Some(norm) = normalize_access_path(rel_path, false) else {
            return;
        };
        let mut sessions = self.sessions.lock().unwrap();
        for (_, trace) in sessions.iter_mut() {
            if !trace.read_files.contains(&norm) {
                trace.read_files.insert(norm.clone());
            }
        }
    }

    /// Record a negative lookup (`ENOENT`) for `rel_path` in all active sessions.
    pub fn record_enoent(&self, rel_path: &str) {
        if !self.is_active() {
            return;
        }
        let Some(norm) = normalize_access_path(rel_path, false) else {
            return;
        };
        let mut sessions = self.sessions.lock().unwrap();
        for (_, trace) in sessions.iter_mut() {
            if !trace.enoent_paths.contains(&norm) {
                trace.enoent_paths.insert(norm.clone());
            }
        }
    }

    /// Record a directory listing (`readdir`) for `rel_path` in all active sessions.
    ///
    /// Root directory inputs (`""`, `"/"`, `"."`, `"./"`) normalize to `""`.
    pub fn record_readdir(&self, rel_path: &str) {
        if !self.is_active() {
            return;
        }
        let Some(norm) = normalize_access_path(rel_path, true) else {
            return;
        };
        let mut sessions = self.sessions.lock().unwrap();
        for (_, trace) in sessions.iter_mut() {
            if !trace.read_dirs.contains(&norm) {
                trace.read_dirs.insert(norm.clone());
            }
        }
    }
}

/// Normalize a workspace-relative path for access tracing.
///
/// - Strips leading/trailing `/` and redundant `.` segments.
/// - Rejects `..` traversal components.
/// - Skips `.git` internal noise (while preserving `.gitignore`, `.github`, etc.).
/// - Maps root directory (`""`, `"/"`, `"."`) to `Some("")` when `allow_root` is `true`,
///   or `None` otherwise.
fn normalize_access_path(raw: &str, allow_root: bool) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        if seg == ".git" {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return if allow_root {
            Some(String::new())
        } else {
            None
        };
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_normalization_and_git_noise_filtering() {
        let rec = VfsAccessRecorder::new();
        assert!(!rec.is_active());

        // Calls while inactive are ignored and leave recorder inactive.
        rec.record_read("src/ignored.rs");
        rec.record_enoent("missing.rs");
        rec.record_readdir("");
        assert!(!rec.is_active());

        let sid = rec.begin_session();
        assert!(rec.is_active());

        rec.record_read("/src//lib.rs");
        rec.record_read("./README.md/");
        rec.record_read("");
        rec.record_read(".");
        rec.record_read(".git/HEAD");
        rec.record_read("/.git/objects/ab/cd");
        rec.record_read(".gitignore");

        rec.record_enoent("/missing/file.txt");
        rec.record_enoent(".git/index.lock");
        rec.record_enoent("/");

        rec.record_readdir("");
        rec.record_readdir("/");
        rec.record_readdir(".");
        rec.record_readdir("/src/");
        rec.record_readdir(".git");
        rec.record_readdir(".git/refs");

        let trace = rec.end_session(sid).expect("session trace");
        assert!(!rec.is_active());
        assert_eq!(rec.end_session(sid), None);

        assert_eq!(
            trace.read_files,
            BTreeSet::from([
                ".gitignore".to_string(),
                "README.md".to_string(),
                "src/lib.rs".to_string(),
            ])
        );
        assert_eq!(
            trace.enoent_paths,
            BTreeSet::from(["missing/file.txt".to_string()])
        );
        assert_eq!(
            trace.read_dirs,
            BTreeSet::from([String::new(), "src".to_string()])
        );

        // JSON roundtrip on VfsAccessTrace
        let json = serde_json::to_string(&trace).unwrap();
        let decoded: VfsAccessTrace = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, trace);
    }

    #[test]
    fn overlapping_sessions_receive_independent_traces() {
        let rec = VfsAccessRecorder::new();
        assert!(!rec.is_active());

        let s1 = rec.begin_session();
        assert!(rec.is_active());
        rec.record_read("only_s1.rs");

        let s2 = rec.begin_session();
        assert_ne!(s1, s2);
        assert!(rec.is_active());
        rec.record_read("shared.rs");
        rec.record_enoent("shared_missing.rs");
        rec.record_readdir("src");

        let t1 = rec.end_session(s1).expect("trace 1");
        assert!(rec.is_active(), "s2 is still active");

        rec.record_read("only_s2.rs");
        rec.record_enoent("only_s2_missing.rs");
        rec.record_readdir("");

        let t2 = rec.end_session(s2).expect("trace 2");
        assert!(!rec.is_active(), "all sessions ended");

        assert_eq!(
            t1.read_files,
            BTreeSet::from(["only_s1.rs".to_string(), "shared.rs".to_string()])
        );
        assert_eq!(
            t1.enoent_paths,
            BTreeSet::from(["shared_missing.rs".to_string()])
        );
        assert_eq!(t1.read_dirs, BTreeSet::from(["src".to_string()]));

        assert_eq!(
            t2.read_files,
            BTreeSet::from(["only_s2.rs".to_string(), "shared.rs".to_string()])
        );
        assert_eq!(
            t2.enoent_paths,
            BTreeSet::from([
                "only_s2_missing.rs".to_string(),
                "shared_missing.rs".to_string(),
            ])
        );
        assert_eq!(
            t2.read_dirs,
            BTreeSet::from([String::new(), "src".to_string()])
        );
    }
}
