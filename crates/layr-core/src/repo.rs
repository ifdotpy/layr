//! Core Layr v2 Repository engine (ADR-0001..0004).
//!
//! Owns:
//! - Stacked `Layer`s (`main` = canonical Git SHA-1 DAG; `private` = encrypted DAG with downward-only `on_base`)
//! - Working-copy-as-commit (`@`), partial commit by path, commit-message leak guard
//! - First-class conflicts stored in commits (merge, rebase, cherry-pick, revert)
//! - Global `Ref`s (`heads/*`, `tags/*`, `stash/*`, `keep/*`) & purely local `Line`s (`attach`, `fork`)
//! - Full `op_log` + atomic `undo`
//! - Compact revsets + cross-project GC + native `.git` sync.

use crate::config::{GlobalConfig, LayerDecl, RepoConfig, verify_peer_signature};
use crate::conflict::{Diff, contains_conflict_markers, extract_conflict_hunks};
use crate::db::{ProjectDb, WarmCacheAttach};
use crate::git::{git_fetch_public_with_have, git_push_public_with_lease, import_git_dir_objects};
use crate::layer::{LayerRouter, unlock_peer_layers};
use crate::model::*;
use crate::repo_merge::{GitTreeLeaf, WorkspaceScan};
use crate::revset::{RevsetContext, eval_revset};
use anyhow::{Context, Result, anyhow, bail};
use layr_objects::{
    EntryKind, GitCommitData, GitObjKind, GitOid, LayerKey, ObjectId, ObjectPool, Tree, TreeEntry, decode_git_commit,
    encode_git_commit, wrap_layer_key,
};
#[cfg(test)]
use layr_objects::{GitTreeEntry, encode_git_tree};
use rayon::prelude::*;
use rusqlite::{OptionalExtension, params};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};

pub(crate) const MAIN_REF: &str = "refs/heads/main";

/// What an op log entry stores of the project before and after the op.
#[derive(serde::Deserialize)]
struct OpSnapshot<L = LineRecord> {
    refs: Vec<RefRecord>,
    lines: Vec<L>,
    #[serde(default)]
    layer_paths: BTreeMap<String, Vec<String>>,
}

/// A logged line whose `is_attached` may be absent: older versions did not store it.
#[derive(serde::Deserialize)]
struct LoggedLine {
    #[serde(flatten)]
    line: LineRecord,
    is_attached: Option<bool>,
}

impl OpSnapshot {
    /// The one line that the op changed, if it changed nothing else: every moved ref is that line's
    /// branch, its head in another layer or a stash that the line itself pushed or popped (the op
    /// `summary` names it). Layer routing and ref immutability belong to no line.
    fn sole_changed_line<'a>(&'a self, after: &'a Self, kind: &str, summary: &str) -> Option<&'a str> {
        let refs = |s: &'a Self| -> BTreeMap<_, _> {
            s.refs.iter().map(|r| ((r.layer.as_str(), r.name.as_str()), (r.target_oid.as_str(), r.immutable))).collect()
        };
        let lines = |s: &'a Self| -> BTreeMap<_, _> {
            s.lines
                .iter()
                .map(|l| (l.name.as_str(), (&l.layer_heads, l.attached_ref.as_deref(), l.path.as_str(), l.mount_kind.as_str())))
                .collect()
        };
        let (old_refs, new_refs, old_lines, new_lines) = (refs(self), refs(after), lines(self), lines(after));
        let moved: BTreeSet<_> =
            old_refs.keys().chain(new_refs.keys()).copied().filter(|k| old_refs.get(k) != new_refs.get(k)).collect();
        let stash_line = |layer: &str, name: &'a str| {
            let line = name.strip_prefix("refs/stash/")?.split_once('/')?.0;
            (layer == crate::layer::MAIN_LAYER
                && matches!(kind, "stash_push" | "stash_pop")
                && summary == format!("{} {line}", kind.replace('_', " ")))
            .then_some(line)
        };
        let mut changed: BTreeSet<_> =
            old_lines.keys().chain(new_lines.keys()).copied().filter(|k| old_lines.get(k) != new_lines.get(k)).collect();
        changed.extend(moved.iter().filter_map(|(layer, name)| stash_line(layer, name)));
        let line = changed.pop_first()?;
        let own = |layer, name| {
            stash_line(layer, name) == Some(line)
                || [&old_lines, &new_lines]
                    .iter()
                    .filter_map(|ls| ls.get(line))
                    .any(|l| Repo::line_layer_ref(line, l.1, layer) == name)
        };
        let immutable = |refs: &BTreeMap<_, (&str, bool)>, key| refs.get(key).is_some_and(|r| r.1);
        let only_own = changed.is_empty()
            && self.layer_paths == after.layer_paths
            && moved.iter().all(|r| own(r.0, r.1) && immutable(&old_refs, r) == immutable(&new_refs, r));
        only_own.then_some(line)
    }
}

/// A single materialized file entry (path relative to line root).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlatFile {
    pub mode: u32,
    pub bytes: Vec<u8>,
    pub symlink: bool,
    pub mtime: i64,
}

impl FlatFile {
    pub(crate) fn write_to(&self, path: &Path, exclusive: bool) -> std::io::Result<()> {
        self.write_to_meta(path, exclusive).map(|_| ())
    }

    pub(crate) fn write_to_meta(&self, path: &Path, exclusive: bool) -> std::io::Result<Option<fs::Metadata>> {
        use std::io::Write;
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        if self.symlink {
            #[cfg(unix)]
            return std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(&self.bytes), path).map(|()| None);
            #[cfg(not(unix))]
            return Err(std::io::ErrorKind::Unsupported.into());
        }
        let mode = if self.mode == 0 { 0o644 } else { self.mode & 0o777 };
        let mut opts = fs::OpenOptions::new();
        #[cfg(unix)]
        opts.mode(mode).custom_flags(libc::O_NOFOLLOW);
        let mut file = opts.write(true).create(true).truncate(true).create_new(exclusive).open(path)?;
        let result = file.write_all(&self.bytes).and_then(|()| {
            let mut meta = file.metadata()?;
            #[cfg(unix)]
            if (meta.permissions().mode() & 0o777) != mode {
                file.set_permissions(fs::Permissions::from_mode(mode))?;
                meta = file.metadata()?;
            }
            Ok(Some(meta))
        });
        if exclusive && result.is_err() {
            let _ = fs::remove_file(path);
        }
        result
    }
}

pub(crate) type Entries = BTreeMap<String, GitTreeLeaf>;

/// A Git tree over a fixed set of layer heads. The local pin lives only for this attempt.
#[derive(Debug)]
pub struct WorkTree {
    pub tree_id: String,
    pub dirty_paths: Vec<String>,
    pub layer_heads: BTreeMap<String, String>,
    /// The line instance this input was captured from, read under its workspace lock.
    pub storage_key: Option<String>,
    pub(crate) edits: Option<(Entries, Entries)>,
    _pin: RunPin,
}

/// A transient GC root owned by a live run. GC also reclaims pins after a worker exits.
#[derive(Debug)]
pub struct RunPin {
    owner: fs::File,
    path: PathBuf,
}

impl Drop for RunPin {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Only a stale merge target can be retried by recomputing the candidate.
#[derive(Debug)]
pub struct MergeTargetChanged(String);

impl std::fmt::Display for MergeTargetChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MergeTargetChanged {}

/// Prepared merge candidate computed before advancing a line or protected ref.
#[derive(Clone, Debug)]
pub struct PreparedMerge {
    pub line_name: String,
    pub source_rev: String,
    pub target_ref: Option<String>,
    /// Target OID on which `candidate_oid` was computed.
    pub base_oid: String,
    /// Target ref's OID observed when `prepare_merge_candidate` ran (for atomic CAS on finalize).
    pub base_ref_oid: Option<String>,
    /// Optional explicit expected target OID supplied by the caller (`--expect`).
    pub expected_target_oid: Option<String>,
    pub old_heads: BTreeMap<String, String>,
    pub candidate_oid: String,
    pub is_fast_forward: bool,
    pub has_conflicts: bool,
    pub conflicted_paths: Vec<String>,
    pub conflict_hunks: Vec<layr_api::ConflictHunk>,
    pub auto_resolved_paths: Vec<String>,
    pub union_merged: Vec<UnionMerge>,
    pub op_summary: String,
    pub(crate) _pin: Option<std::sync::Arc<RunPin>>,
}

pub(crate) fn parse_author_name_email(author: &str, fallback_name: &str, fallback_email: &str) -> (String, String) {
    let trimmed = author.trim();
    if let (Some(lt), Some(gt)) = (trimmed.rfind('<'), trimmed.rfind('>'))
        && lt < gt
    {
        let (name, email) = (trimmed[..lt].trim(), trimmed[lt + 1..gt].trim());
        return (
            if name.is_empty() { fallback_name } else { name }.to_string(),
            if email.is_empty() { fallback_email } else { email }.to_string(),
        );
    }
    (if trimmed.is_empty() { fallback_name } else { trimmed }.to_string(), fallback_email.to_string())
}

/// Atomic directory reservation guard for `clone` / `lazy_clone_project`.
/// Creates `<home>/projects/<project>` atomically with `fs::create_dir` and a unique
/// `.layr-clone.lock` ownership token, refusing any pre-existing path, symlink, invalid
/// name, or concurrent `Repo::init`, and removes ONLY the exact directory it created on drop.
pub struct CloneProjectGuard {
    projects_root: PathBuf,
    project_dir: PathBuf,
    project: String,
    token: String,
    #[cfg(unix)]
    dir_id: (u64, u64),
    committed: bool,
}

impl CloneProjectGuard {
    const LOCK_FILE: &'static str = ".layr-clone.lock";

    pub fn reserve(home: &Path, project: &str) -> Result<Self> {
        Repo::validate_project_name(project)?;
        let projects_root = home.join("projects");
        fs::create_dir_all(&projects_root)?;
        let project_dir = projects_root.join(project);
        match fs::create_dir(&project_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                bail!("project '{project}' already exists at {}", project_dir.display());
            }
            Err(e) => return Err(e).with_context(|| format!("reserve project dir {}", project_dir.display())),
        }
        let token = format!("{}-{}", std::process::id(), rand::random::<u128>());
        let lock_path = project_dir.join(Self::LOCK_FILE);
        if let Err(e) = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&lock_path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, token.as_bytes()))
        {
            let _ = fs::remove_dir(&project_dir);
            return Err(e).with_context(|| format!("write clone lock {}", lock_path.display()));
        }
        let canon_root = fs::canonicalize(&projects_root)?;
        #[cfg(unix)]
        let dir_id = {
            use std::os::unix::fs::MetadataExt;
            let m = fs::symlink_metadata(&project_dir)?;
            (m.dev(), m.ino())
        };
        Ok(Self {
            projects_root: canon_root,
            project_dir,
            project: project.to_string(),
            token,
            #[cfg(unix)]
            dir_id,
            committed: false,
        })
    }

    pub(crate) fn owns_dir(&self) -> bool {
        let Ok(m) = fs::symlink_metadata(&self.project_dir) else {
            return false;
        };
        if m.file_type().is_symlink() || !m.is_dir() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (m.dev(), m.ino()) != self.dir_id {
                return false;
            }
        }
        self.project_dir.file_name().and_then(|n| n.to_str()) == Some(self.project.as_str())
            && self.project_dir.parent().and_then(|p| fs::canonicalize(p).ok()).as_deref() == Some(self.projects_root.as_path())
            && fs::read_to_string(self.project_dir.join(Self::LOCK_FILE)).ok().as_deref() == Some(self.token.as_str())
    }

    pub fn commit(mut self) {
        if self.owns_dir() {
            let _ = fs::remove_file(self.project_dir.join(Self::LOCK_FILE));
        }
        self.committed = true;
    }
}

impl Drop for CloneProjectGuard {
    fn drop(&mut self) {
        if !self.committed && self.owns_dir() {
            for f in ["meta.sqlite", "meta.sqlite-wal", "meta.sqlite-shm"] {
                let _ = fs::remove_file(self.project_dir.join(f));
            }
            let tmp = self.projects_root.join(format!(".layr-clone-abort-{}-{}", std::process::id(), rand::random::<u32>()));
            if fs::rename(&self.project_dir, &tmp).is_ok() {
                let _ = fs::remove_dir_all(&tmp);
            } else {
                let _ = fs::remove_dir_all(&self.project_dir);
            }
        }
    }
}

pub struct LineWorkspaceGuard {
    _line: fs::File,
    _barrier: fs::File,
}

#[derive(Clone)]
pub struct Repo {
    pub home: PathBuf,
    pub project: String,
    pub project_dir: PathBuf,
    pub pool: ObjectPool,
    pub db: ProjectDb,
    pub global_cfg: GlobalConfig,
}

// Test hook: runs inside `collect_referenced_cache_scopes` after the workspaces are listed and
// before their symlinks are scanned, to force a concurrent move into that window.
#[cfg(test)]
thread_local! { pub(crate) static SCOPE_SCAN_HOOK: std::cell::Cell<Option<fn(&Repo)>> = const { std::cell::Cell::new(None) }; }

impl Repo {
    fn single_normal_component(name: &str) -> bool {
        let mut comps = Path::new(name).components();
        matches!((comps.next(), comps.next()), (Some(std::path::Component::Normal(_)), None))
    }

    /// Strict project name check for newly created/cloned projects: single normal component,
    /// no leading `.` or `-`, no `/`, `\`, `:`, or control bytes.
    pub fn validate_project_name(name: &str) -> Result<()> {
        if name.is_empty() || name.len() > 128 {
            bail!("invalid project name '{name}': must be 1..=128 bytes");
        }
        if name.starts_with('.')
            || name.starts_with('-')
            || name.bytes().any(|b| b < 0x20 || b == 0x7f || matches!(b, b'/' | b'\\' | b':'))
            || !Self::single_normal_component(name)
        {
            bail!("invalid project name '{name}'");
        }
        Ok(())
    }

    /// Project name check for opening existing projects: strictly flat top-level single-segment
    /// names (allowing legacy top-level `.dotfiles` / `-proj`, while rejecting nested `/` paths).
    pub fn validate_open_project_name(name: &str) -> Result<()> {
        if name.contains('/') || name.contains('\\') {
            bail!(
                "nested project name '{name}' is unsupported in Layr v2.7; move the project directory to a top-level name under <home>/projects/ and try again"
            );
        }
        if name.is_empty()
            || name.len() > 256
            || name.bytes().any(|b| b < 0x20 || b == 0x7f)
            || !Self::single_normal_component(name)
        {
            bail!("invalid project name '{name}'");
        }
        Ok(())
    }

    pub fn abs_path_at(base: &Path, path: &Path) -> Result<PathBuf> {
        let raw = if path.is_absolute() { path.to_path_buf() } else { base.join(path) };
        resolve_path_with_symlinks(&raw)
    }

    pub fn abs_home_path(home: &Path) -> Result<PathBuf> {
        let base = if home.is_absolute() { PathBuf::new() } else { std::env::current_dir()? };
        Self::abs_path_at(&base, home)
    }

    pub fn init(home: impl AsRef<Path>, project: &str) -> Result<Self> {
        Self::validate_project_name(project)?;
        let home = Self::abs_home_path(home.as_ref())?;
        let projects_root = home.join("projects");
        fs::create_dir_all(&projects_root)?;
        let project_dir = projects_root.join(project);
        match fs::create_dir(&project_dir) {
            Ok(()) => Self::init_inner(&home, project).inspect_err(|_| {
                if !project_dir.join("meta.sqlite").is_file() {
                    let _ = fs::remove_dir_all(&project_dir);
                }
            }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if !project_dir.join("meta.sqlite").is_file()
                    || project_dir.join(CloneProjectGuard::LOCK_FILE).symlink_metadata().is_ok()
                {
                    bail!("project '{project}' is currently being cloned or initialized");
                }
                let repo = Self::open_dir(&home, project_dir, project.to_string())?;
                repo.ensure_main_line()?;
                Ok(repo)
            }
            Err(e) => Err(e).with_context(|| format!("create project dir {}", project_dir.display())),
        }
    }

    pub fn init_reserved(home: impl AsRef<Path>, project: &str, guard: &CloneProjectGuard) -> Result<Self> {
        Self::validate_project_name(project)?;
        if guard.project != project || !guard.owns_dir() {
            bail!("clone reservation for project '{project}' is no longer valid");
        }
        Self::init_inner(home.as_ref(), project)
    }

