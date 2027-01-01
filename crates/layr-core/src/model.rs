use layr_objects::{GitOid, ObjectId, WrappedLayerKey};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, path::Path, time};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum LayerVisibility {
    Public,
    Git,
    Private,
    Asset,
}

impl LayerVisibility {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Git => "git",
            Self::Private => "private",
            Self::Asset => "asset",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "private" => Self::Private,
            "asset" => Self::Asset,
            "git" => Self::Git,
            _ => Self::Public,
        }
    }

    /// True if this layer is client-side E2EE encrypted (`Private` or `Asset`).
    pub fn is_encrypted(&self) -> bool {
        matches!(self, Self::Private | Self::Asset)
    }

    /// True if this layer stores canonical Git commits/trees/blobs (`~/.layr/objects/git/` for SHA-1
    /// or `~/.layr/objects/git-sha256/` for SHA-256; `Public` base `main` or `Git`-backed stacked
    /// access layers per ADR-0009).
    pub fn is_git_backed(&self) -> bool {
        matches!(self, Self::Public | Self::Git)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LayerRecord {
    pub name: String,
    pub visibility: LayerVisibility,
    pub key_id: Option<String>,
    pub wrapped_keys: Vec<WrappedLayerKey>,
    pub paths: Vec<String>,
    /// Dedicated Git remote URL for `visibility = "git"` stacked access layers (ADR-0009).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitRecord {
    /// Canonical Git commit OID (40-char SHA-1 or 64-char SHA-256) for git-backed layers, or 64-char BLAKE3 ObjectId for private layers.
    pub oid: String,
    pub layer: String,
    pub change_id: String,
    pub parents: Vec<String>,
    pub tree_id: String,
    /// Strictly downward-only reference for upper private layers (ADR-0003). Always `None` on `main`.
    pub on_base: Option<GitOid>,
    pub author: String,
    pub message: String,
    pub has_conflicts: bool,
    pub timestamp: i64,
}

/// Encrypted payload stored inside `~/.layr/objects/blobs/` for a private layer commit.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PrivateCommitPayload {
    pub change_id: String,
    pub parents: Vec<ObjectId>,
    pub tree_id: ObjectId,
    pub on_base: Option<GitOid>,
    pub author: String,
    pub message: String,
    pub has_conflicts: bool,
    pub timestamp: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RefRecord {
    pub layer: String,
    pub name: String,
    pub target_oid: String,
    pub immutable: bool,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LineRecord {
    pub name: String,
    pub path: String,
    pub mount_kind: String,
    /// Current head OID per active layer (`{"main": "<git_oid>", "private": "<obj_id>"}`).
    pub layer_heads: BTreeMap<String, String>,
    pub active_epoch: u64,
    pub attached_ref: Option<String>,
    pub change_id: String,
    pub dirty_paths: Vec<String>,
    #[serde(default)]
    pub unlanded_paths: Vec<String>,
    #[serde(default)]
    pub storage_id: Option<String>,
    #[serde(default)]
    pub is_attached: bool,
    pub created_at: i64,
    /// What is known about recent writes to the uncommitted files. Internal evidence read with the
    /// row, not part of the JSON output (nor of op log snapshots).
    #[serde(skip)]
    pub write_activity: WriteActivity,
    /// Grows on every change that can make a running scan's `write_activity` stale. A scan records
    /// its result only if the line still has the generation the scan started from.
    #[serde(skip)]
    pub write_activity_gen: i64,
    /// A workspace operation moved the heads and has not finished syncing the files yet.
    #[serde(skip)]
    pub pending_workspace_op: bool,
}

impl LineRecord {
    pub fn storage_key(&self) -> &str {
        self.storage_id.as_deref().unwrap_or(&self.name)
    }
    pub fn root(&self) -> &Path {
        Path::new(&self.path)
    }
}

/// [`LineRecord::write_activity`]: the evidence sibling `status` uses to fold a line as inactive
/// without scanning it. Only `Recorded` can make a line stale; the other two keep it visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WriteActivity {
    /// Nothing recorded it yet (an upgraded or forked line). `layr sys sweep` scans it once.
    #[default]
    Unrecorded,
    /// The file times cannot be trusted (no trusted ctime, a nested mount, a stat error, a symlinked
    /// parent). A rescan cannot do better, so `layr sys sweep` does not retry it.
    Untrusted,
    /// Newest write time (mtime/ctime, Unix seconds) of the uncommitted files when a scan of the
    /// line or a layr write into it recorded it; `0` when it had none.
    Recorded(i64),
}

impl WriteActivity {
    /// The stored `lines.write_activity_at`: `NULL` is unrecorded, a negative value untrusted.
    pub fn from_db(at: Option<i64>) -> Self {
        at.map_or(Self::Unrecorded, |at| if at < 0 { Self::Untrusted } else { Self::Recorded(at) })
    }
    pub fn to_db(self) -> Option<i64> {
        match self {
            Self::Unrecorded => None,
            Self::Untrusted => Some(-1),
            Self::Recorded(at) => Some(at.max(0)),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProtectionRecord {
    pub ref_name: String,
    pub checks: Vec<String>,
    pub require_approval: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpLogEntry {
    pub seq: i64,
    pub op_id: String,
    pub kind: String,
    pub summary: String,
    pub created_at: i64,
}

pub use layr_api::{FileChangeKind, FileStatus, StatusReport};

#[derive(Clone, Debug, Default)]
pub struct CommitOptions {
    pub message: String,
    pub layer: Option<String>,
    pub paths: Vec<String>,
    pub amend: bool,
    pub allow_mixed: bool,
    pub author: Option<String>,
    /// What the live LayrFS host of a `fuse` line reports. When its lower trees are the line's
    /// heads, only the paths it saw written are read; otherwise every file is.
    pub live: Option<LiveLower>,
    /// Told why every file is read when `live` is given but does not apply to the line.
    pub full_scan_notice: Option<fn(&str)>,
}

/// `snap --amend` refused: the head commit is already part of history that a ref or
/// another line holds, so amending would rewrite it. The CLI exits 2.
#[derive(Clone, Debug)]
pub struct AmendRefused(pub String);

impl fmt::Display for AmendRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AmendRefused {}

/// An operation stopped before it changed anything because of new conflicts
/// (`--stop-on-conflicts` or `[rebase] stop_on_conflicts`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConflictStop {
    /// `rebase`, `cherry-pick`, `revert` or `stash pop`.
    pub operation: String,
    pub line: String,
    /// The commit (or stash) that conflicted.
    pub at: String,
    pub subject: String,
    pub conflicted_paths: Vec<String>,
    /// Always true: with `--json` this is the `has_conflicts` of the stopped operation.
    pub has_conflicts: bool,
    /// Always true: the operation changed no commit, file or ref.
    pub stopped: bool,
}

impl ConflictStop {
    pub fn new(operation: &str, line: &str, at: &str, subject: &str, conflicted_paths: Vec<String>) -> Self {
        Self {
            operation: operation.into(),
            line: line.into(),
            at: at.into(),
            subject: subject.into(),
            conflicted_paths,
            has_conflicts: true,
            stopped: true,
        }
    }
}

impl fmt::Display for ConflictStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} stopped at {}", self.operation, self.at)?;
        if !self.subject.is_empty() {
            write!(f, " \"{}\"", self.subject)?;
        }
        write!(f, ": conflicts in: {}. Line '{}' is unchanged.", self.conflicted_paths.join(", "), self.line)
    }
}

impl std::error::Error for ConflictStop {}

/// What peer sync did with one received ref (#497). `Repo::apply_synced_ref_tx` is the only writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncRefOutcome {
    /// The ref already points at this commit.
    Unchanged,
    /// Written. `old` is the previous commit, `None` for a new ref.
    Applied { old: Option<String> },
    /// Not written, no error: a pull that is not a fast-forward, or a received push that
    /// would move a branch back to an older commit (a peer that has not pulled yet).
    Skipped,
    /// Not written: a received push would move a branch that a local line stands on to a
    /// divergent commit. The text names the ref, the line and both commits.
    Refused(String),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MergeResult {
    pub commit_oid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_oid: Option<String>,
    pub has_conflicts: bool,
    pub conflicted_paths: Vec<String>,
    /// Compact diff3 conflict hunks (±2 context lines) for conflicted paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_hunks: Vec<layr_api::ConflictHunk>,
    /// Paths whose pure insert/insert collisions were deterministically auto-resolved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_resolved_paths: Vec<String>,
    /// Files merged with `merge=union` from `.gitattributes`, with the number of regions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub union_merged: Vec<UnionMerge>,
    /// Rebase only: commits not replayed because their change is already in the target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_commits: Vec<String>,
}

/// One file where `merge=union` kept both sides' inserted lines instead of a conflict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnionMerge {
    pub path: String,
    pub regions: usize,
}

