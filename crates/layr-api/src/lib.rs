//! Lightweight, dependency-minimal typed machine contract for Layr v2 CLI (`--json`) and MCP.
//!
//! Only depends on `serde` and `serde_json` so external tools (Layr Studio, editors, agent
//! orchestrators) can consume Layr's structured responses without pulling in core storage or VFS crates.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Monotonic major schema version for `layr-api` DTOs.
pub const API_MAJOR: u32 = 1;
/// Layr release version compiled into this `layr-api` crate.
pub const RELEASE: &str = env!("CARGO_PKG_VERSION");

// =============================================================================
// Status & working copy
// =============================================================================

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Conflicted,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileStatus {
    pub path: String,
    pub layer: String,
    pub kind: FileChangeKind,
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactCommit {
    pub oid: String,
    pub subject: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointBrief {
    pub epoch: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckBrief {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictHunk {
    pub path: String,
    /// 1-based start line of the conflict marker block in the merged file.
    pub line: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<String>,
    pub ours: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base: Vec<String>,
    pub theirs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusReport {
    pub line: String,
    pub layer_heads: BTreeMap<String, String>,
    pub changes_by_layer: BTreeMap<String, Vec<FileStatus>>,
    /// Local lines touching each dirty path. Includes work committed ahead of main.
    pub overlaps: BTreeMap<String, Vec<String>>,
    /// Subset of overlaps with only committed changes, without confirmed working edits.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unlanded_overlaps: BTreeMap<String, Vec<String>>,
    /// Sibling lines inactive >7d that also touch dirty paths (folded unless `--all-overlaps`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_overlap_lines: Vec<String>,
    /// Overlapping native lines shown only because they have no recorded write activity (run
    /// `layr sys sweep` to record it). Every other signal says they are inactive >7d.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unrecorded_overlap_lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncovered_lines: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub head_has_conflicts: bool,
    /// Public paths committed on this line ahead of `main` (not yet landed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unlanded_paths: Vec<String>,
    /// Number of commits on this line ahead of `merge_base(main, @)`.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub base_ahead: usize,
    /// Up to 3 newest commits on this line ahead of `merge_base(main, @)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ahead_commits: Vec<CompactCommit>,
    /// Number of commits `main` has advanced since this line's merge base.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub base_behind: usize,
    /// Most recent 1ms working-copy checkpoint saved on this line, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_checkpoint: Option<CheckpointBrief>,
    /// Latest check results recorded directly on this line's HEAD commit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks_at_head: Vec<CheckBrief>,
    /// Computed 0-2 suggested next actions based on exact line state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next: Vec<String>,
    /// Warning when native Git `HEAD` in this line drifted from Layr's recorded `main` head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_head_warning: Option<String>,
    /// Why `status` of a live LayrFS line read every file instead of the host's dirty set.
    /// The result is still exact; only its cost grew with the tree size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_scan_reason: Option<String>,
}

// =============================================================================
// Exact-state reads (`layr show <rev>:<path>`, `layr blame --rev`)
// =============================================================================

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileEncoding {
    Utf8,
    Base64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileAtRev {
    pub oid: String,
    pub layer: String,
    pub path: String,
    pub encoding: FileEncoding,
    pub content: String,
    pub byte_len: usize,
    #[serde(default)]
    pub is_symlink: bool,
    /// True when content was capped by `max_bytes` / range limits.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlameRow {
    /// Full origin commit OID (40-char Git SHA-1 or 64-char private ObjectId), or `"unknown"` when unresolved.
    pub oid: String,
    pub author: String,
    /// 1-based line number in the target file.
    pub line: usize,
    pub text: String,
    /// True if history stopped before this line's origin could be established.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unresolved: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlameAtRev {
    pub oid: String,
    pub layer: String,
    pub path: String,
    pub rows: Vec<BlameRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated_reason: Option<String>,
}

// =============================================================================
// Pre-edit live overlap radar (`layr status <path>`)
// =============================================================================

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WhoElseSource {
    /// Unsaved in a live LayrFS line: touched in its live set and different from its head.
    Live,
    /// Confirmed by inspecting the single target path in the sibling line's working directory.
    WorkingTree,
    /// Committed on a sibling line, ahead of `merge_base(main, line)` and not yet landed.
    Unlanded,
    /// Path belongs to an open or queued change targeting `main`.
    Queued,
    /// From the sibling line's last persisted `status` snapshot (`dirty_paths_json`).
    LastStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WhoElseEntry {
    pub line: String,
    pub source: WhoElseSource,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WhoElseReport {
    pub path: String,
    pub active_line: String,
    pub matches: Vec<WhoElseEntry>,
    /// Sibling lines that were neither live-mounted nor directly readable on disk (offline/unmounted),
    /// so callers can distinguish "confirmed clean" from "incomplete coverage".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncovered_lines: Vec<String>,
    /// Recorded path-scoped notes (e.g. `rejected` / `decision`) attached to this path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<WhyNoteEvidence>,
}

// =============================================================================
// Provenance & evidence (`layr why <rev> [-L A,B] -- <path>`)
// =============================================================================

/// Explicit evidentiary basis for a provenance relation in `layr why`.
/// Coding models should treat `unrecorded` as genuinely absent rather than guessing.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WhyBasis {
    /// Target OID matches the exact commit OID recorded on a change or attachment.
    ExactCommit,
    /// A merged `changes` row identifies its landed `head_oid` as the target commit.
    QueueLanding,
    /// Linked via shared stable `change_id` (e.g. sibling/rewritten revision of the same logical change).
    ChangeIdLink,
    /// Matched via explicit repo-relative path metadata (e.g. `layr close --reason` on an abandoned line).
    PathMatch,
    /// Requested provenance link is not recorded in Layr metadata (e.g. original pre-rebase head).
    Unrecorded,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WhySpan {
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WhyChangeLink {
    pub id: String,
    pub change_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub status: String,
    pub target_ref: String,
    pub head_oid: String,
    /// Original pre-landing commit OID preserved when a change is merged via queue landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_head_oid: Option<String>,
    pub author_peer: String,
    pub basis: WhyBasis,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WhyNoteEvidence {
    pub attachment_id: String,
    /// Note category: `"decision"`, `"rejected"`, or `"note"`.
    pub tag: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    pub author_peer: String,
    pub created_at: i64,
    pub basis: WhyBasis,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WhyReviewEvidence {
    pub attachment_id: String,
    pub target_kind: String,
    pub target_id: String,
    pub author_peer: String,
    pub verdict: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    pub created_at: i64,
    pub basis: WhyBasis,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WhyCheckEvidence {
    pub attachment_id: String,
    pub tested_oid: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_peer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_from_commit: Option<String>,
    pub created_at: i64,
    pub basis: WhyBasis,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WhyOrigin {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub merge: bool,
    pub oid: String,
    pub change_id: String,
    pub author: String,
    pub subject: String,
    pub timestamp: i64,
    pub spans: Vec<WhySpan>,
    /// True if blame history stopped early and these spans could not be attributed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unresolved: bool,
    /// True if a merged change landed on this commit and its original pre-landing source head
    /// is not separately recorded (`basis: unrecorded`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source_head_unrecorded: bool,
    pub changes: Vec<WhyChangeLink>,
    /// Sibling commits sharing the same `change_id` (e.g. earlier pre-rebase revisions).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_commits: Vec<String>,
    pub reviews: Vec<WhyReviewEvidence>,
    pub checks: Vec<WhyCheckEvidence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<WhyNoteEvidence>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WhyReport {
    #[serde(default)]
    pub attribution_mode: String,
    pub api_major: u32,
    pub oid: String,
    pub layer: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<WhySpan>,
    pub origins: Vec<WhyOrigin>,
    /// Decision / rejected-attempt notes recorded against this path (e.g. from `layr close --reason`
    /// or `layr undo --reason`), surfaced automatically so agents avoid repeating failed approaches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_notes: Vec<WhyNoteEvidence>,
    /// Other active lines or queued changes touching this path right now (live + unlanded + queued).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub siblings: Vec<WhoElseEntry>,
    /// Offline/unmounted sibling lines whose working trees could not be inspected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncovered_siblings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated_reason: Option<String>,
}

// =============================================================================
// Compact run output digest (`layr run --json` & MCP `layr_run`)
// =============================================================================

/// Identity of one local attempt. Private layer names and lease tokens stay local.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunInfo {
    pub id: String,
    pub kind: String,
    pub tree: String,
    pub snapshot: String,
    pub freshness: String,
    pub lease: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_save_skipped: bool,
}

/// Token-compact execution summary. Full combined output is stored in the local
/// content-addressed object pool under `log_ref` and can be read on demand.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunDigest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunInfo>,
    pub exit_code: i32,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_oid: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skipped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_from_commit: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub work_slots_saved: usize,
    /// Caches the run asked to save but did not publish.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_caches: Vec<SkippedSave>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_id: Option<String>,
    pub total_lines: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signal_lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tail: Vec<String>,
}

/// A build cache a save left unpublished: the revision it was asked for, the revision its outputs
/// answer for (if known), and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedSave {
    pub cache_name: String,
    pub requested_commit: String,
    pub origin_commit: Option<String>,
    pub reason: SkipReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// No versioned evidence: a directory Layr did not restore, an older Layr, or a lost record.
    Unknown,
    /// Inputs changed after the outputs were built: restored differences, edits or command writes.
    PendingInputs,
    /// The package manager's record does not show that the install was made from the current lockfile.
    Unverified,
    /// The toolchain, adapter or path differs from the one the outputs were selected for.
    Changed,
    /// An image of a build graph or install: it holds one time per file and no build evidence.
    Image,
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unknown => "its build history is unknown. Build with `layr run --save-caches -- <build>` where Layr can watch writes. For a manual build on a filesystem with trusted file times across commands, save the empty directory or run `layr cache warm <name>` at HEAD before building, then save",
            Self::PendingInputs => "inputs changed after its outputs were built. Build it from a restore at this revision",
            Self::Unverified => "its package manager's record does not show an install from the current lockfile. Install from the lockfile, then save",
            Self::Changed => "its toolchain, adapter or path changed after its outputs were selected. Build it from a restore with this toolchain",
            Self::Image => "images of build graphs and installs are not published until they carry build evidence",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_report_json_shape_is_stable() {
        let mut heads = BTreeMap::new();
        heads.insert("main".to_string(), "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string());
        let rep = StatusReport {
            line: "main".to_string(),
            layer_heads: heads,
            changes_by_layer: BTreeMap::new(),
            overlaps: BTreeMap::new(),
            unlanded_overlaps: BTreeMap::new(),
            stale_overlap_lines: Vec::new(),
            unrecorded_overlap_lines: Vec::new(),
            uncovered_lines: Vec::new(),
            head_has_conflicts: false,
            unlanded_paths: Vec::new(),
            base_ahead: 0,
            ahead_commits: Vec::new(),
            base_behind: 0,
            latest_checkpoint: None,
            checks_at_head: Vec::new(),
            next: Vec::new(),
            git_head_warning: None,
            full_scan_reason: None,
        };
        let v = serde_json::to_value(&rep).unwrap();
        assert_eq!(v["line"], "main");
        assert_eq!(v["layer_heads"]["main"], "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert!(v["changes_by_layer"].is_object());
        assert!(v["overlaps"].is_object());
        let back: StatusReport = serde_json::from_value(v).unwrap();
        assert_eq!(back, rep);
    }

    #[test]
    fn why_basis_serializes_as_snake_case() {
        assert_eq!(serde_json::to_string(&WhyBasis::ExactCommit).unwrap(), "\"exact_commit\"");
        assert_eq!(serde_json::to_string(&WhyBasis::QueueLanding).unwrap(), "\"queue_landing\"");
        assert_eq!(serde_json::to_string(&WhyBasis::ChangeIdLink).unwrap(), "\"change_id_link\"");
        assert_eq!(serde_json::to_string(&WhyBasis::Unrecorded).unwrap(), "\"unrecorded\"");
    }
}