    fn init_inner(home: &Path, project: &str) -> Result<Self> {
        let home = Self::abs_home_path(home)?;
        let global_cfg = GlobalConfig::load_or_init(&home)?;
        let pool = ObjectPool::open(home.join("objects"))?;
        let project_dir = home.join("projects").join(project);
        fs::create_dir_all(project_dir.join("lines/main"))?;
        fs::create_dir_all(project_dir.join("caches"))?;
        let db = ProjectDb::open(project_dir.join("meta.sqlite"))?;
        let now = now_unix();
        db.write(|tx| {
            tx.execute("INSERT OR IGNORE INTO layers(name, visibility, key_id, wrapped_keys_json, paths_json, created_at) VALUES('main', 'public', NULL, '[]', '[]', ?1)", params![now])?;
            tx.execute("INSERT OR IGNORE INTO peers(peer_id, name, pub_sign, pub_box, caps_json, added_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![global_cfg.peer.id, global_cfg.peer.name, global_cfg.peer.sign_public_b64, global_cfg.peer.box_public_b64, serde_json::to_string(&["read", "write", "admin", "run"])?, now])?;
            Ok(())
        })?;
        let repo = Self { home, project: project.to_string(), project_dir, pool, db, global_cfg };
        repo.init_common_git()?;
        repo.ensure_main_line()?;
        Ok(repo)
    }

    fn ensure_main_line(&self) -> Result<()> {
        if self.get_line(crate::layer::MAIN_LAYER)?.is_none() {
            let line_dir = self.project_dir.join("lines/main");
            fs::create_dir_all(&line_dir)?;
            let (cid, sid, now) = (new_change_id(), Self::new_line_storage_id(), now_unix());
            self.db.write(|tx| {
                tx.execute(
                    "INSERT OR IGNORE INTO lines(name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, storage_id, is_attached, created_at, write_activity_at)
                     VALUES('main', ?1, 'native', '{}', 0, 'refs/heads/main', ?2, '[]', ?3, 0, ?4, 0)",
                    params![line_dir.to_string_lossy().to_string(), cid, sid, now],
                )?;
                Ok(())
            })?;
            self.refresh_line_git(crate::layer::MAIN_LAYER)?;
        }
        Ok(())
    }

    pub fn open(home: impl AsRef<Path>, project: &str) -> Result<Self> {
        Self::validate_open_project_name(project)?;
        let home = Self::abs_home_path(home.as_ref())?;
        let project_dir = home.join("projects").join(project);
        Self::open_dir(&home, project_dir, project.to_string())
    }

    fn ensure_project_not_cloning(project_dir: &Path, project: &str) -> Result<()> {
        if project_dir.join(CloneProjectGuard::LOCK_FILE).symlink_metadata().is_ok() {
            bail!("project '{project}' is currently being cloned; wait for clone to finish");
        }
        Ok(())
    }

    fn validate_open_project_db(project_dir: &Path, project: &str) -> Result<PathBuf> {
        let db_path = project_dir.join("meta.sqlite");
        Self::ensure_project_not_cloning(project_dir, project)?;
        ProjectDb::inspect_project(&db_path, true).map_err(|v| Self::probe_error(project_dir, project, v))?;
        Self::ensure_project_not_cloning(project_dir, project)?;
        Ok(db_path)
    }

    fn probe_error(dir: &Path, project: &str, verdict: Option<bool>) -> anyhow::Error {
        match verdict {
            None => anyhow!(
                "cannot read {}: check permissions and locks, then run layr --project {project} status to recover the WAL",
                dir.join("meta.sqlite").display()
            ),
            Some(_) => anyhow!("layr project '{project}' not found at {}", dir.display()),
        }
    }

    /// Open a validated project's `meta.sqlite` strictly read-only without initializing `ObjectPool`
    /// or running schema migrations. Respects project-name validation, DB identity, and clone guards.
    pub fn open_project_db_readonly(home: impl AsRef<Path>, project: &str) -> Result<(PathBuf, rusqlite::Connection)> {
        Self::validate_open_project_name(project)?;
        let home = Self::abs_home_path(home.as_ref())?;
        let project_dir = home.join("projects").join(project);
        // One probe connection both checks that this is a Layr project DB and serves the reads.
        let db_path = project_dir.join("meta.sqlite");
        let conn = ProjectDb::open_layr_probe(&db_path).map_err(|v| Self::probe_error(&project_dir, project, v))?;
        let ver: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if ver < crate::db::CURRENT_SCHEMA_VERSION {
            return Err(ProjectDb::legacy_schema_err(&db_path, ver));
        }
        Self::ensure_project_not_cloning(&project_dir, project)?;
        Ok((project_dir, conn))
    }

    pub(crate) fn open_dir(home: &Path, project_dir: PathBuf, project: String) -> Result<Self> {
        let db_path = Self::validate_open_project_db(&project_dir, &project)?;
        let global_cfg = GlobalConfig::load_or_init(home)?;
        let pool = ObjectPool::open(home.join("objects"))?;
        let db = ProjectDb::open_existing(&db_path)?;
        Self::ensure_project_not_cloning(&project_dir, &project)?;
        let repo = Self { home: home.to_path_buf(), project, project_dir, pool, db, global_cfg };
        repo.require_common_git()?;
        Ok(repo)
    }

    pub fn list_projects(home: impl AsRef<Path>) -> Result<Vec<String>> {
        let dir = home.as_ref().join("projects");
        let mut out = Vec::new();
        if dir.is_dir() {
            for e in fs::read_dir(dir)? {
                let e = e?;
                if ProjectDb::is_layr_project_db(&e.path().join("meta.sqlite")) {
                    out.push(e.file_name().to_string_lossy().to_string());
                }
            }
        }
        out.sort();
        Ok(out)
    }

    pub fn git_packs_dir(&self) -> PathBuf {
        self.project_dir.join("git-packs")
    }

    pub(crate) fn merge_project_local_config(&self, cfg: &mut RepoConfig) -> Result<()> {
        let local_path = self.project_dir.join("layr.toml");
        // `[lines]` is a machine-local policy: a tracked layr.toml never sets it, even when no
        // project-local file exists.
        cfg.lines = crate::config::LinesDecl::default();
        if local_path.is_file() {
            let raw = fs::read_to_string(&local_path)?;
            let mut raw_tbl: toml::Table = toml::from_str(&raw)?;
            let limits =
                crate::config::take_cache_limits(&mut raw_tbl).with_context(|| format!("parse {}", local_path.display()))?;
            let local: RepoConfig = toml::Value::Table(raw_tbl.clone()).try_into()?;
            for (k, mut v) in local.layers {
                let lt = raw_tbl.get("layers").and_then(|x| x.get(&k)).and_then(|x| x.as_table());
                let has_paths = lt.is_some_and(|m| m.contains_key("paths"));
                v.paths_set = has_paths;
                match cfg.layers.get_mut(&k) {
                    Some(ex) => {
                        if has_paths {
                            if ex.paths.is_empty() {
                                ex.paths = v.paths;
                                ex.paths_set = true;
                            } else {
                                for p in v.paths {
                                    if !ex.paths.contains(&p) {
                                        ex.paths.push(p);
                                        ex.paths_set = true;
                                    }
                                }
                            }
                        }
                        if lt.is_some_and(|m| m.contains_key("auto_snap")) {
                            ex.auto_snap = v.auto_snap;
                        }
                        if lt.is_some_and(|m| m.contains_key("max_cache_gb")) {
                            ex.max_cache_gb = v.max_cache_gb;
                        }
                        if lt.is_some_and(|m| m.contains_key("remote")) {
                            ex.remote = v.remote;
                        }
                    }
                    None => {
                        cfg.layers.insert(k, v);
                    }
                }
            }
            cfg.remotes.extend(local.remotes);
            for (k, v) in local.checks {
                let ct = raw_tbl.get("checks").and_then(|x| x.get(&k)).and_then(|x| x.as_table());
                match cfg.checks.get_mut(&k) {
                    Some(ex) => {
                        if !v.command.trim().is_empty() && ct.is_some_and(|m| m.contains_key("command")) {
                            ex.command = v.command;
                        }
                        if ct.is_some_and(|m| m.contains_key("save_caches")) {
                            ex.save_caches = v.save_caches;
                        }
                        if ct.is_some_and(|m| m.contains_key("peer")) {
                            ex.peer = v.peer;
                        }
                        if ct.is_some_and(|m| m.contains_key("inputs")) {
                            ex.inputs = v.inputs;
                        }
                        if ct.is_some_and(|m| m.contains_key("artifacts")) {
                            ex.artifacts = v.artifacts;
                        }
                        if v.metrics.is_some() {
                            ex.metrics = v.metrics;
                        }
                        if v.tools.is_some() {
                            ex.tools = v.tools;
                        }
                        if v.compare_env.is_some() {
                            ex.compare_env = v.compare_env;
                        }
                    }
                    None => {
                        cfg.checks.insert(k, v);
                    }
                }
            }
            cfg.protect.extend(local.protect);
            cfg.caches.extend(local.caches);
            // Limits for a cache this line does not declare have nothing to limit.
            for (name, limits) in limits {
                if let Some(decl) = cfg.caches.get_mut(&name) {
                    if limits.history.is_some() {
                        decl.history = limits.history;
                    }
                    if limits.limit_gb.is_some() {
                        decl.limit_gb = limits.limit_gb;
                    }
                }
            }
            if local.rebase.stop_on_conflicts.is_some() {
                cfg.rebase.stop_on_conflicts = local.rebase.stop_on_conflicts;
            }
            for p in local.action_cache.clang_plugins {
                if !cfg.action_cache.clang_plugins.contains(&p) {
                    cfg.action_cache.clang_plugins.push(p);
                }
            }
            for f in local.action_cache.allow_flags {
                if !cfg.action_cache.allow_flags.contains(&f) {
                    cfg.action_cache.allow_flags.push(f);
                }
            }
            if local.action_cache.max_mb.is_some() {
                cfg.action_cache.max_mb = local.action_cache.max_mb;
            }
            cfg.lines = local.lines;
        }
        Ok(())
    }

    /// Load effective repository configuration by merging tracked `layr.toml` (from `line_path`
    /// or the `main` line) with project-local overrides in `<project_dir>/layr.toml`.
    pub fn load_effective_config(&self, line_path: Option<&Path>) -> Result<RepoConfig> {
        let base_dir = match line_path {
            Some(lp) => Some(lp.to_path_buf()),
            None => self.get_line("main")?.map(|l| PathBuf::from(l.path)),
        };
        let mut cfg = match base_dir {
            Some(ref lp) => RepoConfig::load(lp)?,
            None => RepoConfig::default(),
        };
        self.merge_project_local_config(&mut cfg)?;
        Ok(cfg)
    }

    pub fn load_effective_config_at_commit(&self, commit_oid: Option<&str>) -> Result<RepoConfig> {
        self.db.read(|conn| self.load_effective_config_at_commit_conn(conn, commit_oid))
    }

    /// Same as `load_effective_config_at_commit` using an open SQLite handle (fail-closed).
    pub fn load_effective_config_at_commit_conn(
        &self,
        conn: &rusqlite::Connection,
        commit_oid: Option<&str>,
    ) -> Result<RepoConfig> {
        let mut cfg = match commit_oid {
            Some(oid) => self.load_committed_tracked_config_opt(conn, oid, false)?.unwrap_or_default(),
            None => RepoConfig::default(),
        };
        self.merge_project_local_config(&mut cfg)?;
        Ok(cfg)
    }

    pub fn load_trusted_gate_config(&self, target_ref: &str) -> Result<RepoConfig> {
        let target_oid = self.get_ref(crate::layer::MAIN_LAYER, target_ref)?.map(|r| r.target_oid);
        self.load_effective_config_at_commit(target_oid.as_deref())
    }

    pub fn load_repo_config(&self) -> Result<RepoConfig> {
        self.load_effective_config(None)
    }

    /// Load ONLY `<project_dir>/layr.toml` (never committed `main/layr.toml`), so local config
    /// writers never promote committed remotes/checks into trusted project-local config.
    pub fn load_project_local_config(&self) -> Result<RepoConfig> {
        let path = self.project_dir.join("layr.toml");
        if !path.is_file() {
            return Ok(RepoConfig::default());
        }
        RepoConfig::parse_project_local(&fs::read_to_string(&path)?).with_context(|| format!("parse {}", path.display()))
    }

    pub fn save_repo_config(&self, cfg: &RepoConfig) -> Result<()> {
        fs::create_dir_all(&self.project_dir)?;
        let dst = self.project_dir.join("layr.toml");
        let mut rendered_tbl: toml::Table = cfg.to_table()?;
        // Preserve explicit empty `inputs = []` overrides in existing local `[checks.<k>]`
        // tables across unrelated `load_project_local_config -> save_repo_config` round-trips.
        if let Ok(prev_raw) = fs::read_to_string(&dst)
            && let Ok(prev_tbl) = toml::from_str::<toml::Table>(&prev_raw)
            && let Some(prev_checks) = prev_tbl.get("checks").and_then(|v| v.as_table())
            && let Some(cur_checks) = rendered_tbl.get_mut("checks").and_then(|v| v.as_table_mut())
        {
            for (k, pv) in prev_checks {
                if pv.as_table().is_some_and(|t| t.contains_key("inputs"))
                    && let Some(ct) = cur_checks.get_mut(k).and_then(|v| v.as_table_mut())
                    && !ct.contains_key("inputs")
                {
                    ct.insert("inputs".into(), toml::Value::Array(Vec::new()));
                }
            }
        }
        let tmp = self.project_dir.join(format!(".layr.toml.{}.{}.tmp", std::process::id(), rand::random::<u32>()));
        fs::write(&tmp, toml::to_string_pretty(&rendered_tbl)?)?;
        Ok(fs::rename(&tmp, dst)?)
    }

    // -------------------------------------------------------------------------
    // Layers (ADR-0003, ADR-0009)
    // -------------------------------------------------------------------------

    pub(crate) fn layer_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<LayerRecord> {
        let vis: String = r.get(1)?;
        let wrapped_s: String = r.get(3)?;
        let paths_s: String = r.get(4)?;
        Ok(LayerRecord {
            name: r.get(0)?,
            visibility: LayerVisibility::from_str(&vis),
            key_id: r.get(2)?,
            wrapped_keys: serde_json::from_str(&wrapped_s).unwrap_or_default(),
            paths: serde_json::from_str(&paths_s).unwrap_or_default(),
            remote_url: r.get(5)?,
            created_at: r.get(6)?,
        })
    }

    pub(crate) fn list_layers_conn(conn: &rusqlite::Connection) -> Result<Vec<LayerRecord>> {
        let mut stmt = conn.prepare(
            "SELECT name, visibility, key_id, wrapped_keys_json, paths_json, remote_url, created_at
             FROM layers ORDER BY CASE WHEN name='main' THEN 0 ELSE 1 END, name",
        )?;
        Ok(stmt.query_map([], Self::layer_from_row)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn list_layers(&self) -> Result<Vec<LayerRecord>> {
        self.db.read(Self::list_layers_conn)
    }

    pub fn get_layer(&self, name: &str) -> Result<Option<LayerRecord>> {
        Ok(self.list_layers()?.into_iter().find(|l| l.name == name))
    }

    /// True if `layer_name` stores canonical Git SHA-1 commits/trees/blobs (`main` or any
    /// `visibility = "git"` stacked access layer per ADR-0009).
    pub fn layer_uses_git_objects(&self, layer_name: &str) -> bool {
        if layer_name == "main" {
            return true;
        }
        self.db
            .read(|conn| {
                let vis: Option<String> =
                    conn.query_row("SELECT visibility FROM layers WHERE name = ?1", params![layer_name], |r| r.get(0)).ok();
                Ok(vis.as_deref().map(|s| LayerVisibility::from_str(s).is_git_backed()).unwrap_or(false))
            })
            .unwrap_or(false)
    }

    fn create_layer_inner(
        &self,
        name: &str,
        visibility: LayerVisibility,
        patterns: Vec<String>,
        remote_url: Option<String>,
        max_cache_gb: Option<u64>,
    ) -> Result<LayerRecord> {
        let vis_str = visibility.as_str();
        let mut patterns = patterns;
        crate::layer::validate_non_main_layer_name(name)?;
        let line_roots: Vec<PathBuf> = self.list_lines()?.into_iter().map(|l| PathBuf::from(l.path)).collect();
        for pat in &patterns {
            if pat.starts_with('/') || Path::new(pat).components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                bail!("layer pattern '{pat}' must be a relative path without '..'");
            }
            let trimmed = pat.trim_start_matches("./").trim_end_matches('/');
            if pat.ends_with('/')
                || (!trimmed.is_empty()
                    && !pat.contains(['*', '?', '[', '{'])
                    && line_roots.iter().any(|r| r.join(trimmed).is_dir()))
            {
                let hint = if trimmed.is_empty() { "**" } else { trimmed };
                bail!("layer pattern '{pat}' matches a directory, not files inside it; use '{hint}/**'");
            }
        }
        // Single routing guard validates against authoritative committed layers (never mutable working-tree layr.toml).
        let db_layers = self.list_layers()?;
        let existing_layers = self.committed_layers_at_mode(None, true)?;
        let mut candidate_layers = existing_layers.clone();
        if let Some(ex) = candidate_layers.iter_mut().find(|l| l.name == name) {
            if ex.visibility != visibility {
                bail!(
                    "cannot change existing layer '{name}' visibility from '{}' to '{vis_str}' without migrating history",
                    ex.visibility.as_str()
                );
            }
            if !visibility.is_git_backed() && db_layers.iter().any(|l| l.name == name) {
                bail!("layer '{name}' already exists");
            }
            if patterns.is_empty() && !ex.paths.is_empty() {
                patterns = ex.paths.clone();
            }
            ex.paths = patterns.clone();
        } else {
            candidate_layers.push(LayerRecord {
                name: name.into(),
                visibility: visibility.clone(),
                key_id: None,
                wrapped_keys: Vec::new(),
                paths: patterns.clone(),
                remote_url: remote_url.clone(),
                created_at: 0,
            });
        }
        self.verify_layer_routing_preserved(&existing_layers, &candidate_layers)?;
        let (key_id, wrapped_keys) = if visibility.is_git_backed() {
            (None, Vec::new())
        } else {
            let key = LayerKey::generate();
            let kid = key.key_id();
            let my_pub = self.global_cfg.peer.box_public_bytes()?;
            let mut wrapped = wrap_layer_key(&key, name, &self.global_cfg.peer.id, &my_pub)?;
            self.sign_layer_wrap(&mut wrapped, name, &kid, &patterns)?;
            (Some(kid), vec![wrapped])
        };
        let now = now_unix();
        let rec = LayerRecord {
            name: name.to_string(),
            visibility: visibility.clone(),
            key_id,
            wrapped_keys,
            paths: patterns.clone(),
            remote_url: remote_url.clone(),
            created_at: now,
        };
        // Validate and persist `main/layr.toml` BEFORE mutating SQLite (restoring prior bytes if
        // SQLite rejects the change) so a read-only or malformed config never leaves a partial layer.
        let main_cfg_backup: Option<(PathBuf, Option<Vec<u8>>)> =
            if let Some(main_line) = self.get_line(crate::layer::MAIN_LAYER)? {
                let lp = PathBuf::from(&main_line.path);
                if lp.is_dir() {
                    let mut rcfg = RepoConfig::load(&lp)?;
                    let cfg_path = lp.join("layr.toml");
                    let prev = layr_objects::fsutil::lstat_opt(&cfg_path)?.is_some().then(|| fs::read(&cfg_path)).transpose()?;
                    rcfg.layers.insert(
                        name.to_string(),
                        LayerDecl {
                            visibility: vis_str.to_string(),
                            paths: patterns,
                            paths_set: true,
                            remote: remote_url,
                            max_cache_gb,
                            auto_snap: false,
                        },
                    );
                    rcfg.save(&lp)?;
                    Some((cfg_path, prev))
                } else {
                    None
                }
            } else {
                None
            };
        let db_res = self.db.write(|tx| {
            let existing: Option<String> =
                tx.query_row("SELECT visibility FROM layers WHERE name = ?1", params![&rec.name], |r| r.get(0)).optional()?;
            if let Some(ref cur) = existing {
                if LayerVisibility::from_str(cur) != rec.visibility {
                    bail!(
                        "cannot change existing layer '{}' visibility from '{cur}' to '{vis_str}' without migrating history",
                        rec.name
                    );
                }
                if !visibility.is_git_backed() {
                    bail!("layer '{}' already exists", rec.name);
                }
                tx.execute(
                    "UPDATE layers SET paths_json = ?1, remote_url = COALESCE(?2, remote_url) WHERE name = ?3",
                    params![serde_json::to_string(&rec.paths)?, rec.remote_url, rec.name],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO layers(name, visibility, key_id, wrapped_keys_json, paths_json, remote_url, created_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        rec.name,
                        vis_str,
                        rec.key_id,
                        serde_json::to_string(&rec.wrapped_keys)?,
                        serde_json::to_string(&rec.paths)?,
                        rec.remote_url,
                        now
                    ],
                )?;
            }
            Ok(())
        });
        if let Err(e) = db_res {
            if let Some((cfg_path, prev)) = main_cfg_backup {
                match prev {
                    Some(bytes) => {
                        let _ = fs::write(&cfg_path, bytes);
                    }
                    None => {
                        let _ = fs::remove_file(&cfg_path);
                    }
                }
            }
            return Err(e);
        }
        Ok(rec)
    }

    pub fn create_private_layer(&self, name: &str, patterns: Vec<String>) -> Result<LayerRecord> {
        self.create_layer_inner(name, LayerVisibility::Private, patterns, None, None)
    }
    pub fn create_asset_layer(&self, name: &str, patterns: Vec<String>, max_cache_gb: Option<u64>) -> Result<LayerRecord> {
        self.create_layer_inner(name, LayerVisibility::Asset, patterns, None, max_cache_gb)
    }
    pub fn create_git_layer(&self, name: &str, patterns: Vec<String>, remote_url: Option<String>) -> Result<LayerRecord> {
        self.create_layer_inner(name, LayerVisibility::Git, patterns, remote_url, None)
    }

    pub fn layer_keys(&self) -> Result<BTreeMap<String, LayerKey>> {
        unlock_peer_layers(&self.list_layers()?, &self.global_cfg.peer)
    }

    // -------------------------------------------------------------------------
    // Trees & Commits (Canonical Git on `main`, Encrypted DAG on `private`)
    // -------------------------------------------------------------------------

    /// Encode a flat map of relative file paths into a canonical Git tree hierarchy in `ObjectPool::git`.
    pub fn write_git_tree_from_flat(&self, files: &BTreeMap<String, FlatFile>) -> Result<GitOid> {
        let mut entries = BTreeMap::new();
        for (path, file) in files {
            let oid = self.pool.put_git_object(GitObjKind::Blob, &file.bytes)?;
            let mode = if file.symlink { 0o120000 } else { file.mode & 0o777 };
            entries.insert(path.clone(), GitTreeLeaf::from_git_mode(mode, oid));
        }
        self.write_git_tree_from_entries(&entries)
    }

    /// Read a canonical Git tree recursively into a flat file map.
    pub fn read_git_tree_flat(&self, tree_oid: &GitOid) -> Result<BTreeMap<String, FlatFile>> {
        let leaves: Vec<(String, GitTreeLeaf)> =
            self.read_git_tree_entries(tree_oid)?.into_iter().filter(|(_, leaf)| !leaf.is_gitlink()).collect();
        let files: Vec<(String, FlatFile)> = leaves
            .into_par_iter()
            .map(|(path, leaf)| {
                let (_bk, bytes) = self.pool.get_git_object(&leaf.oid)?;
                Ok((path, FlatFile { mode: leaf.mode & 0o777, bytes, symlink: leaf.is_symlink(), mtime: 0 }))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(files.into_iter().collect())
    }

    /// Every committed file and link of `commit`, from one walk: path → (blob, whether it is a link).
    pub fn committed_tree(&self, commit: &str) -> Result<BTreeMap<String, (GitOid, bool)>> {
        Ok(self
            .read_commit_git_entries(commit)?
            .into_iter()
            .filter(|(_, leaf)| !leaf.is_gitlink())
            .map(|(path, leaf)| (path, (leaf.oid, leaf.is_symlink())))
            .collect())
    }

    /// Encrypt and write a flat map of private layer files into `~/.layr/objects/blobs/`.
    pub fn write_private_tree_from_flat(
        &self,
        layer_name: &str,
        key: &LayerKey,
        files: &BTreeMap<String, FlatFile>,
    ) -> Result<ObjectId> {
        let mut tree = Tree::default();
        for (path, f) in files {
            let blob_id = self.pool.put_private_object(key, layer_name, "blob", &f.bytes)?;
            let kind = if f.symlink {
                EntryKind::Symlink
            } else if contains_conflict_markers(&f.bytes) {
                EntryKind::Conflict
            } else if f.mode & 0o111 != 0 {
                EntryKind::Executable
            } else {
                EntryKind::File
            };
            tree.entries.insert(
                path.clone(),
                TreeEntry {
                    name: path.clone(),
                    kind,
                    mode: f.mode,
                    size: f.bytes.len() as u64,
                    mtime: f.mtime,
                    mtime_nsec: 0,
                    epoch_mtime: false,
                    git_oid: None,
                    object_id: Some(blob_id),
                    symlink_target: f.symlink.then(|| String::from_utf8_lossy(&f.bytes).to_string()),
                },
            );
        }
        let encoded = tree.encode()?;
        self.pool.put_private_object(key, layer_name, "tree", &encoded)
    }

    fn read_private_tree_flat_opt(
        &self,
        layer_name: &str,
        key: Option<&LayerKey>,
        tree_id: &ObjectId,
    ) -> Result<BTreeMap<String, FlatFile>> {
        let plain = self.get_private_object_any_key(layer_name, "tree", tree_id, key)?;
        let tree = Tree::decode(&plain)?;
        let mut out = BTreeMap::new();
        for (path, e) in tree.entries {
            let oid = e.object_id.ok_or_else(|| anyhow!("missing blob id in private tree for {path}"))?;
            let bytes = self.get_private_object_any_key(layer_name, "blob", &oid, key)?;
            out.insert(path, FlatFile { mode: e.mode, bytes, symlink: e.kind == EntryKind::Symlink, mtime: e.mtime });
        }
        Ok(out)
    }

    pub fn read_commit_files(&self, commit: &CommitRecord) -> Result<BTreeMap<String, FlatFile>> {
        if self.layer_uses_git_objects(&commit.layer) || commit.tree_id.len() == 40 {
            let oid = GitOid::from_hex(&commit.tree_id)?;
            self.read_git_tree_flat(&oid)
        } else {
            let keys = self.layer_keys()?;
            let tid = ObjectId::from_hex(&commit.tree_id)?;
            self.read_private_tree_flat_opt(&commit.layer, keys.get(&commit.layer), &tid)
        }
    }

    const COMMIT_COLS: &'static str =
        "oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, timestamp";

    fn commit_decode_ctx(&self) -> (HashSet<String>, BTreeMap<String, Vec<LayerKey>>) {
        let keys = self.all_layer_keys().unwrap_or_default();
        let git_layers =
            self.list_layers().unwrap_or_default().into_iter().filter(|l| l.visibility.is_git_backed()).map(|l| l.name).collect();
        (git_layers, keys)
    }

    fn commit_from_row(
        r: &rusqlite::Row<'_>,
        git_layers: &HashSet<String>,
        keys: &BTreeMap<String, Vec<LayerKey>>,
    ) -> rusqlite::Result<CommitRecord> {
        let (oid, layer, parents_s, on_base_s, msg_blob): (String, String, String, Option<String>, Vec<u8>) =
            (r.get(0)?, r.get(1)?, r.get(3)?, r.get(5)?, r.get(7)?);
        let message = if layer == crate::layer::MAIN_LAYER || git_layers.contains(&layer) || oid.len() == 40 {
            String::from_utf8_lossy(&msg_blob).to_string()
        } else if let Some(ks) = keys.get(&layer) {
            ks.iter()
                .find_map(|k| k.decrypt(&layer, "msg", &msg_blob).ok())
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .unwrap_or_else(|| "<encrypted>".to_string())
        } else {
            "<encrypted>".to_string()
        };
        Ok(CommitRecord {
            oid,
            layer,
            change_id: r.get(2)?,
            parents: serde_json::from_str(&parents_s)
                .map_err(|e| rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e)))?,
            tree_id: r.get(4)?,
            on_base: on_base_s.as_deref().and_then(|s| GitOid::from_hex(s).ok()),
            author: r.get(6)?,
            message,
            has_conflicts: r.get::<_, i64>(8)? != 0,
            timestamp: r.get(9)?,
        })
    }

    pub fn get_commit(&self, oid: &str) -> Result<Option<CommitRecord>> {
        // A Git OID always identifies a plaintext commit. Only private commits need keys.
        let (git_layers, keys) = if oid.len() == 40 { Default::default() } else { self.commit_decode_ctx() };
        self.db.query_opt(&format!("SELECT {} FROM commits WHERE oid = ?1", Self::COMMIT_COLS), params![oid], |r| {
            Self::commit_from_row(r, &git_layers, &keys)
        })
    }

    /// Create a canonical Git commit on `Layer("main")`.
    #[allow(clippy::too_many_arguments)]
    pub fn create_main_commit(
        &self,
        files: &BTreeMap<String, FlatFile>,
        parents: Vec<GitOid>,
        message: &str,
        author_name: &str,
        author_email: &str,
        change_id: Option<String>,
        timestamp: Option<i64>,
    ) -> Result<CommitRecord> {
        self.create_git_layer_commit("main", files, parents, None, message, author_name, author_email, change_id, timestamp)
    }

    fn insert_commit_row(&self, rec: &CommitRecord, msg_blob: &[u8], raw_git: Option<&[u8]>) -> Result<()> {
        self.db.write(|tx| Self::insert_commit_row_tx(tx, rec, msg_blob, raw_git))
    }

    fn insert_commit_row_tx(
        tx: &rusqlite::Transaction<'_>,
        rec: &CommitRecord,
        msg_blob: &[u8],
        raw_git: Option<&[u8]>,
    ) -> Result<()> {
        let parents_json = serde_json::to_string(&rec.parents)?;
        let on_base = rec.on_base.map(|g| g.to_hex());
        tx.execute(
            "INSERT OR IGNORE INTO commits(oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, timestamp, raw_git)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![rec.oid, rec.layer, rec.change_id, parents_json, rec.tree_id, on_base, rec.author, msg_blob, i32::from(rec.has_conflicts), rec.timestamp, raw_git],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_git_commit_record(
        &self,
        layer_name: &str,
        tree_oid: GitOid,
        parents: Vec<GitOid>,
        on_base: Option<GitOid>,
        message: &str,
        author_name: &str,
        author_email: &str,
        change_id: Option<String>,
        timestamp: Option<i64>,
        has_conflicts: bool,
    ) -> Result<CommitRecord> {
        let (rec, raw) = self.prepare_git_commit_record(
            layer_name,
            tree_oid,
            parents,
            on_base,
            message,
            author_name,
            author_email,
            change_id,
            timestamp,
            has_conflicts,
        )?;
        self.insert_commit_row(&rec, rec.message.as_bytes(), Some(&raw))?;
        Ok(rec)
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_git_commit_record(
        &self,
        layer_name: &str,
        tree_oid: GitOid,
        parents: Vec<GitOid>,
        on_base: Option<GitOid>,
        message: &str,
        author_name: &str,
        author_email: &str,
        change_id: Option<String>,
        timestamp: Option<i64>,
        has_conflicts: bool,
    ) -> Result<(CommitRecord, Vec<u8>)> {
        let (ts, cid) = (timestamp.unwrap_or_else(now_unix), change_id.unwrap_or_else(new_change_id));
        let effective_on_base = if layer_name == "main" { None } else { on_base };
        let git_message = match effective_on_base {
            Some(base_oid) if !message.contains("Layr-Base:") => {
                format!("{}\n\nLayr-Base: {}", message.trim_end(), base_oid.to_hex())
            }
            _ => message.to_string(),
        };
        let raw_git = encode_git_commit(&GitCommitData {
            tree: tree_oid,
            parents: parents.clone(),
            author_name: author_name.to_string(),
            author_email: author_email.to_string(),
            timestamp: ts,
            tz_offset: "+0000".to_string(),
            message: git_message.clone(),
            change_id: Some(cid.clone()),
        });
        let oid = self.pool.put_git_object(GitObjKind::Commit, &raw_git)?;
        let rec = CommitRecord {
            oid: oid.to_hex(),
            layer: layer_name.to_string(),
            change_id: cid,
            parents: parents.iter().map(|p| p.to_hex()).collect(),
            tree_id: tree_oid.to_hex(),
            on_base: effective_on_base,
            author: format!("{author_name} <{author_email}>"),
            message: git_message,
            has_conflicts,
            timestamp: ts,
        };
        Ok((rec, raw_git))
    }

    /// Create a canonical Git commit on `main` or any `visibility = "git"` stacked access layer
    /// (ADR-0009). For upper Git layers, appends a downward-only `Layr-Base: <main_oid>` trailer
    /// when `on_base` is provided so the layer's standalone Git history tracks its base commit.
    #[allow(clippy::too_many_arguments)]
    pub fn create_git_layer_commit(
        &self,
        layer_name: &str,
        files: &BTreeMap<String, FlatFile>,
        parents: Vec<GitOid>,
        on_base: Option<GitOid>,
        message: &str,
        author_name: &str,
        author_email: &str,
        change_id: Option<String>,
        timestamp: Option<i64>,
    ) -> Result<CommitRecord> {
        let tree_oid = self.write_git_tree_from_flat(files)?;
        let has_conflicts = files.values().any(|f| !f.symlink && contains_conflict_markers(&f.bytes));
        self.create_git_commit_record(
            layer_name,
            tree_oid,
            parents,
            on_base,
            message,
            author_name,
            author_email,
            change_id,
            timestamp,
            has_conflicts,
        )
    }

    /// Create an encrypted commit on a private upper layer (strictly downward-only `on_base`).
    pub fn create_private_commit(
        &self,
        layer_name: &str,
        files: &BTreeMap<String, FlatFile>,
        parents: Vec<ObjectId>,
        on_base: Option<GitOid>,
        message: &str,
        author: &str,
        change_id: Option<String>,
    ) -> Result<CommitRecord> {
        if layer_name == "main" {
            bail!("use create_main_commit for public layer 'main'");
        }
        let keys = self.layer_keys()?;
        let key = keys.get(layer_name).ok_or_else(|| anyhow!("local peer does not hold key for private layer '{layer_name}'"))?;
        let tree_id = self.write_private_tree_from_flat(layer_name, key, files)?;
        let (ts, cid) = (now_unix(), change_id.unwrap_or_else(new_change_id));
        let has_conflicts = files.values().any(|f| !f.symlink && contains_conflict_markers(&f.bytes));
        let encoded = serde_json::to_vec(&PrivateCommitPayload {
            change_id: cid.clone(),
            parents: parents.clone(),
            tree_id,
            on_base,
            author: author.to_string(),
            message: message.to_string(),
            has_conflicts,
            timestamp: ts,
        })?;
        let oid = self.pool.put_private_object(key, layer_name, "commit", &encoded)?;
        let enc_msg = key.encrypt(layer_name, "msg", message.as_bytes())?;
        let rec = CommitRecord {
            oid: oid.to_hex(),
            layer: layer_name.to_string(),
            change_id: cid,
            parents: parents.iter().map(|p| p.to_hex()).collect(),
            tree_id: tree_id.to_hex(),
            on_base,
            author: author.to_string(),
            message: message.to_string(),
            has_conflicts,
            timestamp: ts,
        };
        self.insert_commit_row(&rec, &enc_msg, None)?;
        Ok(rec)
    }

    const UPSERT_REF_SQL: &'static str = "INSERT INTO refs(layer, name, target_oid, immutable, updated_at) VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(layer, name) DO UPDATE SET target_oid=excluded.target_oid, immutable=MAX(refs.immutable, excluded.immutable), updated_at=excluded.updated_at";

    pub fn upsert_ref_tx(tx: &rusqlite::Connection, layer: &str, name: &str, oid: &str, immutable: bool, now: i64) -> Result<()> {
        crate::git::validate_git_ref_name(name)?;
        let existing: Option<(String, i64)> = tx
            .query_row("SELECT target_oid, immutable FROM refs WHERE layer = ?1 AND name = ?2", params![layer, name], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        if let Some((cur_oid, 1)) = existing
            && cur_oid != oid
        {
            bail!("ref '{name}' in layer '{layer}' is immutable");
        }
        tx.execute(Self::UPSERT_REF_SQL, params![layer, name, oid, i32::from(immutable), now])?;
        Ok(())
    }

    pub(crate) fn write_op<T>(
        &self,
        kind: &str,
        summary: &str,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.db.write(|tx| {
            let before = Self::snapshot_state_json_tx(tx)?;
            let out = f(tx)?;
            let after = Self::snapshot_state_json_tx(tx)?;
            Self::record_op_tx(tx, kind, summary, &before, &after)?;
            Ok(out)
        })
    }

    fn mutable_ref_target(tx: &rusqlite::Connection, layer: &str, name: &str) -> Result<Option<String>> {
        let row: Option<(String, bool)> = tx
            .query_row("SELECT target_oid, immutable FROM refs WHERE layer=?1 AND name=?2", [layer, name], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        if let Some((_, true)) = row {
            bail!("ref '{name}' in layer '{layer}' is immutable");
        }
        Ok(row.map(|(oid, _)| oid))
    }

    pub fn set_ref(&self, layer: &str, name: &str, target_oid: &str, immutable: bool) -> Result<()> {
        self.set_ref_db(layer, name, target_oid, immutable)?;
        if layer == crate::layer::MAIN_LAYER {
            self.mirror_moved_main_refs(&[name]);
        }
        Ok(())
    }

    fn set_ref_db(&self, layer: &str, name: &str, target_oid: &str, immutable: bool) -> Result<()> {
        let now = now_unix();
        self.write_op("ref_set", &format!("set {layer}:{name} -> {}", short_oid(target_oid)), |tx| {
            Self::mutable_ref_target(tx, layer, name)?;
            Self::upsert_ref_tx(tx, layer, name, target_oid, immutable, now)
        })?;
        Ok(())
    }

    fn ref_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RefRecord> {
        Ok(RefRecord {
            layer: r.get(0)?,
            name: r.get(1)?,
            target_oid: r.get(2)?,
            immutable: r.get::<_, i64>(3)? != 0,
            updated_at: r.get(4)?,
        })
    }

    fn list_refs_conn(conn: &rusqlite::Connection) -> Result<Vec<RefRecord>> {
        let mut stmt = conn.prepare("SELECT layer, name, target_oid, immutable, updated_at FROM refs ORDER BY layer, name")?;
        Ok(stmt.query_map([], Self::ref_from_row)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_ref(&self, layer: &str, name: &str) -> Result<Option<RefRecord>> {
        self.db.query_opt(
            "SELECT layer, name, target_oid, immutable, updated_at FROM refs WHERE layer = ?1 AND name = ?2",
            params![layer, name],
            Self::ref_from_row,
        )
    }

    pub fn list_refs(&self, layer: Option<&str>, prefix: Option<&str>) -> Result<Vec<RefRecord>> {
        Ok(self
            .db
            .read(Self::list_refs_conn)?
            .into_iter()
            .filter(|rec| layer.is_none_or(|l| rec.layer == l) && prefix.is_none_or(|p| rec.name.starts_with(p)))
            .collect())
    }

    pub fn delete_ref(&self, layer: &str, name: &str) -> Result<()> {
        if layer == "main" {
            self.check_branch_owner(name, None)?;
        }
        let old_oid = self.write_op("ref_delete", &format!("delete {layer}:{name}"), |tx| {
            let prev = Self::mutable_ref_target(tx, layer, name)?;
            tx.execute("DELETE FROM refs WHERE layer = ?1 AND name = ?2", params![layer, name])?;
            Ok(prev)
        })?;
        if layer == crate::layer::MAIN_LAYER
            && let Some(oid) = old_oid
        {
            self.mirror_refs_in_lines(&[name], &[(name.to_owned(), HashSet::from([oid]))]);
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Protections (ADR-0008: checks without approval bureaucracy by default)
    // -------------------------------------------------------------------------

    pub fn protect_ref(&self, ref_name: &str, checks: Vec<String>, require_approval: bool) -> Result<()> {
        self.db.write(|tx| {
            tx.execute("INSERT INTO protections(ref_name, checks_json, require_approval) VALUES(?1, ?2, ?3) ON CONFLICT(ref_name) DO UPDATE SET checks_json=excluded.checks_json, require_approval=excluded.require_approval", params![ref_name, serde_json::to_string(&checks)?, i32::from(require_approval)])?;
            Ok(())
        })
    }

    pub fn unprotect_ref(&self, ref_name: &str) -> Result<()> {
        self.db.write(|tx| {
            tx.execute("DELETE FROM protections WHERE ref_name = ?1", params![ref_name])?;
            Ok(())
        })
    }

    pub fn get_protection(&self, ref_name: &str) -> Result<Option<ProtectionRecord>> {
        self.db.query_opt(
            "SELECT ref_name, checks_json, require_approval FROM protections WHERE ref_name = ?1",
            params![ref_name],
            |r| {
                Ok(ProtectionRecord {
                    ref_name: r.get(0)?,
                    checks: serde_json::from_str(&r.get::<_, String>(1)?).unwrap_or_default(),
                    require_approval: r.get::<_, i64>(2)? != 0,
                })
            },
        )
    }

    /// Enforce protected ref invariants: refuse commits with unresolved conflicts, missing
    /// required checks, or missing required approvals (ADR-0004, ADR-0008).
    pub fn ensure_ref_admits_commit(&self, ref_name: &str, commit_oid: &str) -> Result<()> {
        self.check_commit_protection(ref_name, &self.require_commit(commit_oid)?)
    }

    fn check_commit_protection(&self, ref_name: &str, commit: &CommitRecord) -> Result<()> {
        let commit_oid = commit.oid.as_str();
        let Some(prot) = self.get_protection(ref_name)? else {
            return Ok(());
        };
        if commit.has_conflicts {
            bail!("ref '{ref_name}' is protected and refuses commit {} with unresolved conflicts", short_oid(commit_oid));
        }
        if commit.layer == "main" {
            let tid = GitOid::from_hex(&commit.tree_id)
                .with_context(|| format!("commit {} has invalid tree id", short_oid(commit_oid)))?;
            self.read_git_tree_entries(&tid)
                .with_context(|| format!("commit {} has unreadable tree {tid}", short_oid(commit_oid)))?;
        }
        let missing_checks = self.missing_required_checks(ref_name, commit_oid)?;
        if !missing_checks.is_empty() {
            bail!(
                "ref '{ref_name}' is protected and requires passing checks for {}: {}",
                short_oid(commit_oid),
                missing_checks.join(", ")
            );
        }
        if prot.require_approval && !self.has_commit_approval(commit_oid)? {
            bail!(
                "ref '{ref_name}' is protected and requires review approval for {}; open a change and use 'layr merge --queue'",
                short_oid(commit_oid)
            );
        }
        Ok(())
    }

    /// Shared authoritative check-gate evaluator used by both `Repo::missing_required_checks`
    /// and `layr_collab::check_merge_gate`.
    pub fn evaluate_required_checks(
        required: &[String],
        trusted_cfg: &RepoConfig,
        rows: impl IntoIterator<Item = (serde_json::Value, i64)>,
        allow_status_pass: bool,
    ) -> Vec<String> {
        let mut state: std::collections::HashMap<String, (i64, bool, bool)> = std::collections::HashMap::new();
        for (v, ts) in rows {
            if v.get("reused_from_commit").is_some() && !v.get("exact_tree_reuse").and_then(|x| x.as_bool()).unwrap_or(false) {
                continue;
            }
            let Some(name) = v.get("check").or_else(|| v.get("name")).and_then(|s| s.as_str()) else {
                continue;
            };
            let is_pass = v.get("exit_code").and_then(|x| x.as_i64()) == Some(0)
                || (allow_status_pass
                    && v.get("exit_code").is_none()
                    && v.get("status").and_then(|s| s.as_str()) == Some("pass"));
            // Fail-closed: untrusted/override passes NEVER satisfy a declared check, while
            // any failing attestation still invalidates older passes so the gate re-runs.
            if is_pass {
                let script = match v.get("command").and_then(|c| c.as_array()).map(Vec::as_slice) {
                    Some([sh, flag, script]) if sh == "sh" && flag == "-c" => script.as_str(),
                    _ => None,
                };
                // Old releases could sign an empty shell command after a partial override.
                if script.is_some_and(|s| s.trim().is_empty()) {
                    continue;
                }
                if let Some(decl) = trusted_cfg.checks.get(name)
                    && (v["explicit_override"] == true || script != Some(decl.command.as_str()))
                {
                    continue;
                }
            }
            let entry = state.entry(name.to_string()).or_insert((i64::MIN, false, false));
            if ts > entry.0 {
                *entry = (ts, !is_pass, is_pass);
            } else if ts == entry.0 {
                entry.1 |= !is_pass;
                entry.2 |= is_pass;
            }
        }
        required
            .iter()
            .filter(|chk| !state.get(chk.as_str()).is_some_and(|(_, any_fail, any_pass)| *any_pass && !*any_fail))
            .cloned()
            .collect()
    }

    /// Canonical JSON bytes signed by an attachment's Ed25519 signature (shared by core/collab/net).
    pub fn canonical_attachment_sign_bytes(
        target_kind: &str,
        target_id: &str,
        kind: &str,
        author_peer: &str,
        payload: &serde_json::Value,
        blobs: &[String],
        created_at: i64,
    ) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&serde_json::json!({
            "v": 2, "target_kind": target_kind, "target_id": target_id, "kind": kind,
            "author_peer": author_peer, "payload": payload, "blobs": blobs, "created_at": created_at,
        }))?)
    }

    /// Verify an attachment's Ed25519 signature against `peers.pub_sign` using an open SQLite handle.
    #[allow(clippy::too_many_arguments)]
    pub fn verify_attachment_sig_conn(
        conn: &rusqlite::Connection,
        target_kind: &str,
        target_id: &str,
        kind: &str,
        author_peer: &str,
        signature: &str,
        payload: &serde_json::Value,
        blobs: &[String],
        created_at: i64,
    ) -> Result<bool> {
        let Some(pub_sign) = conn
            .query_row("SELECT pub_sign FROM peers WHERE peer_id = ?1", params![author_peer], |r| r.get::<_, String>(0))
            .optional()?
        else {
            return Ok(false);
        };
        let msg = Self::canonical_attachment_sign_bytes(target_kind, target_id, kind, author_peer, payload, blobs, created_at)?;
        verify_peer_signature(&pub_sign, &msg, signature)
    }

    /// Verify an attachment's Ed25519 signature against `peers.pub_sign`.
    #[allow(clippy::too_many_arguments)]
    pub fn verify_attachment_sig(
        &self,
        target_kind: &str,
        target_id: &str,
        kind: &str,
        author_peer: &str,
        signature: &str,
        payload: &serde_json::Value,
        blobs: &[String],
        created_at: i64,
    ) -> Result<bool> {
        self.db.read(|conn| {
            Self::verify_attachment_sig_conn(
                conn,
                target_kind,
                target_id,
                kind,
                author_peer,
                signature,
                payload,
                blobs,
                created_at,
            )
        })
    }

    /// Shared authoritative review-verdict evaluator: requires >= 1 latest `"approve"` and
    /// 0 latest `"request-changes"`, honoring `reviewed_head_oid`. On same-second ties, `"request-changes"` wins.
    pub fn evaluate_review_verdicts<'a>(
        rows: impl IntoIterator<Item = (&'a str, i64, &'a serde_json::Value, bool)>,
        expected_head_oid: Option<&str>,
    ) -> bool {
        let mut latest_by_peer: std::collections::HashMap<&'a str, (i64, &'a str)> = std::collections::HashMap::new();
        for (peer, ts, v, unpinned_mismatch) in rows {
            let Some(action) = v.get("action").and_then(|s| s.as_str()) else {
                continue;
            };
            if !matches!(action, "approve" | "request-changes") {
                continue;
            }
            if let Some(exp_oid) = expected_head_oid {
                if let Some(reviewed_oid) = v.get("reviewed_head_oid").and_then(|s| s.as_str()) {
                    if reviewed_oid != exp_oid {
                        continue;
                    }
                } else if unpinned_mismatch {
                    continue;
                }
            }
            match latest_by_peer.get(peer) {
                Some(&(prev_ts, _)) if ts < prev_ts => {}
                Some(&(prev_ts, "request-changes")) if ts == prev_ts => {}
                _ => {
                    latest_by_peer.insert(peer, (ts, action));
                }
            }
        }
        !latest_by_peer.is_empty() && latest_by_peer.values().all(|&(_, v)| v == "approve")
    }

    /// Evaluate missing required checks for `commit_oid` using an open SQLite handle (shared by direct & peer push gates).
    pub fn missing_required_checks_conn(
        conn: &rusqlite::Connection,
        required: &[String],
        trusted_cfg: &RepoConfig,
        commit_oid: &str,
    ) -> Result<Vec<String>> {
        if required.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(
            "SELECT author_peer, signature, payload_json, blobs_json, created_at FROM attachments
             WHERE target_kind = 'commit' AND target_id = ?1 AND kind = 'check'",
        )?;
        let mut verified = Vec::new();
        for row in stmt.query_map(params![commit_oid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })? {
            let (peer, sig, raw, blobs_s, ts) = row?;
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            let blobs: Vec<String> = serde_json::from_str(&blobs_s).unwrap_or_default();
            if Self::verify_attachment_sig_conn(conn, "commit", commit_oid, "check", &peer, &sig, &v, &blobs, ts).unwrap_or(false)
            {
                verified.push((v, ts));
            }
        }
        Ok(Self::evaluate_required_checks(required, trusted_cfg, verified, true))
    }

    /// Evaluate cryptographically verified review approval for `commit_oid` using an open SQLite handle.
    pub fn has_commit_approval_conn(conn: &rusqlite::Connection, commit_oid: &str) -> Result<bool> {
        let mut stmt = conn.prepare(
            "SELECT a.author_peer, a.signature, a.payload_json, a.blobs_json, a.created_at, a.target_kind, a.target_id, c.id
             FROM attachments a
             LEFT JOIN changes c ON (a.target_kind = 'change' AND (a.target_id = c.id OR a.target_id = c.change_id))
             WHERE a.kind = 'review'
               AND ((a.target_kind = 'commit' AND a.target_id = ?1)
                    OR (a.target_kind = 'change' AND c.head_oid = ?1))
             ORDER BY a.created_at ASC, a.id ASC",
        )?;
        let mut verified = Vec::new();
        for row in stmt.query_map(params![commit_oid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })? {
            let (peer, sig, raw, blobs_s, ts, tk, tid, cpk) = row?;
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            let blobs: Vec<String> = serde_json::from_str(&blobs_s).unwrap_or_default();
            if Self::verify_attachment_sig_conn(conn, &tk, &tid, "review", &peer, &sig, &v, &blobs, ts).unwrap_or(false) {
                verified.push((peer, ts, v, tk == "change" && cpk.as_deref() != Some(tid.as_str())));
            }
        }
        Ok(Self::evaluate_review_verdicts(verified.iter().map(|(p, ts, v, m)| (p.as_str(), *ts, v, *m)), Some(commit_oid)))
    }

    /// Return the list of required check names from `protections` that do NOT have a latest
    /// cryptographically verified passing `check` attachment on `commit_oid`.
    pub fn missing_required_checks(&self, ref_name: &str, commit_oid: &str) -> Result<Vec<String>> {
        let Some(prot) = self.get_protection(ref_name)? else {
            return Ok(Vec::new());
        };
        if prot.checks.is_empty() {
            return Ok(Vec::new());
        }
        let trusted_cfg = self.load_trusted_gate_config(ref_name)?;
        self.db.read(|conn| Self::missing_required_checks_conn(conn, &prot.checks, &trusted_cfg, commit_oid))
    }

    pub fn has_commit_approval(&self, commit_oid: &str) -> Result<bool> {
        self.db.read(|conn| Self::has_commit_approval_conn(conn, commit_oid))
    }

    pub fn validated_project_subdir(&self, sub: &str) -> Option<PathBuf> {
        crate::repo_gc::validated_subdir_under(&self.project_dir, sub).map(|(_, dir)| dir)
    }

    pub fn validated_caches_root(&self) -> Option<PathBuf> {
        self.validated_project_subdir("caches")
    }

    /// Collect `<project_dir>/caches/<scope>` names still used by any surviving line or workspace symlink.
    pub fn referenced_cache_scopes(&self, dry_run: bool) -> Result<HashSet<String>> {
        self.collect_referenced_cache_scopes(true, dry_run)
    }

    /// `dry_run`: the caller deletes nothing, so the archive-move lock is taken only if its file
    /// exists (a dry run must not create it).
    pub(crate) fn collect_referenced_cache_scopes(&self, deep_scan: bool, dry_run: bool) -> Result<HashSet<String>> {
        // Shared from the DB read to the end of the symlink scan: no archive or restore can
        // move a workspace in between, so every workspace is found where the DB says it is.
        let _moves = self.lock_archive_moves_shared(!dry_run)?;
        let (mut referenced, mut workspaces, mut seen_ws) = (HashSet::new(), Vec::new(), HashSet::new());
        let mut push_ws = |p: PathBuf, label: &str| -> Result<bool> {
            match fs::symlink_metadata(&p) {
                Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {
                    if seen_ws.insert(p.clone()) {
                        workspaces.push(p);
                    }
                    Ok(true)
                }
                Ok(_) => Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e).with_context(|| format!("stat {label} {}", p.display())),
            }
        };
        let (lines, archived) = self.lines_and_archived()?;
        for line in lines {
            let _ = push_ws(PathBuf::from(&line.path), "line workspace")?;
            referenced.insert(line.name);
        }
        for a in archived {
            for p in self.archived_workspace_candidates(&a) {
                let _ = push_ws(p, "archived line workspace")?;
            }
            referenced.insert(a.name);
        }
        let lines_root = self.project_dir.join("lines");
        match fs::symlink_metadata(&lines_root) {
            Ok(m) if m.file_type().is_symlink() => {
                bail!("lines root {} is a symlink; refusing cache reference discovery", lines_root.display())
            }
            Ok(m) if m.is_dir() => {
                for e in fs::read_dir(&lines_root).with_context(|| format!("read lines root {}", lines_root.display()))? {
                    let e = e.with_context(|| format!("read entry in lines root {}", lines_root.display()))?;
                    if push_ws(e.path(), "line dir")? {
                        referenced.insert(e.file_name().to_string_lossy().to_string());
                    }
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("stat lines root {}", lines_root.display())),
        }
        #[cfg(test)]
        SCOPE_SCAN_HOOK.with(|h| {
            if let Some(f) = h.get() {
                f(self)
            }
        });
        let Some(canon_caches) = self.validated_caches_root() else {
            return Ok(referenced);
        };
        let raw_caches = self.project_dir.join("caches");
        let project_cfg_res = self.load_project_local_config();
        let malformed_project_cfg = project_cfg_res.is_err();
        let project_cfg = project_cfg_res.unwrap_or_default();
        for ws in workspaces {
            let ws_cfg_res = RepoConfig::load(&ws);
            let malformed_cfg = ws_cfg_res.is_err();
            let ws_cfg = ws_cfg_res.unwrap_or_default();
            for decl in ws_cfg.caches.values().chain(project_cfg.caches.values()) {
                record_symlink_cache_scope(&ws.join(&decl.path), &raw_caches, &canon_caches, &mut referenced)?;
            }
            if deep_scan || malformed_cfg || malformed_project_cfg {
                scan_workspace_cache_symlinks(&ws, &raw_caches, &canon_caches, &mut referenced)?;
            }
        }
        Ok(referenced)
    }

    /// Collect the stacked tracked file map (`main` first, then upper layers) for `layer_heads`.
    /// Fails closed on missing commits/trees/blobs; skips only encrypted private layers whose
    /// local decryption key is absent.
    fn ordered_layer_heads<'a>(&self, heads: &'a BTreeMap<String, String>) -> Result<Vec<(String, bool, &'a str)>> {
        let db_layers = self.list_layers()?;
        let db_names: HashSet<&str> = db_layers.iter().map(|l| l.name.as_str()).collect();
        Ok(db_layers
            .iter()
            .filter_map(|l| heads.get(&l.name).map(|o| (l.name.clone(), l.visibility.is_git_backed(), o.as_str())))
            .chain(heads.iter().filter(|(k, _)| !db_names.contains(k.as_str())).map(|(k, o)| (k.clone(), true, o.as_str())))
            .collect())
    }

    pub fn collect_heads_files(&self, layer_heads: &BTreeMap<String, String>) -> Result<BTreeMap<String, FlatFile>> {
        let mut combined = BTreeMap::new();
        let keys = self.all_layer_keys()?;
        for (lname, is_git, oid) in self.ordered_layer_heads(layer_heads)? {
            let commit = self.get_commit(oid)?.ok_or_else(|| anyhow!("missing commit {oid} for layer '{lname}'"))?;
            if !is_git && commit.tree_id.len() != 40 && !keys.contains_key(&lname) {
                continue;
            }
            combined.extend(self.read_commit_files(&commit)?);
        }
        Ok(combined)
    }

    /// True when `link` is a symlink whose immediate target lies strictly inside `dir`
    /// (matching both verbatim paths and symlink-aliased `LAYR_HOME` prefixes without following
    /// chained user symlinks like `app -> target/app`).
    pub fn is_symlink_into_dir(link: &Path, dir: &Path) -> bool {
        let Ok(t) = fs::read_link(link) else {
            return false;
        };
        (t.starts_with(dir) && t != dir)
            || (t.is_absolute()
                && fs::canonicalize(dir).is_ok_and(|c| t.ancestors().skip(1).any(|a| fs::canonicalize(a).is_ok_and(|a| a == c))))
    }

    pub(crate) fn is_managed_cache_symlink(&self, p: &Path) -> bool {
        Self::is_symlink_into_dir(p, &self.project_dir.join("caches"))
    }

    /// Pre-flight check: fail if transitioning from `old_heads` to `new_heads` would overwrite
    /// an untracked file on disk.
    pub(crate) fn has_deleted_ancestor(rel: &str, deleted: &BTreeSet<&str>) -> bool {
        Path::new(rel).ancestors().skip(1).filter_map(|a| a.to_str()).any(|a| !a.is_empty() && deleted.contains(a))
    }

    fn check_untracked_collisions(
        &self,
        line: &LineRecord,
        old_files: &BTreeMap<String, FlatFile>,
        new_files: &BTreeMap<String, FlatFile>,
        deleted_refs: &BTreeSet<&str>,
    ) -> Result<()> {
        let root = Path::new(&line.path);
        for (rel, nf) in new_files {
            if old_files.contains_key(rel) || Self::has_deleted_ancestor(rel, deleted_refs) {
                continue;
            }
            let dst = root.join(rel);
            let Ok(meta) = fs::symlink_metadata(&dst) else {
                continue;
            };
            if self.is_managed_cache_symlink(&dst) {
                continue;
            }
            let matches = if meta.file_type().is_symlink() && nf.symlink {
                fs::read_link(&dst).is_ok_and(|t| t.as_os_str().as_encoded_bytes() == nf.bytes.as_slice())
            } else if meta.is_file() && !nf.symlink {
                fs::read(&dst).is_ok_and(|b| b == nf.bytes)
            } else {
                false
            };
            if !matches {
                bail!("untracked file '{rel}' in line '{}' would be overwritten; commit, move, or remove it first", line.name);
            }
        }
        Ok(())
    }

    /// Refuse writing through any symlinked ancestor directory or non-directory ancestor
    /// obstruction inside `root` (unless that ancestor is scheduled for deletion in `deleted_paths`).
    pub fn ensure_ancestors_traversable(root: &Path, rel: &str, deleted_paths: &BTreeSet<&str>) -> Result<()> {
        let parts: Vec<&str> = rel.split('/').collect();
        if parts.len() <= 1 {
            return Ok(());
        }
        let (mut cur, mut rel_anc) = (root.to_path_buf(), String::new());
        for comp in &parts[..parts.len() - 1] {
            if !rel_anc.is_empty() {
                rel_anc.push('/');
            }
            rel_anc.push_str(comp);
            cur.push(comp);
            if let Ok(meta) = fs::symlink_metadata(&cur) {
                if deleted_paths.contains(rel_anc.as_str()) {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        break;
                    }
                    continue;
                }
                if meta.file_type().is_symlink() {
                    bail!("refusing to write '{rel}' through symlinked directory '{}'", cur.display());
                }
                if !meta.is_dir() {
                    bail!("refusing to write '{rel}': ancestor '{rel_anc}' is a non-directory file");
                }
            }
        }
        Ok(())
    }

    /// Refuse writing through any symlinked ancestor directory inside `root`.
    pub fn ensure_no_symlink_ancestors(root: &Path, rel: &str) -> Result<()> {
        Self::ensure_ancestors_traversable(root, rel, &BTreeSet::new())
    }

    /// Validate that `rel` is strictly workspace-relative (normal path components only, no `..`,
    /// no leading `/`) and has no symlinked ancestor directories under `root`.
    pub fn validate_workspace_rel_path(root: &Path, rel: &str) -> Result<()> {
        let p = Path::new(rel);
        if rel.is_empty() || p.is_absolute() || !p.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
            bail!("invalid workspace-relative path '{rel}'");
        }
        Self::ensure_no_symlink_ancestors(root, rel)
    }

    /// Publish complete files on native lines. The VFS authorizes the final path.
    pub fn write_flat_file(&self, line: &LineRecord, rel: &str, f: &FlatFile) -> Result<()> {
        let root = Path::new(&line.path);
        let dst = root.join(rel);
        if Self::disk_matches_flat_file(&dst, f) {
            return Ok(());
        }
        let parent = dst.parent().context("missing workspace parent")?;
        fs::create_dir_all(parent)?;
        let native = line.mount_kind == "native";
        if let Ok(meta) = dst.symlink_metadata() {
            if meta.is_dir() {
                Self::remove_empty_dir_tree(&dst)
                    .with_context(|| format!("refusing to overwrite non-empty directory {}", dst.display()))?;
            } else if !native && (f.symlink || meta.is_symlink()) {
                fs::remove_file(&dst)?;
            }
        }
        if !native {
            return Ok(f.write_to(&dst, false)?);
        }
        let publish = |dir: &Path| {
            let tmp = dir.join(format!(".layr-write-{}", uuid::Uuid::now_v7()));
            f.write_to(&tmp, true)?;
            let result = fs::rename(&tmp, &dst);
            if result.is_err() {
                let _ = fs::remove_file(tmp);
            }
            result
        };
        if let Ok(git) = self.checked_git_dir(line, root)
            && git.symlink_metadata().is_ok_and(|m| m.is_dir())
            && same_fs_dev(parent, &git)
        {
            match publish(&git) {
                Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
                result => return Ok(result?),
            }
        }
        // Separate mounts can share st_dev. Stage on the destination mount,
        // under the same reserved directory skipped by the workspace walker.
        // A parallel restore must not remove the directory while another
        // writer is entering it. The workspace lock already excludes other processes.
        static LOCAL_STAGE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCAL_STAGE.lock().unwrap_or_else(|e| e.into_inner());
        let local = parent.join(".layr-cache");
        let created = fs::create_dir(&local).is_ok();
        if !local.symlink_metadata()?.is_dir() {
            bail!("unsafe staging directory {}", local.display());
        }
        // Scope Git's ignore rule to this one private scratch directory.
        let scratch = local.join(uuid::Uuid::now_v7().to_string());
        fs::create_dir(&scratch)?;
        let ignore = scratch.join(".gitignore");
        let result = fs::write(&ignore, b"*\n").and_then(|_| publish(&scratch));
        let _ = fs::remove_file(ignore);
        let _ = fs::remove_dir(&scratch);
        if created {
            let _ = fs::remove_dir(&local);
        }
        Ok(result?)
    }

    pub(crate) fn flat_file_same_content(a: &FlatFile, b: &FlatFile) -> bool {
        a.symlink == b.symlink && a.bytes == b.bytes && ((a.mode & 0o111) != 0) == ((b.mode & 0o111) != 0)
    }

    fn disk_matches_flat_file(dst: &Path, f: &FlatFile) -> bool {
        let Ok(meta) = fs::symlink_metadata(dst) else {
            return false;
        };
        if f.symlink {
            meta.file_type().is_symlink()
                && fs::read_link(dst).map(|t| t.as_os_str().as_encoded_bytes() == f.bytes.as_slice()).unwrap_or(false)
        } else if meta.is_file() {
            #[cfg(unix)]
            let cur_exec = (meta.permissions().mode() & 0o111) != 0;
            #[cfg(unix)]
            let want_exec = (f.mode & 0o111) != 0;
            #[cfg(not(unix))]
            let (cur_exec, want_exec) = (false, false);
            cur_exec == want_exec && fs::read(dst).map(|b| b == f.bytes).unwrap_or(false)
        } else {
            false
        }
    }

    fn only_main_changed(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> bool {
        a.iter()
            .filter(|(k, _)| k.as_str() != crate::layer::MAIN_LAYER)
            .eq(b.iter().filter(|(k, _)| k.as_str() != crate::layer::MAIN_LAYER))
    }

    pub fn require_line(&self, name: &str) -> Result<LineRecord> {
        self.get_line(name)?.ok_or_else(|| anyhow!("line '{name}' not found"))
    }

    pub(crate) fn require_commit(&self, oid: &str) -> Result<CommitRecord> {
        self.get_commit(oid)?.ok_or_else(|| anyhow!("commit '{oid}' not found"))
    }

    fn check_dirty_tracked_collisions(
        &self,
        line: &LineRecord,
        old_files: &BTreeMap<String, FlatFile>,
        new_files: &BTreeMap<String, FlatFile>,
        skip_non_main_router: Option<&LayerRouter>,
    ) -> Result<()> {
        let root = Path::new(&line.path);
        for (rel, of) in old_files {
            if skip_non_main_router.is_some_and(|r| r.layer_for_path(rel) != "main")
                || new_files.get(rel).is_some_and(|nf| Self::flat_file_same_content(of, nf))
            {
                continue;
            }
            let dst = root.join(rel);
            if self.is_managed_cache_symlink(&dst)
                || (dst.symlink_metadata().is_err() && !new_files.contains_key(rel))
                || Self::disk_matches_flat_file(&dst, of)
                || new_files.get(rel).is_some_and(|nf| Self::disk_matches_flat_file(&dst, nf))
            {
                continue;
            }
            bail!(
                "local uncommitted changes to '{rel}' in line '{}' would be overwritten; commit or stash them first",
                line.name
            );
        }
        Ok(())
    }

    pub fn check_tree_transition_safe(
        &self,
        line: &LineRecord,
        old_heads: &BTreeMap<String, String>,
        new_heads: &BTreeMap<String, String>,
    ) -> Result<()> {
        self.check_tree_transition_safe_with_router(line, old_heads, new_heads, None)
    }

    fn check_tree_transition_safe_with_router(
        &self,
        line: &LineRecord,
        old_heads: &BTreeMap<String, String>,
        new_heads: &BTreeMap<String, String>,
        router_override: Option<&LayerRouter>,
    ) -> Result<()> {
        if Self::only_main_changed(old_heads, new_heads) {
            return self.check_main_entries_transition_safe_with_router(
                line,
                old_heads.get("main").map(String::as_str),
                new_heads.get("main").map(String::as_str),
                router_override,
            );
        }
        if old_heads.get("main") != new_heads.get("main") {
            let pending = self.read_pending_workspace_json(&line.name)?.and(new_heads.get("main").map(String::as_str));
            self.check_no_staged_git_index_edits(line, old_heads.get("main").map(String::as_str), true, pending)?;
        }
        let (old_files, _new_files, deleted_owned) = self.preflight_flat_tree_transition(line, old_heads, new_heads)?;
        let deleted_set: BTreeSet<&str> = deleted_owned.iter().map(String::as_str).collect();
        let root = Path::new(&line.path);
        let mut target_line = line.clone();
        target_line.layer_heads = new_heads.clone();
        for gl in self.main_gitlink_dirs(&target_line)? {
            Self::ensure_ancestors_traversable(root, &gl, &deleted_set)?;
            if !old_files.contains_key(&gl)
                && !Self::has_deleted_ancestor(&gl, &deleted_set)
                && root.join(&gl).symlink_metadata().is_ok_and(|md| md.file_type().is_symlink() || !md.is_dir())
            {
                bail!("untracked file '{gl}' in line '{}' would be overwritten by submodule; move or remove it first", line.name);
            }
        }
        Ok(())
    }

    fn preflight_flat_tree_transition(
        &self,
        line: &LineRecord,
        old_heads: &BTreeMap<String, String>,
        new_heads: &BTreeMap<String, String>,
    ) -> Result<(BTreeMap<String, FlatFile>, BTreeMap<String, FlatFile>, BTreeSet<String>)> {
        let root = Path::new(&line.path);
        let (old_files, new_files) = (self.collect_heads_files(old_heads)?, self.collect_heads_files(new_heads)?);
        let deleted_owned: BTreeSet<String> = old_files
            .keys()
            .filter(|k| !new_files.contains_key(*k) && !self.is_managed_cache_symlink(&root.join(k)))
            .cloned()
            .collect();
        let deleted_refs: BTreeSet<&str> = deleted_owned.iter().map(String::as_str).collect();
        self.check_untracked_collisions(line, &old_files, &new_files, &deleted_refs)?;
        self.check_dirty_tracked_collisions(line, &old_files, &new_files, None)?;
        let (old_main, new_main) = (old_heads.get("main").map(String::as_str), new_heads.get("main").map(String::as_str));
        if old_main != new_main {
            let allow = self.read_pending_workspace_json(&line.name)?.and(new_main);
            self.check_no_staged_git_index_edits(line, old_main, true, allow)?;
        }
        for rel in &deleted_refs {
            Self::ensure_ancestors_traversable(root, rel, &deleted_refs)?;
        }
        for (rel, f) in &new_files {
            if !old_files.get(rel).is_some_and(|of| Self::flat_file_same_content(of, f)) {
                Self::ensure_ancestors_traversable(root, rel, &deleted_refs)?;
            }
        }
        Ok((old_files, new_files, deleted_owned))
    }

    fn remove_tracked_file_and_prune(&self, root: &Path, rel: &str, kind: &str) -> Result<()> {
        let p = root.join(rel);
        if p.symlink_metadata().is_ok() && !self.is_managed_cache_symlink(&p) {
            if let Err(e) = fs::remove_file(&p)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e).with_context(|| format!("remove {kind} file {}", p.display()));
            }
            Self::prune_empty_parents(root, &p);
        }
        Ok(())
    }

    pub fn sync_line_workspace_from_trees(&self, line: &LineRecord, old_heads: &BTreeMap<String, String>) -> Result<()> {
        if Self::only_main_changed(old_heads, &line.layer_heads) {
            return self.sync_main_entries_fast(
                line,
                old_heads.get("main").map(String::as_str),
                line.layer_heads.get("main").map(String::as_str),
            );
        }
        let root = Path::new(&line.path);
        fs::create_dir_all(root)?;
        let (old_files, new_files, deleted_owned) = self.preflight_flat_tree_transition(line, old_heads, &line.layer_heads)?;
        let deleted_refs: BTreeSet<&str> = deleted_owned.iter().map(String::as_str).collect();
        for rel in &deleted_refs {
            self.remove_tracked_file_and_prune(root, rel, "deleted tracked")?;
        }
        for (rel, f) in &new_files {
            if !old_files.get(rel).is_some_and(|of| Self::flat_file_same_content(of, f)) {
                Self::ensure_no_symlink_ancestors(root, rel)?;
                self.write_flat_file(line, rel, f)?;
            }
        }
        for gl in self.main_gitlink_dirs(line)? {
            Self::ensure_ancestors_traversable(root, &gl, &deleted_refs)?;
            fs::create_dir_all(root.join(gl))?;
        }
        Ok(())
    }

    pub(crate) fn prune_empty_parents(root: &Path, path: &Path) {
        let mut cur = path.parent();
        while let Some(dir) = cur {
            if dir == root || !dir.starts_with(root) || fs::remove_dir(dir).is_err() {
                break;
            }
            cur = dir.parent();
        }
    }

    pub(crate) fn insert_line_row(&self, tx: &rusqlite::Transaction<'_>, l: &LineRecord, pending: Option<&str>) -> Result<()> {
        if Self::line_is_archived_tx(tx, &l.name)? {
            bail!("line '{}' is archived; restore it with `layr sys restore {}`", l.name, l.name);
        }
        let managed = self.is_managed_line_parts(&l.name, &l.path, l.storage_id.as_deref(), l.is_attached);
        let stored_path =
            if managed { self.project_dir.join("lines").join(&l.name).to_string_lossy().to_string() } else { l.path.clone() };
        tx.execute(
            "INSERT INTO lines(name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, pending_from_heads_json, storage_id, is_attached, created_at, write_activity_at, write_activity_gen)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![l.name, stored_path, l.mount_kind, serde_json::to_string(&l.layer_heads)?, l.active_epoch as i64,
                    l.attached_ref, l.change_id, serde_json::to_string(&l.dirty_paths)?, pending, l.storage_id, i32::from(!managed), l.created_at,
                    l.write_activity.to_db(), l.write_activity_gen],
        )?;
        Ok(())
    }