/// Add `more` to `list`, summing the regions of the same path.
pub fn add_union_merges(list: &mut Vec<UnionMerge>, more: impl IntoIterator<Item = UnionMerge>) {
    for m in more {
        match list.iter_mut().find(|u| u.path == m.path) {
            Some(u) => u.regions += m.regions,
            None => list.push(m),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PeerRecord {
    pub peer_id: String,
    pub name: String,
    pub pub_sign: String,
    pub pub_box: String,
    pub caps: Vec<String>,
    pub added_at: i64,
}

pub const STALE_OVERLAP_SECS: i64 = 7 * 86_400;

/// Private `run --work` build slots under `<project>/caches/`, one directory per line instance.
pub const WORK_SLOTS_DIR: &str = ".work-slots";

pub fn format_age(age_secs: i64) -> String {
    let s = age_secs.max(0);
    if s >= 86_400 {
        format!("{}d", s / 86_400)
    } else if s >= 3_600 {
        format!("{}h", s / 3_600)
    } else {
        format!("{}m", (s / 60).max(1))
    }
}

pub fn now_unix() -> i64 {
    time::SystemTime::now().duration_since(time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

pub fn new_change_id() -> String {
    format!("chg-{}", uuid::Uuid::now_v7().simple())
}

/// What a live LayrFS host reports for a line: the root tree of each lower layer, by layer name,
/// and every path that differs from them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveLower {
    pub trees: BTreeMap<String, String>,
    pub dirty: std::collections::HashSet<String>,
}