    /// Write all stacked `Layer`s (`main` first, then private layers on top) into the line folder
    /// without deleting untracked files or ignored build outputs.
    pub fn materialize_line_layers(&self, line: &LineRecord) -> Result<()> {
        self.populate_line(line, false).map(|_| ())
    }

    /// Fast materialization into a freshly created empty directory (skips per-file collision checks).
    pub fn materialize_fresh_line_layers(&self, line: &LineRecord) -> Result<()> {
        self.populate_line(line, true).map(|_| ())
    }

    /// Populate `line` from its `layer_heads`. When `fresh` is true, clones unchanged regular files
    /// via CoW `FICLONE` from a settled managed donor line on the same device when possible, and
    /// returns `(raw_seeds, main_tree)` for every Git-backed regular file written.
    pub(crate) fn populate_line(
        &self,
        line: &LineRecord,
        fresh: bool,
    ) -> Result<(Vec<(String, crate::stat_cache::StatEntry)>, Option<BTreeMap<String, crate::repo_merge::GitTreeLeaf>>)> {
        let _pin = self.pool.pin_git_packs(false)?;
        let root = Path::new(&line.path);
        fs::create_dir_all(root)?;
        let keys = self.all_layer_keys()?;
        let mut git_leaves: BTreeMap<String, crate::repo_merge::GitTreeLeaf> = BTreeMap::new();
        let mut main_tree: Option<BTreeMap<String, crate::repo_merge::GitTreeLeaf>> = None;
        let mut gitlinks: Vec<String> = Vec::new();
        let mut private_files: BTreeMap<String, FlatFile> = BTreeMap::new();
        for (lname, is_git, oid) in self.ordered_layer_heads(&line.layer_heads)? {
            let commit = self.get_commit(oid)?.ok_or_else(|| anyhow!("missing commit {oid} for layer '{lname}'"))?;
            if lname == crate::layer::MAIN_LAYER || is_git || commit.tree_id.len() == 40 {
                let entries = self.read_git_tree_entries(&GitOid::from_hex(&commit.tree_id)?)?;
                if fresh && lname == crate::layer::MAIN_LAYER {
                    main_tree = Some(entries.clone());
                }
                for (rel, leaf) in entries {
                    private_files.remove(&rel);
                    if leaf.is_gitlink() {
                        gitlinks.push(rel);
                    } else {
                        git_leaves.insert(rel, leaf);
                    }
                }
            } else if keys.contains_key(&lname) {
                for (rel, f) in self.read_commit_files(&commit)? {
                    git_leaves.remove(&rel);
                    private_files.insert(rel, f);
                }
            }
        }
        if fresh {
            let mut dirs = BTreeSet::new();
            for rel in git_leaves.keys().chain(private_files.keys()) {
                if let Some(par) = Path::new(rel).parent()
                    && !par.as_os_str().is_empty()
                {
                    dirs.insert(par);
                }
            }
            for d in dirs {
                fs::create_dir_all(root.join(d))?;
            }
        }

        // On Linux with CoW filesystems (btrfs/XFS), clone regular Git-backed files from an
        // existing settled donor line (preferring `main`) verified pre+post by open-fd fstat.
        let mut raw_seeds: Vec<(String, crate::stat_cache::StatEntry)> = Vec::new();
        let mut pool_needed: Vec<(String, crate::repo_merge::GitTreeLeaf)> = Vec::new();
        let donor = if fresh && cfg!(target_os = "linux") && !git_leaves.is_empty() {
            self.list_lines().ok().and_then(|ls| {
                ls.into_iter().find_map(|l| {
                    if l.name == line.name || l.is_attached || l.mount_kind != "native" || !same_fs_dev(Path::new(&l.path), root)
                    {
                        return None;
                    }
                    let droot = PathBuf::from(&l.path);
                    let fence = crate::stat_cache::StatFence::read(&droot, false)?;
                    let map = self.load_stat_cache(&l.name, Some(fence));
                    (!map.is_empty()).then_some((droot, fence, map))
                })
            })
        } else {
            None
        };
        if let Some((donor_root, donor_fence, donor_stat)) = donor {
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt;
            #[cfg(unix)]
            let mut donor_cursor = layr_objects::fsutil::DirCursor::open(&donor_root);
            let mut ficlone_ok = true;
            for (rel, leaf) in git_leaves {
                if !ficlone_ok || leaf.is_symlink() {
                    pool_needed.push((rel, leaf));
                    continue;
                }
                let oid_hex = leaf.oid.to_hex();
                let want_exec = leaf.mode == 0o100755;
                let Some(entry) = donor_stat
                    .get(&rel)
                    .filter(|e| e.settled(&donor_fence) && e.git_oid == oid_hex && ((e.mode() & 0o111) != 0) == want_exec)
                else {
                    pool_needed.push((rel, leaf));
                    continue;
                };
                let cloned: Option<fs::Metadata> = (|| {
                    #[cfg(unix)]
                    let src_f = match donor_cursor.as_mut() {
                        Some(cur) => cur.open_file(&rel)?,
                        None => {
                            Self::ensure_no_symlink_ancestors(&donor_root, &rel).ok()?;
                            layr_objects::fsutil::open_nofollow(&donor_root.join(&rel), false, false).ok()?
                        }
                    };
                    #[cfg(not(unix))]
                    let src_f = {
                        Self::ensure_no_symlink_ancestors(&donor_root, &rel).ok()?;
                        layr_objects::fsutil::open_nofollow(&donor_root.join(&rel), false, false).ok()?
                    };
                    let m1 = src_f.metadata().ok()?;
                    if !m1.is_file() || !entry.matches(&crate::stat_cache::StatEntry::from_meta(&m1, String::new())) {
                        return None;
                    }
                    let dst_path = root.join(&rel);
                    let mode = leaf.mode & 0o777;
                    let mut dst_opts = fs::OpenOptions::new();
                    dst_opts.write(true).create_new(true);
                    #[cfg(unix)]
                    dst_opts.mode(mode).custom_flags(libc::O_NOFOLLOW);
                    let dst_f = dst_opts.open(&dst_path).ok()?;
                    match layr_objects::reflink::try_ficlone_fd(&src_f, &dst_f) {
                        Ok(true) => {
                            let m2 = src_f.metadata().ok();
                            if !m2.as_ref().is_some_and(|m| {
                                m.is_file() && entry.matches(&crate::stat_cache::StatEntry::from_meta(m, String::new()))
                            }) {
                                drop(dst_f);
                                let _ = fs::remove_file(&dst_path);
                                return None;
                            }
                            let mut dm = match dst_f.metadata() {
                                Ok(m) => m,
                                Err(_) => {
                                    drop(dst_f);
                                    let _ = fs::remove_file(&dst_path);
                                    return None;
                                }
                            };
                            #[cfg(unix)]
                            if (dm.permissions().mode() & 0o777) != mode {
                                if dst_f.set_permissions(fs::Permissions::from_mode(mode)).is_err() {
                                    drop(dst_f);
                                    let _ = fs::remove_file(&dst_path);
                                    return None;
                                }
                                dm = match dst_f.metadata() {
                                    Ok(m) => m,
                                    Err(_) => {
                                        drop(dst_f);
                                        let _ = fs::remove_file(&dst_path);
                                        return None;
                                    }
                                };
                            }
                            layr_objects::cost::inc(layr_objects::cost::Cost::ReflinkFiles);
                            Some(dm)
                        }
                        Ok(false) => {
                            ficlone_ok = false;
                            drop(dst_f);
                            let _ = fs::remove_file(&dst_path);
                            None
                        }
                        Err(_) => {
                            drop(dst_f);
                            let _ = fs::remove_file(&dst_path);
                            None
                        }
                    }
                })();
                if let Some(dm) = cloned {
                    raw_seeds.push((rel, crate::stat_cache::StatEntry::from_meta(&dm, oid_hex)));
                } else {
                    pool_needed.push((rel, leaf));
                }
            }
        } else {
            pool_needed = git_leaves.into_iter().collect();
        }

        // Inflate remaining Git blobs in parallel (CPU-bound), then write sequentially to avoid
        // multi-thread filesystem inode-tree lock contention (e.g. btrfs_tree_lock_nested).
        let pinned = _pin.is_some();
        let git_vec: Vec<(String, GitOid, FlatFile)> = pool_needed
            .into_par_iter()
            .map(|(rel, leaf)| {
                let (_bk, bytes) =
                    if pinned { self.pool.get_git_object_pinned(&leaf.oid)? } else { self.pool.get_git_object(&leaf.oid)? };
                Ok((rel, leaf.oid, FlatFile { mode: leaf.mode & 0o777, bytes, symlink: leaf.is_symlink(), mtime: 0 }))
            })
            .collect::<Result<Vec<_>>>()?;
        for (rel, oid, f) in &git_vec {
            if !fresh {
                self.write_flat_file(line, rel, f)?;
            } else if let Some(meta) = f.write_to_meta(&root.join(rel), true)? {
                raw_seeds.push((rel.clone(), crate::stat_cache::StatEntry::from_meta(&meta, oid.to_hex())));
            }
        }
        for (rel, f) in &private_files {
            if !fresh {
                self.write_flat_file(line, rel, f)?;
            } else {
                f.write_to(&root.join(rel), true)?;
            }
        }
        for gl in gitlinks {
            Self::ensure_ancestors_traversable(root, &gl, &BTreeSet::new())?;
            fs::create_dir_all(root.join(gl))?;
        }
        Ok((raw_seeds, main_tree))
    }

    /// Local changes only, for callers that don't need a comparison with sibling lines.
    pub fn workspace_changes(&self, line_name: &str) -> Result<BTreeMap<String, Vec<FileStatus>>> {
        self.repair_pending_workspace(line_name)?;
        let line = self.require_line(line_name)?;
        self.workspace_changes_unlocked(&line)
    }

    pub fn workspace_changes_unlocked(&self, line: &LineRecord) -> Result<BTreeMap<String, Vec<FileStatus>>> {
        Ok(self.status_fast_native(line)?.0)
    }

    pub fn workspace_changes_readonly(
        &self,
        line: &LineRecord,
    ) -> Result<(BTreeMap<String, Vec<FileStatus>>, Option<WriteActivity>)> {
        let root = Path::new(&line.path);
        let layers = self.effective_layers_for_line(root)?;
        let scan = self.scan_workspace(line, &layers, None, None, false, false)?;
        let act = (line.mount_kind == "native" && !line.pending_workspace_op)
            .then(|| Self::dirty_write_activity(root, &scan.dirty))
            .filter(|at| *at != line.write_activity);
        Ok((scan.changes, act))
    }

    /// Block a main-layer tree operation only for uncommitted changes still owned by main.
    pub fn ensure_line_clean_for_tree_op(&self, line_name: &str, op: &str) -> Result<()> {
        self.repair_pending_workspace(line_name)?;
        let line = self.require_line(line_name)?;
        self.ensure_line_clean_unlocked(&line, op)
    }

    pub(crate) fn ensure_line_clean_unlocked(&self, line: &LineRecord, op: &str) -> Result<()> {
        let changes = self.workspace_changes_unlocked(line)?;
        let router = LayerRouter::from_layers(&self.list_layers().unwrap_or_default()).ok();
        let dirty: Vec<String> = changes
            .get(crate::layer::MAIN_LAYER)
            .into_iter()
            .flat_map(|v| v.iter())
            .filter(|fs| {
                fs.kind != FileChangeKind::Conflicted
                    && !(fs.kind == FileChangeKind::Deleted
                        && router.as_ref().is_some_and(|r| r.layer_for_path(&fs.path) != crate::layer::MAIN_LAYER))
            })
            .map(|fs| fs.path.clone())
            .collect();
        if !dirty.is_empty() {
            let preview = dirty.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
            let suffix = if dirty.len() > 5 { format!(" (+{} more)", dirty.len() - 5) } else { String::new() };
            bail!("line '{}' has uncommitted changes ({preview}{suffix}); commit or stash them before {op}", line.name);
        }
        Ok(())
    }

    /// Atomically clear `lines.pending_from_heads_json` ONLY if `layer_heads_json` still matches
    /// the heads that were just reconciled on disk (so a concurrent CAS winner's pending repair
    /// marker can never be cleared by an earlier writer).
    pub fn clear_workspace_sync_pending(&self, line_name: &str, reconciled_heads: &BTreeMap<String, String>) -> Result<()> {
        let heads_json = serde_json::to_string(reconciled_heads)?;
        self.db.write(|tx| {
            tx.execute(
                "UPDATE lines SET pending_from_heads_json = NULL, pending_git_only = 0, write_activity_gen = write_activity_gen + 1
                 WHERE name = ?1 AND layer_heads_json = ?2",
                params![line_name, heads_json],
            )?;
            Ok(())
        })
    }

    /// If a previous atomic DB CAS committed a new head (`pending_from_heads_json IS NOT NULL`)
    /// but failed while syncing the working tree or `.git`, finish reconciling the workspace from
    /// the atomically recorded pre-CAS heads to the current DB head and clear the flag via CAS.
    /// Acquire an exclusive advisory lock for workspace + `.git` synchronization on `line_name`
    /// using Rust std `File::lock()` (prevents concurrent `status` repair from racing an active
    /// `land`/`rebase` on `.git/index.lock`).
    pub(crate) fn open_lock_file(lock_path: &Path) -> Result<fs::File> {
        if let Some(par) = lock_path.parent() {
            fs::create_dir_all(par)?;
        }
        fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .with_context(|| format!("open lock {}", lock_path.display()))
    }

    fn lock_file_path(lock_path: &Path, label: &str) -> Result<fs::File> {
        let file = Self::open_lock_file(lock_path)?;
        file.lock().with_context(|| format!("lock {label}"))?;
        Ok(file)
    }

    pub(crate) fn line_workspace_lock_path(&self, line_name: &str) -> PathBuf {
        self.project_dir.join("locks").join(format!("line-{}.lock", ObjectId::hash_bytes(line_name.as_bytes()).to_hex()))
    }

    fn archive_move_lock_path(&self) -> PathBuf {
        self.project_dir.join("locks").join("archive-move.lock")
    }

    /// Archive and restore hold this exclusively around their DB write, rename and rollback.
    /// Lock order: line workspace lock, then this, then the snapshot barrier.
    pub(crate) fn lock_archive_moves(&self) -> Result<fs::File> {
        Self::lock_file_path(&self.archive_move_lock_path(), "archive moves")
    }

    /// Shared side, for readers that need workspaces to stay where the DB says. With `create`
    /// false a missing lock file means no lock (for callers that must not write).
    pub(crate) fn lock_archive_moves_shared(&self, create: bool) -> Result<Option<fs::File>> {
        let path = self.archive_move_lock_path();
        let file = if create {
            Self::open_lock_file(&path)?
        } else {
            match fs::OpenOptions::new().read(true).open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e).with_context(|| format!("open lock {}", path.display())),
            }
        };
        file.lock_shared().context("lock archive moves (shared)")?;
        Ok(Some(file))
    }

    pub fn lock_line_workspace(&self, line_name: &str) -> Result<LineWorkspaceGuard> {
        let _line = Self::lock_file_path(&self.line_workspace_lock_path(line_name), &format!("line workspace '{line_name}'"))?;
        let _barrier = self.pool.lock_gc_shared()?;
        Ok(LineWorkspaceGuard { _line, _barrier })
    }

    /// Non-blocking lock on the line lock file only (without `snapshot_barrier`), preserving
    /// canonical lock order `line lock -> archive-move.lock` for cache directory sweeps.
    pub fn try_lock_line_file(&self, line_name: &str) -> Result<fs::File> {
        let f = Self::open_lock_file(&self.line_workspace_lock_path(line_name))?;
        f.try_lock().with_context(|| format!("line workspace '{line_name}' is busy"))?;
        Ok(f)
    }

    /// During host startup a concurrent CLI can itself be waiting for the host.
    pub fn try_lock_line_workspace(&self, line_name: &str) -> Result<LineWorkspaceGuard> {
        let _line = self.try_lock_line_file(line_name)?;
        let _barrier = self.pool.snapshot_barrier()?;
        _barrier.try_lock_shared().with_context(|| format!("GC barrier is busy for line '{line_name}'"))?;
        Ok(LineWorkspaceGuard { _line, _barrier })
    }

    pub(crate) fn lock_home_attach(&self) -> Result<fs::File> {
        Self::lock_file_path(&self.home.join("locks/attach.lock"), "home attach")
    }

    pub(crate) fn read_pending_workspace_json(&self, line_name: &str) -> Result<Option<String>> {
        self.db
            .query_opt("SELECT pending_from_heads_json FROM lines WHERE name = ?1", params![line_name], |r| {
                r.get::<_, Option<String>>(0)
            })
            .map(|o| o.flatten())
    }

    pub fn has_pending_workspace_op(&self, line_name: &str) -> Result<bool> {
        Ok(self.read_pending_workspace_json(line_name)?.is_some())
    }

    pub fn repair_pending_workspace(&self, line_name: &str) -> Result<bool> {
        if self.read_pending_workspace_json(line_name)?.is_none() {
            return Ok(false);
        }
        // Serialize with any in-flight `finish_prepared_merge` / `refresh_line_git`, then re-check
        // so an active writer finishes cleanly without concurrent `.git/index.lock` contention.
        let _ws_lock = self.lock_line_workspace(line_name)?;
        self.repair_pending_workspace_unlocked(line_name)
    }

    pub fn repair_pending_workspace_unlocked(&self, line_name: &str) -> Result<bool> {
        let Some((raw, git_only)) = self.db.query_opt(
            "SELECT pending_from_heads_json, pending_git_only FROM lines WHERE name = ?1 AND pending_from_heads_json IS NOT NULL",
            [line_name],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
        )?
        else {
            return Ok(false);
        };
        let from_heads: BTreeMap<String, String> =
            serde_json::from_str(&raw).with_context(|| format!("parse pending_from_heads_json for line '{line_name}'"))?;
        if let Some(line) = self.get_line(line_name)? {
            if git_only {
                if self.vfs_offline(&line) || !Path::new(&line.path).is_dir() {
                    bail!("cannot repair Git on offline line '{line_name}'");
                }
                self.check_no_staged_git_index_edits(
                    &line,
                    from_heads.get("main").map(String::as_str),
                    false,
                    line.layer_heads.get("main").map(String::as_str),
                )?;
            } else {
                self.sync_line_workspace_from_trees(&line, &from_heads)?;
            }
            if line.layer_heads.get(crate::layer::MAIN_LAYER) != from_heads.get(crate::layer::MAIN_LAYER) {
                self.refresh_line_git_cas_unlocked(
                    line_name,
                    Some(from_heads.get(crate::layer::MAIN_LAYER).map(String::as_str)),
                )?;
            }
            self.clear_workspace_sync_pending(line_name, &line.layer_heads)?;
        }
        Ok(true)
    }

    pub fn refresh_line_git(&self, line_name: &str) -> Result<()> {
        let _ws_lock = self.lock_line_workspace(line_name)?;
        self.refresh_line_git_unlocked(line_name)?;
        self.sync_common_refs(&[], &[])
    }

    pub fn refresh_line_git_cas_unlocked(&self, line_name: &str, expected_old: Option<Option<&str>>) -> Result<()> {
        let Some(line) = self.get_line(line_name)? else { return Ok(()) };
        self.refresh_line_git_for_record_cas(&line, expected_old)
    }

    pub fn refresh_line_git_unlocked(&self, line_name: &str) -> Result<()> {
        self.refresh_line_git_cas_unlocked(line_name, None)
    }

    /// Register a mounted live FUSE line row using the single canonical `insert_line_row` SQL.
    pub fn register_fuse_line(&self, line: &LineRecord) -> Result<()> {
        self.persist_line(line, None)
    }

    pub(crate) fn finish_line_creation(&self, line: &LineRecord) {
        let _ = fs::remove_file(self.line_workspace_lock_path(&line.name).with_extension("creating"));
    }

    // Git cannot represent main as both a branch and a directory. Reserve the
    // branch even before the first snap. Layr still resolves nested names.
    pub(crate) fn mirrorable_ref(name: &str) -> bool {
        !name.starts_with("refs/stash/") && !name.starts_with("refs/heads/main/")
    }

    /// Populate a standalone `.git` control directory for ephemeral run workspaces.
    pub fn sync_workspace_git(&self, worktree: &Path, git_dir: &Path, branch: &str, head_oid: Option<&str>) -> Result<()> {
        let all_refs = self.list_refs(Some("main"), None)?;
        let mut map = BTreeMap::new();
        for r in &all_refs {
            if r.name.starts_with("refs/remotes/") || r.name == MAIN_REF || !Self::mirrorable_ref(&r.name) {
                continue;
            }
            let oid = GitOid::from_hex(&r.target_oid)
                .with_context(|| format!("invalid main ref OID '{}' for '{}'", r.target_oid, r.name))?;
            map.insert(r.name.clone(), oid);
        }
        let head = head_oid
            .map(|s| GitOid::from_hex(s).with_context(|| format!("invalid main head OID '{s}' for '{branch}'")))
            .transpose()?;
        let extra_alts: Vec<_> = [self.git_packs_dir()].into_iter().filter(|p| p.is_dir()).collect();
        let new_tree = head_oid.and_then(|h| self.get_commit(h).ok().flatten()).and_then(|c| GitOid::from_hex(&c.tree_id).ok());
        crate::git::sync_line_dot_git_cas(worktree, git_dir, &self.pool, branch, head.as_ref(), &map, &extra_alts, new_tree)?;
        let own_ref = format!("refs/heads/{branch}");
        let refs: Vec<_> = all_refs
            .into_iter()
            .filter(|r| r.name.starts_with("refs/remotes/") || (r.name == MAIN_REF && own_ref != MAIN_REF))
            .collect();
        self.mirror_git_refs(git_dir, &["refs/remotes/", MAIN_REF], &refs, &[])?;
        self.sync_git_dir_remotes(git_dir);
        self.sync_git_dir_cache_excludes(worktree, git_dir);
        Ok(())
    }

    /// The git remotes for line `.git/config` files: each project-local remote with a Git URL
    /// (`layr trust remote add --local`), and `origin` from `git.origin` when it is set.
    pub fn line_git_remotes(&self) -> Result<BTreeMap<String, String>> {
        let cfg = self.load_project_local_config()?;
        let mut remotes: BTreeMap<String, String> = cfg
            .remotes
            .into_iter()
            .filter(|(_, r)| crate::git_remotes::is_git_remote_url(&r.url))
            .map(|(name, r)| (name, r.url.trim().to_string()))
            .collect();
        if let Some(url) = cfg.git.origin.filter(|u| crate::git_remotes::origin_setting_ok(u)) {
            remotes.insert("origin".into(), url);
        }
        Ok(remotes)
    }

    pub(crate) fn sync_git_dir_remotes(&self, git_dir: &Path) {
        if let Err(e) = self.line_git_remotes().and_then(|r| crate::git_remotes::sync_git_config_remotes(git_dir, &r)) {
            eprintln!("warning: git remotes in {} not updated: {e:#}", git_dir.join("config").display());
        }
    }

    pub(crate) fn sync_git_dir_cache_excludes(&self, worktree: &Path, git_dir: &Path) {
        if worktree == git_dir {
            return;
        }
        let real_git = fs::symlink_metadata(git_dir)
            .ok()
            .filter(|m| m.file_type().is_symlink())
            .and_then(|_| fs::canonicalize(git_dir).ok().zip(fs::canonicalize(self.project_dir.join("git")).ok()))
            .and_then(|(g, r)| (g.parent() == Some(r.as_path())).then_some(g))
            .unwrap_or_else(|| git_dir.to_path_buf());
        let r = self.load_effective_config(Some(worktree)).and_then(|cfg| {
            let linked: Vec<String> = cfg
                .caches
                .values()
                .filter(|d| {
                    let rel = d.path.trim_end_matches('/');
                    Self::validate_workspace_rel_path(worktree, rel).is_ok() && self.is_managed_cache_symlink(&worktree.join(rel))
                })
                .map(|d| d.path.clone())
                .collect();
            crate::git_remotes::sync_git_info_exclude(&real_git, &linked)
        });
        if let Err(e) = r {
            eprintln!("warning: git exclude in {} not updated: {e:#}", real_git.join("info/exclude").display());
        }
    }

    /// Update `<line_git_dir>/info/exclude` for managed cache symlinks present in `line`.
    pub fn sync_line_cache_excludes(&self, line: &LineRecord) {
        let root = Path::new(&line.path);
        if self.is_valid_line_git_dir(line) {
            self.sync_git_dir_cache_excludes(root, &self.line_git_dir(line));
        }
    }

    /// Rewrite the `remote` sections of `common.git/config` from `line_git_remotes`, without
    /// touching refs or the index. Returns the names of the lines whose config changed.
    pub fn sync_all_line_git_remotes(&self) -> Result<Vec<String>> {
        let remotes = self.line_git_remotes()?;
        if !crate::git_remotes::sync_git_config_remotes(&self.common_git(), &remotes)? {
            return Ok(Vec::new());
        }
        Ok(self.list_lines()?.into_iter().map(|l| l.name).collect())
    }

    pub(crate) fn refresh_line_git_for_record_with_hints(
        &self,
        line: &LineRecord,
        stat_hint: Option<&HashMap<String, crate::stat_cache::StatEntry>>,
        tree_hint: Option<&BTreeMap<String, crate::repo_merge::GitTreeLeaf>>,
    ) -> Result<()> {
        self.sync_worktree_with_hints(line, None, false, stat_hint, tree_hint)
    }

    fn refresh_line_git_for_record_cas(&self, line: &LineRecord, expected_old: Option<Option<&str>>) -> Result<()> {
        let line_dir = Path::new(&line.path);
        if !line_dir.is_dir() || self.vfs_offline(line) {
            return Ok(());
        }
        self.sync_worktree(line, expected_old, true)
    }

    // -------------------------------------------------------------------------
    // Working-Copy Scanning, Status, Overlap Radar, Diff, Commit (ADR-0003/0004)
    // -------------------------------------------------------------------------

    pub fn status(&self, line_name: &str) -> Result<StatusReport> {
        self.status_with_options(line_name, true, |_| None, None)
    }

    /// Map each layer head of `line` to its committed tree ID.
    pub fn line_head_trees(&self, line: &LineRecord) -> Result<BTreeMap<String, String>> {
        line.layer_heads
            .iter()
            .map(|(layer, oid)| Ok((layer.clone(), self.get_commit(oid)?.context("missing head commit")?.tree_id)))
            .collect()
    }

    /// `live` lists another LayrFS line's dirty paths. `own` is what a live LayrFS host reports for
    /// this line: when its lower trees are the line's heads, only the paths it lists are read.
    pub fn status_with_options(
        &self,
        line_name: &str,
        all_overlaps: bool,
        live: impl Fn(&str) -> Option<HashSet<String>>,
        own: Option<LiveLower>,
    ) -> Result<StatusReport> {
        self.repair_pending_workspace(line_name)?;
        let line = self.require_line(line_name)?;
        let (own, full_scan_reason) = match self.live_dirty_set(&line, own) {
            Ok(dirty) => (dirty, None),
            Err(reason) => (None, Some(reason.to_owned())),
        };
        let scan = self.scan_workspace_inner(
            &line,
            &self.effective_layers_for_line(Path::new(&line.path))?,
            None,
            own.as_ref(),
            true,
            false,
            true,
        )?;
        let (changes_by_layer, _all_dirty) = (scan.changes, scan.dirty);
        let git_head_warning = self.check_line_git_head_synced(&line).err().map(|e| format!("{e:#}"));
        let mut status = StatusReport {
            line: line.name,
            layer_heads: line.layer_heads,
            changes_by_layer,
            overlaps: BTreeMap::new(),
            unlanded_overlaps: BTreeMap::new(),
            stale_overlap_lines: Vec::new(),
            unrecorded_overlap_lines: Vec::new(),
            uncovered_lines: Vec::new(),
            unlanded_paths: Vec::new(),
            base_ahead: 0,
            ahead_commits: Vec::new(),
            head_has_conflicts: false,
            base_behind: 0,
            latest_checkpoint: None,
            checks_at_head: Vec::new(),
            next: Vec::new(),
            git_head_warning,
            full_scan_reason,
        };
        self.fill_line_status(&mut status, all_overlaps, live)?;
        Ok(status)
    }

    /// Without a target commit compare the selected base (default HEAD) to disk.
    pub fn collect_diff_between(
        &self,
        line_name: &str,
        layer: Option<&str>,
        paths: &[String],
        base: Option<&str>,
        target: Option<&str>,
        diff: &mut Diff,
    ) -> Result<()> {
        let _pin = self.pool.pin_git_packs(false)?;
        let matches =
            |p: &str| paths.is_empty() || paths.iter().any(|f| p == f || p.strip_prefix(f).is_some_and(|s| s.starts_with('/')));
        let commit = |id: &str| self.get_commit(id)?.ok_or_else(|| anyhow!("missing commit {id}"));
        let read = |entry: Option<(GitOid, u32)>| {
            entry
                .map(|(oid, mode)| -> Result<_> {
                    if mode == 0o160000 {
                        return Ok((format!("Subproject commit {oid}\n").into_bytes(), mode));
                    }
                    let (kind, bytes) = self.pool.get_git_object(&oid)?;
                    if kind != GitObjKind::Blob {
                        bail!("expected Git blob {oid}");
                    }
                    Ok((bytes, mode))
                })
                .transpose()
        };
        let flat = |f: &FlatFile| {
            (
                f.bytes.clone(),
                if f.symlink {
                    0o120000
                } else if f.mode & 0o111 != 0 {
                    0o100755
                } else {
                    0o100644
                },
            )
        };
        let base = base.map(commit).transpose()?;
        let layer = if base.is_some() { Some(layer.unwrap_or("main")) } else { layer };
        if let Some(a) = &base
            && Some(a.layer.as_str()) != layer
        {
            bail!("diff layer mismatch");
        }
        if let Some(id) = target {
            let a = base.context("missing diff base")?;
            let b = commit(id)?;
            if a.layer != b.layer {
                bail!("diff layer mismatch");
            }
            diff.hash.update(a.oid.as_bytes()).update(b.oid.as_bytes());
            if self.layer_uses_git_objects(&a.layer) {
                let (old, new) = (GitOid::from_hex(&a.tree_id)?, GitOid::from_hex(&b.tree_id)?);
                return self.diff_git_tree_entries(b"", Some(old), Some(new), &mut |p, x, y| {
                    let p = String::from_utf8(p)?;
                    if matches(&p) {
                        diff.file(&p, read(x)?, read(y)?);
                    }
                    Ok(())
                });
            }
            let (old, new) = (self.read_commit_files(&a)?, self.read_commit_files(&b)?);
            for p in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
                if matches(p) {
                    diff.file(p, old.get(p).map(flat), new.get(p).map(flat));
                }
            }
            return Ok(());
        }
        let line = self.require_line(line_name)?;
        let root = Path::new(&line.path);
        if base.is_some() && line.mount_kind == "lazy" {
            bail!("cannot diff against an unavailable workspace");
        }
        let scan = self.scan_layers_against(&line, &self.effective_layers_for_line(root)?, base.as_ref(), None)?;
        for (name, items) in scan.changes {
            if layer.is_some_and(|l| l != name) || items.is_empty() {
                continue;
            }
            let head = base.as_ref().map(|c| &c.oid).or_else(|| line.layer_heads.get(&name));
            diff.hash.update(name.as_bytes()).update(&[0]).update(head.map_or(&[], String::as_bytes));
            let git = scan.base.get(&name);
            let private = match head {
                Some(id) if git.is_none() => self.read_commit_files(&commit(id)?)?,
                _ => BTreeMap::new(),
            };
            for item in items.iter().filter(|i| matches(&i.path)) {
                let p = &item.path;
                let old = match git.and_then(|m| m.get(p)) {
                    Some(e) => read(Some((e.oid, e.mode)))?,
                    None => private.get(p).map(flat),
                };
                // Look up bytes only in this layer. A deleted path may now belong to another.
                let new = match scan.git.get(&name).and_then(|files| files.get(p)) {
                    Some((e, _)) if e.is_gitlink() => read(Some((e.oid, e.mode)))?,
                    Some((e, bytes)) => Some((e.disk_bytes(root, p, bytes)?.into_owned(), e.mode)),
                    None => scan.private.get(&name).and_then(|files| files.get(p)).map(flat),
                };
                diff.file(p, old, new);
            }
        }
        Ok(())
    }

    /// Reuse the scanner's blob bytes and staged gitlinks, splicing only changed paths onto the
    /// layer's current Git tree (O(changed) tree writes instead of rewriting the whole tree).
    fn snapshot_tree_spliced(
        &self,
        line: &LineRecord,
        scan: &WorkspaceScan,
        layer: &str,
        select: impl Fn(&str) -> bool,
    ) -> Result<GitOid> {
        let root = Path::new(&line.path);
        let head = line.layer_heads.get(layer);
        let base_tree = head
            .map(|o| self.get_commit(o)?.context("missing head commit").and_then(|c| GitOid::from_hex(&c.tree_id)))
            .transpose()?;
        let base_entries = scan.base.get(layer);
        let mut delta: Vec<(&str, Option<&GitTreeLeaf>)> = Vec::new();
        for change in scan.changes.get(layer).into_iter().flatten().filter(|s| select(&s.path)) {
            let path = &change.path;
            if change.kind == FileChangeKind::Deleted {
                if base_entries.and_then(|m| m.get(path)).is_some_and(GitTreeLeaf::is_gitlink)
                    && layer == "main"
                    && self.read_synced_staged_gitlinks(line, head.map(String::as_str))?.is_none_or(|m| m.contains_key(path))
                {
                    bail!(
                        "tracked submodule '{path}' was removed or moved without git; run `git rm` or `git mv` before snapping"
                    );
                }
                delta.push((path.as_str(), None));
            } else {
                let (leaf, bytes) = &scan.git[layer][path];
                if !leaf.is_gitlink() {
                    self.pool.put_git_object(GitObjKind::Blob, &leaf.disk_bytes(root, path, bytes)?)?;
                }
                delta.push((path.as_str(), Some(leaf)));
            }
        }
        let tree_oid = self.splice_git_tree(base_tree, delta.iter().copied())?;
        if let Some(bt) = base_tree {
            let diff = delta.into_iter().map(|(p, l)| (p.as_bytes().to_vec(), l.cloned())).collect();
            crate::git_index::note_tree_diff(bt, tree_oid, diff);
        }
        Ok(tree_oid)
    }

    fn work_scan(&self, line: &LineRecord) -> Result<WorkspaceScan> {
        let layers = self.effective_layers_for_line(Path::new(&line.path))?;
        let scan = self.scan_layers(line, &layers)?;
        if line.mount_kind == "lazy"
            || scan.changes.keys().any(|k| k != "main")
            || line.layer_heads.iter().any(|(l, o)| !self.is_layer_head_readable(l, o))
        {
            bail!("cannot freeze an unavailable workspace or dirty or unreadable upper layers");
        }
        Ok(scan)
    }

    /// The workspace scan when the workspace holds exactly `entries`.
    pub(crate) fn work_files_match(
        &self,
        line: &LineRecord,
        entries: &BTreeMap<String, GitTreeLeaf>,
    ) -> Result<Option<WorkspaceScan>> {
        let scan = self.work_scan(line)?;
        Ok(scan.git["main"].iter().map(|(p, (v, _))| (p, v)).eq(entries.iter()).then_some(scan))
    }

    fn matches_entries(&self, line: &LineRecord, entries: &BTreeMap<String, GitTreeLeaf>) -> Result<bool> {
        Ok(self.work_files_match(line, entries)?.is_some()
            && self.get_line(&line.name)?.is_some_and(|l| l.layer_heads == line.layer_heads))
    }

    /// Check a captured tree against the current workspace without storing new objects.
    pub fn matches_work_tree(&self, name: &str, tree_id: &str, layer_heads: &BTreeMap<String, String>) -> Result<bool> {
        let line = self.get_line(name)?.context("unknown workspace")?;
        if &line.layer_heads != layer_heads {
            return Ok(false);
        }
        self.matches_entries(&line, &self.read_git_tree_entries(&GitOid::from_hex(tree_id)?)?)
    }

    /// Freeze a workspace without creating a commit, changing refs or refreshing the index.
    pub fn capture_work_tree(&self, name: &str, base_oid: &str) -> Result<WorkTree> {
        let _ws = self.lock_line_workspace(name)?;
        self.repair_pending_workspace_unlocked(name)?;
        let line = self.get_line(name)?.context("unknown workspace")?;
        if line.layer_heads.get("main").map(String::as_str) != Some(base_oid) {
            bail!("input_changed: base moved");
        }
        let mut observed = self.work_scan(&line)?;
        let tree_id = self.snapshot_tree_spliced(&line, &observed, "main", |_| true)?.to_hex();
        let dirty_paths = std::mem::take(&mut observed.dirty);
        let entries: BTreeMap<String, GitTreeLeaf> =
            observed.git.remove("main").unwrap_or_default().into_iter().map(|(p, (leaf, _))| (p, leaf)).collect();
        drop(observed);
        if !self.matches_entries(&line, &entries)? {
            bail!("input_changed: workspace changed while capturing the tree");
        }
        let storage_key = line.storage_key().to_owned();
        let mut tree = self.pin_tree(tree_id, line.layer_heads, dirty_paths)?;
        tree.storage_key = Some(storage_key);
        Ok(tree)
    }

    /// Keep a detached revision reachable while a local check is queued or running.
    pub fn pin_run_input(&self, tree_id: String, heads: BTreeMap<String, String>) -> Result<WorkTree> {
        let _barrier = self.pool.lock_gc_shared()?;
        self.pin_tree(tree_id, heads, Vec::new())
    }

    /// The caller holds the shared snapshot barrier through object creation and pinning.
    pub(crate) fn pin_tree(
        &self,
        tree_id: String,
        layer_heads: BTreeMap<String, String>,
        dirty_paths: Vec<String>,
    ) -> Result<WorkTree> {
        let pin = self.pin_run_roots("tree", &(&tree_id, &layer_heads))?;
        Ok(WorkTree { tree_id, layer_heads, dirty_paths, storage_key: None, edits: None, _pin: pin })
    }

    /// The caller holds the shared snapshot barrier from ingestion through pinning.
    pub fn pin_cache_trees(&self, roots: &[ObjectId]) -> Result<RunPin> {
        self.pin_run_roots("cache", &roots)
    }

    fn pin_run_roots(&self, kind: &str, data: &impl serde::Serialize) -> Result<RunPin> {
        fs::create_dir_all(self.project_dir.join("runs"))?;
        let path = self
            .validated_project_subdir("runs")
            .context("invalid runs directory")?
            .join(format!(".{kind}-{}", uuid::Uuid::now_v7()));
        let pin = RunPin { owner: fs::File::create_new(&path)?, path };
        pin.owner.lock()?;
        serde_json::to_writer(&pin.owner, data)?;
        Ok(pin)
    }

    /// A report can be evicted during a fork. Pin its tree under the GC barrier before copying.
    pub(crate) fn retained_work_input(&self, id: &str) -> Result<WorkTree> {
        let barrier = self.pool.lock_gc_shared()?;
        let input: String = self
            .db
            .query_opt("SELECT work_input FROM run_logs WHERE run_id=?1 AND work_input IS NOT NULL", [id], |r| r.get(0))?
            .context("input_expired: no retained work input for this run")?;
        let (tree, heads): (String, BTreeMap<String, String>) = serde_json::from_str(&input)?;
        if !heads.contains_key("main") || !self.pool.has_git(&GitOid::from_hex(&tree)?) {
            bail!("input_expired: missing recorded tree or base");
        }
        let input = self.pin_tree(tree, heads, Vec::new())?;
        drop(barrier);
        let layers = self.list_layers()?;
        for (name, oid) in &input.layer_heads {
            if !layers.iter().any(|l| &l.name == name) || self.get_commit(oid)?.is_none() {
                bail!("input_expired: missing recorded layer or base");
            }
            if !self.is_layer_head_readable(name, oid) {
                bail!("recorded layer is no longer readable");
            }
        }
        Ok(input)
    }

    /// Replay only changed entries onto the isolated base before validating its build caches.
    pub fn apply_work_tree(&self, run: &LineRecord, tree: &WorkTree) -> Result<()> {
        if run.mount_kind != "ephemeral" || run.layer_heads.get("main") != tree.layer_heads.get("main") {
            bail!("invalid working tree destination or base");
        }
        if let Some((old, new)) = &tree.edits {
            return self.apply_work_changes(run, tree, old, new);
        }
        self.apply_work_entries(run, tree)?;
        Ok(())
    }

    pub(crate) fn apply_work_entries(&self, run: &LineRecord, tree: &WorkTree) -> Result<BTreeMap<String, GitTreeLeaf>> {
        let old = self.read_commit_git_entries(&tree.layer_heads["main"])?;
        let new = self.read_git_tree_entries(&GitOid::from_hex(&tree.tree_id)?)?;
        self.apply_work_changes(run, tree, &old, &new)?;
        Ok(new)
    }

    fn apply_work_changes(&self, run: &LineRecord, tree: &WorkTree, old: &Entries, new: &Entries) -> Result<()> {
        self.apply_git_entries(run, old, new, None)?;
        // A gitlink's empty directory carries no revision. The isolated run and
        // every fork must expose the same gitlinks, with ordinary edits unstaged.
        let links: BTreeSet<_> =
            old.iter().chain(new).filter(|(p, leaf)| leaf.is_gitlink() && old.get(*p) != new.get(*p)).map(|(p, _)| p).collect();
        if !links.is_empty() && Path::new(&run.path).join(".git").try_exists()? {
            let out = crate::git::clean_git_cmd()
                .current_dir(&run.path)
                .args(["--literal-pathspecs", "reset", "-q", &tree.tree_id, "--"])
                .args(links)
                .output()?;
            if !out.status.success() {
                bail!("restore gitlinks: {}", String::from_utf8_lossy(&out.stderr));
            }
        }
        Ok(())
    }

    /// Working-copy-as-commit (`layr commit -m "..."`):
    /// - No mandatory `add` ceremony; optional partial commit via `opts.paths`.
    /// - Enforces Commit-Message Leak Guard (ADR-0003): refuses mixing `public` and `private`
    ///   changes under a single commit message unless `--layer <name>` or `--allow-mixed` is passed.
    pub fn commit(&self, line_name: &str, opts: CommitOptions) -> Result<Vec<CommitRecord>> {
        let _ws_lock = self.lock_line_workspace(line_name)?;
        self.commit_unlocked(line_name, opts)
    }

    /// The dirty set to read for `line`: `Ok(None)` for a native line (read every file),
    /// `Ok(Some(paths))` for a live line whose host lower trees are its heads, and `Err(reason)`
    /// for a live line that must read every file because the host's set does not apply.
    pub fn live_dirty_set(
        &self,
        line: &LineRecord,
        live: Option<LiveLower>,
    ) -> std::result::Result<Option<HashSet<String>>, &'static str> {
        if line.mount_kind != "fuse" {
            return Ok(None);
        }
        match live {
            None => Err("no live dirty set from the LayrFS host"),
            Some(l) if self.line_head_trees(line).is_ok_and(|h| h == l.trees) => Ok(Some(l.dirty)),
            Some(_) => Err("the line's head moved without its LayrFS host (its lower trees differ)"),
        }
    }

    pub fn commit_unlocked(&self, line_name: &str, opts: CommitOptions) -> Result<Vec<CommitRecord>> {
        if opts.message.trim().is_empty() && (!opts.amend || !opts.message.is_empty()) {
            bail!("commit message cannot be empty (pass -m <message>)");
        }
        self.repair_pending_workspace_unlocked(line_name)?;
        let mut line = self.require_line(line_name)?;
        if line.mount_kind == "lazy" {
            bail!("line '{}' is a lazy (unmaterialized) clone; run `layr pull` to hydrate before snapping", line.name);
        }
        self.check_line_git_head_synced(&line)?;
        let eff_layers = self.effective_layers_for_line(Path::new(&line.path))?;
        let live = match self.live_dirty_set(&line, opts.live.clone()) {
            Ok(dirty) => dirty,
            Err(reason) => {
                if opts.live.is_some()
                    && let Some(notice) = opts.full_scan_notice
                {
                    notice(reason);
                }
                None
            }
        };
        let mut scan = self.scan_workspace(&line, &eff_layers, None, live.as_ref(), false, true)?;
        let changes = &scan.changes;
        let orig_heads = line.layer_heads.clone();
        let orig_heads_json = serde_json::to_string(&orig_heads)?;

        // Apply `opts.paths` BEFORE checking dirty layers so committing a single `main` path
        // never trips the ADR-0003 leak guard over an unrelated dirty file in `private`.
        let path_filter: Option<Vec<String>> = (!opts.paths.is_empty()).then(|| {
            opts.paths
                .iter()
                .map(|p| p.trim_start_matches("./").trim_end_matches('/').to_string())
                .filter(|p| !p.is_empty())
                .collect()
        });
        let path_matches =
            |p: &str| path_filter.as_ref().is_none_or(|fs| fs.iter().any(|f| p == f || p.starts_with(&format!("{f}/"))));
        let main_head_conflicts: Vec<String> = match line.layer_heads.get(crate::layer::MAIN_LAYER) {
            Some(oid) if self.get_commit(oid)?.is_some_and(|c| c.has_conflicts) => self.get_commit_conflict_paths(oid)?,
            _ => Vec::new(),
        };
        let layer_has_matching_changes = |l: &str| -> bool {
            changes.get(l).is_some_and(|items| items.iter().any(|it| path_matches(&it.path)))
                || (l == crate::layer::MAIN_LAYER
                    && path_filter.is_some()
                    && main_head_conflicts.iter().any(|cp| path_matches(cp)))
        };

        let mut dirty_layers: Vec<String> = match &opts.layer {
            Some(l) if layer_has_matching_changes(l) || opts.amend => vec![l.clone()],
            Some(l) => bail!("nothing to commit in layer '{l}'"),
            None => changes.keys().filter(|l| layer_has_matching_changes(l)).cloned().collect(),
        };

        if dirty_layers.is_empty()
            && opts.layer.as_deref().unwrap_or(crate::layer::MAIN_LAYER) == crate::layer::MAIN_LAYER
            && path_filter.is_some()
            && main_head_conflicts.iter().any(|cp| path_matches(cp))
        {
            dirty_layers.push(crate::layer::MAIN_LAYER.to_string());
        }
        if dirty_layers.is_empty() && opts.amend {
            if line.layer_heads.contains_key(crate::layer::MAIN_LAYER) {
                dirty_layers.push(crate::layer::MAIN_LAYER.to_string());
            } else {
                bail!("nothing to amend on line '{line_name}'");
            }
        }
        if dirty_layers.is_empty() {
            if path_filter.is_some() {
                bail!("nothing to commit for specified path(s) on line '{line_name}'");
            }
            bail!("nothing to commit on line '{line_name}'");
        }
        if dirty_layers.len() > 1 && !opts.allow_mixed {
            bail!(
                "refusing to mix changes across distinct access layers ({}) in one commit message (ADR-0003 commit-message leak guard). Commit separately with --layer <name>, or pass --allow-mixed.",
                dirty_layers.join(", ")
            );
        }
        if opts.amend {
            for layer in &dirty_layers {
                if let Some(head) = line.layer_heads.get(layer) {
                    self.ensure_amend_rewrites_nothing_held(&line, layer, head)?;
                }
            }
        }
        let mut created = Vec::new();
        // Keep the commit row, line heads and recovery marker in one transaction.
        let mut git_rows = Vec::new();
        if self.common_git().join("objects/info/alternates").symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            bail!("refusing to commit: '{}' has symlinked Git alternates", line.path);
        }
        let snapping_main = dirty_layers.iter().any(|l| l == crate::layer::MAIN_LAYER);
        // What stays uncommitted after this commit sets the line's write activity (`0` when none).
        let committed = |l: &String, p: &str| dirty_layers.contains(l) && path_matches(p);
        let remaining =
            changes.iter().flat_map(|(l, items)| items.iter().filter(move |it| !committed(l, &it.path))).map(|it| &it.path);
        let activity = (line.mount_kind == "native").then(|| Self::dirty_write_activity(Path::new(&line.path), remaining));
        if snapping_main {
            self.ensure_no_index_only_content(
                &line,
                orig_heads.get(crate::layer::MAIN_LAYER).map(String::as_str),
                scan.base.get(crate::layer::MAIN_LAYER),
                path_filter.is_some(),
                path_matches,
            )?;
        }
        let dg = self.checked_git_dir(&line, Path::new(&line.path))?;
        if dg.is_dir()
            && !dg.join("HEAD").symlink_metadata().is_ok_and(|m| m.is_file())
            && ((snapping_main && !self.vfs_offline(&line) && Path::new(&line.path).is_dir())
                || dg.join("index").symlink_metadata().is_ok()
                || crate::git::read_synced_index_head_checked(&dg).map_or(true, |o| o.is_some()))
        {
            bail!("refusing to snap while .git/HEAD is missing in '{}'", line.path);
        }
        let unlocked_keys = self.layer_keys()?;
        for lname in &dirty_layers {
            if eff_layers.iter().find(|l| l.name == *lname).is_some_and(|l| l.visibility.is_encrypted())
                && !unlocked_keys.contains_key(lname)
            {
                bail!("local peer lacks key for encrypted layer '{lname}'");
            }
        }
        let lp = Path::new(&line.path);
        let prepared_sync = self.prepare_declared_layers_sync(Some(lp), false)?;
        // On a feature line, encrypted pattern widening in `layr.toml` is persisted via `main`'s
        // commit rather than mutating global `layers`; refuse a partial encrypted snap that relies
        // on an uncommitted widening without committing `main`.
        if line_name != crate::layer::MAIN_LAYER
            && (!snapping_main || !path_matches("layr.toml"))
            && prepared_sync.iter().any(|op| matches!(op, crate::layer::LayerSyncOp::UpdateEncryptedPaths { .. }))
        {
            let committed_router = LayerRouter::from_layers(
                &self.committed_layers_at_mode(orig_heads.get(crate::layer::MAIN_LAYER).map(String::as_str), true)?,
            )?;
            for lname in &dirty_layers {
                if eff_layers.iter().find(|l| l.name == *lname).is_some_and(|l| l.visibility.is_encrypted())
                    && changes
                        .get(lname)
                        .into_iter()
                        .flatten()
                        .any(|f| path_matches(&f.path) && committed_router.layer_for_path(&f.path) != lname.as_str())
                {
                    bail!(
                        "encrypted layer '{lname}' pattern widening in layr.toml is uncommitted; snap with '--allow-mixed' (or commit layr.toml on 'main' first)"
                    );
                }
            }
        }

        let (default_name, author_email) = self.global_cfg.commit_identity();
        let author_name = opts.author.clone().unwrap_or(default_name);

        for layer_name in &dirty_layers {
            let is_git_layer = layer_name == crate::layer::MAIN_LAYER
                || self.layer_uses_git_objects(layer_name)
                || eff_layers.iter().find(|l| l.name == *layer_name).is_some_and(|l| l.visibility.is_git_backed());
            if is_git_layer {
                let head_oid = line.layer_heads.get(layer_name).cloned();
                let head_c = head_oid.as_deref().map(|o| self.get_commit(o)?.context("missing head commit")).transpose()?;
                let tree_oid = self.snapshot_tree_spliced(&line, &scan, layer_name, path_matches)?;
                let selected = changes.get(layer_name).into_iter().flatten().filter(|s| path_matches(&s.path));
                let touched_paths: HashSet<_> = selected.clone().map(|s| s.path.as_str()).collect();
                let touched_conflict_paths: Vec<_> =
                    selected.filter(|s| s.kind == FileChangeKind::Conflicted).map(|s| s.path.clone()).collect();
                // Carry unresolved conflict paths ONLY when an explicit `--paths` filter excluded
                // them; an unfiltered snap/amend or explicitly selecting a path resolves "keep ours".
                let mut remaining_conflicts = touched_conflict_paths;
                let head_has_conflicts = head_c.as_ref().is_some_and(|c| c.has_conflicts);
                if head_has_conflicts && let Some(ref ho) = head_oid {
                    let prev_conflicts = self.get_commit_conflict_paths(ho)?;
                    if prev_conflicts.is_empty() && path_filter.is_some() {
                        remaining_conflicts.push(Self::LEGACY_UNSCOPED_CONFLICT.to_string());
                    }
                    for cp in prev_conflicts {
                        if path_filter.is_some()
                            && (cp == Self::LEGACY_UNSCOPED_CONFLICT || !path_matches(&cp))
                            && !remaining_conflicts.contains(&cp)
                        {
                            remaining_conflicts.push(cp);
                        }
                    }
                }
                let remaining_tree_conflict = if remaining_conflicts.is_empty()
                    && head_has_conflicts
                    && let Some(base_entries) = scan.base.get(layer_name)
                {
                    let unselected = base_entries.keys().filter(|k| !touched_paths.contains(k.as_str()));
                    self.tree_entries_carry_conflict_markers(base_entries, unselected)?
                } else {
                    false
                };
                let (parents, cid, commit_msg) = if opts.amend {
                    let hc = head_c
                        .as_ref()
                        .ok_or_else(|| anyhow!("cannot amend: line '{line_name}' has no commit on layer '{layer_name}'"))?;
                    let msg = if opts.message.is_empty() { hc.message.as_str() } else { opts.message.as_str() };
                    (hc.parents.iter().filter_map(|p| GitOid::from_hex(p).ok()).collect(), Some(hc.change_id.clone()), msg)
                } else {
                    (
                        head_oid.iter().filter_map(|h| GitOid::from_hex(h).ok()).collect(),
                        (layer_name == crate::layer::MAIN_LAYER).then(|| line.change_id.clone()),
                        opts.message.as_str(),
                    )
                };
                let on_base = (layer_name != crate::layer::MAIN_LAYER)
                    .then(|| {
                        if opts.amend
                            && opts.message.is_empty()
                            && head_c.as_ref().is_some_and(|hc| hc.message.contains("Layr-Base:"))
                        {
                            head_c.as_ref().and_then(|hc| hc.on_base)
                        } else {
                            None
                        }
                        .or_else(|| line.layer_heads.get(crate::layer::MAIN_LAYER).and_then(|s| GitOid::from_hex(s).ok()))
                    })
                    .flatten();
                let (rec, raw) = self.prepare_git_commit_record(
                    layer_name,
                    tree_oid,
                    parents,
                    on_base,
                    commit_msg,
                    &author_name,
                    &author_email,
                    cid,
                    None,
                    !remaining_conflicts.is_empty() || remaining_tree_conflict,
                )?;
                git_rows.push((created.len(), raw, remaining_conflicts));
                if layer_name == crate::layer::MAIN_LAYER
                    && let Some(ref_name) = &line.attached_ref
                {
                    self.check_commit_protection(ref_name, &rec)?;
                }
                line.layer_heads.insert(layer_name.clone(), rec.oid.clone());
                created.push(rec);
                continue;
            }

            let cur_files = scan.private.remove(layer_name).unwrap_or_default();
            let target_files = if path_filter.is_none() {
                cur_files
            } else {
                let mut merged = match line.layer_heads.get(layer_name) {
                    Some(oid) => match self.get_commit(oid)? {
                        Some(c) => self.read_commit_files(&c)?,
                        None => bail!("missing head commit '{}' for layer '{layer_name}'", short_oid(oid)),
                    },
                    None => BTreeMap::new(),
                };
                let candidate_paths: BTreeSet<String> =
                    merged.keys().chain(cur_files.keys()).filter(|p| path_matches(p)).cloned().collect();
                for p in candidate_paths {
                    if let Some(cf) = cur_files.get(&p) {
                        merged.insert(p, cf.clone());
                    } else {
                        merged.remove(&p);
                    }
                }
                merged
            };

            let (parent_hex, commit_msg, priv_cid) = if opts.amend {
                let head_oid = line
                    .layer_heads
                    .get(layer_name)
                    .ok_or_else(|| anyhow!("cannot amend: line '{line_name}' has no commit on layer '{layer_name}'"))?;
                let hc = self.get_commit(head_oid)?.ok_or_else(|| anyhow!("missing head commit for '{layer_name}'"))?;
                let msg = if opts.message.is_empty() { hc.message } else { opts.message.clone() };
                (hc.parents, msg, Some(hc.change_id))
            } else {
                (line.layer_heads.get(layer_name).cloned().into_iter().collect(), opts.message.clone(), None)
            };
            let on_base = line.layer_heads.get(crate::layer::MAIN_LAYER).and_then(|s| GitOid::from_hex(s).ok());
            let ps: Vec<ObjectId> = parent_hex.iter().filter_map(|p| ObjectId::from_hex(p).ok()).collect();
            let rec = self.create_private_commit(
                layer_name,
                &target_files,
                ps,
                on_base,
                &commit_msg,
                &format!("{author_name} <{author_email}>"),
                priv_cid,
            )?;
            line.layer_heads.insert(layer_name.clone(), rec.oid.clone());
            created.push(rec);
        }

        // Open a fresh Change-ID for the next working copy commit and refresh unlanded paths
        // so sibling lines' overlap radar stays accurate immediately after `snap`.
        line.change_id = new_change_id();
        let now = now_unix();
        let summary_msg = created.first().map_or(opts.message.as_str(), |c| c.message.lines().next().unwrap_or(""));
        if snapping_main
            && crate::git::validate_strict_git_ref_name(&format!("refs/heads/{line_name}")).is_ok()
            && self.common_git().join(format!("refs/heads/{line_name}.lock")).try_exists()?
        {
            bail!("Git branch refs/heads/{line_name} is locked");
        }
        self.write_op("commit", &format!("commit on {line_name}: {summary_msg}"), |tx| {
            for (index, raw, conflicts) in git_rows {
                let rec = &created[index];
                Self::insert_commit_row_tx(tx, rec, rec.message.as_bytes(), Some(&raw))?;
                Self::set_commit_conflict_paths_tx(tx, &rec.oid, &conflicts)?;
            }
            let changed = tx.execute(
                "UPDATE lines SET layer_heads_json = ?1, change_id = ?2, dirty_paths_json = '[]', write_activity_at = ?5,
                 pending_from_heads_json = CASE WHEN ?6 THEN ?4 END, pending_git_only = ?6,
                 write_activity_gen = write_activity_gen + 1 WHERE name = ?3 AND layer_heads_json = ?4",
                params![
                    serde_json::to_string(&line.layer_heads)?,
                    line.change_id,
                    line_name,
                    orig_heads_json,
                    activity.and_then(WriteActivity::to_db),
                    snapping_main
                ],
            )?;
            if changed != 1 {
                bail!("line '{line_name}' changed concurrently during commit; retry");
            }
            for rec in &created {
                let ref_name = Self::line_layer_ref(line_name, line.attached_ref.as_deref(), &rec.layer);
                Self::verify_ref_can_advance_tx(
                    tx,
                    &rec.layer,
                    &ref_name,
                    orig_heads.get(&rec.layer).map(String::as_str),
                    line_name,
                )?;
                Self::upsert_ref_tx(tx, &rec.layer, &ref_name, &rec.oid, false, now)?;
            }
            if line_name == crate::layer::MAIN_LAYER {
                self.apply_prepared_layer_sync_tx(tx, &prepared_sync)?;
            }
            if scan.stat_fence_trusted {
                Self::best_effort_stat_cache_tx(tx, line_name, |c| {
                    Self::apply_stat_cache_tx(c, line_name, &scan.stat_stale, &scan.stat_updates)
                });
            } else {
                Self::clear_stat_cache_tx(tx, line_name)?;
            }
            Ok(())
        })?;
        // Keep the new OID available for same-commit recovery when git
        // read-tree fails. Git still checks the original OID under its lock.
        if snapping_main {
            let expected = Some(orig_heads.get(crate::layer::MAIN_LAYER).map(String::as_str));
            self.refresh_line_git_cas_unlocked(line_name, expected)?;
            self.clear_workspace_sync_pending(line_name, &line.layer_heads)?;
        }
        Ok(created)
    }

    /// Fail closed before `commit` overwrites `.git/index` if the native Git index holds
    /// unmerged stages, unrelated staged changes on a path-limited snap, or staged content
    /// differing from the working tree (e.g. `git add` + `rm`, `git add -p`, `git add -N`).
    fn ensure_no_index_only_content(
        &self,
        line: &LineRecord,
        head_oid: Option<&str>,
        head_tree: Option<&BTreeMap<String, crate::repo_merge::GitTreeLeaf>>,
        path_limited: bool,
        path_matches: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let root = Path::new(&line.path);
        let dg = self.checked_git_dir(line, root)?;
        if !dg.is_dir() || !dg.join("index").is_file() {
            return Ok(());
        }
        self.sync_git_alternates_if_stale();
        let synced = crate::git::read_synced_index_head_checked(&dg).ok().flatten();
        let eff_head = if let Some(h) = head_oid {
            if synced.as_deref() == Some(h) {
                Some(h.to_string())
            } else {
                synced.or_else(|| crate::git::resolve_git_ref_oid(&dg, "HEAD"))
            }
        } else if !dg.join(crate::git::INDEX_SYNCED_MARKER).exists() && crate::git::resolve_git_ref_oid(&dg, "HEAD").is_none() {
            None
        } else {
            return Ok(());
        };
        if head_oid.is_some() && eff_head.is_none() {
            bail!(
                "cannot verify staged .git/index while .git/HEAD and {} are missing; restore .git/HEAD or remove .git/index before snapping",
                crate::git::INDEX_SYNCED_MARKER
            );
        }
        if !dg.join("HEAD").is_file() {
            bail!("missing .git/HEAD in {} while .git/index exists; restore .git/HEAD or inspect .git", dg.display());
        }
        // Fast pure-Rust check: if the binary index has no unmerged/intent-to-add entries and
        // matches `eff_head`'s tree entry-for-entry, there is zero index-only content (0 git spawns).
        if let Some(decoded) = crate::git_index::read_git_index(&dg) {
            if let Some(h) = eff_head.as_deref()
                && decoded.is_clean_verified(&dg, h)
            {
                return Ok(());
            }
            let empty = BTreeMap::new();
            let owned;
            let expected = match eff_head.as_deref() {
                None => Some(&empty),
                Some(h) if Some(h) == head_oid && head_tree.is_some() => head_tree,
                Some(h) => {
                    owned = self.read_commit_git_entries(h).ok();
                    owned.as_ref()
                }
            };
            if let Some(tree) = expected
                && crate::git_index::index_matches_tree(&decoded, tree)
            {
                if let Some(h) = eff_head.as_deref() {
                    crate::git_index::note_verified_index(&dg, decoded.index_sha1, h);
                }
                return Ok(());
            }
        }

        let unmerged = crate::git::clean_git_cmd().arg("--git-dir").arg(&dg).args(["ls-files", "-u", "-z"]).output()?;
        if !unmerged.status.success() || !unmerged.stdout.is_empty() {
            bail!("line has unmerged entries in .git/index; resolve them with git before snapping");
        }
        let base_ref = eff_head.as_deref().unwrap_or("4b825dc642cb6eb9a060e54bf8d69288fbee4904");
        let diff_idx = crate::git::clean_git_cmd()
            .arg("--no-replace-objects")
            .arg("--git-dir")
            .arg(&dg)
            .args(["diff-index", "--cached", "--raw", "--no-renames", "-z", base_ref])
            .output()?;
        if !diff_idx.status.success() {
            bail!("failed to inspect staged .git/index before snapping");
        }
        let mut staged_non_gl: HashSet<Vec<u8>> = HashSet::new();
        let mut it = diff_idx.stdout.split(|&b| b == 0);
        while let Some(hdr_b) = it.next() {
            if hdr_b.is_empty() {
                continue;
            }
            let Some(path_b) = it.next() else {
                break;
            };
            let cols: Vec<&str> = std::str::from_utf8(hdr_b).unwrap_or("").trim_start_matches(':').split_whitespace().collect();
            let is_staged_gitlink = cols.get(1) == Some(&"160000");
            if path_limited {
                let path = std::str::from_utf8(path_b).map_err(|_| {
                    anyhow!("line has staged non-UTF-8 path in .git/index; commit or unstage it before a path-limited snap")
                })?;
                if !path_matches(path) {
                    bail!(
                        "line has unrelated staged Git change '{path}' in .git/index; commit or unstage it before a path-limited snap"
                    );
                }
            }
            if !is_staged_gitlink {
                staged_non_gl.insert(path_b.to_vec());
            }
        }
        let ita = crate::git::clean_git_cmd()
            .arg("--git-dir")
            .arg(&dg)
            .arg("--work-tree")
            .arg(root)
            .args(["diff-files", "--ignore-submodules=all", "--diff-filter=A", "--name-only", "-z"])
            .output()?;
        if !ita.status.success() {
            bail!("failed to inspect intent-to-add entries in .git/index before snapping");
        }
        for p in ita.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let path = std::str::from_utf8(p).unwrap_or("<non-utf8>");
            if path_limited && !path_matches(path) {
                bail!(
                    "line has unrelated intent-to-add entry '{path}' in .git/index; finish staging or unstage it before a path-limited snap"
                );
            }
        }
        if !staged_non_gl.is_empty() {
            // Check `--skip-worktree` ('S') and `--assume-unchanged` (lowercase) flags that `git diff` skips.
            let ls_v = crate::git::clean_git_cmd().arg("--git-dir").arg(&dg).args(["ls-files", "-v", "-z"]).output()?;
            if !ls_v.status.success() {
                bail!("failed to inspect index flags in .git/index before snapping");
            }
            for rec in ls_v.stdout.split(|&b| b == 0).filter(|s| s.len() > 2 && s[1] == b' ') {
                let tag = rec[0];
                let path_b = &rec[2..];
                if (tag == b'S' || tag.is_ascii_lowercase()) && staged_non_gl.contains(path_b) {
                    let path = std::str::from_utf8(path_b).unwrap_or("<non-utf8>");
                    bail!(
                        "line has staged skip-worktree/assume-unchanged entry '{path}' in .git/index; clear flag or commit with git before snapping"
                    );
                }
            }
            let wt = crate::git::clean_git_cmd()
                .arg("--git-dir")
                .arg(&dg)
                .arg("--work-tree")
                .arg(root)
                .args(["diff", "--no-relative", "--ignore-submodules=all", "--name-only", "--no-renames", "-z"])
                .output()?;
            if !wt.status.success() {
                bail!("failed to compare .git/index with working tree before snapping");
            }
            for p in wt.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
                if staged_non_gl.contains(p) {
                    let path = std::str::from_utf8(p).unwrap_or("<non-utf8>");
                    bail!(
                        "line has staged index-only content for '{path}' differing from working tree; commit or unstage it with git before snapping"
                    );
                }
            }
        }
        // Slow path accepted intentional staged gitlinks/working-tree edits; drop any cached
        // clean-index digest so the upcoming commit refresh rewrites the index cleanly.
        crate::git_index::evict_verified_index(&dg);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Merge, Rebase, Cherry-Pick, Revert (First-Class Conflicts in Commits!)
    // -------------------------------------------------------------------------

    fn ref_state_tx(tx: &rusqlite::Transaction<'_>, layer: &str, ref_name: &str) -> Result<Option<(String, i64)>> {
        Ok(tx
            .query_row("SELECT target_oid, immutable FROM refs WHERE layer = ?1 AND name = ?2", params![layer, ref_name], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?)
    }

    fn verify_ref_can_advance_tx(
        tx: &rusqlite::Transaction<'_>,
        layer: &str,
        ref_name: &str,
        expected_head: Option<&str>,
        line_name: &str,
    ) -> Result<()> {
        let Some((actual, imm)) = Self::ref_state_tx(tx, layer, ref_name)? else {
            return Ok(());
        };
        if imm != 0 {
            bail!("ref '{ref_name}' in layer '{layer}' is immutable");
        }
        if Some(actual.as_str()) == expected_head {
            return Ok(());
        }
        if let Some(exp) = expected_head
            && Self::is_ancestor_conn(tx, &actual, exp)?
        {
            return Ok(());
        }
        bail!(
            "ref '{ref_name}' advanced independently (expected {}, actual {actual}); update or rebase line '{line_name}' first",
            expected_head.unwrap_or("<none>")
        );
    }

    /// True when the ref exists, is mutable, and `new_oid` is its commit or a descendant.
    fn ref_fast_forwards_to_tx(tx: &rusqlite::Transaction<'_>, layer: &str, ref_name: &str, new_oid: &str) -> Result<bool> {
        let Some((actual, 0)) = Self::ref_state_tx(tx, layer, ref_name)? else {
            return Ok(false);
        };
        Ok(actual == new_oid || Self::is_ancestor_conn(tx, &actual, new_oid)?)
    }

    /// Search in breadth-first order, visiting each commit at most once.
    pub fn find_ancestor<T>(
        conn: &rusqlite::Connection,
        start: &str,
        limit: usize,
        mut visit: impl FnMut(&str) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let mut parents = conn.prepare_cached("SELECT parents_json FROM commits WHERE oid = ?1")?;
        let mut queue = std::collections::VecDeque::from([start.to_owned()]);
        let mut seen = HashSet::new();
        while let Some(oid) = queue.pop_front() {
            if seen.len() == limit {
                break;
            }
            if !seen.insert(oid.clone()) {
                continue;
            }
            if let Some(value) = visit(&oid)? {
                return Ok(Some(value));
            }
            let raw: Option<String> = parents.query_row([&oid], |r| r.get(0)).optional()?;
            if let Some(raw) = raw {
                queue.extend(serde_json::from_str::<Vec<String>>(&raw)?);
            }
        }
        Ok(None)
    }

    const ANCESTORS_CTE: &'static str =
        "WITH RECURSIVE a(oid, bad) AS (
            SELECT ?1, 0 UNION
            SELECT CASE WHEN json_type(c.parents_json)='array' AND NOT EXISTS(SELECT 1 FROM json_each(c.parents_json) x WHERE x.type!='text') THEN j.value ELSE '' END,
                   CASE WHEN json_type(c.parents_json)!='array' OR EXISTS(SELECT 1 FROM json_each(c.parents_json) x WHERE x.type!='text') THEN 1 ELSE 0 END
            FROM a JOIN commits c ON c.oid = a.oid AND a.bad = 0
            LEFT JOIN json_each(CASE WHEN json_type(c.parents_json)='array' AND NOT EXISTS(SELECT 1 FROM json_each(c.parents_json) x WHERE x.type!='text') THEN c.parents_json ELSE '[null]' END) j
            WHERE json_type(c.parents_json)!='array' OR EXISTS(SELECT 1 FROM json_each(c.parents_json) x WHERE x.type!='text') OR j.value IS NOT NULL
         )";

    pub fn is_ancestor_conn(conn: &rusqlite::Connection, anc: &str, desc: &str) -> Result<bool> {
        if anc == desc {
            return Ok(true);
        }
        let sql = format!("{} SELECT bad FROM a WHERE bad = 1 OR oid = ?2 LIMIT 1", Self::ANCESTORS_CTE);
        let mut stmt = conn.prepare_cached(&sql)?;
        match stmt.query_row(params![desc, anc], |r| r.get::<_, i64>(0)).optional()? {
            Some(1) => bail!("malformed parents_json in commits table"),
            Some(_) => Ok(true),
            None => Ok(false),
        }
    }

    /// Return true iff the ancestor is reachable following any parent.
    pub fn is_ancestor(&self, ancestor_oid: &str, descendant_oid: &str) -> Result<bool> {
        if ancestor_oid == descendant_oid {
            return Ok(true);
        }
        self.db.read(|conn| Self::is_ancestor_conn(conn, ancestor_oid, descendant_oid))
    }

    /// True when `target` has a commit, not in the history of `head_oid`, that turns
    /// `parent_tree` into `tree`. This reads the whole commits table, so call it only on a conflict.
    fn has_same_change(&self, target: &HashSet<String>, head_oid: &str, parent_tree: &str, tree: &str) -> Result<bool> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT c.oid FROM commits c JOIN commits p ON p.oid = json_extract(c.parents_json, '$[0]')
                 WHERE c.layer = 'main' AND c.tree_id = ?1 AND p.tree_id = ?2
                   AND c.has_conflicts = 0 AND json_array_length(c.parents_json) = 1",
            )?;
            let found = stmt.query_map([tree, parent_tree], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for oid in found {
                if target.contains(&oid) && !Self::is_ancestor_conn(conn, &oid, head_oid)? {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    pub(crate) fn ancestors_of_conn(conn: &rusqlite::Connection, start_oid: &str) -> Result<HashSet<String>> {
        let sql = format!("{} SELECT oid, bad FROM a", Self::ANCESTORS_CTE);
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut out = HashSet::new();
        for row in stmt.query_map([start_oid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (oid, bad) = row?;
            if bad != 0 {
                bail!("malformed parents_json in commits table");
            }
            out.insert(oid);
        }
        Ok(out)
    }

    pub fn ancestors_of(&self, start_oid: &str) -> Result<HashSet<String>> {
        self.db.read(|conn| Self::ancestors_of_conn(conn, start_oid))
    }

    pub fn prepare_merge_candidate(&self, line_name: &str, source_rev: &str) -> Result<PreparedMerge> {
        self.prepare_merge_candidate_with_expect(line_name, source_rev, None)
    }

    pub fn prepare_merge_candidate_with_expect(
        &self,
        line_name: &str,
        source_rev: &str,
        expected_target_rev: Option<&str>,
    ) -> Result<PreparedMerge> {
        self.prepare_merge_candidate_inner(line_name, source_rev, expected_target_rev, false)
    }

    /// Prepare a merge using already-resolved exact commit OIDs so a line/ref named after a
    /// 40-character OID can never shadow the pinned source or `--expect` commit.
    pub fn prepare_merge_candidate_pinned(
        &self,
        line_name: &str,
        source_oid: &str,
        expected_target_oid: Option<&str>,
    ) -> Result<PreparedMerge> {
        self.prepare_merge_candidate_inner(line_name, source_oid, expected_target_oid, true)
    }

    fn prepare_merge_candidate_inner(
        &self,
        line_name: &str,
        source_rev: &str,
        expected_target_rev: Option<&str>,
        pinned_oids: bool,
    ) -> Result<PreparedMerge> {
        let line = {
            let _ws_lock = self.lock_line_workspace(line_name)?;
            self.repair_pending_workspace_unlocked(line_name)?;
            let line = self.require_line(line_name)?;
            self.ensure_line_clean_unlocked(&line, "merging")?;
            line
        };
        let _gc_barrier = self.pool.lock_gc_shared()?;

        let theirs_oid = if pinned_oids {
            self.require_commit(source_rev)?.oid
        } else {
            self.resolve_exact_rev(Some(line_name), "main", source_rev)?
        };
        let ours_oid = line.layer_heads.get("main").cloned().ok_or_else(|| anyhow!("line '{line_name}' has no commits yet"))?;
        let ref_name = Self::line_attached_ref(&line);
        let base_ref_oid = self.get_ref("main", &ref_name)?.map(|r| r.target_oid);

        let expected_target_oid = if let Some(exp_rev) = expected_target_rev {
            let exp_oid = if pinned_oids {
                exp_rev.to_string()
            } else {
                self.resolve_single_rev(Some(line_name), "main", exp_rev)?
                    .ok_or_else(|| anyhow!("cannot resolve expected target '{exp_rev}'"))?
            };
            if ours_oid != exp_oid {
                bail!(
                    "expected target OID {exp_oid} does not match current line '{line_name}' head {ours_oid}; target untouched"
                );
            }
            if let Some(ref actual_ref) = base_ref_oid
                && actual_ref != &exp_oid
            {
                bail!("expected target OID {exp_oid} does not match current ref '{ref_name}' ({actual_ref}); target untouched");
            }
            Some(exp_oid)
        } else {
            None
        };

        let old_heads = line.layer_heads.clone();
        let base_oid = self.merge_base(&ours_oid, &theirs_oid)?;

        let check_transition_locked = |candidate_oid: &str| -> Result<()> {
            let _ws_lock = self.lock_line_workspace(line_name)?;
            self.repair_pending_workspace_unlocked(line_name)?;
            let cur = self.require_line(line_name)?;
            let cur_head = cur.layer_heads.get("main").map(String::as_str);
            if cur_head != Some(ours_oid.as_str()) {
                bail!(MergeTargetChanged(format!(
                    "target line '{line_name}' changed during merge preparation: expected {ours_oid}, actual {}; target untouched",
                    cur_head.unwrap_or("<none>")
                )));
            }
            self.check_main_entries_transition_safe(&cur, Some(&ours_oid), Some(candidate_oid))
        };

        if base_oid.as_deref() == Some(ours_oid.as_str()) {
            let has_conflicts = self.get_commit(&theirs_oid)?.is_some_and(|c| c.has_conflicts);
            drop(_gc_barrier);
            check_transition_locked(&theirs_oid)?;
            return Ok(PreparedMerge {
                line_name: line_name.to_string(),
                source_rev: source_rev.to_string(),
                target_ref: line.attached_ref.clone(),
                base_oid: ours_oid,
                base_ref_oid,
                expected_target_oid,
                old_heads,
                candidate_oid: theirs_oid,
                is_fast_forward: true,
                has_conflicts,
                conflicted_paths: Vec::new(),
                conflict_hunks: Vec::new(),
                auto_resolved_paths: Vec::new(),
                union_merged: Vec::new(),
                op_summary: format!("ff-merge {source_rev} into {line_name}"),
                _pin: None,
            });
        }

        let (ours_c, theirs_c) = (self.require_commit(&ours_oid)?, self.require_commit(&theirs_oid)?);
        let ours_tree = GitOid::from_hex(&ours_c.tree_id)?;
        let theirs_tree = GitOid::from_hex(&theirs_c.tree_id)?;
        // O(changed) fast path for clean disjoint 3-way merges: skip unchanged subtrees instead of
        // flattening all 3 full trees. Falls back to full merge on any overlap, prefix collision,
        // or inherited conflict.
        let disjoint_tree: Option<GitOid> = if let Some(bo) = &base_oid
            && !ours_c.has_conflicts
            && !theirs_c.has_conflicts
            && let Some(base_c) = self.get_commit(bo)?
            && let Ok(base_tree) = GitOid::from_hex(&base_c.tree_id)
        {
            fn anc_of(p: &str) -> impl Iterator<Item = &str> {
                std::iter::successors(p.rsplit_once('/').map(|(d, _)| d), |d| d.rsplit_once('/').map(|(x, _)| x))
            }
            let (mut ours_paths, mut theirs_changes) = (HashSet::new(), BTreeMap::new());
            self.diff_git_tree_entries(b"", Some(base_tree), Some(ours_tree), &mut |p, _, _| {
                ours_paths.insert(String::from_utf8(p)?);
                Ok(())
            })?;
            self.diff_git_tree_entries(b"", Some(base_tree), Some(theirs_tree), &mut |p, _, b| {
                theirs_changes.insert(String::from_utf8(p)?, b.map(|(o, m)| GitTreeLeaf::from_git_mode(m, o)));
                Ok(())
            })?;
            let overlap = theirs_changes.keys().any(|p| ours_paths.contains(p) || anc_of(p).any(|a| ours_paths.contains(a)))
                || ours_paths.iter().any(|p| anc_of(p).any(|a| theirs_changes.contains_key(a)));
            let mut prefix_ok = !overlap;
            for (p, _) in theirs_changes.iter().filter(|(_, v)| v.is_some()) {
                if !prefix_ok {
                    break;
                }
                if matches!(self.resolve_git_path_oid(&ours_c.tree_id, p)?, Some((_, 0o040000))) {
                    prefix_ok = false;
                    break;
                }
                for a in anc_of(p) {
                    if matches!(self.resolve_git_path_oid(&ours_c.tree_id, a)?, Some((_, m)) if m != 0o040000) {
                        prefix_ok = false;
                        break;
                    }
                }
            }
            if prefix_ok {
                Some(self.splice_git_tree(Some(ours_tree), theirs_changes.iter().map(|(k, v)| (k.as_str(), v.as_ref())))?)
            } else {
                None
            }
        } else {
            None
        };

        let (tree_oid, conflicted, conflict_hunks, auto_resolved_paths, union_merged, inherited_conflict) =
            if let Some(tid) = disjoint_tree {
                (tid, Vec::new(), Vec::new(), Vec::new(), Vec::new(), false)
            } else {
                let base_entries = match &base_oid {
                    Some(bo) => self.read_commit_git_entries(bo)?,
                    None => BTreeMap::new(),
                };
                let ours_entries = self.read_git_tree_entries(&ours_tree)?;
                let theirs_entries = self.read_git_tree_entries(&theirs_tree)?;
                let (merged, mut conflicted, conflict_hunks, auto_resolved_paths, union_merged) =
                    self.merge_git_tree_entries(&base_entries, &ours_entries, &theirs_entries)?;
                self.inherit_parent_conflict_paths(
                    &[(&ours_oid, ours_c.has_conflicts), (&theirs_oid, theirs_c.has_conflicts)],
                    &mut conflicted,
                )?;
                let inherited_conflict = conflicted.is_empty()
                    && (ours_c.has_conflicts || theirs_c.has_conflicts)
                    && self.tree_entries_carry_conflict_markers(&merged, merged.keys())?;
                let tid = self.splice_git_tree_diff(ours_tree, &ours_entries, &merged)?;
                (tid, conflicted, conflict_hunks, auto_resolved_paths, union_merged, inherited_conflict)
            };
        let msg = format!("Merge {} into {line_name}", short_oid(&theirs_oid));
        let (identity_name, identity_email) = self.global_cfg.commit_identity();
        let commit = self.create_git_commit_record(
            "main",
            tree_oid,
            vec![GitOid::from_hex(&ours_oid)?, GitOid::from_hex(&theirs_oid)?],
            None,
            &msg,
            &identity_name,
            &identity_email,
            None,
            None,
            !conflicted.is_empty() || inherited_conflict,
        )?;
        self.set_commit_conflict_paths(&commit.oid, &conflicted)?;
        let pin = self
            .pin_run_roots("tree", &(&commit.tree_id, &BTreeMap::from([(crate::MAIN_LAYER.to_string(), commit.oid.clone())])))?;
        drop(_gc_barrier);
        check_transition_locked(&commit.oid)?;
        Ok(PreparedMerge {
            line_name: line_name.to_string(),
            source_rev: source_rev.to_string(),
            target_ref: line.attached_ref.clone(),
            base_oid: ours_oid,
            base_ref_oid,
            expected_target_oid,
            old_heads,
            candidate_oid: commit.oid,
            is_fast_forward: false,
            has_conflicts: !conflicted.is_empty() || commit.has_conflicts,
            conflicted_paths: conflicted,
            conflict_hunks,
            auto_resolved_paths,
            union_merged,
            op_summary: msg,
            _pin: Some(std::sync::Arc::new(pin)),
        })
    }

    pub fn finish_prepared_merge(&self, prep: PreparedMerge) -> Result<MergeResult> {
        self.finish_prepared_merge_with_caches(prep, &[])
    }

    pub fn finish_prepared_merge_with_caches(&self, prep: PreparedMerge, caches: &[WarmCacheAttach]) -> Result<MergeResult> {
        let _ws_lock = self.lock_line_workspace(&prep.line_name)?;
        self.repair_pending_workspace_unlocked(&prep.line_name)?;
        let mut line = self.require_line(&prep.line_name)?;
        let expected_old = prep.expected_target_oid.as_deref().unwrap_or(&prep.base_oid);
        let expected_ref_old = prep.expected_target_oid.as_deref().or(prep.base_ref_oid.as_deref());

        let cur_line_head = line.layer_heads.get("main").map(String::as_str);
        if cur_line_head != Some(expected_old) {
            bail!(MergeTargetChanged(format!(
                "target line '{}' changed before merge finalized: expected {expected_old}, actual {}; target untouched",
                prep.line_name,
                cur_line_head.unwrap_or("<none>")
            )));
        }
        let ref_name = Self::line_attached_ref(&line);
        let cur_ref_oid = self.get_ref("main", &ref_name)?.map(|r| r.target_oid);
        if let Some(exp_ref) = expected_ref_old
            && cur_ref_oid.as_deref() != Some(exp_ref)
        {
            bail!(MergeTargetChanged(format!(
                "target ref '{ref_name}' changed before merge finalized: expected {exp_ref}, actual {}; target untouched",
                cur_ref_oid.as_deref().unwrap_or("<missing>")
            )));
        }
        if let Some(ref actual) = cur_ref_oid
            && actual != expected_old
            && !self.is_ancestor(actual, expected_old)?
        {
            bail!(
                "target ref '{ref_name}' advanced independently of line '{}' (line {expected_old}, ref {actual}); target untouched",
                line.name
            );
        }
        if expected_old != prep.candidate_oid && !self.is_ancestor(expected_old, &prep.candidate_oid)? {
            bail!(
                "refusing non-fast-forward merge advance on '{ref_name}': expected base {expected_old} is not an ancestor of {}",
                prep.candidate_oid
            );
        }
        if let Some(ref_name) = &prep.target_ref {
            self.ensure_ref_admits_commit(ref_name, &prep.candidate_oid)?;
        }

        self.check_line_git_head_synced(&line)?;
        line.layer_heads.insert("main".to_string(), prep.candidate_oid.clone());
        let layer_sync = self.verify_main_commit_routing_with_sync_ops(
            Some(expected_old),
            &prep.candidate_oid,
            line.name == crate::layer::MAIN_LAYER || ref_name == MAIN_REF,
        )?;
        self.check_tree_transition_safe(&line, &prep.old_heads, &line.layer_heads)?;
        let updated_heads = self.update_line_main_head_cas(
            &line,
            caches,
            expected_old,
            expected_ref_old,
            &prep.candidate_oid,
            Some(&prep.op_summary),
            &layer_sync,
        )?;
        self.finish_workspace_head_sync(&line, &prep.old_heads, &updated_heads, _ws_lock)?;
        Ok(MergeResult {
            commit_oid: prep.candidate_oid,
            base_oid: Some(expected_old.to_string()),
            has_conflicts: prep.has_conflicts,
            conflicted_paths: prep.conflicted_paths,
            conflict_hunks: prep.conflict_hunks,
            auto_resolved_paths: prep.auto_resolved_paths,
            union_merged: prep.union_merged,
            dropped_commits: Vec::new(),
        })
    }

    /// Merge `source_rev` into `line_name` on `Layer("main")`.
    /// Conflicts are stored first-class inside the resulting commit (ADR-0004) unless the target ref is protected.
    pub fn merge(&self, line_name: &str, source_rev: &str) -> Result<MergeResult> {
        let prep = self.prepare_merge_candidate(line_name, source_rev)?;
        self.finish_prepared_merge(prep)
    }

    /// Rebase the commits unique to `line_name` onto `onto_rev`. Never aborts mid-rebase:
    /// conflicts are recorded first-class in the rebased commit (ADR-0004).
    pub fn rebase(&self, line_name: &str, onto_rev: &str) -> Result<MergeResult> {
        self.rebase_with(line_name, onto_rev, false)
    }

    /// Like `rebase`. With `stop_on_conflicts`, a step whose merge conflicts fails the
    /// rebase and names the files. The line head and its files do not change.
    pub fn rebase_with(&self, line_name: &str, onto_rev: &str, stop_on_conflicts: bool) -> Result<MergeResult> {
        self.rebase_checked(line_name, onto_rev, None, stop_on_conflicts)
    }

    /// Like `rebase_with`, also verifying `expected_head` under the line workspace lock so
    /// concurrent source commits cannot sneak into a retry rebase.
    pub fn rebase_checked(
        &self,
        line_name: &str,
        onto_rev: &str,
        expected_head: Option<&str>,
        stop_on_conflicts: bool,
    ) -> Result<MergeResult> {
        let ws_lock = self.lock_line_workspace(line_name)?;
        self.repair_pending_workspace_unlocked(line_name)?;
        let mut line = self.require_line(line_name)?;
        self.ensure_line_clean_unlocked(&line, "rebasing")?;

        let onto_oid = self.resolve_exact_rev(Some(line_name), "main", onto_rev)?;
        let head_oid = line.layer_heads.get("main").cloned().ok_or_else(|| anyhow!("line '{line_name}' has no commits"))?;
        if let Some(exp) = expected_head
            && head_oid != exp
        {
            bail!(
                "source line '{line_name}' changed concurrently before rebase (expected {}, actual {}); aborting without landing new commits",
                short_oid(exp),
                short_oid(&head_oid)
            );
        }

        // If `onto_oid` is already an ancestor of `head_oid`, nothing to replay (preserves exact history & author!).
        if onto_oid == head_oid || self.is_ancestor(&onto_oid, &head_oid)? {
            if let Some(ref_name) = &line.attached_ref {
                self.ensure_ref_admits_commit(ref_name, &head_oid)?;
            }
            let has_conflicts = self.get_commit(&head_oid)?.is_some_and(|c| c.has_conflicts);
            return Ok(MergeResult {
                commit_oid: head_oid,
                base_oid: None,
                has_conflicts,
                conflicted_paths: Vec::new(),
                conflict_hunks: Vec::new(),
                auto_resolved_paths: Vec::new(),
                union_merged: Vec::new(),
                dropped_commits: Vec::new(),
            });
        }

        let old_heads = line.layer_heads.clone();
        let onto_ancestors = self.ancestors_of(&onto_oid)?;
        let mut chain = Vec::new();
        let mut visited = HashSet::new();
        enum Frame {
            Enter(String),
            Exit(CommitRecord),
        }
        let head_has_conflicts = self.get_commit(&head_oid)?.is_some_and(|c| c.has_conflicts);
        let mut stack = vec![Frame::Enter(head_oid.clone())];
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Enter(oid) => {
                    if onto_ancestors.contains(&oid) || !visited.insert(oid.clone()) {
                        continue;
                    }
                    let c = self.get_commit(&oid)?.ok_or_else(|| anyhow!("missing commit {oid}"))?;
                    let parents = c.parents.clone();
                    stack.push(Frame::Exit(c));
                    for p in parents.into_iter().rev() {
                        if !onto_ancestors.contains(&p) && !visited.contains(&p) {
                            stack.push(Frame::Enter(p));
                        }
                    }
                }
                Frame::Exit(c) => {
                    if c.parents.len() <= 1 {
                        chain.push(c);
                    } else if c.has_conflicts && head_has_conflicts {
                        bail!("cannot rebase unresolved conflicted merge commit {}; resolve conflicts first", short_oid(&c.oid));
                    } else if c.parents.len() > 2 {
                        bail!("cannot rebase {}-parent merge commit {}; merge instead", c.parents.len(), short_oid(&c.oid));
                    } else {
                        let (p1, p2) =
                            (self.read_commit_git_entries(&c.parents[0])?, self.read_commit_git_entries(&c.parents[1])?);
                        let lca = self
                            .merge_base(&c.parents[0], &c.parents[1])?
                            .map(|b| self.read_commit_git_entries(&b))
                            .transpose()?
                            .unwrap_or_default();
                        let (auto_merged, _, _, _, _) = self.merge_git_tree_entries(&lca, &p1, &p2)?;
                        let actual = self.read_git_tree_entries(&GitOid::from_hex(&c.tree_id)?)?;
                        if !Self::same_git_tree_entries(&actual, &auto_merged) {
                            bail!("cannot rebase merge commit {} with manual merge-only edits; merge instead", short_oid(&c.oid));
                        }
                    }
                }
            }
        }

        let (mut new_tip, mut last_conflicts, mut all_auto, mut all_union, mut dropped) =
            (onto_oid, Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let onto_c = self.require_commit(&new_tip)?;
        let mut onto_tree_oid = GitOid::from_hex(&onto_c.tree_id)?;
        let mut onto_entries = self.read_git_tree_entries(&onto_tree_oid)?;
        let mut onto_has_conflicts = onto_c.has_conflicts;
        let onto_root_legacy = onto_has_conflicts && {
            let p = self.get_commit_conflict_paths(&new_tip)?;
            p.is_empty() || p.iter().any(|s| s == Self::LEGACY_UNSCOPED_CONFLICT)
        };
        for c in chain {
            let parent_c = c.parents.first().map(|p| self.get_commit(p)).transpose()?.flatten();
            let parent_entries = self.read_opt_commit_entries(parent_c.as_ref())?;
            let c_entries = self.read_git_tree_entries(&GitOid::from_hex(&c.tree_id)?)?;
            let (merged, mut conflicted, _hunks, auto_res, union_res) =
                self.merge_git_tree_entries(&parent_entries, &onto_entries, &c_entries)?;
            // The target can hold the same change and later edits of the same lines. The
            // merge then conflicts, but there is nothing to replay.
            if !conflicted.is_empty()
                && !c.has_conflicts
                && let Some(p) = &parent_c
                && p.tree_id != c.tree_id
                && self.has_same_change(&onto_ancestors, &head_oid, &p.tree_id, &c.tree_id)?
            {
                dropped.push(c.oid.clone());
                continue;
            }
            if stop_on_conflicts && !conflicted.is_empty() {
                let subject = c.message.lines().next().unwrap_or_default();
                return Err(crate::ConflictStop::new(
                    &format!("rebase onto {onto_rev}"),
                    line_name,
                    &short_oid(&c.oid),
                    subject,
                    conflicted,
                )
                .into());
            }
            // As `git rebase` does: a commit whose change is already in the target
            // becomes empty, so drop it. A commit that was empty from the start stays.
            if conflicted.is_empty()
                && !c.has_conflicts
                && Self::same_git_tree_entries(&merged, &onto_entries)
                && !Self::same_git_tree_entries(&c_entries, &parent_entries)
            {
                dropped.push(c.oid.clone());
                continue;
            }
            // Drop inherited conflicts from `new_tip` that `c` explicitly resolved relative to its parent,
            // while never clearing an independent unscoped v8 conflict that originated on `onto_oid`.
            let mut c_paths = Vec::new();
            self.inherit_parent_conflict_paths(&[(&c.oid, c.has_conflicts)], &mut c_paths)?;
            let c_set: HashSet<&str> = c_paths.iter().map(String::as_str).collect();
            let mut p_paths = Vec::new();
            if let Some(ref p) = parent_c {
                self.inherit_parent_conflict_paths(&[(&p.oid, p.has_conflicts)], &mut p_paths)?;
            }
            let resolved_by_c: HashSet<String> = p_paths.into_iter().filter(|p| !c_set.contains(p.as_str())).collect();
            if onto_has_conflicts {
                let mut tip_paths = Vec::new();
                self.inherit_parent_conflict_paths(&[(&new_tip, onto_has_conflicts)], &mut tip_paths)?;
                for cp in tip_paths {
                    let keep_target_legacy = cp == Self::LEGACY_UNSCOPED_CONFLICT && onto_root_legacy;
                    if (keep_target_legacy || !resolved_by_c.contains(&cp)) && !conflicted.contains(&cp) {
                        conflicted.push(cp);
                    }
                }
            }
            for cp in c_paths {
                if !conflicted.contains(&cp) {
                    conflicted.push(cp);
                }
            }
            add_union_merges(&mut all_union, union_res);
            for p in auto_res {
                if !all_auto.contains(&p) {
                    all_auto.push(p);
                }
            }
            let step_conflicts = !conflicted.is_empty()
                || ((onto_has_conflicts || c.has_conflicts)
                    && self.tree_entries_carry_conflict_markers(&merged, merged.keys())?);
            let (fallback_name, fallback_email) = self.global_cfg.commit_identity();
            let (author_name, author_email) = parse_author_name_email(&c.author, &fallback_name, &fallback_email);
            let tree_oid = self.splice_git_tree_diff(onto_tree_oid, &onto_entries, &merged)?;
            let rebased = self.create_git_commit_record(
                "main",
                tree_oid,
                vec![GitOid::from_hex(&new_tip)?],
                None,
                &c.message,
                &author_name,
                &author_email,
                Some(c.change_id.clone()),
                None,
                step_conflicts,
            )?;
            self.set_commit_conflict_paths(&rebased.oid, &conflicted)?;
            new_tip = rebased.oid;
            onto_tree_oid = tree_oid;
            onto_has_conflicts = rebased.has_conflicts;
            last_conflicts = conflicted;
            onto_entries = merged;
        }

        // Extract conflict hunks from the final rebased tree so line coordinates match `new_tip`.
        let mut final_hunks = Vec::new();
        for p in &last_conflicts {
            if let Some(leaf) = onto_entries.get(p)
                && let Ok((_, bytes)) = self.pool.get_git_object(&leaf.oid)
            {
                final_hunks.extend(extract_conflict_hunks(p, &bytes));
            }
        }

        if let Some(ref_name) = &line.attached_ref {
            self.ensure_ref_admits_commit(ref_name, &new_tip)?;
        }
        line.layer_heads.insert("main".to_string(), new_tip.clone());
        self.apply_line_main_head_with_op(
            &line,
            &old_heads,
            &new_tip,
            "rebase",
            &format!("rebase {line_name} onto {onto_rev}"),
            ws_lock,
        )?;
        Ok(MergeResult {
            commit_oid: new_tip,
            base_oid: Some(head_oid),
            has_conflicts: onto_has_conflicts,
            conflicted_paths: last_conflicts,
            conflict_hunks: final_hunks,
            auto_resolved_paths: all_auto,
            union_merged: all_union,
            dropped_commits: dropped,
        })
    }

    /// With `stop_on_conflicts`, new conflicts return [`crate::ConflictStop`] and change nothing.
    pub fn cherry_pick_with(&self, line_name: &str, rev: &str, stop_on_conflicts: bool) -> Result<MergeResult> {
        let pick_oid = self.resolve_exact_rev(Some(line_name), "main", rev)?;
        let pick_c = self.require_commit(&pick_oid)?;
        let parent_entries = self.read_first_parent_git_entries(&pick_c)?;
        let pick_entries = self.read_git_tree_entries(&GitOid::from_hex(&pick_c.tree_id)?)?;
        self.apply_three_way_main_op(
            line_name,
            "cherry-picking",
            "cherry-pick",
            &format!("cherry-pick {rev} onto {line_name}"),
            &parent_entries,
            &pick_entries,
            Some((&pick_oid, pick_c.has_conflicts)),
            &pick_c.message,
            Some(&pick_c.author),
            stop_on_conflicts.then_some(&pick_oid),
        )
    }

    /// With `stop_on_conflicts`, new conflicts return [`crate::ConflictStop`] and change nothing.
    pub fn revert_with(&self, line_name: &str, rev: &str, stop_on_conflicts: bool) -> Result<MergeResult> {
        let rev_oid = self.resolve_exact_rev(Some(line_name), "main", rev)?;
        let rev_c = self.require_commit(&rev_oid)?;
        let parent_c = rev_c.parents.first().map(|p| self.get_commit(p)).transpose()?.flatten();
        let parent_entries = self.read_opt_commit_entries(parent_c.as_ref())?;
        let rev_entries = self.read_git_tree_entries(&GitOid::from_hex(&rev_c.tree_id)?)?;
        let msg = format!("Revert \"{}\"", rev_c.message.lines().next().unwrap_or(&rev_oid));
        // Revert = 3-way merge with base=rev_entries, ours=head_entries, theirs=parent_entries
        self.apply_three_way_main_op(
            line_name,
            "reverting",
            "revert",
            &msg,
            &rev_entries,
            &parent_entries,
            parent_c.as_ref().map(|p| (p.oid.as_str(), p.has_conflicts)),
            &msg,
            None,
            stop_on_conflicts.then_some(&rev_oid),
        )
    }

    fn same_git_tree_entries(
        a: &BTreeMap<String, crate::repo_merge::GitTreeLeaf>,
        b: &BTreeMap<String, crate::repo_merge::GitTreeLeaf>,
    ) -> bool {
        a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| w.same_as(v)))
    }

    fn read_opt_commit_entries(&self, c: Option<&CommitRecord>) -> Result<BTreeMap<String, crate::repo_merge::GitTreeLeaf>> {
        match c {
            Some(p) => self.read_git_tree_entries(&GitOid::from_hex(&p.tree_id)?),
            None => Ok(BTreeMap::new()),
        }
    }

    fn read_first_parent_git_entries(&self, c: &CommitRecord) -> Result<BTreeMap<String, crate::repo_merge::GitTreeLeaf>> {
        match c.parents.first() {
            Some(p) => self.read_commit_git_entries(p),
            None => Ok(BTreeMap::new()),
        }
    }

    fn line_layer_ref(line_name: &str, attached_ref: Option<&str>, layer: &str) -> String {
        if layer == crate::layer::MAIN_LAYER {
            attached_ref.map(str::to_owned).unwrap_or_else(|| format!("refs/heads/{line_name}"))
        } else {
            format!("refs/layers/{layer}/heads/{line_name}")
        }
    }

    pub(crate) fn line_attached_ref(line: &LineRecord) -> String {
        Self::line_layer_ref(&line.name, line.attached_ref.as_deref(), crate::layer::MAIN_LAYER)
    }

    fn finish_workspace_head_sync(
        &self,
        line: &LineRecord,
        old_heads: &BTreeMap<String, String>,
        new_heads: &BTreeMap<String, String>,
        ws_lock: LineWorkspaceGuard,
    ) -> Result<()> {
        self.sync_line_workspace_from_trees(line, old_heads)?;
        self.refresh_line_git_cas_unlocked(&line.name, Some(old_heads.get(crate::layer::MAIN_LAYER).map(String::as_str)))?;
        self.clear_workspace_sync_pending(&line.name, new_heads)?;
        drop(ws_lock);
        Ok(())
    }

    pub(crate) fn update_line_main_head(&self, line: &LineRecord, new_oid: &str) -> Result<()> {
        let (now, ref_name) = (now_unix(), Self::line_attached_ref(line));
        self.db.write(|tx| {
            tx.execute(
                "UPDATE lines SET layer_heads_json = ?1, dirty_paths_json = '[]' WHERE name = ?2",
                params![serde_json::to_string(&line.layer_heads)?, line.name],
            )?;
            Self::upsert_ref_tx(tx, "main", &ref_name, new_oid, false, now)
        })
    }

    pub(crate) fn apply_line_main_head_with_op(
        &self,
        line: &LineRecord,
        old_heads: &BTreeMap<String, String>,
        new_oid: &str,
        op_kind: &str,
        op_summary: &str,
        ws_lock: LineWorkspaceGuard,
    ) -> Result<()> {
        self.repair_pending_workspace_unlocked(&line.name)?;
        let mut orig = line.clone();
        orig.layer_heads = old_heads.clone();
        self.check_line_git_head_synced(&orig)?;
        let (now, ref_name) = (now_unix(), Self::line_attached_ref(line));
        let layer_sync = self.verify_main_commit_routing_with_sync_ops(
            old_heads.get(crate::MAIN_LAYER).map(String::as_str),
            new_oid,
            line.name == crate::layer::MAIN_LAYER || ref_name == MAIN_REF,
        )?;
        self.check_tree_transition_safe(line, old_heads, &line.layer_heads)?;
        let old_heads_json = serde_json::to_string(old_heads)?;
        let expected_main = old_heads.get("main").map(String::as_str);
        let cur_heads = self.write_op(op_kind, op_summary, |tx| {
            let mut cur_heads: BTreeMap<String, String> = tx
                .query_row("SELECT layer_heads_json FROM lines WHERE name = ?1", params![line.name], |r| r.get::<_, String>(0))
                .ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| line.layer_heads.clone());
            if cur_heads.get("main").map(String::as_str) != expected_main {
                bail!("line '{}' changed concurrently during {op_kind}; retry", line.name);
            }
            // A new head built on the ref's current commit only moves the ref forward and
            // loses nothing on it, even when the line was out of step (rebase onto the ref).
            if !Self::ref_fast_forwards_to_tx(tx, "main", &ref_name, new_oid)? {
                Self::verify_ref_can_advance_tx(tx, "main", &ref_name, expected_main, &line.name)?;
            }
            cur_heads.insert("main".into(), new_oid.to_string());
            tx.execute("UPDATE lines SET layer_heads_json = ?1, dirty_paths_json = '[]', pending_from_heads_json = ?2, pending_git_only = 0, write_activity_gen = write_activity_gen + 1 WHERE name = ?3",
                params![serde_json::to_string(&cur_heads)?, old_heads_json, line.name])?;
            Self::upsert_ref_tx(tx, "main", &ref_name, new_oid, false, now)?;
            self.apply_prepared_layer_sync_tx(tx, &layer_sync)?;
            Ok(cur_heads)
        })?;
        self.finish_workspace_head_sync(line, old_heads, &cur_heads, ws_lock)
    }

    pub(crate) fn update_line_main_head_cas(
        &self,
        line: &LineRecord,
        caches: &[WarmCacheAttach],
        expected_line_oid: &str,
        expected_ref_oid: Option<&str>,
        new_oid: &str,
        op_summary: Option<&str>,
        layer_sync: &[crate::layer::LayerSyncOp],
    ) -> Result<BTreeMap<String, String>> {
        let (now, ref_name) = (now_unix(), Self::line_attached_ref(line));
        self.db.write(|tx| {
            let before = op_summary.map(|_| Self::snapshot_state_json_tx(tx)).transpose()?;
            let cur_heads_json: String = tx.query_row("SELECT layer_heads_json FROM lines WHERE name = ?1", params![line.name], |r| r.get(0))
                .map_err(|_| anyhow!("line '{}' disappeared during merge", line.name))?;
            let mut cur_heads: BTreeMap<String, String> = serde_json::from_str(&cur_heads_json).unwrap_or_default();
            if cur_heads.get("main").map(String::as_str) != Some(expected_line_oid) {
                bail!(MergeTargetChanged(format!("target line '{}' changed concurrently: expected {expected_line_oid}, actual {}; target untouched", line.name, cur_heads.get("main").map(String::as_str).unwrap_or("<none>"))));
            }
            let cur_ref_oid: Option<String> = tx.query_row("SELECT target_oid FROM refs WHERE layer = 'main' AND name = ?1", params![ref_name], |r| r.get(0)).optional()?;
            if cur_ref_oid.as_deref() != expected_ref_oid {
                bail!(MergeTargetChanged(format!("target ref '{ref_name}' changed concurrently: expected {}, actual {}; target untouched", expected_ref_oid.unwrap_or("<missing>"), cur_ref_oid.as_deref().unwrap_or("<missing>"))));
            }
            Self::verify_ref_can_advance_tx(tx, "main", &ref_name, Some(expected_line_oid), &line.name)?;
            if let Some(exp) = expected_ref_oid {
                if tx.execute("UPDATE refs SET target_oid = ?1, updated_at = ?2 WHERE layer = 'main' AND name = ?3 AND target_oid = ?4", params![new_oid, now, ref_name, exp])? != 1 {
                    bail!(MergeTargetChanged(format!("atomic CAS failed for target ref '{ref_name}' (expected {exp}); target untouched")));
                }
            } else {
                tx.execute("INSERT INTO refs(layer, name, target_oid, immutable, updated_at) VALUES('main', ?1, ?2, 0, ?3)", params![ref_name, new_oid, now])?;
            }
            for cache in caches {
                cache.record_tx(tx, new_oid, now, now)?;
            }
            self.apply_prepared_layer_sync_tx(tx, layer_sync)?;
            cur_heads.insert("main".into(), new_oid.to_string());
            tx.execute("UPDATE lines SET layer_heads_json = ?1, dirty_paths_json = '[]', pending_from_heads_json = ?2, pending_git_only = 0, write_activity_gen = write_activity_gen + 1 WHERE name = ?3",
                params![serde_json::to_string(&cur_heads)?, cur_heads_json, line.name])?;
            if let (Some(summary), Some(before_json)) = (op_summary, before) {
                let after_json = Self::snapshot_state_json_tx(tx)?;
                Self::record_op_tx(tx, "merge", summary, &before_json, &after_json)?;
            }
            Ok(cur_heads)
        })
    }

    // -------------------------------------------------------------------------
    // Stash (thin convenience over Ref + Commit, ADR-0004)
    // -------------------------------------------------------------------------

    pub fn stash_push(&self, line_name: &str, message: Option<&str>) -> Result<String> {
        let _ws_lock = self.lock_line_workspace(line_name)?;
        let line = self.require_line(line_name)?;
        if !line.layer_heads.contains_key("main") {
            bail!("cannot stash on line '{line_name}' before the first commit");
        }
        let created = self.commit_unlocked(
            line_name,
            CommitOptions {
                message: message.unwrap_or("WIP stash").to_string(),
                layer: Some("main".into()),
                ..Default::default()
            },
        )?;
        let stash_oid = created[0].oid.clone();
        let prev =
            created[0].parents.first().cloned().ok_or_else(|| anyhow!("cannot stash root commit on line '{line_name}'"))?;
        let stash_ref = format!("refs/stash/{line_name}/{}", uuid::Uuid::now_v7().simple());
        let mut l2 = self.require_line(line_name)?;
        if l2.layer_heads.get("main").map(String::as_str) != Some(stash_oid.as_str()) {
            bail!("line '{line_name}' advanced concurrently during stash_push; stash commit kept at {}", short_oid(&stash_oid));
        }
        let stashed_heads = l2.layer_heads.clone();
        let stashed_heads_json = serde_json::to_string(&stashed_heads)?;
        l2.layer_heads.insert("main".into(), prev.clone());
        let (now, line_ref) = (now_unix(), Self::line_attached_ref(&l2));
        self.write_op("stash_push", &format!("stash push {line_name}"), |tx| {
            let changed = tx.execute(
                "UPDATE lines SET layer_heads_json = ?1, dirty_paths_json = '[]', pending_from_heads_json = ?2, pending_git_only = 0,
                 write_activity_gen = write_activity_gen + 1 WHERE name = ?3 AND layer_heads_json = ?4",
                params![serde_json::to_string(&l2.layer_heads)?, stashed_heads_json, line_name, stashed_heads_json],
            )?;
            if changed != 1 { bail!("line '{line_name}' changed concurrently during stash_push"); }
            Self::verify_ref_can_advance_tx(tx, "main", &line_ref, Some(&stash_oid), line_name)?;
            Self::upsert_ref_tx(tx, "main", &stash_ref, &stash_oid, false, now)?;
            Self::upsert_ref_tx(tx, "main", &line_ref, &prev, false, now)
        })?;
        // A concurrent workspace refresh could have seen the temporary commit.
        self.finish_workspace_head_sync(&l2, &stashed_heads, &l2.layer_heads, _ws_lock)?;
        Ok(stash_ref)
    }

    pub fn stash_pop(&self, line_name: &str, stash_ref: Option<&str>) -> Result<MergeResult> {
        self.stash_pop_with(line_name, stash_ref, false)
    }

    /// Like `stash_pop`. With `stop_on_conflicts`, new conflicts return [`crate::ConflictStop`]
    /// before any file is written, and the stash is kept.
    pub fn stash_pop_with(&self, line_name: &str, stash_ref: Option<&str>, stop_on_conflicts: bool) -> Result<MergeResult> {
        let _ws_lock = self.lock_line_workspace(line_name)?;
        let line = self.require_line(line_name)?;
        let line_prefix = format!("refs/stash/{line_name}/");
        let stashes = match stash_ref {
            Some(_) => self.list_refs(Some("main"), Some("refs/stash/"))?,
            None => {
                let per_line = self.list_refs(Some("main"), Some(&line_prefix))?;
                if !per_line.is_empty() {
                    per_line
                } else {
                    self.list_refs(Some("main"), Some("refs/stash/"))?
                        .into_iter()
                        .filter(|s| s.name.strip_prefix("refs/stash/").is_some_and(|r| !r.contains('/')))
                        .collect()
                }
            }
        };
        let chosen = match stash_ref {
            Some(r) => stashes.into_iter().find(|s| s.name == r || s.name.ends_with(r)),
            None => stashes.into_iter().max_by(|a, b| a.updated_at.cmp(&b.updated_at).then_with(|| a.name.cmp(&b.name))),
        }
        .ok_or_else(|| anyhow!("no stash found for line '{line_name}'"))?;

        let stash_c =
            self.get_commit(&chosen.target_oid)?.ok_or_else(|| anyhow!("stash commit '{}' not found", chosen.target_oid))?;
        let base_entries = self.read_first_parent_git_entries(&stash_c)?;
        let stash_entries = self.read_commit_git_entries(&chosen.target_oid)?;
        let head_oid = line.layer_heads.get("main").cloned();
        let head_entries = head_oid.as_deref().map(|h| self.read_commit_git_entries(h)).transpose()?.unwrap_or_default();
        let stash_changed: BTreeSet<String> = base_entries
            .keys()
            .chain(stash_entries.keys())
            .filter(|rel| base_entries.get(*rel).zip(stash_entries.get(*rel)).is_none_or(|(a, b)| !a.same_as(b)))
            .cloned()
            .collect();
        let (merged, conflicted, conflict_hunks, auto_resolved_paths, union_merged) =
            self.merge_git_tree_entries(&base_entries, &head_entries, &stash_entries)?;
        if stop_on_conflicts && !conflicted.is_empty() {
            return Err(crate::ConflictStop::new("stash pop", line_name, &chosen.name, "", conflicted).into());
        }

        let root = Path::new(&line.path);
        fs::create_dir_all(root)?;
        let router = self.list_layers().ok().and_then(|ls| LayerRouter::from_layers(&ls).ok());
        let deleted_paths: BTreeSet<&str> = stash_changed
            .iter()
            .filter(|rel| !merged.contains_key(rel.as_str()) && !self.is_managed_cache_symlink(&root.join(rel)))
            .map(String::as_str)
            .collect();
        for rel in &stash_changed {
            if let Some(ref r) = router
                && r.layer_for_path(rel) != "main"
            {
                bail!(
                    "stashed path '{rel}' is now routed to layer '{}', not 'main'; restore it manually or drop the stash",
                    r.layer_for_path(rel)
                );
            }
            Self::ensure_ancestors_traversable(root, rel, &deleted_paths)?;
            let dst = root.join(rel);
            let meta_opt = if Self::has_deleted_ancestor(rel, &deleted_paths) {
                None
            } else {
                match dst.symlink_metadata() {
                    Ok(m) => Some(m),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => bail!("cannot apply stashed path '{rel}' in line '{line_name}': {e}"),
                }
            };
            let matches_target = merged.get(rel).is_some_and(|mf| Self::disk_matches_tree_leaf(&dst, mf));
            if let Some(hf) = head_entries.get(rel) {
                if !(meta_opt.is_none() && !merged.contains_key(rel))
                    && !Self::disk_matches_tree_leaf(&dst, hf)
                    && !matches_target
                {
                    bail!(
                        "local uncommitted changes to '{rel}' in line '{line_name}' would be overwritten by stash pop; commit or stash them first"
                    );
                }
            } else if let Some(ref md) = meta_opt {
                if md.is_dir() && merged.contains_key(rel) {
                    if !Self::dir_entries_all_in(root, &dst, &deleted_paths)? {
                        bail!("directory '{rel}' in line '{line_name}' contains files that would be overwritten by stash pop");
                    }
                } else if !matches_target && !Self::is_case_only_rename_alias(root, rel, &dst, &deleted_paths, &head_entries) {
                    bail!("untracked file '{rel}' in line '{line_name}' would be overwritten by stash pop");
                }
            }
        }
        self.db.write(|tx| Self::note_workspace_write_tx(tx, line_name))?;
        for rel in &stash_changed {
            if !merged.contains_key(rel) {
                self.remove_tracked_file_and_prune(root, rel, "stashed deleted")?;
            }
        }
        for rel in &stash_changed {
            if let Some(leaf) = merged.get(rel) {
                Self::ensure_no_symlink_ancestors(root, rel)?;
                self.write_flat_file(&line, rel, &self.leaf_to_flat_file(leaf)?)?;
            }
        }
        if conflicted.is_empty() {
            self.write_op("stash_pop", &format!("stash pop {line_name}"), |tx| {
                tx.execute("DELETE FROM refs WHERE layer = 'main' AND name = ?1", params![chosen.name])?;
                Self::note_workspace_write_tx(tx, line_name)
            })?;
            let _ = self.refresh_line_git_unlocked(line_name);
        } else {
            self.db.write(|tx| Self::note_workspace_write_tx(tx, line_name))?;
        }
        Ok(MergeResult {
            commit_oid: head_oid.unwrap_or_default(),
            base_oid: Some(chosen.target_oid),
            has_conflicts: !conflicted.is_empty(),
            conflicted_paths: conflicted,
            conflict_hunks,
            auto_resolved_paths,
            union_merged,
            dropped_commits: Vec::new(),
        })
    }

    pub(crate) fn dir_entries_all_in(root: &Path, dir: &Path, allowed: &BTreeSet<&str>) -> Result<bool> {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(cur) = stack.pop() {
            for entry in fs::read_dir(&cur)? {
                let entry = entry?;
                let p = entry.path();
                let md = fs::symlink_metadata(&p)?;
                if md.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p.strip_prefix(root).ok().and_then(|r| r.to_str()).map(|s| s.replace('\\', "/"));
                    if !rel.as_deref().is_some_and(|r| allowed.contains(r)) {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Revsets, Log, Blame
    // -------------------------------------------------------------------------

    pub fn eval_revset(&self, line_name: Option<&str>, layer: &str, expr: &str) -> Result<Vec<String>> {
        struct Ctx<'a> {
            repo: &'a Repo,
            line: Option<&'a str>,
            layer: &'a str,
            parents_cache: std::cell::OnceCell<std::collections::HashMap<String, Vec<String>>>,
        }
        impl RevsetContext for Ctx<'_> {
            fn resolve_atom(&self, atom: &str) -> Result<Vec<String>> {
                match self.repo.resolve_single_rev(self.line, self.layer, atom)? {
                    Some(oid) => Ok(vec![oid]),
                    None => bail!("unknown revision '{atom}'"),
                }
            }
            fn parents(&self, oid: &str) -> Result<Vec<String>> {
                if let Some(map) = self.parents_cache.get() {
                    return Ok(map.get(oid).cloned().unwrap_or_default());
                }
                let loaded = self.repo.db.read(|conn| {
                    let mut stmt = conn.prepare("SELECT oid, parents_json FROM commits")?;
                    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
                    let mut map = std::collections::HashMap::new();
                    for r in rows {
                        let (k, pj) = r?;
                        let ps: Vec<String> = serde_json::from_str(&pj).unwrap_or_default();
                        map.insert(k, ps);
                    }
                    Ok(map)
                })?;
                let res = loaded.get(oid).cloned().unwrap_or_default();
                let _ = self.parents_cache.set(loaded);
                Ok(res)
            }
            fn all_commits(&self) -> Result<Vec<String>> {
                self.repo.db.query_vec(
                    "SELECT oid FROM commits WHERE layer = ?1 ORDER BY timestamp DESC",
                    params![self.layer],
                    |r| r.get(0),
                )
            }
            fn conflict_commits(&self) -> Result<Vec<String>> {
                self.repo.db.query_vec(
                    "SELECT oid FROM commits WHERE layer = ?1 AND has_conflicts != 0 ORDER BY timestamp DESC",
                    params![self.layer],
                    |r| r.get(0),
                )
            }
            fn mine_commits(&self) -> Result<Vec<String>> {
                let name = &self.repo.global_cfg.peer.name;
                let (expected, name_prefix) = (format!("{name} <{}>", self.repo.global_cfg.peer.email), format!("{name} <"));
                let (id_name, id_email) = self.repo.global_cfg.commit_identity();
                let id_expected = format!("{id_name} <{id_email}>");
                self.filter_by_author(|a| a == expected || a == id_expected || a.starts_with(&name_prefix) || a == name)
            }
            fn author_commits(&self, pattern: &str) -> Result<Vec<String>> {
                let n = pattern.to_lowercase();
                self.filter_by_author(|a| a.to_lowercase().contains(&n))
            }
            fn grep_commits(&self, pattern: &str) -> Result<Vec<String>> {
                let n = pattern.to_lowercase();
                self.filter_all_commits(|c| Ok(c.message.to_lowercase().contains(&n)))
            }
            fn file_commits(&self, prefix: &str) -> Result<Vec<String>> {
                let n = crate::history::normalize_repo_path(prefix)?;
                self.filter_all_commits(|c| self.repo.commit_touches_path_prefix(c, &n))
            }
        }
        impl Ctx<'_> {
            fn filter_by_author(&self, mut pred: impl FnMut(&str) -> bool) -> Result<Vec<String>> {
                let rows = self.repo.db.query_vec(
                    "SELECT oid, author FROM commits WHERE layer = ?1 ORDER BY timestamp DESC",
                    params![self.layer],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )?;
                Ok(rows.into_iter().filter(|(_, a)| pred(a)).map(|(oid, _)| oid).collect())
            }
            fn filter_all_commits(&self, mut pred: impl FnMut(&CommitRecord) -> Result<bool>) -> Result<Vec<String>> {
                let mut out = Vec::new();
                for oid in self.all_commits()? {
                    if let Some(c) = self.repo.get_commit(&oid)?
                        && pred(&c)?
                    {
                        out.push(oid);
                    }
                }
                Ok(out)
            }
        }
        eval_revset(&Ctx { repo: self, line: line_name, layer, parents_cache: std::cell::OnceCell::new() }, expr)
    }

    /// Return the first commit OID reachable from `head_oid` and not from any commit in `bases`
    /// that has `has_conflicts = 1` (single SQLite read; 2-sided BFS meets at the LCA in O(distance)
    /// hops, failing closed on missing rows or malformed `parents_json`).
    pub fn first_conflicted_in_range(&self, bases: &[&str], head_oid: &str) -> Result<Option<String>> {
        if bases.contains(&head_oid) {
            return Ok(None);
        }
        self.db.read(|conn| {
            let mut stmt = conn.prepare_cached("SELECT parents_json, has_conflicts FROM commits WHERE oid = ?1")?;
            let mut load = |oid: &str, cur: u8| -> Result<(Vec<String>, bool)> {
                let Some((ps, hc)): Option<(String, i64)> =
                    stmt.query_row(params![oid], |r| Ok((r.get(0)?, r.get(1)?))).optional()?
                else {
                    // Shallow repositories legitimately omit absent parents on the base side;
                    // head-only nodes fail closed unless already an ancestor of a base.
                    if (cur & 1) == 0 {
                        return Ok((Vec::new(), false));
                    }
                    for b in bases {
                        if Self::is_ancestor_conn(conn, oid, b)? {
                            return Ok((Vec::new(), false));
                        }
                    }
                    bail!("cannot verify conflict history: missing commit '{oid}'");
                };
                let parents: Vec<String> = serde_json::from_str(&ps)
                    .with_context(|| format!("cannot verify conflict history: malformed parents_json on '{oid}'"))?;
                Ok((parents, hc != 0))
            };
            let mut color: HashMap<String, u8> = HashMap::from([(head_oid.to_string(), 1)]);
            let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::from([head_oid.to_string()]);
            let mut queued_head: HashSet<String> = HashSet::from([head_oid.to_string()]);
            for &b in bases {
                if color.insert(b.to_string(), 2).is_none() {
                    queue.push_back(b.to_string());
                }
            }
            let mut conflicted = Vec::new();
            while !queued_head.is_empty()
                && let Some(oid) = queue.pop_front()
            {
                let cur = color[&oid];
                let was_head = queued_head.remove(&oid);
                let (ps, hc) = load(&oid, cur)?;
                if cur == 1 && was_head && hc {
                    conflicted.push(oid);
                }
                for p in ps {
                    let prev = color.get(&p).copied().unwrap_or(0);
                    let next = prev | cur;
                    if next != prev {
                        color.insert(p.clone(), next);
                        if prev == 1 {
                            queued_head.remove(&p);
                        }
                        if next == 1 {
                            queued_head.insert(p.clone());
                        }
                        queue.push_back(p);
                    }
                }
            }
            for c in conflicted {
                if color.get(&c) != Some(&1) {
                    continue;
                }
                let mut in_base = false;
                for b in bases {
                    if Self::is_ancestor_conn(conn, &c, b)? {
                        in_base = true;
                        break;
                    }
                }
                if !in_base {
                    return Ok(Some(c));
                }
            }
            Ok(None)
        })
    }

    /// Fast single-connection commit walk with metadata, path-prefix, and pickaxe (`-S`) filters.
    #[allow(clippy::too_many_arguments)]
    pub fn log_first_parent_filtered(
        &self,
        start_oid: &str,
        layer: &str,
        limit: usize,
        since_ts: Option<i64>,
        until_ts: Option<i64>,
        author_lc: Option<&str>,
        grep_lc: Option<&str>,
        norm_paths: &[String],
        pickaxe: Option<&str>,
    ) -> Result<Vec<CommitRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let is_git_layer = self.layer_uses_git_objects(layer);
        let (git_layers, keys) = self.commit_decode_ctx();
        let (mut step_cache, needle) = (std::collections::HashMap::new(), pickaxe.filter(|s| !s.is_empty()));
        let inline_filter = is_git_layer || (norm_paths.is_empty() && needle.is_none());
        let (mut by_oid, mut deferred, mut out, mut pickaxe_batch) =
            (std::collections::HashMap::new(), Vec::new(), Vec::with_capacity(limit.min(64)), Vec::new());
        let shared_blobs = crate::history::ShardedBlobCounts::default();
        self.db.read(|conn| {
            let mut stmt = conn.prepare(&format!("SELECT {} FROM commits WHERE oid = ?1", Self::COMMIT_COLS))?;
            let mut load = |oid: &str| -> Result<Option<CommitRecord>> {
                Ok(stmt.query_row(params![oid], |r| Self::commit_from_row(r, &git_layers, &keys)).optional()?)
            };
            let (mut heap, mut seq, mut seen) = (std::collections::BinaryHeap::new(), usize::MAX, HashSet::new());
            if let Some(first) = load(start_oid)? {
                seen.insert(first.oid.clone());
                heap.push((first.timestamp, seq, start_oid.to_string()));
                by_oid.insert(first.oid.clone(), first);
                seq = seq.saturating_sub(1);
            }
            let mut pickaxe_batch_target = limit.clamp(1, 8);
            let flush_pickaxe =
                |batch: &mut Vec<(CommitRecord, Vec<String>)>, out: &mut Vec<CommitRecord>, nb: &[u8]| -> Result<bool> {
                    if batch.is_empty() {
                        return Ok(out.len() >= limit);
                    }
                    for item in self.filter_git_pickaxe_batch(std::mem::take(batch), nb, norm_paths, &shared_blobs) {
                        if let Some(hc) = item? {
                            out.push(hc);
                            if out.len() >= limit {
                                return Ok(true);
                            }
                        }
                    }
                    Ok(false)
                };
            while let Some((_, _, oid)) = heap.pop() {
                let Some(c) = by_oid.get(&oid).cloned() else { continue };
                let step = (|| -> Result<Option<Vec<String>>> {
                    let mut parent_trees = Vec::with_capacity(c.parents.len());
                    for p in &c.parents {
                        if seen.insert(p.clone())
                            && let Some(pc) = load(p)?
                        {
                            heap.push((pc.timestamp, seq, p.clone()));
                            seq = seq.saturating_sub(1);
                            by_oid.insert(p.clone(), pc);
                        }
                        if let Some(pc) = by_oid.get(p) {
                            parent_trees.push(pc.tree_id.clone());
                        } else if needle.is_some() {
                            bail!("missing parent commit '{p}'");
                        }
                    }
                    if since_ts.is_some_and(|s| c.timestamp < s)
                        || until_ts.is_some_and(|u| c.timestamp > u)
                        || author_lc.is_some_and(|a| !c.author.to_lowercase().contains(a))
                        || grep_lc.is_some_and(|g| !c.message.to_lowercase().contains(g))
                    {
                        return Ok(None);
                    }
                    if !inline_filter {
                        deferred.push(c.clone());
                        return Ok(None);
                    }
                    if !norm_paths.is_empty() {
                        if parent_trees.iter().any(|pt| pt == &c.tree_id) {
                            return Ok(None);
                        }
                        let cur_entries: Vec<_> = norm_paths
                            .iter()
                            .map(|p| self.resolve_git_path_cached(&c.tree_id, p, &mut step_cache))
                            .collect::<Result<_>>()?;
                        let hit = if parent_trees.is_empty() {
                            cur_entries.iter().any(Option::is_some)
                        } else {
                            let mut differs_all = true;
                            for pt in &parent_trees {
                                let mut same_all = true;
                                for (p, cur_e) in norm_paths.iter().zip(&cur_entries) {
                                    if &self.resolve_git_path_cached(pt, p, &mut step_cache)? != cur_e {
                                        same_all = false;
                                        break;
                                    }
                                }
                                if same_all {
                                    differs_all = false;
                                    break;
                                }
                            }
                            differs_all
                        };
                        if !hit {
                            return Ok(None);
                        }
                    }
                    Ok(Some(parent_trees))
                })();
                let parent_trees = match step {
                    Ok(Some(pt)) => pt,
                    Ok(None) => continue,
                    Err(e) => {
                        if let Some(n) = needle
                            && flush_pickaxe(&mut pickaxe_batch, &mut out, n.as_bytes())?
                        {
                            break;
                        }
                        return Err(e);
                    }
                };
                if let Some(needle) = needle {
                    if !parent_trees.iter().any(|pt| pt == &c.tree_id) {
                        pickaxe_batch.push((c, parent_trees));
                        if pickaxe_batch.len() >= pickaxe_batch_target {
                            if flush_pickaxe(&mut pickaxe_batch, &mut out, needle.as_bytes())? {
                                break;
                            }
                            pickaxe_batch_target = (pickaxe_batch_target * 2).min(256);
                        }
                    }
                    continue;
                }
                out.push(c);
                if out.len() >= limit {
                    break;
                }
            }
            if let Some(needle) = needle
                && out.len() < limit
            {
                let _ = flush_pickaxe(&mut pickaxe_batch, &mut out, needle.as_bytes())?;
            }
            Ok(())
        })?;
        if !inline_filter {
            for c in deferred {
                if !norm_paths.is_empty() {
                    let mut hit = false;
                    for p in norm_paths {
                        if self.commit_touches_path_prefix(&c, p)? {
                            hit = true;
                            break;
                        }
                    }
                    if !hit {
                        continue;
                    }
                }
                if let Some(n) = needle
                    && !self.commit_matches_pickaxe(&c, n, norm_paths)?
                {
                    continue;
                }
                out.push(c);
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    pub fn commit_touches_path_prefix(&self, commit: &CommitRecord, norm_prefix: &str) -> Result<bool> {
        let dir_prefix = format!("{norm_prefix}/");
        if self.layer_uses_git_objects(&commit.layer) {
            let cur_oid = self.resolve_git_path_oid(&commit.tree_id, norm_prefix)?;
            let parent_oid = match commit.parents.first() {
                Some(p) => match self.get_commit(p)? {
                    Some(pc) if self.layer_uses_git_objects(&pc.layer) => self.resolve_git_path_oid(&pc.tree_id, norm_prefix)?,
                    _ => None,
                },
                None => None,
            };
            return Ok(cur_oid != parent_oid);
        }
        if let Some(paths) = self.commit_changed_paths(commit)? {
            return Ok(paths.iter().any(|p| p == norm_prefix || p.starts_with(&dir_prefix)));
        }
        Ok(false)
    }

    pub fn log(
        &self,
        line_name: Option<&str>,
        layer: &str,
        revset_expr: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CommitRecord>> {
        if let Some(expr) = revset_expr {
            let oids = self.eval_revset(line_name, layer, expr)?;
            let mut out = Vec::new();
            for oid in oids.into_iter().take(limit) {
                if let Some(c) = self.get_commit(&oid)? {
                    out.push(c);
                }
            }
            return Ok(out);
        }
        let Some(start) = self.resolve_single_rev(line_name, layer, "@")? else {
            return Ok(Vec::new());
        };
        self.log_first_parent_filtered(&start, layer, limit, None, None, None, None, &[], None)
    }

    // -------------------------------------------------------------------------
    // Operation Log & Atomic Undo (ADR-0004)
    // -------------------------------------------------------------------------

    fn snapshot_state_json_tx(tx: &rusqlite::Connection) -> Result<String> {
        let refs = Self::list_refs_conn(tx)?;
        let mut ls =
            tx.prepare(&format!("SELECT {} FROM lines ORDER BY CASE WHEN name='main' THEN 0 ELSE 1 END, name", Self::LINE_COLS))?;
        let lines: Vec<LineRecord> = ls.query_map([], Self::line_from_row)?.collect::<rusqlite::Result<_>>()?;
        let layer_paths: BTreeMap<String, Vec<String>> =
            Self::list_layers_conn(tx)?.into_iter().map(|l| (l.name, l.paths)).collect();
        Ok(serde_json::to_string(&serde_json::json!({ "refs": refs, "lines": lines, "layer_paths": layer_paths }))?)
    }

    /// Refuse `--amend` when `head` is reachable from a branch ref other than this line's own,
    /// a `refs/remotes/*` ref (except the line's own branch, see below), a `refs/tags/*` ref,
    /// or another line's head in the same layer.
    /// Amending would then rewrite history that someone else stands on.
    fn ensure_amend_rewrites_nothing_held(&self, line: &LineRecord, layer: &str, head: &str) -> Result<()> {
        let own_ref = Self::line_layer_ref(&line.name, line.attached_ref.as_deref(), layer);
        // The remote copy of a line's own branch (`refs/remotes/<remote>/<line>`) is not a holder:
        // `push --force` already guards rewriting it. The `main` line has no such exception.
        let own_remote_suffix = (line.name != "main" && layer == crate::layer::MAIN_LAYER).then(|| format!("/{}", line.name));
        let is_own_remote_copy = |name: &str| {
            own_remote_suffix.as_deref().is_some_and(|sfx| {
                name.strip_prefix("refs/remotes/")
                    .and_then(|rest| rest.strip_suffix(sfx))
                    .is_some_and(|remote| !remote.is_empty() && !remote.contains('/'))
            })
        };
        let mut tips: Vec<(String, String)> = Vec::new();
        let is_git = self.layer_uses_git_objects(layer);
        for r in self.list_refs(Some(layer), None)? {
            let held = r.name.starts_with("refs/heads/")
                || r.name.starts_with("refs/remotes/")
                || r.name.starts_with("refs/tags/")
                || r.name.contains("/heads/");
            if held && r.name != own_ref && !is_own_remote_copy(&r.name) {
                let target = if is_git && self.get_commit(&r.target_oid)?.is_none() {
                    self.peel_git_tag_oid(&r.target_oid, false)?
                } else {
                    r.target_oid
                };
                tips.push((format!("ref {}", r.name), target));
            }
        }
        for l in self.list_lines_with_archived()? {
            if l.name == line.name {
                continue;
            }
            if let Some(h) = l.layer_heads.get(layer) {
                tips.push((format!("line '{}'", l.name), h.clone()));
            }
        }
        let holder = self.db.read(|conn| {
            let mut stmt = conn.prepare("SELECT parents_json FROM commits WHERE oid = ?1")?;
            let mut seen: HashSet<String> = HashSet::new();
            let mut queue: std::collections::VecDeque<(String, usize)> = std::collections::VecDeque::new();
            for (i, (_, oid)) in tips.iter().enumerate() {
                queue.push_back((oid.clone(), i));
            }
            while let Some((oid, i)) = queue.pop_front() {
                if oid == head {
                    return Ok(Some(i));
                }
                if !seen.insert(oid.clone()) {
                    continue;
                }
                let parents: Option<String> = stmt.query_row([&oid], |r| r.get(0)).optional()?;
                for p in parents.and_then(|pj| serde_json::from_str::<Vec<String>>(&pj).ok()).unwrap_or_default() {
                    queue.push_back((p, i));
                }
            }
            Ok(None)
        })?;
        if let Some(i) = holder {
            return Err(crate::AmendRefused(format!(
                "refusing to amend {}: {} already holds it; use `layr snap -m` for a new commit",
                short_oid(head),
                tips[i].0
            ))
            .into());
        }
        Ok(())
    }

    /// The only writer for refs that peer sync receives (pull, or a push from a peer), #497.
    /// Rules for `refs/heads/*` (and `refs/layers/*/heads/*`) when the move is not a fast-forward:
    /// - a pull skips it (unchanged rule);
    /// - a received push skips a move back to an ancestor (the sender has not pulled yet);
    /// - a received push refuses a divergent move of a ref that a local line stands on,
    ///   unless that line is already at the new commit. Other refs are mirrors and move.
    ///
    /// `gate` runs only for a ref that will be written, with its current commit (protection checks).
    pub fn apply_synced_ref_tx(
        tx: &rusqlite::Connection,
        r: &RefRecord,
        from_pull: bool,
        gate: impl FnOnce(Option<&str>) -> Result<()>,
    ) -> Result<SyncRefOutcome> {
        let cur: Option<(String, i64)> = tx
            .query_row("SELECT target_oid, immutable FROM refs WHERE layer = ?1 AND name = ?2", params![r.layer, r.name], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        if let Some((old, imm)) = &cur
            && old != &r.target_oid
        {
            if *imm != 0 {
                bail!("ref '{}' in layer '{}' is immutable and cannot be moved", r.name, r.layer);
            }
            let branch = r.name.starts_with("refs/heads/") || r.name.contains("/heads/");
            if branch && !Self::is_ancestor_conn(tx, old, &r.target_oid)? {
                if from_pull || Self::is_ancestor_conn(tx, &r.target_oid, old)? {
                    return Ok(SyncRefOutcome::Skipped);
                }
                if let Some((line, head)) = Self::line_on_ref_tx(tx, &r.layer, &r.name)?
                    && head != r.target_oid
                {
                    return Ok(SyncRefOutcome::Refused(format!(
                        "{} diverged: here {} (line '{line}' at {}), received {}",
                        r.name,
                        short_oid(old),
                        short_oid(&head),
                        short_oid(&r.target_oid)
                    )));
                }
            }
        }
        gate(cur.as_ref().map(|(old, _)| old.as_str()))?;
        tx.execute(Self::UPSERT_REF_SQL, params![r.layer, r.name, r.target_oid, i32::from(r.immutable), r.updated_at])?;
        Ok(match cur {
            Some((old, _)) if old == r.target_oid => SyncRefOutcome::Unchanged,
            other => SyncRefOutcome::Applied { old: other.map(|(old, _)| old) },
        })
    }

    /// The line whose head in `layer` is published as `ref_name`, with that head.
    fn line_on_ref_tx(tx: &rusqlite::Connection, layer: &str, ref_name: &str) -> Result<Option<(String, String)>> {
        let mut st = tx.prepare("SELECT name, attached_ref, layer_heads_json FROM lines
            UNION ALL SELECT name, json_extract(row_json, '$.attached_ref'), json_extract(row_json, '$.layer_heads_json') FROM archived_lines")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?)))?;
        for row in rows {
            let (name, attached, heads_json) = row?;
            if Self::line_layer_ref(&name, attached.as_deref(), layer) != ref_name {
                continue;
            }
            let heads: BTreeMap<String, String> = serde_json::from_str(&heads_json).unwrap_or_default();
            if let Some(head) = heads.get(layer) {
                return Ok(Some((name, head.clone())));
            }
        }
        Ok(None)
    }

    /// State before peer sync writes refs; pass it to [`Self::record_synced_refs_tx`].
    pub fn synced_refs_before_tx(tx: &rusqlite::Connection) -> Result<String> {
        Self::snapshot_state_json_tx(tx)
    }

    /// One `sync` op_log entry for the refs that peer sync moved: source, ref, old and new commit.
    pub fn record_synced_refs_tx(
        tx: &rusqlite::Connection,
        source: &str,
        before_json: &str,
        moved: &[(String, Option<String>, String)],
    ) -> Result<()> {
        if moved.is_empty() {
            return Ok(());
        }
        let mut parts: Vec<String> = moved
            .iter()
            .take(8)
            .map(|(name, old, new)| format!("{name} {}->{}", old.as_deref().map_or("new".into(), short_oid), short_oid(new)))
            .collect();
        if moved.len() > 8 {
            parts.push(format!("+{} more", moved.len() - 8));
        }
        let after_json = Self::snapshot_state_json_tx(tx)?;
        Self::record_op_tx(tx, "sync", &format!("sync from {source}: {}", parts.join(", ")), before_json, &after_json)
    }

    fn record_op_tx(tx: &rusqlite::Connection, kind: &str, summary: &str, before_json: &str, after_json: &str) -> Result<()> {
        tx.execute(
            "INSERT INTO op_log(op_id, kind, summary, before_json, after_json, created_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![uuid::Uuid::now_v7().to_string(), kind, summary, before_json, after_json, now_unix()],
        )?;
        Ok(())
    }

    pub fn op_log(&self, limit: usize) -> Result<Vec<OpLogEntry>> {
        self.db.query_vec(
            "SELECT seq, op_id, kind, summary, created_at FROM op_log ORDER BY seq DESC LIMIT ?1",
            params![limit as i64],
            |r| Ok(OpLogEntry { seq: r.get(0)?, op_id: r.get(1)?, kind: r.get(2)?, summary: r.get(3)?, created_at: r.get(4)? }),
        )
    }

    /// Atomically undo the latest operation from `op_log` (restoring refs + lines + workspaces).
    pub fn undo(&self) -> Result<OpLogEntry> {
        self.undo_expected_for_line(None, None)
    }

    fn read_latest_op_row(conn: &rusqlite::Connection) -> Result<Option<(i64, String, String, String, String, String, i64)>> {
        Ok(conn
            .query_row(
                "SELECT seq, op_id, kind, summary, before_json, after_json, created_at FROM op_log ORDER BY seq DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .optional()?)
    }

    pub(crate) fn parse_op_snapshot(json_s: &str) -> Result<(Vec<RefRecord>, Vec<LineRecord>)> {
        let snap: OpSnapshot = serde_json::from_str(json_s)?;
        Ok((snap.refs, snap.lines))
    }

    fn parse_op_snapshot_for(&self, json_s: &str) -> Result<OpSnapshot> {
        let OpSnapshot { refs, lines, layer_paths } = serde_json::from_str::<OpSnapshot<LoggedLine>>(json_s)?;
        let lines = lines
            .into_iter()
            .map(|LoggedLine { line: mut l, is_attached }| {
                l.is_attached = is_attached.unwrap_or_else(|| {
                    l.storage_id.is_some() && {
                        // Not stored: a line outside its managed folder was attached.
                        let managed = self.project_dir.join("lines").join(&l.name);
                        let same_c =
                            fs::canonicalize(&l.path).ok().zip(fs::canonicalize(&managed).ok()).is_some_and(|(a, b)| a == b);
                        Path::new(&l.path) != managed && Path::new(&l.path) != Path::new("lines").join(&l.name) && !same_c
                    }
                });
                l
            })
            .collect();
        Ok(OpSnapshot { refs, lines, layer_paths })
    }

    pub(crate) fn is_valid_line_git_dir(&self, line: &LineRecord) -> bool {
        self.checked_git_dir(line, Path::new(&line.path)).is_ok()
    }

    /// Move what a line that undo removed owns to the trash, as [`Self::delete_checked_line`] does.
    fn retire_undone_line(&self, line: &LineRecord) {
        let retire = |dir: &Path, kind: &str| {
            if !crate::repo_gc::move_to_trash(&self.project_dir, dir, kind)
                && !crate::repo_gc::remove_dir_safe_preserving_dbs(dir)
            {
                eprintln!("warning: undid the creation of line '{}', but left {kind} '{}' in place", line.name, dir.display());
            }
        };
        let sub = |name: &str, entry: &str| Some(self.validated_project_subdir(name)?.join(entry));
        for (kind, dir) in [
            ("line", sub("lines", &line.name).filter(|_| !line.is_attached)),
            ("git", self.registration_path(line).ok().filter(|_| !line.is_attached)),
            ("checkpoints", sub("checkpoints", line.storage_key()).filter(|d| !crate::repo_gc::dir_contains_project_db(d))),
        ] {
            if let Some(dir) =
                dir.filter(|d| d.symlink_metadata().is_ok_and(|m| m.is_dir()) && d.parent().is_some_and(|p| same_fs_dev(p, d)))
            {
                retire(&dir, kind);
            }
        }
        self.retire_line_cache(line, retire);
    }

    /// [`Self::undo_expected`] for a user who works in `active_line`. Without an expected op id it
    /// undoes only an op that changed that line alone and created no line. With one it also removes
    /// a created line, if its files are clean or gone. Without a line neither rule applies, and the
    /// folder of a created line stays.
    pub fn undo_expected_for_line(&self, active_line: Option<&str>, expected_op_id: Option<&str>) -> Result<OpLogEntry> {
        let cur_lines_vec = self.list_lines()?;
        let current_heads_by_line: BTreeMap<String, BTreeMap<String, String>> =
            cur_lines_vec.iter().map(|l| (l.name.clone(), l.layer_heads.clone())).collect();
        let current_mount_kinds: BTreeMap<String, String> =
            cur_lines_vec.iter().map(|l| (l.name.clone(), l.mount_kind.clone())).collect();

        let (_, pre_op_id, pre_kind, pre_summary, pre_before_json, pre_after_json, _) =
            self.db.read(Self::read_latest_op_row)?.ok_or_else(|| anyhow!("nothing to undo (op_log is empty)"))?;
        if pre_kind == "sync" {
            bail!("refused undo: the latest op is a peer sync ({pre_summary}); the next sync would write those refs again");
        }
        if let Some(exp) = expected_op_id
            && pre_op_id != exp
        {
            bail!(
                "refused undo: latest op_id is '{pre_op_id}' ({pre_summary}), expected '{exp}' (a newer operation occurred; run `layr undo --log` to inspect)"
            );
        }
        let before = self.parse_op_snapshot_for(&pre_before_json)?;
        let after = self
            .parse_op_snapshot_for(&pre_after_json)
            .with_context(|| format!("refused undo: corrupt op_log after_json for op '{pre_op_id}'"))?;
        // Compare the two snapshots: a line that came back from the archive since is not from this op.
        let has = |s: &OpSnapshot, name: &str| s.lines.iter().any(|l| l.name == name);
        let created: Vec<_> = cur_lines_vec.iter().filter(|l| has(&after, &l.name) && !has(&before, &l.name)).collect();
        if let Some(active) = active_line
            && expected_op_id.is_none()
        {
            if let Some(l) = created.first() {
                bail!(
                    "refused undo: the latest op '{pre_op_id}' created line '{0}'; use `layr close {0}`, or `layr undo --op {pre_op_id}` (MCP: expected_op_id) if it has no edits",
                    l.name
                );
            }
            let owner = before.sole_changed_line(&after, &pre_kind, &pre_summary);
            if owner != Some(active) {
                let scope =
                    owner.map_or("changed several lines or shared state".to_owned(), |o| format!("belongs to line '{o}'"));
                bail!(
                    "refused undo from line '{active}': the latest op '{pre_op_id}' ({pre_summary}) {scope}; \
                    check `layr undo --log`, then confirm with `layr undo --op {pre_op_id}` (MCP: expected_op_id)"
                );
            }
        }
        // A closed live workspace comes back as a local directory. Its
        // former FSKit path belongs to the volume, including on later undos.
        let mut pre_lines: Vec<LineRecord> = before
            .lines
            .into_iter()
            .map(|mut l| {
                let current = current_mount_kinds.get(&l.name);
                if l.mount_kind == "fuse" && current.is_none_or(|kind| kind != "fuse") {
                    l.is_attached = false;
                    l.mount_kind = "native".into();
                }
                if let Some(kind) = current {
                    l.mount_kind.clone_from(kind);
                }
                self.resolve_line(l)
            })
            .collect();
        let ext_lines: Vec<PathBuf> = pre_lines
            .iter()
            .filter(|l| !current_heads_by_line.contains_key(&l.name) && l.is_attached)
            .map(|l| {
                fs::canonicalize(&l.path)
                    .unwrap_or_else(|_| resolve_path_with_symlinks(Path::new(&l.path)).unwrap_or_else(|_| PathBuf::from(&l.path)))
            })
            .collect();
        let _attach_lock = if !ext_lines.is_empty() { Some(self.lock_home_attach()?) } else { None };
        for ep in &ext_lines {
            self.check_path_no_home_or_other_project_overlap(ep)?;
        }
        // Sort alphabetically by line name so multi-line workspace locks follow the same canonical
        // order as `lock_line_creation` and `atomic_merge_with_warm_cache_cas`.
        pre_lines.sort_by(|a, b| a.name.cmp(&b.name));
        let names: BTreeSet<_> = pre_lines
            .iter()
            .filter(|l| current_heads_by_line.get(&l.name) != Some(&l.layer_heads))
            .chain(created.iter().copied())
            .map(|l| &l.name)
            .collect();
        let ws_locks = names.into_iter().map(|n| self.lock_line_workspace(n)).collect::<Result<Vec<_>>>()?;
        for &l in &created {
            let refuse = |why: String| {
                anyhow!("refused undo: the latest op '{pre_op_id}' created line '{0}': {why}; use `layr close {0}`", l.name)
            };
            // Only `layr close` can unmount a live view and check its edits.
            if active_line.is_some() && (l.mount_kind != "native" || self.has_legacy_fskit_view(l)?) {
                return Err(refuse("it is a live LayrFS line".into()));
            }
            // A missing folder has no working files, but its shared Git worktree registration may still hold staged edits or commits.
            if layr_objects::fsutil::lstat_opt(Path::new(&l.path))
                .map_err(|e| refuse(format!("cannot read {}: {e}", l.path)))?
                .is_none()
            {
                self.check_missing_line_git_clean(l).map_err(|e| refuse(format!("{e:#}")))?;
                continue;
            }
            if active_line.is_some() {
                self.check_line_clean_for_delete_unlocked(&l.name).map_err(|e| refuse(format!("{e:#}")))?;
            }
            self.check_line_git_head_synced(l)?;
        }
        let post_undo_router = self.preflight_undo_layer_paths(&cur_lines_vec, &pre_lines, &pre_before_json, &pre_after_json)?;
        let empty_heads = BTreeMap::new();
        for l in &pre_lines {
            let prev_opt = current_heads_by_line.get(&l.name);
            if prev_opt.is_none_or(|p| p != &l.layer_heads) {
                // A failed snap already put the new tree on disk. Finish Git before undo uses it as the base.
                if self.db.query_opt("SELECT 1 FROM lines WHERE name = ?1 AND pending_git_only", [&l.name], |_| Ok(()))?.is_some()
                {
                    self.repair_pending_workspace_unlocked(&l.name)?;
                }
                let lp = Path::new(&l.path);
                if !lp.is_absolute() {
                    bail!("refusing undo: line '{}' has ambiguous relative path '{}'", l.name, l.path);
                }
                if !l.is_attached && fs::symlink_metadata(lp).is_ok_and(|m| m.file_type().is_symlink()) {
                    bail!("refusing undo into symlinked line path '{}'", lp.display());
                }
                if l.is_attached {
                    if !lp.is_dir() {
                        bail!(
                            "cannot undo: external workspace directory '{}' for line '{}' does not exist",
                            lp.display(),
                            l.name
                        );
                    }
                    let canon_lp = fs::canonicalize(lp).unwrap_or_else(|_| lp.to_path_buf());
                    if prev_opt.is_none() || canon_lp != lp {
                        self.check_path_no_home_or_other_project_overlap(&canon_lp)?;
                        for o in &cur_lines_vec {
                            if o.name == l.name {
                                continue;
                            }
                            let oc = fs::canonicalize(&o.path).unwrap_or_else(|_| PathBuf::from(&o.path));
                            if canon_lp.starts_with(&oc) || oc.starts_with(&canon_lp) {
                                bail!("refusing undo: attached path '{}' overlaps line '{}'", canon_lp.display(), o.name);
                            }
                        }
                    }
                }
                if prev_opt.is_none()
                    && !l.is_attached
                    && fs::symlink_metadata(lp)
                        .is_ok_and(|m| !m.is_dir() || fs::read_dir(lp).ok().and_then(|mut rd| rd.next()).is_some())
                {
                    bail!("refusing undo: destination '{}' for restored line '{}' is occupied", lp.display(), l.name);
                }
                let dg = lp.join(".git");
                if dg.symlink_metadata().is_ok() {
                    if !self.is_valid_line_git_dir(l) {
                        bail!("refusing undo: '{}' contains a linked Git worktree or non-directory .git", lp.display());
                    }
                    let dg = self.checked_git_dir(l, lp)?;
                    if self
                        .common_git()
                        .join("objects/info/alternates")
                        .symlink_metadata()
                        .is_ok_and(|m| m.file_type().is_symlink())
                    {
                        bail!("refusing undo: '{}' has symlinked Git alternates", lp.display());
                    }
                    match crate::git::resolve_git_ref_oid(&dg, "HEAD") {
                        Some(h) if self.get_commit(&h)?.is_none() => {
                            bail!("refusing undo: '{}' has native or unrelated Git commit {}", lp.display(), short_oid(&h))
                        }
                        Some(h)
                            if prev_opt.is_none()
                                || prev_opt.and_then(|p| p.get(crate::layer::MAIN_LAYER)).map(String::as_str)
                                    != Some(h.as_str()) =>
                        {
                            self.check_no_staged_git_index_edits(l, Some(&h), false, None)?
                        }
                        Some(_) => {}
                        None => {
                            let synced = crate::git::read_synced_index_head_checked(&dg).ok().flatten();
                            if let Some(ref h) = synced
                                && self.get_commit(h)?.is_some()
                            {
                                self.check_no_staged_git_index_edits(l, Some(h), false, None)?;
                            } else {
                                self.check_no_staged_git_index_edits(l, None, false, None)?;
                            }
                        }
                    }
                }
                if prev_opt.is_some() && self.vfs_offline(l) {
                    bail!("cannot undo on offline LayrFS line '{}'; start `layr host` first", l.name);
                }
                self.check_tree_transition_safe_with_router(
                    l,
                    prev_opt.unwrap_or(&empty_heads),
                    &l.layer_heads,
                    post_undo_router.as_ref(),
                )?;
            }
        }

        let (entry, lines, sync_from_by_line, removed_main_refs) = self.with_worktree_rollback(|changes| self.db.write(|tx| {
            let (seq, op_id, kind, summary, before_json, after_json, created_at) = Self::read_latest_op_row(tx)?.ok_or_else(|| anyhow!("nothing to undo (op_log is empty)"))?;
            let must_match = expected_op_id.unwrap_or(&pre_op_id);
            if op_id != must_match { bail!("refused undo: latest op_id is '{op_id}' ({summary}), expected '{must_match}' (another operation ran concurrently; retry or check `layr undo --log`)"); }
            if before_json != pre_before_json || after_json != pre_after_json { bail!("refused undo: snapshot changed during workspace checks"); }
            let expected_map: BTreeMap<(String, String), String> = after.refs.into_iter().map(|r| ((r.layer, r.name), r.target_oid)).collect();
            let cur_map: BTreeMap<(String, String), String> = tx.prepare("SELECT layer, name, target_oid FROM refs")?.query_map([], |r| Ok(((r.get::<_, String>(0)?, r.get::<_, String>(1)?), r.get::<_, String>(2)?)))?.collect::<rusqlite::Result<_>>()?;
            if cur_map != expected_map { bail!("refused undo: refs diverged since op '{op_id}' (another ref update occurred)"); }
            let expected_line_heads: BTreeMap<String, BTreeMap<String, String>> = after.lines.iter().map(|l| (l.name.clone(), l.layer_heads.clone())).collect();
            let cur_line_heads: BTreeMap<String, BTreeMap<String, String>> = tx.prepare("SELECT name, layer_heads_json FROM lines")?.query_map([], |r| Ok((r.get::<_, String>(0)?, serde_json::from_str(&r.get::<_, String>(1)?).unwrap_or_default())))?.collect::<rusqlite::Result<_>>()?;
            if cur_line_heads != expected_line_heads || cur_line_heads != current_heads_by_line { bail!("refused undo: lines diverged since op '{op_id}' (another line update occurred)"); }
            let mut lines = pre_lines;
            let cur_main_refs: BTreeMap<&str, &str> = cur_map.iter().filter(|((l, _), _)| l == crate::layer::MAIN_LAYER).map(|((_, n), o)| (n.as_str(), o.as_str())).collect();
            let restored_main_refs: BTreeMap<&str, &str> = before.refs.iter().filter(|r| r.layer == crate::layer::MAIN_LAYER).map(|r| (r.name.as_str(), r.target_oid.as_str())).collect();
            let removed_main_refs: Vec<(String, String)> = cur_main_refs.iter().filter(|(k, _)| !restored_main_refs.contains_key(*k)).map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
            tx.execute("DELETE FROM refs", [])?;
            for r in &before.refs { tx.execute("INSERT INTO refs(layer, name, target_oid, immutable, updated_at) VALUES(?1, ?2, ?3, ?4, ?5)", params![r.layer, r.name, r.target_oid, i32::from(r.immutable), r.updated_at])?; }
            for l in &created {
                tx.execute("DELETE FROM lines WHERE name = ?1", [&l.name])?;
                Self::clear_stat_cache_tx(tx, &l.name)?;
            }
            let mut sync_from: BTreeMap<String, Option<BTreeMap<String, String>>> = BTreeMap::new();
            for l in &mut lines {
                let prev = current_heads_by_line.get(&l.name);
                // Ops move heads. A line with the same heads keeps its row: the epoch, storage id, activity
                // and pending work there can be newer than the op.
                if prev == Some(&l.layer_heads) { continue; }
                let old_row = tx.query_row("DELETE FROM lines WHERE name = ?1 RETURNING write_activity_gen, pending_from_heads_json", [&l.name], |r| Ok((r.get(0)?, r.get(1)?)));
                let (activity_gen, pending): (i64, Option<String>) = old_row.optional()?.unwrap_or_default();
                // Undo writes this line's files. They have no recorded activity until a scan, and the
                // newer generation keeps out a scan from before the undo.
                l.write_activity_gen = activity_gen + 1;
                sync_from.insert(l.name.clone(), match &pending { Some(pj) => serde_json::from_str(pj).ok(), None => prev.cloned() });
                let pending = match pending { None => prev.map(serde_json::to_string).transpose()?, some => some };
                self.insert_line_row(tx, l, pending.as_deref())?;
            }
            self.restore_undo_layer_paths_tx(tx, &op_id, &before_json, &after_json)?;
            tx.execute("DELETE FROM op_log WHERE seq = ?1", params![seq])?;
            for &l in &created {
                self.release_worktree(l, l.layer_heads.get("main").map(String::as_str), false)?;
                changes.push(crate::git_store::WorktreeUndo::Reattach(l.clone()));
            }
            for l in &lines {
                if l.is_attached && !current_heads_by_line.contains_key(&l.name) {
                    self.reattach_worktree(l)?;
                    changes.push(crate::git_store::WorktreeUndo::Release(l.clone()));
                }
            }
            Ok((OpLogEntry { seq, op_id, kind, summary, created_at }, lines, sync_from, removed_main_refs))
        }))?;
        if active_line.is_some() {
            for l in &created {
                self.retire_undone_line(l);
            }
        }

        let removed_sets: Vec<(String, HashSet<String>)> =
            removed_main_refs.into_iter().map(|(n, o)| (n, HashSet::from([o]))).collect();
        for l in &lines {
            if let Some(from_opt) = sync_from_by_line.get(&l.name) {
                match from_opt {
                    Some(prev_heads) if prev_heads != &l.layer_heads => self.sync_line_workspace_from_trees(l, prev_heads)?,
                    Some(_) => {}
                    None => self.materialize_line_layers(l)?,
                }
                let old = from_opt.as_ref().and_then(|h| h.get("main")).map(String::as_str);
                self.refresh_line_git_cas_unlocked(&l.name, Some(old))?;
                self.clear_workspace_sync_pending(&l.name, &l.layer_heads)?;
            }
        }
        self.sync_common_refs(&[], &removed_sets)?;
        drop(ws_locks);
        Ok(entry)
    }

    pub fn mirror_moved_main_refs<S: AsRef<str>>(&self, names: &[S]) {
        let names: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
        if !names.is_empty() {
            self.mirror_refs_in_lines(&names, &[]);
        }
    }

    fn mirror_refs_in_lines(&self, names: &[&str], removed: &[(String, HashSet<String>)]) {
        if let Err(e) = self.sync_common_refs(names, removed) {
            eprintln!("warning: {names:?} not published to common.git: {e:#}");
        }
    }

    pub(crate) fn main_ref_oid<'a>(rs: &'a [RefRecord], name: &str) -> Option<&'a str> {
        rs.iter().find(|r| r.layer == crate::layer::MAIN_LAYER && r.name == name).map(|r| r.target_oid.as_str())
    }

    pub(crate) fn line_written_ref_oids_tx(
        conn: &rusqlite::Connection,
        line: &LineRecord,
        line_ref: &str,
    ) -> Result<HashSet<String>> {
        fn find_gen<'a>(ls: &'a [LineRecord], t: &LineRecord) -> Option<&'a LineRecord> {
            ls.iter().find(|l| l.name == t.name && l.storage_id == t.storage_id && l.created_at == t.created_at)
        }
        let mut oids = HashSet::new();
        let (sql, needle) = match &line.storage_id {
            Some(sid) => (
                "SELECT before_json, after_json FROM op_log WHERE instr(after_json, ?1) > 0 ORDER BY seq DESC",
                Some(serde_json::to_string(sid)?),
            ),
            None => ("SELECT before_json, after_json FROM op_log ORDER BY seq DESC", None),
        };
        let mut stmt = conn.prepare(sql)?;
        let mut seen = false;
        let mut rows = if let Some(ref n) = needle { stmt.query(params![n])? } else { stmt.query([])? };
        while let Some(r) = rows.next()? {
            let (before, after): (String, String) = (r.get(0)?, r.get(1)?);
            let ok = if let (Ok((b_refs, b_lines)), Ok((a_refs, a_lines))) =
                (Self::parse_op_snapshot(&before), Self::parse_op_snapshot(&after))
                && let Some(a_line) = find_gen(&a_lines, line)
            {
                let b_head =
                    find_gen(&b_lines, line).and_then(|l| l.layer_heads.get(crate::layer::MAIN_LAYER).map(String::as_str));
                let b_oid = Self::main_ref_oid(&b_refs, line_ref);
                if let Some(a_oid) = Self::main_ref_oid(&a_refs, line_ref)
                    && a_line.layer_heads.get(crate::layer::MAIN_LAYER).map(String::as_str) == Some(a_oid)
                    && b_head != Some(a_oid)
                    && b_oid != Some(a_oid)
                {
                    oids.insert(a_oid.to_owned());
                    if line.attached_ref.as_deref() == Some(line_ref)
                        && let Some(prev) = b_head
                        && b_oid == Some(prev)
                    {
                        oids.insert(prev.to_owned());
                    }
                }
                true
            } else {
                false
            };
            if ok {
                seen = true;
            } else if needle.is_none() && seen {
                break;
            }
        }
        Ok(oids)
    }

    // -------------------------------------------------------------------------
    // Git Remote Sync (`git://`, strictly Layer("main") ONLY!)
    // -------------------------------------------------------------------------

    pub(crate) fn run_git_stdout(flag: &str, dir: &Path, args: &[&str]) -> Result<String> {
        let mut cmd = crate::git::clean_git_cmd();
        if dir.is_dir() {
            cmd.current_dir(dir).arg(flag).arg(".");
        } else {
            cmd.arg(flag).arg(dir);
        }
        let out = cmd.args(args).output().with_context(|| format!("git {} in {}", args.join(" "), dir.display()))?;
        if !out.status.success() {
            bail!("git {} failed in {}: {}", args.join(" "), dir.display(), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn fetch_git_layer_inner(
        &self,
        layer_name: &str,
        remote_name: Option<&str>,
        remote_url: &str,
        branch: &str,
        advance_local: bool,
    ) -> Result<(GitOid, usize, usize)> {
        let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        let remote_ref = if branch.starts_with("refs/") { branch.to_string() } else { format!("refs/heads/{short_branch}") };
        // The import pin travels with the result and drops only after the ref is recorded.
        let known_tips: Vec<GitOid> = if self.get_line("main").ok().flatten().is_some_and(|l| l.mount_kind == "lazy") {
            Vec::new()
        } else {
            let mut refs = self.list_refs(Some(layer_name), None).unwrap_or_default();
            refs.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
            refs.into_iter().filter_map(|r| GitOid::from_hex(&r.target_oid).ok()).take(64).collect()
        };
        let fetch = || {
            let (tip, import) = git_fetch_public_with_have(&self.pool, remote_url, &remote_ref, &known_tips)?;
            let indexed = self.index_git_history_scanned(layer_name, &[tip], true, &import.clean_blobs)?;
            Ok((tip, (tip, import.imported.len(), indexed), import.pin))
        };
        if layer_name == "main"
            && let Some(remote) = remote_name
        {
            return self.exchange_git_branch(remote, short_branch, advance_local.then_some(remote_ref.as_str()), |_| fetch());
        }
        let (tip, stats, pin) = fetch()?;
        if advance_local {
            let local = if layer_name == "main" { remote_ref } else { format!("refs/layers/{layer_name}/heads/{short_branch}") };
            self.record_git_ref(layer_name, &local, &tip.to_hex(), true)?;
        }
        drop(pin);
        Ok(stats)
    }

    fn record_git_ref(&self, layer: &str, name: &str, oid: &str, ff_only: bool) -> Result<()> {
        self.db.write(|tx| {
            let current = Self::mutable_ref_target(tx, layer, name)?;
            if let Some(ref old) = current
                && (old == oid || (ff_only && !Self::is_ancestor_conn(tx, old, oid)?))
            {
                return Ok(());
            }
            let before = Self::snapshot_state_json_tx(tx)?;
            if layer == crate::MAIN_LAYER && name == MAIN_REF {
                self.verify_main_commit_routing_and_sync_tx(tx, current.as_deref(), oid, true, false)?;
            }
            Self::upsert_ref_tx(tx, layer, name, oid, false, now_unix())?;
            let after = Self::snapshot_state_json_tx(tx)?;
            let summary = format!("set {layer}:{name} -> {}", short_oid(oid));
            Self::record_op_tx(tx, "ref_set", &summary, &before, &after)?;
            Ok(())
        })
    }

    /// Serialize server observations of a branch, never holding SQLite across Git I/O.
    pub fn sync_git_branch<T>(
        &self,
        remote: &str,
        branch: &str,
        exchange: impl FnOnce(&fs::File) -> Result<(GitOid, T)>,
    ) -> Result<T> {
        self.exchange_git_branch(remote, branch, None, |lock| exchange(lock).map(|(oid, result)| (oid, result, None)))
    }

    fn exchange_git_branch<T>(
        &self,
        remote: &str,
        branch: &str,
        fetch_ref: Option<&str>,
        exchange: impl FnOnce(&fs::File) -> Result<(GitOid, T, Option<fs::File>)>,
    ) -> Result<T> {
        let name = format!("refs/remotes/{remote}/{branch}");
        let mirror = crate::git::validate_strict_git_ref_name(&name).is_ok();
        if !mirror {
            eprintln!("warning: {name} cannot be mirrored as a Git ref");
        }
        let id = ObjectId::hash_bytes(name.as_bytes()).to_hex();
        let lock = Self::lock_file_path(&self.project_dir.join(format!("locks/tracking-{id}")), &name)?;
        let (oid, result, pin) = exchange(&lock)?;
        let hex = oid.to_hex();
        if crate::git::validate_git_ref_name(&name).is_ok() {
            self.record_git_ref("main", &name, &hex, false)
                .with_context(|| format!("Git confirmed {name} at {oid}, but local tracking failed"))?;
        }
        // Fetch may advance the local branch, while push/fetch-only only records the server tip.
        let local = fetch_ref.map_or(Ok(()), |r| self.record_git_ref("main", r, &hex, true));
        drop(pin);
        drop(lock);
        let mut names = Vec::new();
        if mirror {
            names.push(name.as_str());
        }
        if branch == "main" {
            names.push(MAIN_REF);
        }
        if !names.is_empty() {
            self.mirror_refs_in_lines(&names, &[]);
        }
        local?;
        Ok(result)
    }

    /// Fetch `branch` from a Git remote, returning `(tip, imported_git_objects, indexed_commits)`.
    pub fn fetch_from_git_remote_stats(
        &self,
        remote_name: Option<&str>,
        remote_url: &str,
        branch: &str,
    ) -> Result<(GitOid, usize, usize)> {
        self.fetch_git_layer_inner("main", remote_name, remote_url, branch, true)
    }

    /// Fetch `branch` from a Git remote into `refs/remotes/<remote>/<branch>` without moving local `refs/heads/*`.
    pub fn fetch_only_from_git_remote_stats(
        &self,
        remote_name: &str,
        remote_url: &str,
        branch: &str,
    ) -> Result<(GitOid, usize, usize)> {
        self.fetch_git_layer_inner("main", Some(remote_name), remote_url, branch, false)
    }

    pub fn import_from_git_dir(&self, git_dir: &Path, ref_name: &str) -> Result<GitOid> {
        self.import_git_dir_into_main(git_dir, ref_name, false)
    }

    /// [`Self::import_from_git_dir`] for a project created under `guard`: the project stays
    /// invisible until the caller commits the guard, and dropping the guard after a failure
    /// deletes it, so the main line's files can be written in place without per-file staging.
    pub fn import_new_project_from_git(&self, git_dir: &Path, ref_name: &str, guard: &CloneProjectGuard) -> Result<GitOid> {
        if guard.project != self.project || !guard.owns_dir() {
            bail!("clone reservation for project '{}' is no longer valid", self.project);
        }
        self.import_git_dir_into_main(git_dir, ref_name, true)
    }

    fn import_git_dir_into_main(&self, git_dir: &Path, ref_name: &str, reserved: bool) -> Result<GitOid> {
        let tip = GitOid::from_hex(&Self::run_git_stdout("--git-dir", git_dir, &["rev-parse", ref_name])?)?;
        let import = import_git_dir_objects(git_dir, &self.pool, &tip)?;
        self.index_git_history_scanned("main", &[tip], true, &import.clean_blobs)?;
        self.set_ref_db("main", MAIN_REF, &tip.to_hex(), false)?;
        drop(import);
        self.mirror_moved_main_refs(&[MAIN_REF]);
        let local_origin = |extra: &[&str]| {
            let out = crate::git::clean_git_cmd()
                .arg("--git-dir")
                .arg(git_dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "")
                .args(["remote", "get-url", "--all"])
                .args(extra)
                .arg("origin")
                .output()
                .ok()?;
            out.status.success().then_some(out.stdout)
        };
        if let Some(raw) = local_origin(&[]) {
            let mut rcfg = self.load_project_local_config()?;
            if !raw.is_empty() && !rcfg.remotes.contains_key("origin") {
                let single = (local_origin(&["--push"]).as_ref() == Some(&raw))
                    .then(|| {
                        std::str::from_utf8(&raw)
                            .ok()
                            .and_then(|s| s.strip_suffix('\n'))
                            .filter(|s| !s.is_empty() && !s.contains('\n'))
                    })
                    .flatten();
                let resolved = single.and_then(|url| {
                    if !url.starts_with('/')
                        && !url.contains("://")
                        && !crate::git_remotes::is_git_remote_helper(url)
                        && !crate::git_remotes::is_scp_ssh_url(url, true)
                    {
                        let base = if git_dir.file_name().is_some_and(|n| n == ".git") {
                            git_dir.parent().unwrap_or(git_dir)
                        } else {
                            git_dir
                        };
                        let p = base.join(url);
                        p.exists().then(|| fs::canonicalize(&p).ok().and_then(|c| c.to_str().map(str::to_owned))).flatten()
                    } else {
                        Some(url.to_owned())
                    }
                });
                let http_userinfo = |u: &str| {
                    u.strip_prefix("https://")
                        .or_else(|| u.strip_prefix("http://"))
                        .is_some_and(|r| r.trim_start_matches('/').split(['/', '?', '#']).next().unwrap_or("").contains('@'))
                };
                if let Some(u) = resolved
                    && !u.starts_with('-')
                    && !http_userinfo(&u)
                    && crate::git_remotes::origin_url_ok(&u)
                    && crate::git_remotes::is_git_remote_url(&u)
                {
                    rcfg.remotes.insert(
                        "origin".into(),
                        crate::RemotePolicyConfig {
                            url: u,
                            priority: 50,
                            layers: vec![crate::MAIN_LAYER.into()],
                            caches: crate::CacheSyncPolicy::Never,
                            peer_id: None,
                            auth_token: None,
                            sync: crate::SyncMode::Manual,
                        },
                    );
                    self.save_repo_config(&rcfg)?;
                } else {
                    eprintln!(
                        "warning: skipped importing 'origin' remote from source Git repo; add it manually with `layr trust remote add --local origin <url>`"
                    );
                }
            }
        }
        if let Some(mut line) = self.get_line("main")? {
            if line.mount_kind != "native" {
                bail!("cannot import Git history into main line with mount kind '{}'", line.mount_kind);
            }
            let _ws_lock = self.lock_line_workspace("main")?;
            line.layer_heads.insert("main".to_string(), tip.to_hex());
            self.update_line_main_head(&line, &tip.to_hex())?;
            if reserved {
                let (raw_seeds, main_tree) = self.populate_line(&line, true)?;
                let seed_map: HashMap<String, crate::stat_cache::StatEntry> = raw_seeds.iter().cloned().collect();
                self.sync_worktree_with_hints(
                    &line,
                    None,
                    true,
                    (!seed_map.is_empty()).then_some(&seed_map),
                    main_tree.as_ref(),
                )?;
                let root = Path::new(&line.path);
                if !raw_seeds.is_empty()
                    && let Some(fence) = crate::stat_cache::StatFence::read(root, true)
                {
                    let seeds: Vec<_> = raw_seeds
                        .into_iter()
                        .filter(|(rel, e)| {
                            e.settled(&fence)
                                && fs::symlink_metadata(root.join(rel)).ok().is_some_and(|m| {
                                    m.is_file() && e.matches(&crate::stat_cache::StatEntry::from_meta(&m, String::new()))
                                })
                        })
                        .collect();
                    if !seeds.is_empty() {
                        let _ = self.db.write_cache(|tx| {
                            Self::best_effort_stat_cache_tx(tx, &line.name, |c| {
                                Self::apply_stat_cache_tx(c, &line.name, &[], &seeds)
                            });
                            Ok(())
                        });
                    }
                }
            } else {
                self.materialize_line_layers(&line)?;
                self.refresh_line_git_unlocked("main")?;
            }
        }
        Ok(tip)
    }

    /// Import an existing local Git repository (`git_dir`, either a working tree or bare `.git`
    /// directory) as a `visibility = "git"` stacked access layer (ADR-0009).
    pub fn import_git_layer(
        &self,
        name: &str,
        patterns: Vec<String>,
        git_dir: &Path,
        remote_url: Option<String>,
    ) -> Result<(LayerRecord, String)> {
        crate::layer::validate_non_main_layer_name(name)?;
        if !git_dir.exists() {
            bail!("git repository path does not exist: {}", git_dir.display());
        }
        let resolved_git_dir = PathBuf::from(Self::run_git_stdout("-C", git_dir, &["rev-parse", "--absolute-git-dir"])?.trim());
        let tip = GitOid::from_hex(&Self::run_git_stdout("--git-dir", &resolved_git_dir, &["rev-parse", "--verify", "HEAD"])?)?;
        let resolved_remote = match remote_url {
            Some(url) if !url.trim().is_empty() => Some(url),
            _ => Self::run_git_stdout("-C", git_dir, &["remote", "get-url", "origin"])
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        };
        let layer = self.create_git_layer(name, patterns, resolved_remote)?;
        let import = import_git_dir_objects(&resolved_git_dir, &self.pool, &tip)?;
        self.index_git_history_scanned(name, &[tip], true, &import.clean_blobs)?;
        let tip_hex = tip.to_hex();
        self.set_ref_db(name, &format!("refs/layers/{name}/heads/main"), &tip_hex, false)?;
        drop(import);
        Ok((layer, tip_hex))
    }

    pub fn push_layer_to_git_remote_with_lease(
        &self,
        layer_name: &str,
        remote_url: &str,
        branch: &str,
        expected_old_oid: Option<&GitOid>,
    ) -> Result<GitOid> {
        let is_main = layer_name == crate::layer::MAIN_LAYER;
        if !is_main && !self.layer_uses_git_objects(layer_name) {
            bail!("layer '{layer_name}' is not git-backed (visibility must be 'git' or 'public')");
        }
        let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        let remote_ref = if branch.starts_with("refs/") { branch.to_string() } else { format!("refs/heads/{short_branch}") };
        let r = if is_main {
            self.get_ref(layer_name, &remote_ref)?
                .ok_or_else(|| anyhow!("ref '{remote_ref}' not found in public layer 'main'"))?
        } else {
            self.get_ref(layer_name, &format!("refs/layers/{layer_name}/heads/{short_branch}"))?
                .or(self.get_ref(layer_name, &format!("refs/layers/{layer_name}/heads/main"))?)
                .ok_or_else(|| anyhow!("no local ref found for git layer '{layer_name}'"))?
        };
        let oid = GitOid::from_hex(&r.target_oid)?;
        git_push_public_with_lease(&self.pool, remote_url, &oid, &remote_ref, expected_old_oid)?;
        Ok(oid)
    }

    pub fn fetch_layer_from_git_remote(&self, layer_name: &str, remote_url: &str, branch: &str) -> Result<GitOid> {
        self.fetch_git_layer_inner(layer_name, None, remote_url, branch, true).map(|(tip, _, _)| tip)
    }

    pub fn index_git_commits(&self, oids: &[GitOid]) -> Result<usize> {
        self.index_git_history(crate::layer::MAIN_LAYER, oids, false)
    }

    /// Imports follow the reachable DAG, including gaps under indexed tips. An explicit batch
    /// (e.g. a depth-limited snapshot) only rechecks the requested commits and their conflicts.
    fn index_git_history(&self, layer_name: &str, roots: &[GitOid], follow_parents: bool) -> Result<usize> {
        self.index_git_history_scanned(layer_name, roots, follow_parents, &HashSet::new())
    }

    /// `clean_blobs` were checked for conflict markers during import and are not read again.
    pub(crate) fn index_git_history_scanned(
        &self,
        layer_name: &str,
        roots: &[GitOid],
        follow_parents: bool,
        clean_blobs: &HashSet<GitOid>,
    ) -> Result<usize> {
        let mut conn = self.db.connect()?;
        let read = conn.transaction()?;
        let mut lookup = read.prepare("SELECT parents_json, tree_id, conflict_paths_json FROM commits WHERE oid = ?1")?;
        let requested: HashSet<_> = roots.iter().copied().collect();
        let mut seen = HashSet::new();
        let mut known = std::collections::HashMap::<GitOid, (GitOid, Vec<String>)>::new();
        let mut rows = Vec::new();
        let mut stack: Vec<_> = roots.iter().map(|&id| (id, None)).collect();

        // Iterative postorder keeps the decoded object until its parents' trees and conflicts
        // are known. Each object is read once, even for merges and duplicate roots.
        while let Some((oid, decoded)) = stack.pop() {
            let Some((gc, raw)) = decoded else {
                if !seen.insert(oid) {
                    continue;
                }
                if follow_parents || !requested.contains(&oid) {
                    let row = lookup
                        .query_row([oid.to_hex()], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                        })
                        .optional()?;
                    if let Some((parents, tree, paths)) = row {
                        known.insert(oid, (GitOid::from_hex(&tree)?, serde_json::from_str(&paths)?));
                        if follow_parents {
                            stack.extend(serde_json::from_str::<Vec<GitOid>>(&parents)?.into_iter().map(|p| (p, None)));
                        }
                        continue;
                    }
                    if !follow_parents {
                        continue;
                    }
                }
                let raw = match self.pool.get_git_object(&oid) {
                    Ok((GitObjKind::Commit, raw)) => raw,
                    Ok((kind, _)) => bail!("expected Git commit {oid}, got {kind:?}"),
                    // A shallow repository may legitimately end at an absent parent.
                    Err(_) if !requested.contains(&oid) && !self.pool.git_object_exists(&oid)? => continue,
                    Err(e) => return Err(e),
                };
                let gc = decode_git_commit(&raw).with_context(|| format!("decode Git commit {oid}"))?;
                let parents = gc.parents.clone();
                stack.push((oid, Some((gc, raw))));
                stack.extend(parents.into_iter().map(|p| (p, None)));
                continue;
            };
            let tree_hex = gc.tree.to_hex();
            let mut conflict_paths = Vec::new();
            // The v1 snapshot importer may only have historical commits, without their trees.
            if layer_name == "main" && (follow_parents || self.pool.has_git(&gc.tree)) {
                let base =
                    gc.parents.first().and_then(|p| known.get(p)).map(|p| p.0).filter(|t| follow_parents || self.pool.has_git(t));
                let mut candidates = BTreeMap::new();
                self.diff_git_tree_entries(b"", base, Some(gc.tree), &mut |path, _, entry| {
                    candidates.insert(path, entry);
                    Ok(())
                })?;
                for (_, paths) in gc.parents.iter().filter_map(|p| known.get(p)) {
                    for path in paths {
                        if !candidates.contains_key(path.as_bytes()) {
                            candidates.insert(path.as_bytes().to_vec(), self.resolve_git_path_oid(&tree_hex, path)?);
                        }
                    }
                }
                // Read the changed blobs in parallel; a root commit lists its whole tree.
                let candidates: Vec<_> = candidates.into_iter().collect();
                let flagged = candidates
                    .par_iter()
                    .map(|(_, entry)| -> Result<bool> {
                        let Some((boid, 0o100644 | 0o100755)) = *entry else { return Ok(false) };
                        if clean_blobs.contains(&boid) {
                            return Ok(false);
                        }
                        Ok((follow_parents || self.pool.has_git(&boid))
                            && contains_conflict_markers(&self.pool.get_git_object(&boid)?.1))
                    })
                    .collect::<Result<Vec<bool>>>()?;
                for ((path, _), hit) in candidates.into_iter().zip(flagged) {
                    if hit {
                        conflict_paths.push(String::from_utf8(path).unwrap_or_else(|_| Self::LEGACY_UNSCOPED_CONFLICT.into()));
                    }
                }
            }
            let paths = serde_json::to_string(&conflict_paths)?;
            let has_conflicts = !conflict_paths.is_empty();
            known.insert(oid, (gc.tree, conflict_paths));
            let cid = gc.change_id.unwrap_or_else(|| format!("git-{}", oid.short()));
            let author = format!("{} <{}>", gc.author_name, gc.author_email);
            let on_base = (layer_name != "main").then(|| extract_layr_base_trailer(&gc.message)).flatten();
            rows.push((
                oid.to_hex(),
                cid,
                serde_json::to_string(&gc.parents)?,
                tree_hex,
                on_base,
                author,
                gc.message.into_bytes(),
                has_conflicts,
                paths,
                gc.timestamp,
                raw,
            ));
        }
        drop(lookup);
        read.commit()?;
        if rows.is_empty() {
            return Ok(0);
        }
        self.db.write(|tx| {
            let mut stmt = tx.prepare(
                "INSERT INTO commits(oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, conflict_paths_json, timestamp, raw_git)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(oid) DO UPDATE SET has_conflicts = excluded.has_conflicts, conflict_paths_json = excluded.conflict_paths_json
                 WHERE excluded.has_conflicts != 0 AND commits.has_conflicts = 0",
            )?;
            let mut indexed = 0usize;
            for (oid_hex, cid, parents_json, tree_hex, on_base, author, msg_bytes, has_c, cp_json, timestamp, raw) in &rows {
                indexed += stmt.execute(params![oid_hex, layer_name, cid, parents_json, tree_hex, on_base, author, msg_bytes, i32::from(*has_c), cp_json, timestamp, raw])?;
            }
            Ok(indexed)
        })
    }

    /// Recursively remove a directory tree ONLY if it contains zero files or symlinks.
    pub fn remove_empty_dir_tree(dir: &Path) -> Result<()> {
        for e in fs::read_dir(dir)? {
            let p = e?.path();
            let m = fs::symlink_metadata(&p)?;
            if m.is_dir() {
                Self::remove_empty_dir_tree(&p)?;
            } else {
                bail!("directory '{}' is not empty (contains '{}')", dir.display(), p.display());
            }
        }
        fs::remove_dir(dir)?;
        Ok(())
    }
}

#[test]
fn git_history_repairs_legacy_index_and_preserves_original_oid() -> Result<()> {
    let home = std::env::temp_dir().join(format!("layr-history-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "history")?;
    let tree = |bytes| -> Result<GitOid> {
        let oid = repo.pool.put_git_object(GitObjKind::Blob, bytes)?;
        repo.pool
            .put_git_object(GitObjKind::Tree, &encode_git_tree(&[GitTreeEntry { name: "source".into(), mode: 0o100644, oid }]))
    };
    let base = tree(b"same\nold\nsame\nend\n")?;
    let tip = tree(b"same\nnew\nsame\ninserted\nend\n")?;
    let nested = repo.pool.put_git_object(
        GitObjKind::Tree,
        &encode_git_tree(&[GitTreeEntry { name: "source".into(), mode: 0o040000, oid: base }]),
    )?;
    let mut leaves = Vec::new();
    for (from, to) in [(base, nested), (nested, base)] {
        repo.diff_git_tree_entries(b"", Some(from), Some(to), &mut |path, _, entry| {
            leaves.push((String::from_utf8(path)?, entry.is_some()));
            Ok(())
        })?;
    }
    assert_eq!(
        leaves,
        [("source".into(), false), ("source/source".into(), true), ("source/source".into(), false), ("source".into(), true)]
    );

    let mut raw = format!("tree {base}\nauthor A <a@b> 1 +0000\ncommitter B <b@c> 2 +0000\n").into_bytes();
    raw.extend_from_slice(b"encoding ISO-8859-1\ngpgsig test\n signature\n\ncaf\xe9");
    let parent = repo.pool.put_git_object(GitObjKind::Commit, &raw)?;
    let child = |p| {
        repo.pool.put_git_object(
            GitObjKind::Commit,
            format!("tree {tip}\nparent {p}\nauthor C <c@d> 3 +0000\ncommitter C <c@d> 3 +0000\n\ntip\n").as_bytes(),
        )
    };
    let head = child(parent)?;
    repo.index_git_commits(&[head])?;
    assert!(repo.get_commit(&parent.to_hex())?.is_none());
    let blame = repo.blame_at(&head.to_hex(), "source", Some((2, 5)))?;
    assert_eq!(blame.truncated_reason, None);
    assert_eq!(
        blame.rows.iter().map(|r| r.oid.clone()).collect::<Vec<_>>(),
        [head.to_hex(), parent.to_hex(), head.to_hex(), parent.to_hex()]
    );
    assert!(repo.get_commit(&parent.to_hex())?.is_none());
    assert!(repo.blame_at(&parent.to_hex(), "source", None).is_err());
    // Re-import must walk past the indexed tip to repair the gap.
    assert_eq!(repo.index_git_history("main", &[head], true)?, 1);
    assert_eq!(repo.get_commit(&parent.to_hex())?.unwrap().message, "café");
    let stored: Vec<u8> =
        repo.db.query_opt("SELECT raw_git FROM commits WHERE oid = ?1", [parent.to_hex()], |r| r.get(0))?.unwrap();
    assert_eq!(stored, raw);
    assert_eq!(layr_objects::git_hash(GitObjKind::Commit, &stored), parent);

    assert_eq!(repo.index_git_history("main", &[head], true)?, 0);

    // A name outside UTF-8 in a deleted file must not block importing the current tree.
    let mut raw_tree = b"100644 weird\xff\0".to_vec();
    raw_tree.extend_from_slice(&repo.pool.put_git_object(GitObjKind::Blob, b"old")?.0);
    let historical = repo.pool.put_git_object(GitObjKind::Tree, &raw_tree)?;
    let id = repo.pool.put_git_object(
        GitObjKind::Commit,
        format!("tree {historical}\nauthor A <a@b> 1 +0000\ncommitter A <a@b> 1 +0000\n\nold\n").as_bytes(),
    )?;
    assert_eq!(repo.index_git_history("main", &[child(id)?], true)?, 2);

    let shallow = child(GitOid::ZERO)?;
    repo.index_git_history("main", &[shallow], true)?;
    let incomplete = repo.blame_at(&shallow.to_hex(), "source", Some((1, 1)))?;
    assert!(incomplete.truncated_reason.unwrap().contains("missing git object"));
    assert!(incomplete.rows[0].unresolved);
    let broken = repo.pool.put_git_object(GitObjKind::Commit, b"tree invalid\n\n")?;
    let bad_tip = child(broken)?;
    let error = repo.index_git_history("main", &[bad_tip], true).unwrap_err();
    assert!(error.to_string().contains(&broken.to_hex()));
    assert!(repo.get_commit(&bad_tip.to_hex())?.is_none());
    repo.db.write(|tx| Ok(tx.execute("UPDATE commits SET parents_json = 'broken' WHERE oid = ?1", [parent.to_hex()])?))?;
    let corrupt = repo.blame_at(&head.to_hex(), "source", Some((1, 2)))?;
    assert!(corrupt.truncated_reason.is_some() && corrupt.rows.iter().all(|row| row.unresolved));
    fs::remove_dir_all(home)?;
    Ok(())
}

pub(crate) enum NestedHazard {
    None,
    GitRepo(String),
    ProjectDb,
    Unreadable(String),
}

/// Single-pass fail-closed scan for nested Git repositories or nested Layr project DBs.
pub(crate) fn find_nested_git_or_project_db(root: &Path) -> NestedHazard {
    let mut stack = vec![(root.to_path_buf(), false)];
    while let Some((dir, skip_git)) = stack.pop() {
        if crate::repo_gc::dir_has_direct_project_db(&dir) {
            return NestedHazard::ProjectDb;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            return NestedHazard::Unreadable(dir.display().to_string());
        };
        for entry in rd {
            let Ok(e) = entry else {
                return NestedHazard::Unreadable(dir.display().to_string());
            };
            let Ok(ft) = e.file_type() else {
                return NestedHazard::Unreadable(e.path().display().to_string());
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let fname = e.file_name();
            let is_git_dir = fname.to_string_lossy().eq_ignore_ascii_case(".git");
            let p = e.path();
            // Continue descending into `.git` and `.layr-cache` to catch nested Layr DBs,
            // while suppressing nested Git repository detection inside them.
            let next_skip_git = skip_git || is_git_dir || fname == ".layr-cache";
            if !next_skip_git
                && p.join(".git").symlink_metadata().is_ok()
                && let Ok(rel) = p.strip_prefix(root)
            {
                return NestedHazard::GitRepo(rel.to_string_lossy().replace('\\', "/"));
            }
            stack.push((p, next_skip_git));
        }
    }
    NestedHazard::None
}

fn extract_layr_base_trailer(message: &str) -> Option<String> {
    message.lines().rev().find_map(|line| {
        let candidate = line.trim().strip_prefix("Layr-Base:")?.trim();
        GitOid::from_hex(candidate).ok().map(|_| candidate.to_string())
    })
}

pub fn short_oid(s: &str) -> String {
    s.chars().take(10).collect()
}

pub(crate) fn resolve_path_with_symlinks(path: &Path) -> Result<PathBuf> {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if let Ok(c) = fs::canonicalize(&out) {
                    if !c.is_dir() {
                        bail!("'{}' is not a directory", out.display());
                    }
                    out = c;
                } else if fs::symlink_metadata(&out).is_ok_and(|m| m.file_type().is_symlink()) {
                    bail!("cannot resolve '..' through dangling symlink '{}'", out.display());
                }
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

fn record_symlink_cache_scope(link_path: &Path, raw_caches: &Path, canon_caches: &Path, out: &mut HashSet<String>) -> Result<()> {
    match fs::symlink_metadata(link_path) {
        Ok(m) if m.file_type().is_symlink() => {}
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("stat {}", link_path.display())),
    }
    let raw_target = match fs::read_link(link_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("read_link {}", link_path.display())),
    };
    let resolved =
        if raw_target.is_absolute() { raw_target } else { link_path.parent().unwrap_or(Path::new(".")).join(raw_target) };
    let (lexical, canon) =
        (resolve_path_with_symlinks(&resolved).unwrap_or_else(|_| resolved.clone()), fs::canonicalize(&resolved).ok());
    let extract = |p: &Path, base: &Path| match p.strip_prefix(base).ok()?.components().next() {
        Some(std::path::Component::Normal(seg)) => Some(seg.to_string_lossy().to_string()),
        _ => None,
    };
    if let Some(s) = extract(&lexical, raw_caches)
        .or_else(|| extract(&lexical, canon_caches))
        .or_else(|| canon.as_deref().and_then(|c| extract(c, canon_caches)))
    {
        out.insert(s);
    }
    Ok(())
}

fn scan_workspace_cache_symlinks(dir: &Path, raw_caches: &Path, canon_caches: &Path, out: &mut HashSet<String>) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("scan workspace {}", dir.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("read entry in {}", dir.display()))?;
        if entry.file_name().to_string_lossy().eq_ignore_ascii_case(".git") {
            continue;
        }
        let path = entry.path();
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_symlink() => record_symlink_cache_scope(&path, raw_caches, canon_caches, out)?,
            Ok(m) if m.is_dir() => scan_workspace_cache_symlinks(&path, raw_caches, canon_caches, out)?,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn same_fs_dev(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(a).ok().map(|m| m.dev()) == fs::symlink_metadata(b).ok().map(|m| m.dev())
}
#[cfg(not(unix))]
pub(crate) fn same_fs_dev(_a: &Path, _b: &Path) -> bool {
    true
}

/// A bulk import scans blobs for conflict markers while packing them, and indexing trusts that scan.
#[test]
fn packed_git_import_flags_committed_conflict_markers() -> Result<()> {
    let home = std::env::temp_dir().join(format!("layr-packed-import-{}", uuid::Uuid::now_v7()));
    let src = home.join("src");
    fs::create_dir_all(&src)?;
    let git = |args: &[&str]| -> Result<String> {
        let out = crate::git::clean_git_cmd()
            .current_dir(&src)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()?;
        if !out.status.success() {
            bail!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    git(&["init", "-q", "-b", "main"])?;
    for i in 0..120 {
        fs::write(src.join(format!("f{i}.txt")), format!("file {i}\n"))?;
    }
    fs::write(src.join("merge.txt"), "<<<<<<< ours\na\n=======\nb\n>>>>>>> theirs\n")?;
    git(&["add", "-A"])?;
    git(&["commit", "-q", "-m", "conflicted"])?;
    let conflicted = git(&["rev-parse", "HEAD"])?;
    fs::write(src.join("merge.txt"), "a\n")?;
    git(&["commit", "-q", "-am", "resolved"])?;

    let repo = Repo::init(home.join("layr"), "imp")?;
    let tip = repo.import_from_git_dir(&src.join(".git"), "HEAD")?;
    assert_eq!(repo.pool.get_git_object(&GitOid::from_hex(&conflicted)?)?.0, GitObjKind::Commit);
    assert!(!repo.pool.git_path(&tip).exists(), "a bulk import must be packed, not loose");
    assert!(repo.get_commit(&conflicted)?.context("conflicted commit")?.has_conflicts);
    assert!(!repo.get_commit(&tip.to_hex())?.context("tip commit")?.has_conflicts);
    let _ = fs::remove_dir_all(&home);
    Ok(())
}

#[cfg(test)]
fn git_test_repo(dir: &Path, files: usize) -> Result<impl Fn(&[&str]) -> Result<String> + '_> {
    fs::create_dir_all(dir)?;
    let git = move |args: &[&str]| -> Result<String> {
        let out = crate::git::clean_git_cmd()
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()?;
        if !out.status.success() {
            bail!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    git(&["init", "-q", "-b", "main"])?;
    for i in 0..files {
        fs::write(dir.join(format!("f{i}.txt")), format!("file {i}\n"))?;
    }
    git(&["add", "-A"])?;
    git(&["commit", "-q", "-m", "files"])?;
    Ok(git)
}

/// A source repository that lost a reachable object is refused on the loose and packed paths.
#[test]
fn git_import_fails_closed_when_a_source_object_is_missing() -> Result<()> {
    let home = std::env::temp_dir().join(format!("layr-missing-import-{}", uuid::Uuid::now_v7()));
    for (name, files) in [("small", 3), ("bulk", 150)] {
        let src = home.join(name);
        let git = git_test_repo(&src, files)?;
        let blob = git(&["rev-parse", "HEAD:f1.txt"])?;
        fs::remove_file(src.join(".git/objects").join(&blob[..2]).join(&blob[2..]))?;
        let repo = Repo::init(home.join(format!("layr-{name}")), "imp")?;
        let err = format!("{:#}", repo.import_from_git_dir(&src.join(".git"), "HEAD").unwrap_err());
        assert!(err.contains(&blob), "{name}: {err}");
    }
    let _ = fs::remove_dir_all(&home);
    Ok(())
}

/// A failure while writing a new project's files leaves no project behind.
#[test]
fn failed_new_project_import_leaves_no_project() -> Result<()> {
    let home = std::env::temp_dir().join(format!("layr-failed-import-{}", uuid::Uuid::now_v7()));
    let src = home.join("src");
    let git = git_test_repo(&src, 150)?;
    // No filesystem accepts a 300-byte name, so writing the line fails partway through.
    let oid = git(&["rev-parse", "HEAD:f0.txt"])?;
    git(&["update-index", "--add", "--cacheinfo", &format!("100644,{oid},{}.txt", "n".repeat(300))])?;
    git(&["commit", "-q", "-m", "long name"])?;
    let layr_home = home.join("layr");
    {
        let guard = CloneProjectGuard::reserve(&layr_home, "imp")?;
        let repo = Repo::init_reserved(&layr_home, "imp", &guard)?;
        let err = repo.import_new_project_from_git(&src.join(".git"), "HEAD", &guard).unwrap_err();
        let from_write = err
            .chain()
            .filter_map(|e| e.downcast_ref::<std::io::Error>())
            .any(|e| e.kind() == std::io::ErrorKind::InvalidFilename);
        assert!(from_write, "the failure must come from writing files: {err:#}");
    }
    assert!(!layr_home.join("projects/imp").exists(), "a failed import must remove the project");
    assert!(Repo::open(&layr_home, "imp").is_err());
    let _ = fs::remove_dir_all(&home);
    Ok(())
}
