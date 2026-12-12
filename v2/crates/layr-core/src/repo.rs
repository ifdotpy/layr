//! Core Layr v2 Repository engine (ADR-0001..0004).
//!
//! Owns:
//! - Stacked `Layer`s (`main` = canonical Git SHA-1 DAG; `private` = encrypted DAG with downward-only `on_base`)
//! - Working-copy-as-commit (`@`), partial commit by path, commit-message leak guard
//! - First-class conflicts stored in commits (merge, rebase, cherry-pick, revert)
//! - Global `Ref`s (`heads/*`, `tags/*`, `stash/*`, `keep/*`) & purely local `Line`s (`attach`, `fork`)
//! - Full `op_log` + atomic `undo`
//! - Compact revsets + cross-project GC + native `.git` sync.

use crate::config::{GlobalConfig, LayerDecl, RepoConfig};
use crate::conflict::{contains_conflict_markers, extract_conflict_hunks, merge_3way, unified_diff};
use crate::db::ProjectDb;
use crate::git::{
    git_fetch_public, git_push_public, git_push_public_with_lease, import_git_dir_objects,
    sync_line_dot_git_with_alternates,
};
use crate::layer::{unlock_peer_layers, LayerRouter};
use crate::model::*;
use crate::revset::{eval_revset, RevsetContext};
use anyhow::{anyhow, bail, Context, Result};
use layr_objects::{
    decode_git_commit, decode_git_tree, encode_git_commit, encode_git_tree, reflink_dir,
    wrap_layer_key, EntryKind, GcReport, GitCommitData, GitObjKind, GitOid, GitTreeEntry,
    LayerKey, ObjectId, ObjectPool, Tree, TreeEntry,
};
use rayon::prelude::*;
use rusqlite::{params, OptionalExtension};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// A single materialized file entry (path relative to line root).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlatFile {
    pub mode: u32,
    pub bytes: Vec<u8>,
    pub symlink: bool,
    pub mtime: i64,
}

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
    pub before_snapshot: String,
    pub old_heads: BTreeMap<String, String>,
    pub candidate_oid: String,
    pub is_fast_forward: bool,
    pub has_conflicts: bool,
    pub conflicted_paths: Vec<String>,
    pub conflict_hunks: Vec<layr_api::ConflictHunk>,
    pub auto_resolved_paths: Vec<String>,
    pub op_summary: String,
}

fn parse_author_name_email(author: &str, fallback_name: &str, fallback_email: &str) -> (String, String) {
    let trimmed = author.trim();
    if let (Some(lt), Some(gt)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if lt < gt {
            let name = trimmed[..lt].trim();
            let email = trimmed[lt + 1..gt].trim();
            return (
                if name.is_empty() { fallback_name.to_string() } else { name.to_string() },
                if email.is_empty() { fallback_email.to_string() } else { email.to_string() },
            );
        }
    }
    if !trimmed.is_empty() {
        return (trimmed.to_string(), fallback_email.to_string());
    }
    (fallback_name.to_string(), fallback_email.to_string())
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

impl Repo {
    pub fn init(home: impl AsRef<Path>, project: &str) -> Result<Self> {
        let home = home.as_ref().to_path_buf();
        let global_cfg = GlobalConfig::load_or_init(&home)?;
        let pool = ObjectPool::open(home.join("objects"))?;
        let project_dir = home.join("projects").join(project);
        fs::create_dir_all(project_dir.join("lines"))?;
        fs::create_dir_all(project_dir.join("caches"))?;
        let db = ProjectDb::open(project_dir.join("meta.sqlite"))?;

        let now = now_unix();
        db.write(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO layers(name, visibility, key_id, wrapped_keys_json, paths_json, created_at)
                 VALUES('main', 'public', NULL, '[]', '[]', ?1)",
                params![now],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO peers(peer_id, name, pub_sign, pub_box, caps_json, added_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    global_cfg.peer.id,
                    global_cfg.peer.name,
                    global_cfg.peer.sign_public_b64,
                    global_cfg.peer.box_public_b64,
                    serde_json::to_string(&vec!["read", "write", "admin", "run"])?,
                    now,
                ],
            )?;
            Ok(())
        })?;

        let repo = Self { home, project: project.to_string(), project_dir, pool, db, global_cfg };
        if repo.get_line("main")?.is_none() {
            let line_dir = repo.project_dir.join("lines/main");
            fs::create_dir_all(&line_dir)?;
            let cid = new_change_id();
            repo.db.write(|tx| {
                tx.execute(
                    "INSERT INTO lines(name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, created_at)
                     VALUES('main', ?1, 'native', '{}', 0, 'refs/heads/main', ?2, '[]', ?3)",
                    params![line_dir.to_string_lossy().to_string(), cid, now],
                )?;
                Ok(())
            })?;
            repo.refresh_line_git("main")?;
        }
        Ok(repo)
    }

    pub fn open(home: impl AsRef<Path>, project: &str) -> Result<Self> {
        let home = home.as_ref().to_path_buf();
        let project_dir = home.join("projects").join(project);
        let db_path = project_dir.join("meta.sqlite");
        if !db_path.is_file() {
            bail!("layr project '{project}' not found at {}", project_dir.display());
        }
        let global_cfg = GlobalConfig::load_or_init(&home)?;
        let pool = ObjectPool::open(home.join("objects"))?;
        let db = ProjectDb::open(&db_path)?;
        Ok(Self { home, project: project.to_string(), project_dir, pool, db, global_cfg })
    }

    /// Locate `(home, project, line_name)` by walking up from `cwd`.
    pub fn discover(home: impl AsRef<Path>, cwd: &Path) -> Result<(Self, String)> {
        let home = home.as_ref().to_path_buf();
        let projects_dir = home.join("projects");
        let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        if projects_dir.is_dir() {
            for entry in fs::read_dir(&projects_dir)? {
                let entry = entry?;
                let pname = entry.file_name().to_string_lossy().to_string();
                let db_path = entry.path().join("meta.sqlite");
                if !db_path.is_file() {
                    continue;
                }
                let repo = Self::open(&home, &pname)?;
                for line in repo.list_lines()? {
                    let lp = fs::canonicalize(&line.path).unwrap_or_else(|_| PathBuf::from(&line.path));
                    if canon_cwd == lp || canon_cwd.starts_with(&lp) {
                        return Ok((repo, line.name));
                    }
                }
            }
        }
        bail!("not inside a Layr v2 line (cwd={})", cwd.display());
    }

    pub fn list_projects(home: impl AsRef<Path>) -> Result<Vec<String>> {
        let dir = home.as_ref().join("projects");
        let mut out = Vec::new();
        if dir.is_dir() {
            for e in fs::read_dir(dir)? {
                let e = e?;
                if e.path().join("meta.sqlite").is_file() {
                    out.push(e.file_name().to_string_lossy().to_string());
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// Directory under the project root holding shared historical Git packfiles (`<project_dir>/git-packs`).
    pub fn git_packs_dir(&self) -> PathBuf {
        self.project_dir.join("git-packs")
    }

    /// Load effective repository configuration by merging tracked `layr.toml` (from `line_path`
    /// or the `main` line) with project-local overrides in `<project_dir>/layr.toml`.
    pub fn load_effective_config(&self, line_path: Option<&Path>) -> Result<RepoConfig> {
        let mut cfg = if let Some(lp) = line_path {
            if lp.join("layr.toml").is_file() {
                RepoConfig::load(lp)?
            } else {
                RepoConfig::default()
            }
        } else if let Some(main_line) = self.get_line("main")? {
            let lp = Path::new(&main_line.path);
            if lp.join("layr.toml").is_file() {
                RepoConfig::load(lp)?
            } else {
                RepoConfig::default()
            }
        } else {
            RepoConfig::default()
        };

        if self.project_dir.join("layr.toml").is_file() {
            let local = RepoConfig::load(&self.project_dir)?;
            // Tracked `main/layr.toml` is authoritative for shared `[layers.*]` routing `paths`;
            // `<project_dir>/layr.toml` only supplies machine-local overrides (`auto_snap`,
            // `max_cache_gb`, `remote`) or backfills layers not declared in tracked config.
            for (k, v) in local.layers {
                match cfg.layers.get_mut(&k) {
                    Some(existing) => {
                        if existing.paths.is_empty() && !v.paths.is_empty() {
                            existing.paths = v.paths;
                        }
                        if v.auto_snap {
                            existing.auto_snap = true;
                        }
                        if v.max_cache_gb.is_some() {
                            existing.max_cache_gb = v.max_cache_gb;
                        }
                        if v.remote.is_some() {
                            existing.remote = v.remote;
                        }
                    }
                    None => {
                        cfg.layers.insert(k, v);
                    }
                }
            }
            for (k, v) in local.remotes {
                cfg.remotes.insert(k, v);
            }
            for (k, v) in local.checks {
                cfg.checks.insert(k, v);
            }
            for (k, v) in local.protect {
                cfg.protect.insert(k, v);
            }
            for (k, v) in local.caches {
                cfg.caches.insert(k, v);
            }
        }
        Ok(cfg)
    }

    /// Load repository-level configuration (`<project_dir>/layr.toml` merged over tracked `main/layr.toml`).
    pub fn load_repo_config(&self) -> Result<RepoConfig> {
        self.load_effective_config(None)
    }

    /// Atomically persist repository-level configuration to `<project_dir>/layr.toml`.
    pub fn save_repo_config(&self, cfg: &RepoConfig) -> Result<()> {
        fs::create_dir_all(&self.project_dir)?;
        let path = self.project_dir.join("layr.toml");
        let text = toml::to_string_pretty(cfg)?;
        let tmp = self.project_dir.join(format!(
            ".layr.toml.{}.{}.tmp",
            std::process::id(),
            rand::random::<u32>()
        ));
        fs::write(&tmp, text)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Layers (ADR-0003, ADR-0009)
    // -------------------------------------------------------------------------

    pub fn list_layers(&self) -> Result<Vec<LayerRecord>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT name, visibility, key_id, wrapped_keys_json, paths_json, remote_url, created_at
                 FROM layers ORDER BY CASE WHEN name='main' THEN 0 ELSE 1 END, name",
            )?;
            let rows = stmt.query_map([], |r| {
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
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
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
                let vis: Option<String> = conn
                    .query_row(
                        "SELECT visibility FROM layers WHERE name = ?1",
                        params![layer_name],
                        |r| r.get(0),
                    )
                    .ok();
                Ok(vis
                    .as_deref()
                    .map(|s| LayerVisibility::from_str(s).is_git_backed())
                    .unwrap_or(false))
            })
            .unwrap_or(false)
    }

    pub fn create_private_layer(&self, name: &str, patterns: Vec<String>) -> Result<LayerRecord> {
        if name == "main" || name.is_empty() {
            bail!("invalid private layer name '{name}'");
        }
        let key = LayerKey::generate();
        let my_pub = self.global_cfg.peer.box_public_bytes()?;
        let wrapped = wrap_layer_key(&key, name, &self.global_cfg.peer.id, &my_pub)?;
        let now = now_unix();
        let rec = LayerRecord {
            name: name.to_string(),
            visibility: LayerVisibility::Private,
            key_id: Some(key.key_id()),
            wrapped_keys: vec![wrapped],
            paths: patterns.clone(),
            remote_url: None,
            created_at: now,
        };
        self.db.write(|tx| {
            tx.execute(
                "INSERT INTO layers(name, visibility, key_id, wrapped_keys_json, paths_json, remote_url, created_at)
                 VALUES(?1, 'private', ?2, ?3, ?4, NULL, ?5)",
                params![
                    rec.name,
                    rec.key_id,
                    serde_json::to_string(&rec.wrapped_keys)?,
                    serde_json::to_string(&rec.paths)?,
                    now
                ],
            )?;
            Ok(())
        })?;
        // Mirror layer path rules into `main` line's layr.toml if present
        if let Some(main_line) = self.get_line("main")? {
            let line_path = PathBuf::from(&main_line.path);
            if line_path.is_dir() {
                let mut rcfg = RepoConfig::load(&line_path).unwrap_or_default();
                rcfg.layers.insert(
                    name.to_string(),
                    LayerDecl {
                        visibility: "private".to_string(),
                        paths: patterns,
                        remote: None,
                        max_cache_gb: None,
                        auto_snap: false,
                    },
                );
                let _ = rcfg.save(&line_path);
            }
        }
        Ok(rec)
    }

    /// Create an E2EE large-asset layer (`visibility = "asset"`).
    /// Encrypted with XChaCha20-Poly1305 like `private` layers, never pushed to `git://` remotes,
    /// and persisted to `main` line's `layr.toml` with optional `max_cache_gb`.
    pub fn create_asset_layer(
        &self,
        name: &str,
        patterns: Vec<String>,
        max_cache_gb: Option<u64>,
    ) -> Result<LayerRecord> {
        if name == "main" || name.is_empty() {
            bail!("invalid asset layer name '{name}'");
        }
        let key = LayerKey::generate();
        let my_pub = self.global_cfg.peer.box_public_bytes()?;
        let wrapped = wrap_layer_key(&key, name, &self.global_cfg.peer.id, &my_pub)?;
        let now = now_unix();
        let rec = LayerRecord {
            name: name.to_string(),
            visibility: LayerVisibility::Asset,
            key_id: Some(key.key_id()),
            wrapped_keys: vec![wrapped],
            paths: patterns.clone(),
            remote_url: None,
            created_at: now,
        };
        self.db.write(|tx| {
            tx.execute(
                "INSERT INTO layers(name, visibility, key_id, wrapped_keys_json, paths_json, remote_url, created_at)
                 VALUES(?1, 'asset', ?2, ?3, ?4, NULL, ?5)",
                params![
                    rec.name,
                    rec.key_id,
                    serde_json::to_string(&rec.wrapped_keys)?,
                    serde_json::to_string(&rec.paths)?,
                    now
                ],
            )?;
            Ok(())
        })?;
        // Mirror layer declaration into `main` line's layr.toml if present.
        if let Some(main_line) = self.get_line("main")? {
            let line_path = PathBuf::from(&main_line.path);
            if line_path.is_dir() {
                let mut rcfg = RepoConfig::load(&line_path).unwrap_or_default();
                rcfg.layers.insert(
                    name.to_string(),
                    LayerDecl {
                        visibility: "asset".to_string(),
                        paths: patterns,
                        remote: None,
                        max_cache_gb,
                        auto_snap: false,
                    },
                );
                let _ = rcfg.save(&line_path);
            }
        }
        Ok(rec)
    }

    /// Create a Git-backed stacked access layer (`visibility = "git"`, ADR-0009).
    /// Owns an independent canonical Git commit DAG backed by its own dedicated Git repository
    /// so access control, PRs, code review, and audit logs are delegated to Git/GitHub.
    pub fn create_git_layer(
        &self,
        name: &str,
        patterns: Vec<String>,
        remote_url: Option<String>,
    ) -> Result<LayerRecord> {
        if name == "main" || name.is_empty() {
            bail!("invalid git layer name '{name}'");
        }
        let now = now_unix();
        let rec = LayerRecord {
            name: name.to_string(),
            visibility: LayerVisibility::Git,
            key_id: None,
            wrapped_keys: Vec::new(),
            paths: patterns.clone(),
            remote_url: remote_url.clone(),
            created_at: now,
        };
        self.db.write(|tx| {
            tx.execute(
                "INSERT INTO layers(name, visibility, key_id, wrapped_keys_json, paths_json, remote_url, created_at)
                 VALUES(?1, 'git', NULL, '[]', ?2, ?3, ?4)
                 ON CONFLICT(name) DO UPDATE SET
                   visibility = 'git',
                   paths_json = excluded.paths_json,
                   remote_url = COALESCE(excluded.remote_url, layers.remote_url)",
                params![
                    rec.name,
                    serde_json::to_string(&rec.paths)?,
                    rec.remote_url,
                    now
                ],
            )?;
            Ok(())
        })?;
        // Mirror layer declaration into `main` line's layr.toml if present.
        if let Some(main_line) = self.get_line("main")? {
            let line_path = PathBuf::from(&main_line.path);
            if line_path.is_dir() {
                let mut rcfg = RepoConfig::load(&line_path).unwrap_or_default();
                rcfg.layers.insert(
                    name.to_string(),
                    LayerDecl {
                        visibility: "git".to_string(),
                        paths: patterns,
                        remote: remote_url,
                        max_cache_gb: None,
                        auto_snap: false,
                    },
                );
                let _ = rcfg.save(&line_path);
            }
        }
        Ok(rec)
    }

    /// Synchronize declarative `[layers.<name>]` entries from `layr.toml` into `meta.sqlite`.
    /// Registers any `visibility = "git"` stacked access layers so `clone`/`pull`/`status`/`commit`
    /// automatically route and sync them. Returns all registered `Git`-backed layers.
    pub fn sync_declared_layers_from_config(
        &self,
        line_path: Option<&Path>,
    ) -> Result<Vec<LayerRecord>> {
        let cfg = self.load_effective_config(line_path)?;
        let now = now_unix();
        self.db.write(|tx| {
            for (name, decl) in &cfg.layers {
                if name == "main" {
                    continue;
                }
                let vis = LayerVisibility::from_str(&decl.visibility);
                let paths_json = serde_json::to_string(&decl.paths)?;
                match vis {
                    LayerVisibility::Git => {
                        tx.execute(
                            "INSERT INTO layers(name, visibility, key_id, wrapped_keys_json, paths_json, remote_url, created_at)
                             VALUES(?1, 'git', NULL, '[]', ?2, ?3, ?4)
                             ON CONFLICT(name) DO UPDATE SET
                               visibility = 'git',
                               paths_json = CASE WHEN excluded.paths_json != '[]' THEN excluded.paths_json ELSE layers.paths_json END,
                               remote_url = COALESCE(excluded.remote_url, layers.remote_url)",
                            params![name, paths_json, decl.remote, now],
                        )?;
                    }
                    LayerVisibility::Private | LayerVisibility::Asset => {
                        // Update routing globs if the encrypted layer already exists locally.
                        if !decl.paths.is_empty() {
                            tx.execute(
                                "UPDATE layers SET paths_json = ?1 WHERE name = ?2 AND visibility = ?3",
                                params![paths_json, name, vis.as_str()],
                            )?;
                        }
                    }
                    LayerVisibility::Public => {}
                }
            }
            Ok(())
        })?;
        Ok(self
            .list_layers()?
            .into_iter()
            .filter(|l| l.visibility == LayerVisibility::Git)
            .collect())
    }

    pub fn grant_layer_to_peer(&self, layer_name: &str, peer_id: &str, peer_box_pub: &[u8; 32]) -> Result<()> {
        let layers = self.list_layers()?;
        let mut layer = layers
            .iter()
            .find(|l| l.name == layer_name)
            .cloned()
            .ok_or_else(|| anyhow!("layer '{layer_name}' not found"))?;
        if !layer.visibility.is_encrypted() {
            bail!("layer '{layer_name}' is not encrypted and does not need a key grant");
        }
        let keys = unlock_peer_layers(&layers, &self.global_cfg.peer)?;
        let key = keys
            .get(layer_name)
            .ok_or_else(|| anyhow!("local peer does not hold key for layer '{layer_name}'"))?;
        let wrapped = wrap_layer_key(key, layer_name, peer_id, peer_box_pub)?;
        layer.wrapped_keys.retain(|w| w.peer_id != peer_id);
        layer.wrapped_keys.push(wrapped);
        self.db.write(|tx| {
            tx.execute(
                "UPDATE layers SET wrapped_keys_json = ?1 WHERE name = ?2",
                params![serde_json::to_string(&layer.wrapped_keys)?, layer_name],
            )?;
            Ok(())
        })
    }

    pub fn layer_keys(&self) -> Result<BTreeMap<String, LayerKey>> {
        let layers = self.list_layers()?;
        unlock_peer_layers(&layers, &self.global_cfg.peer)
    }

    // -------------------------------------------------------------------------
    // Layer Pins (Per-layer path / prefix / glob pinning)
    // -------------------------------------------------------------------------

    pub fn pin_layer_path(&self, layer: &str, path_glob: &str) -> Result<LayerPinRecord> {
        let layer_trimmed = layer.trim();
        if layer_trimmed.is_empty() {
            bail!("layer name cannot be empty");
        }
        let norm_glob = normalize_pin_glob(path_glob);
        if norm_glob.is_empty() {
            bail!("pin path_glob cannot be empty");
        }
        globset::Glob::new(&norm_glob)
            .with_context(|| format!("invalid pin glob '{norm_glob}'"))?;
        let now = now_unix();
        self.db.write(|tx| {
            tx.execute(
                "INSERT INTO layer_pins(layer, path_glob, pinned_at) VALUES(?1, ?2, ?3)
                 ON CONFLICT(layer, path_glob) DO UPDATE SET pinned_at = excluded.pinned_at",
                params![layer_trimmed, norm_glob, now],
            )?;
            Ok(())
        })?;
        Ok(LayerPinRecord {
            layer: layer_trimmed.to_string(),
            path_glob: norm_glob,
            pinned_at: now,
        })
    }

    pub fn unpin_layer_path(&self, layer: &str, path_glob: &str) -> Result<bool> {
        let layer_trimmed = layer.trim();
        let norm_glob = normalize_pin_glob(path_glob);
        let removed = self.db.write(|tx| {
            let n = tx.execute(
                "DELETE FROM layer_pins WHERE layer = ?1 AND (path_glob = ?2 OR path_glob = ?3)",
                params![layer_trimmed, norm_glob, path_glob],
            )?;
            Ok(n)
        })?;
        Ok(removed > 0)
    }

    pub fn list_layer_pins(&self, layer: Option<&str>) -> Result<Vec<LayerPinRecord>> {
        self.db.read(|conn| {
            let mut out = Vec::new();
            if let Some(l) = layer {
                let mut stmt = conn.prepare(
                    "SELECT layer, path_glob, pinned_at FROM layer_pins WHERE layer = ?1 ORDER BY path_glob",
                )?;
                let rows = stmt.query_map(params![l], |r| {
                    Ok(LayerPinRecord {
                        layer: r.get(0)?,
                        path_glob: r.get(1)?,
                        pinned_at: r.get(2)?,
                    })
                })?;
                for r in rows {
                    out.push(r?);
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT layer, path_glob, pinned_at FROM layer_pins ORDER BY layer, path_glob",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok(LayerPinRecord {
                        layer: r.get(0)?,
                        path_glob: r.get(1)?,
                        pinned_at: r.get(2)?,
                    })
                })?;
                for r in rows {
                    out.push(r?);
                }
            }
            Ok(out)
        })
    }

    pub fn is_path_pinned(&self, layer: &str, rel_path: &str) -> Result<bool> {
        let norm_path = normalize_pin_glob(rel_path);
        if norm_path.is_empty() {
            return Ok(false);
        }
        let pins = self.list_layer_pins(Some(layer))?;
        for pin in &pins {
            let pat = normalize_pin_glob(&pin.path_glob);
            if pat.is_empty() {
                continue;
            }
            if norm_path == pat {
                return Ok(true);
            }
            if let Some(rest) = norm_path.strip_prefix(&pat) {
                if rest.starts_with('/') {
                    return Ok(true);
                }
            }
            if let Ok(glob) = globset::Glob::new(&pat) {
                if glob.compile_matcher().is_match(&norm_path) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    // -------------------------------------------------------------------------
    // Trees & Commits (Canonical Git on `main`, Encrypted DAG on `private`)
    // -------------------------------------------------------------------------

    /// Encode a flat map of relative file paths into a canonical Git tree hierarchy in `ObjectPool::git`.
    pub fn write_git_tree_from_flat(&self, files: &BTreeMap<String, FlatFile>) -> Result<GitOid> {
        #[derive(Default)]
        struct DirNode {
            files: BTreeMap<String, GitTreeEntry>,
            dirs: BTreeMap<String, DirNode>,
        }
        fn insert(node: &mut DirNode, parts: &[&str], entry: GitTreeEntry) {
            if parts.len() == 1 {
                node.files.insert(parts[0].to_string(), entry);
            } else {
                let child = node.dirs.entry(parts[0].to_string()).or_default();
                insert(child, &parts[1..], entry);
            }
        }
        fn flush(pool: &ObjectPool, node: &DirNode) -> Result<GitOid> {
            let mut entries: Vec<GitTreeEntry> = node.files.values().cloned().collect();
            for (name, sub) in &node.dirs {
                let sub_oid = flush(pool, sub)?;
                entries.push(GitTreeEntry { mode: 0o040000, name: name.clone(), oid: sub_oid });
            }
            let raw = encode_git_tree(&entries);
            pool.put_git_object(GitObjKind::Tree, &raw)
        }

        let mut root = DirNode::default();
        for (path, f) in files {
            let blob_oid = self.pool.put_git_object(GitObjKind::Blob, &f.bytes)?;
            let mode = if f.symlink {
                0o120000
            } else if f.mode & 0o111 != 0 {
                0o100755
            } else {
                0o100644
            };
            let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
            if parts.is_empty() {
                continue;
            }
            insert(&mut root, &parts, GitTreeEntry { mode, name: parts.last().unwrap().to_string(), oid: blob_oid });
        }
        flush(&self.pool, &root)
    }

    /// Read a canonical Git tree recursively into a flat file map.
    pub fn read_git_tree_flat(&self, tree_oid: &GitOid) -> Result<BTreeMap<String, FlatFile>> {
        fn walk(
            pool: &ObjectPool,
            oid: &GitOid,
            prefix: &str,
            out: &mut BTreeMap<String, FlatFile>,
        ) -> Result<()> {
            let (kind, raw) = pool.get_git_object(oid)?;
            if kind != GitObjKind::Tree {
                bail!("expected git tree at {oid}, got {kind:?}");
            }
            for e in decode_git_tree(&raw)? {
                let path = if prefix.is_empty() { e.name.clone() } else { format!("{prefix}/{}", e.name) };
                if e.is_dir() {
                    walk(pool, &e.oid, &path, out)?;
                } else {
                    let (_bk, bytes) = pool.get_git_object(&e.oid)?;
                    out.insert(
                        path,
                        FlatFile {
                            mode: e.mode & 0o777,
                            bytes,
                            symlink: e.mode == 0o120000,
                            mtime: 0,
                        },
                    );
                }
            }
            Ok(())
        }
        let mut out = BTreeMap::new();
        walk(&self.pool, tree_oid, "", &mut out)?;
        Ok(out)
    }

    /// List the file paths of a Git tree without reading any blob.
    pub fn read_git_tree_paths(&self, tree_oid: &GitOid) -> Result<BTreeSet<String>> {
        fn walk(pool: &ObjectPool, oid: &GitOid, prefix: &str, out: &mut BTreeSet<String>) -> Result<()> {
            let (kind, raw) = pool.get_git_object(oid)?;
            if kind != GitObjKind::Tree {
                bail!("expected git tree at {oid}, got {kind:?}");
            }
            for e in decode_git_tree(&raw)? {
                let path = if prefix.is_empty() { e.name.clone() } else { format!("{prefix}/{}", e.name) };
                if e.is_dir() {
                    walk(pool, &e.oid, &path, out)?;
                } else {
                    out.insert(path);
                }
            }
            Ok(())
        }
        let mut out = BTreeSet::new();
        walk(&self.pool, tree_oid, "", &mut out)?;
        Ok(out)
    }

    /// Paths committed at the line's head of a Git-backed layer, plus every parent directory.
    ///
    /// Git never ignores a tracked file, so the workspace scan must keep these paths even when a
    /// `.gitignore` pattern matches them. Otherwise status reports them as deleted and a commit
    /// drops them from history.
    fn tracked_git_paths(&self, line: &LineRecord, layer: &str) -> Result<(HashSet<String>, HashSet<String>)> {
        let mut files = HashSet::new();
        let mut dirs = HashSet::new();
        let Some(oid) = line.layer_heads.get(layer) else {
            return Ok((files, dirs));
        };
        let Some(commit) = self.get_commit(oid)? else {
            return Ok((files, dirs));
        };
        if !(self.layer_uses_git_objects(&commit.layer) || commit.tree_id.len() == 40) {
            return Ok((files, dirs));
        }
        for path in self.read_git_tree_paths(&GitOid::from_hex(&commit.tree_id)?)? {
            let mut cur = path.as_str();
            while let Some((parent, _)) = cur.rsplit_once('/') {
                if !dirs.insert(parent.to_string()) {
                    break;
                }
                cur = parent;
            }
            files.insert(path);
        }
        Ok((files, dirs))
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
                    git_oid: None,
                    object_id: Some(blob_id),
                    symlink_target: f.symlink.then(|| String::from_utf8_lossy(&f.bytes).to_string()),
                },
            );
        }
        let encoded = tree.encode()?;
        self.pool.put_private_object(key, layer_name, "tree", &encoded)
    }

    pub fn read_private_tree_flat(
        &self,
        layer_name: &str,
        key: &LayerKey,
        tree_id: &ObjectId,
    ) -> Result<BTreeMap<String, FlatFile>> {
        let plain = self.pool.get_private_object(key, layer_name, "tree", tree_id)?;
        let tree = Tree::decode(&plain)?;
        let mut out = BTreeMap::new();
        for (path, e) in tree.entries {
            let oid = e.object_id.ok_or_else(|| anyhow!("missing blob id in private tree for {path}"))?;
            let bytes = self.pool.get_private_object(key, layer_name, "blob", &oid)?;
            out.insert(
                path,
                FlatFile {
                    mode: e.mode,
                    bytes,
                    symlink: e.kind == EntryKind::Symlink,
                    mtime: e.mtime,
                },
            );
        }
        Ok(out)
    }

    pub fn read_commit_files(&self, commit: &CommitRecord) -> Result<BTreeMap<String, FlatFile>> {
        if self.layer_uses_git_objects(&commit.layer) || commit.tree_id.len() == 40 {
            let oid = GitOid::from_hex(&commit.tree_id)?;
            self.read_git_tree_flat(&oid)
        } else {
            let keys = self.layer_keys()?;
            let key = keys
                .get(&commit.layer)
                .ok_or_else(|| anyhow!("missing key for private layer '{}'", commit.layer))?;
            let tid = ObjectId::from_hex(&commit.tree_id)?;
            self.read_private_tree_flat(&commit.layer, key, &tid)
        }
    }

    pub fn get_commit(&self, oid: &str) -> Result<Option<CommitRecord>> {
        let keys = self.layer_keys().unwrap_or_default();
        let git_layers: HashSet<String> = self
            .list_layers()
            .unwrap_or_default()
            .into_iter()
            .filter(|l| l.visibility.is_git_backed())
            .map(|l| l.name)
            .collect();
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, timestamp
                 FROM commits WHERE oid = ?1",
            )?;
            let mut rows = stmt.query(params![oid])?;
            if let Some(r) = rows.next()? {
                let layer: String = r.get(1)?;
                let msg_blob: Vec<u8> = r.get(7)?;
                let is_git_layer = layer == "main" || git_layers.contains(&layer) || oid.len() == 40;
                let message = if is_git_layer {
                    String::from_utf8_lossy(&msg_blob).to_string()
                } else if let Some(key) = keys.get(&layer) {
                    key.decrypt(&layer, "msg", &msg_blob)
                        .map(|b| String::from_utf8_lossy(&b).to_string())
                        .unwrap_or_else(|_| "<encrypted>".to_string())
                } else {
                    "<encrypted>".to_string()
                };
                let on_base_s: Option<String> = r.get(5)?;
                let on_base = on_base_s.as_deref().map(GitOid::from_hex).transpose()?;
                let parents_s: String = r.get(3)?;
                let has_conflicts: i64 = r.get(8)?;
                Ok(Some(CommitRecord {
                    oid: r.get(0)?,
                    layer,
                    change_id: r.get(2)?,
                    parents: serde_json::from_str(&parents_s).unwrap_or_default(),
                    tree_id: r.get(4)?,
                    on_base,
                    author: r.get(6)?,
                    message,
                    has_conflicts: has_conflicts != 0,
                    timestamp: r.get(9)?,
                }))
            } else {
                Ok(None)
            }
        })
    }

    /// Create a canonical Git commit on `Layer("main")`.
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
        self.create_git_layer_commit(
            "main",
            files,
            parents,
            None,
            message,
            author_name,
            author_email,
            change_id,
            timestamp,
        )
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
        let ts = timestamp.unwrap_or_else(now_unix);
        let cid = change_id.unwrap_or_else(new_change_id);
        let has_conflicts = files.values().any(|f| !f.symlink && contains_conflict_markers(&f.bytes));
        let effective_on_base = if layer_name == "main" { None } else { on_base };
        let git_message = match effective_on_base {
            Some(base_oid) if !message.contains("Layr-Base:") => {
                format!("{}\n\nLayr-Base: {}", message.trim_end(), base_oid.to_hex())
            }
            _ => message.to_string(),
        };
        let git_commit = GitCommitData {
            tree: tree_oid,
            parents: parents.clone(),
            author_name: author_name.to_string(),
            author_email: author_email.to_string(),
            timestamp: ts,
            tz_offset: "+0000".to_string(),
            message: git_message.clone(),
            change_id: Some(cid.clone()),
        };
        let raw_git = encode_git_commit(&git_commit);
        let oid = self.pool.put_git_object(GitObjKind::Commit, &raw_git)?;
        let parent_strs: Vec<String> = parents.iter().map(|p| p.to_hex()).collect();
        let rec = CommitRecord {
            oid: oid.to_hex(),
            layer: layer_name.to_string(),
            change_id: cid,
            parents: parent_strs.clone(),
            tree_id: tree_oid.to_hex(),
            on_base: effective_on_base,
            author: format!("{author_name} <{author_email}>"),
            message: git_message,
            has_conflicts,
            timestamp: ts,
        };
        self.db.write(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO commits(oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, timestamp, raw_git)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    rec.oid,
                    layer_name,
                    rec.change_id,
                    serde_json::to_string(&parent_strs)?,
                    rec.tree_id,
                    effective_on_base.map(|g| g.to_hex()),
                    rec.author,
                    rec.message.as_bytes(),
                    if rec.has_conflicts { 1 } else { 0 },
                    rec.timestamp,
                    raw_git
                ],
            )?;
            Ok(())
        })?;
        Ok(rec)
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
        let key = keys
            .get(layer_name)
            .ok_or_else(|| anyhow!("local peer does not hold key for private layer '{layer_name}'"))?;
        let tree_id = self.write_private_tree_from_flat(layer_name, key, files)?;
        let ts = now_unix();
        let cid = change_id.unwrap_or_else(new_change_id);
        let has_conflicts = files.values().any(|f| !f.symlink && contains_conflict_markers(&f.bytes));
        let payload = PrivateCommitPayload {
            change_id: cid.clone(),
            parents: parents.clone(),
            tree_id,
            on_base,
            author: author.to_string(),
            message: message.to_string(),
            has_conflicts,
            timestamp: ts,
        };
        let encoded = serde_json::to_vec(&payload)?;
        let oid = self.pool.put_private_object(key, layer_name, "commit", &encoded)?;
        let enc_msg = key.encrypt(layer_name, "msg", message.as_bytes())?;
        let parent_strs: Vec<String> = parents.iter().map(|p| p.to_hex()).collect();
        let rec = CommitRecord {
            oid: oid.to_hex(),
            layer: layer_name.to_string(),
            change_id: cid,
            parents: parent_strs.clone(),
            tree_id: tree_id.to_hex(),
            on_base,
            author: author.to_string(),
            message: message.to_string(),
            has_conflicts,
            timestamp: ts,
        };
        self.db.write(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO commits(oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, timestamp, raw_git)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL)",
                params![
                    rec.oid,
                    layer_name,
                    rec.change_id,
                    serde_json::to_string(&parent_strs)?,
                    rec.tree_id,
                    on_base.map(|g| g.to_hex()),
                    rec.author,
                    enc_msg,
                    if rec.has_conflicts { 1 } else { 0 },
                    rec.timestamp
                ],
            )?;
            Ok(())
        })?;
        Ok(rec)
    }

    // -------------------------------------------------------------------------
    // Refs (Unified: heads/*, tags/*, stash/*, keep/*)
    // -------------------------------------------------------------------------

    pub fn set_ref(&self, layer: &str, name: &str, target_oid: &str, immutable: bool) -> Result<()> {
        let before = self.snapshot_state_json()?;
        let now = now_unix();
        self.db.write(|tx| {
            let existing: Option<i64> = tx
                .query_row(
                    "SELECT immutable FROM refs WHERE layer = ?1 AND name = ?2",
                    params![layer, name],
                    |r| r.get(0),
                )
                .ok();
            if existing == Some(1) {
                bail!("ref '{name}' in layer '{layer}' is immutable");
            }
            tx.execute(
                "INSERT INTO refs(layer, name, target_oid, immutable, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(layer, name) DO UPDATE SET target_oid=excluded.target_oid, updated_at=excluded.updated_at",
                params![layer, name, target_oid, if immutable { 1 } else { 0 }, now],
            )?;
            Ok(())
        })?;
        let after = self.snapshot_state_json()?;
        self.record_op("ref_set", &format!("set {layer}:{name} -> {}", short_oid(target_oid)), &before, &after)?;
        Ok(())
    }

    pub fn get_ref(&self, layer: &str, name: &str) -> Result<Option<RefRecord>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT layer, name, target_oid, immutable, updated_at FROM refs WHERE layer = ?1 AND name = ?2",
            )?;
            let mut rows = stmt.query(params![layer, name])?;
            if let Some(r) = rows.next()? {
                let imm: i64 = r.get(3)?;
                Ok(Some(RefRecord {
                    layer: r.get(0)?,
                    name: r.get(1)?,
                    target_oid: r.get(2)?,
                    immutable: imm != 0,
                    updated_at: r.get(4)?,
                }))
            } else {
                Ok(None)
            }
        })
    }

    pub fn list_refs(&self, layer: Option<&str>, prefix: Option<&str>) -> Result<Vec<RefRecord>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT layer, name, target_oid, immutable, updated_at FROM refs ORDER BY layer, name",
            )?;
            let rows = stmt.query_map([], |r| {
                let imm: i64 = r.get(3)?;
                Ok(RefRecord {
                    layer: r.get(0)?,
                    name: r.get(1)?,
                    target_oid: r.get(2)?,
                    immutable: imm != 0,
                    updated_at: r.get(4)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                let rec = r?;
                if let Some(l) = layer {
                    if rec.layer != l {
                        continue;
                    }
                }
                if let Some(p) = prefix {
                    if !rec.name.starts_with(p) {
                        continue;
                    }
                }
                out.push(rec);
            }
            Ok(out)
        })
    }

    pub fn delete_ref(&self, layer: &str, name: &str) -> Result<()> {
        let before = self.snapshot_state_json()?;
        self.db.write(|tx| {
            tx.execute("DELETE FROM refs WHERE layer = ?1 AND name = ?2", params![layer, name])?;
            Ok(())
        })?;
        let after = self.snapshot_state_json()?;
        self.record_op("ref_delete", &format!("delete {layer}:{name}"), &before, &after)?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Protections (ADR-0008: checks without approval bureaucracy by default)
    // -------------------------------------------------------------------------

    pub fn protect_ref(&self, ref_name: &str, checks: Vec<String>, require_approval: bool) -> Result<()> {
        self.db.write(|tx| {
            tx.execute(
                "INSERT INTO protections(ref_name, checks_json, require_approval) VALUES(?1, ?2, ?3)
                 ON CONFLICT(ref_name) DO UPDATE SET checks_json=excluded.checks_json, require_approval=excluded.require_approval",
                params![ref_name, serde_json::to_string(&checks)?, if require_approval { 1 } else { 0 }],
            )?;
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
        self.db.read(|conn| {
            let mut stmt = conn.prepare("SELECT ref_name, checks_json, require_approval FROM protections WHERE ref_name = ?1")?;
            let mut rows = stmt.query(params![ref_name])?;
            if let Some(r) = rows.next()? {
                let cs: String = r.get(1)?;
                let ra: i64 = r.get(2)?;
                Ok(Some(ProtectionRecord {
                    ref_name: r.get(0)?,
                    checks: serde_json::from_str(&cs).unwrap_or_default(),
                    require_approval: ra != 0,
                }))
            } else {
                Ok(None)
            }
        })
    }

    /// Enforce protected ref invariants: refuse commits with unresolved conflicts, missing
    /// required checks, or missing required approvals (ADR-0004, ADR-0008).
    pub fn ensure_ref_admits_commit(&self, ref_name: &str, commit_oid: &str) -> Result<()> {
        let Some(commit) = self.get_commit(commit_oid)? else {
            bail!("commit '{commit_oid}' not found");
        };
        let Some(prot) = self.get_protection(ref_name)? else {
            return Ok(());
        };
        if commit.has_conflicts {
            bail!(
                "ref '{ref_name}' is protected and refuses commit {} with unresolved conflicts",
                short_oid(commit_oid)
            );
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

    /// Return the list of required check names from `protections` that do NOT have a latest
    /// authoritative passing `check` attachment on `commit_oid`.
    ///
    /// - Rejects partial glob-only skips (`reused_from_commit` without `exact_tree_reuse: true`).
    /// - On same-second ties between a pass and a fail, fails closed (fail wins deterministically).
    pub fn missing_required_checks(&self, ref_name: &str, commit_oid: &str) -> Result<Vec<String>> {
        let Some(prot) = self.get_protection(ref_name)? else {
            return Ok(Vec::new());
        };
        if prot.checks.is_empty() {
            return Ok(Vec::new());
        }
        let passed: HashSet<String> = self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT payload_json, created_at FROM attachments
                 WHERE target_kind = 'commit' AND target_id = ?1 AND kind = 'check'",
            )?;
            let rows = stmt.query_map(params![commit_oid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            // Per check name: (max_created_at, any_fail_at_max, any_pass_at_max)
            let mut state: std::collections::HashMap<String, (i64, bool, bool)> =
                std::collections::HashMap::new();
            for row in rows {
                let (raw, ts) = row?;
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
                    continue;
                };
                let is_reused = v.get("reused_from_commit").is_some();
                let exact_tree = v
                    .get("exact_tree_reuse")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false);
                if is_reused && !exact_tree {
                    continue;
                }
                let Some(name) = v
                    .get("check")
                    .or_else(|| v.get("name"))
                    .and_then(|s| s.as_str())
                else {
                    continue;
                };
                let is_pass = v.get("exit_code").and_then(|x| x.as_i64()) == Some(0)
                    || (v.get("exit_code").is_none()
                        && v.get("status").and_then(|s| s.as_str()) == Some("pass"));
                let entry = state.entry(name.to_string()).or_insert((i64::MIN, false, false));
                if ts > entry.0 {
                    *entry = (ts, !is_pass, is_pass);
                } else if ts == entry.0 {
                    entry.1 |= !is_pass;
                    entry.2 |= is_pass;
                }
            }
            let set = state
                .into_iter()
                .filter(|(_, (_, any_fail, any_pass))| *any_pass && !*any_fail)
                .map(|(k, _)| k)
                .collect();
            Ok(set)
        })?;
        Ok(prot
            .checks
            .into_iter()
            .filter(|chk| !passed.contains(chk))
            .collect())
    }

    fn has_commit_approval(&self, commit_oid: &str) -> Result<bool> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT a.payload_json FROM attachments a
                 LEFT JOIN changes c ON (a.target_kind = 'change' AND (a.target_id = c.id OR a.target_id = c.change_id))
                 WHERE a.kind = 'review'
                   AND ((a.target_kind = 'commit' AND a.target_id = ?1)
                        OR (a.target_kind = 'change' AND c.head_oid = ?1))",
            )?;
            let rows = stmt.query_map(params![commit_oid], |r| r.get::<_, String>(0))?;
            for row in rows {
                let raw = row?;
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if v.get("action").and_then(|s| s.as_str()) == Some("approve") {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        })
    }

    // -------------------------------------------------------------------------
    // Local Lines (`line new/list/delete/attach/fork`) (ADR-0004)
    // -------------------------------------------------------------------------

    pub fn get_line(&self, name: &str) -> Result<Option<LineRecord>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, unlanded_paths_json, created_at
                 FROM lines WHERE name = ?1",
            )?;
            let mut rows = stmt.query(params![name])?;
            if let Some(r) = rows.next()? {
                let heads_s: String = r.get(3)?;
                let dirty_s: String = r.get(7)?;
                let unlanded_s: String = r.get(8)?;
                let epoch: i64 = r.get(4)?;
                Ok(Some(LineRecord {
                    name: r.get(0)?,
                    path: r.get(1)?,
                    mount_kind: r.get(2)?,
                    layer_heads: serde_json::from_str(&heads_s).unwrap_or_default(),
                    active_epoch: epoch.max(0) as u64,
                    attached_ref: r.get(5)?,
                    change_id: r.get(6)?,
                    dirty_paths: serde_json::from_str(&dirty_s).unwrap_or_default(),
                    unlanded_paths: serde_json::from_str(&unlanded_s).unwrap_or_default(),
                    created_at: r.get(9)?,
                }))
            } else {
                Ok(None)
            }
        })
    }

    pub fn list_lines(&self) -> Result<Vec<LineRecord>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, unlanded_paths_json, created_at
                 FROM lines ORDER BY CASE WHEN name='main' THEN 0 ELSE 1 END, name",
            )?;
            let rows = stmt.query_map([], |r| {
                let heads_s: String = r.get(3)?;
                let dirty_s: String = r.get(7)?;
                let unlanded_s: String = r.get(8)?;
                let epoch: i64 = r.get(4)?;
                Ok(LineRecord {
                    name: r.get(0)?,
                    path: r.get(1)?,
                    mount_kind: r.get(2)?,
                    layer_heads: serde_json::from_str(&heads_s).unwrap_or_default(),
                    active_epoch: epoch.max(0) as u64,
                    attached_ref: r.get(5)?,
                    change_id: r.get(6)?,
                    dirty_paths: serde_json::from_str(&dirty_s).unwrap_or_default(),
                    unlanded_paths: serde_json::from_str(&unlanded_s).unwrap_or_default(),
                    created_at: r.get(9)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    pub fn line_new(&self, name: &str, rev: Option<&str>, attach_path: Option<&Path>) -> Result<LineRecord> {
        self.line_new_with_options(name, rev, attach_path, true)
    }

    pub fn line_new_with_options(
        &self,
        name: &str,
        rev: Option<&str>,
        attach_path: Option<&Path>,
        include_private: bool,
    ) -> Result<LineRecord> {
        if self.get_line(name)?.is_some() {
            bail!("line '{name}' already exists");
        }
        let before = self.snapshot_state_json()?;
        let mut layer_heads = BTreeMap::new();
        // Resolve base `main` commit BEFORE creating any directory; unknown `--from` MUST fail!
        let main_oid = match rev {
            Some(r) => Some(
                self.resolve_single_rev(None, "main", r)?
                    .ok_or_else(|| anyhow!("cannot resolve revision '{r}'"))?,
            ),
            None => self.get_ref("main", "refs/heads/main")?.map(|r| r.target_oid),
        };
        let line_path = match attach_path {
            Some(p) => p.to_path_buf(),
            None => self.project_dir.join("lines").join(name),
        };
        fs::create_dir_all(&line_path)?;
        if let Some(oid) = main_oid {
            layer_heads.insert("main".to_string(), oid);
        }
        // Attach latest authorized upper layers (unlocked `private` layers + synced `git` layers)
        let keys = self.layer_keys()?;
        for layer in self.list_layers()? {
            if layer.name == "main" {
                continue;
            }
            if layer.visibility.is_encrypted() && (!include_private || !keys.contains_key(&layer.name)) {
                continue;
            }
            if let Some(r) =
                self.get_ref(&layer.name, &format!("refs/layers/{}/heads/main", layer.name))?
            {
                layer_heads.insert(layer.name, r.target_oid);
            }
        }

        let now = now_unix();
        let unlanded_paths = if name == "main" {
            Vec::new()
        } else {
            layer_heads
                .get("main")
                .map(|h| self.unlanded_paths_against_ref("refs/heads/main", h))
                .unwrap_or_default()
        };
        let rec = LineRecord {
            name: name.to_string(),
            path: line_path.to_string_lossy().to_string(),
            mount_kind: "native".to_string(),
            layer_heads: layer_heads.clone(),
            active_epoch: 0,
            attached_ref: Some(format!("refs/heads/{name}")),
            change_id: new_change_id(),
            dirty_paths: Vec::new(),
            unlanded_paths,
            created_at: now,
        };
        self.db.write(|tx| {
            tx.execute(
                "INSERT INTO lines(name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, unlanded_paths_json, created_at)
                 VALUES(?1, ?2, ?3, ?4, 0, ?5, ?6, '[]', ?7, ?8)",
                params![
                    rec.name,
                    rec.path,
                    rec.mount_kind,
                    serde_json::to_string(&rec.layer_heads)?,
                    rec.attached_ref,
                    rec.change_id,
                    serde_json::to_string(&rec.unlanded_paths)?,
                    now
                ],
            )?;
            if let Some(oid) = layer_heads.get("main") {
                tx.execute(
                    "INSERT OR REPLACE INTO refs(layer, name, target_oid, immutable, updated_at)
                     VALUES('main', ?1, ?2, 0, ?3)",
                    params![format!("refs/heads/{name}"), oid, now],
                )?;
            }
            Ok(())
        })?;

        self.materialize_line_layers(&rec)?;
        self.refresh_line_git(name)?;
        let after = self.snapshot_state_json()?;
        self.record_op("line_new", &format!("create line {name}"), &before, &after)?;
        Ok(rec)
    }

    /// Instant copy-on-write `line fork <src> <dst>`: clones a live working line INCLUDING
    /// uncommitted dirty edits, layer heads, and native cache links (ADR-0004).
    pub fn line_fork(&self, src_name: &str, dst_name: &str) -> Result<LineRecord> {
        if self.get_line(dst_name)?.is_some() {
            bail!("line '{dst_name}' already exists");
        }
        let src = self
            .get_line(src_name)?
            .ok_or_else(|| anyhow!("source line '{src_name}' not found"))?;
        let before = self.snapshot_state_json()?;
        let dst_path = self.project_dir.join("lines").join(dst_name);
        reflink_dir(Path::new(&src.path), &dst_path)?;

        let now = now_unix();
        let rec = LineRecord {
            name: dst_name.to_string(),
            path: dst_path.to_string_lossy().to_string(),
            mount_kind: src.mount_kind.clone(),
            layer_heads: src.layer_heads.clone(),
            active_epoch: src.active_epoch,
            attached_ref: Some(format!("refs/heads/{dst_name}")),
            change_id: new_change_id(),
            dirty_paths: src.dirty_paths.clone(),
            unlanded_paths: src.unlanded_paths.clone(),
            created_at: now,
        };
        self.db.write(|tx| {
            tx.execute(
                "INSERT INTO lines(name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, unlanded_paths_json, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    rec.name,
                    rec.path,
                    rec.mount_kind,
                    serde_json::to_string(&rec.layer_heads)?,
                    rec.active_epoch as i64,
                    rec.attached_ref,
                    rec.change_id,
                    serde_json::to_string(&rec.dirty_paths)?,
                    serde_json::to_string(&rec.unlanded_paths)?,
                    now
                ],
            )?;
            if let Some(oid) = rec.layer_heads.get("main") {
                tx.execute(
                    "INSERT OR REPLACE INTO refs(layer, name, target_oid, immutable, updated_at)
                     VALUES('main', ?1, ?2, 0, ?3)",
                    params![format!("refs/heads/{dst_name}"), oid, now],
                )?;
            }
            Ok(())
        })?;
        self.refresh_line_git(dst_name)?;
        let after = self.snapshot_state_json()?;
        self.record_op("line_fork", &format!("fork {src_name} -> {dst_name}"), &before, &after)?;
        Ok(rec)
    }

    pub fn line_delete(&self, name: &str, force: bool) -> Result<()> {
        if name == "main" {
            bail!("cannot delete primary line 'main'");
        }
        let line = self.get_line(name)?.ok_or_else(|| anyhow!("line '{name}' not found"))?;
        if !force {
            let st = self.status(name)?;
            let has_dirty = st.changes_by_layer.values().any(|v| !v.is_empty());
            if has_dirty {
                bail!("line '{name}' has uncommitted changes; commit or pass --force");
            }
        }
        let before = self.snapshot_state_json()?;
        self.db.write(|tx| {
            tx.execute("DELETE FROM lines WHERE name = ?1", params![name])?;
            Ok(())
        })?;
        let p = Path::new(&line.path);
        if p.exists() && p.starts_with(self.project_dir.join("lines")) {
            let _ = fs::remove_dir_all(p);
        }
        // Remove the closed line's materialized native caches (`<project_dir>/caches/<name>`)
        // only when `caches/` is strictly contained within `project_dir` (never following a
        // symlinked caches root) and no surviving line (e.g. a fork whose symlinks still point
        // into this line's cache directory) references it.
        let mut name_components = Path::new(name).components();
        if name != "_unpacked"
            && !name.starts_with('.')
            && matches!(name_components.next(), Some(std::path::Component::Normal(_)))
            && name_components.next().is_none()
        {
            if let Some(canon_caches) = self.validated_caches_root() {
                if let Ok(referenced) = self.referenced_cache_scopes() {
                    if !referenced.contains(name) {
                        let cache_dir = canon_caches.join(name);
                        if let Ok(meta) = fs::symlink_metadata(&cache_dir) {
                            if !meta.file_type().is_symlink() && meta.is_dir() {
                                if let Ok(canon_target) = fs::canonicalize(&cache_dir) {
                                    if canon_target.parent() == Some(canon_caches.as_path()) {
                                        let _ = fs::remove_dir_all(&canon_target);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let after = self.snapshot_state_json()?;
        self.record_op("line_delete", &format!("delete line {name}"), &before, &after)?;
        Ok(())
    }

    /// Return the canonicalized `<project_dir>/caches` directory only if both `project_dir` and
    /// `caches` exist as real non-symlink directories and `caches` is a direct child of
    /// `project_dir`. Returns `None` if `caches` is absent, is a symlink, or escapes `project_dir`.
    pub fn validated_caches_root(&self) -> Option<PathBuf> {
        let proj_meta = fs::symlink_metadata(&self.project_dir).ok()?;
        if proj_meta.file_type().is_symlink() || !proj_meta.is_dir() {
            return None;
        }
        let caches_root = self.project_dir.join("caches");
        let caches_meta = fs::symlink_metadata(&caches_root).ok()?;
        if caches_meta.file_type().is_symlink() || !caches_meta.is_dir() {
            return None;
        }
        let canon_proj = fs::canonicalize(&self.project_dir).ok()?;
        let canon_caches = fs::canonicalize(&caches_root).ok()?;
        if canon_caches.parent() != Some(canon_proj.as_path()) {
            return None;
        }
        Some(canon_caches)
    }

    /// Collect all `<project_dir>/caches/<scope>` directory names that are currently in use by any
    /// surviving line (either by matching an active line name / `lines/<name>` directory, or by
    /// being targeted by a symlink inside any surviving line workspace, e.g. from `line_fork`).
    pub fn referenced_cache_scopes(&self) -> Result<HashSet<String>> {
        let mut referenced = HashSet::new();
        let mut workspaces: Vec<PathBuf> = Vec::new();
        let mut seen_ws: HashSet<PathBuf> = HashSet::new();

        for line in self.list_lines()? {
            referenced.insert(line.name);
            let p = PathBuf::from(&line.path);
            match fs::symlink_metadata(&p) {
                Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {
                    if seen_ws.insert(p.clone()) {
                        workspaces.push(p);
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("stat line workspace {}", p.display()));
                }
            }
        }

        let lines_root = self.project_dir.join("lines");
        match fs::symlink_metadata(&lines_root) {
            Ok(lmeta) if lmeta.file_type().is_symlink() => {
                bail!(
                    "lines root {} is a symlink; refusing cache reference discovery",
                    lines_root.display()
                );
            }
            Ok(lmeta) if lmeta.is_dir() => {
                let entries = fs::read_dir(&lines_root)
                    .with_context(|| format!("read lines root {}", lines_root.display()))?;
                for e in entries {
                    let e = e.with_context(|| {
                        format!("read entry in lines root {}", lines_root.display())
                    })?;
                    let p = e.path();
                    match fs::symlink_metadata(&p) {
                        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {
                            referenced.insert(e.file_name().to_string_lossy().to_string());
                            if seen_ws.insert(p.clone()) {
                                workspaces.push(p);
                            }
                        }
                        Ok(_) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => {
                            return Err(err)
                                .with_context(|| format!("stat line dir {}", p.display()));
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("stat lines root {}", lines_root.display()));
            }
        }

        let Some(canon_caches) = self.validated_caches_root() else {
            return Ok(referenced);
        };
        let raw_caches = self.project_dir.join("caches");
        let project_cfg = RepoConfig::load(&self.project_dir).unwrap_or_default();

        for ws in workspaces {
            let ws_cfg = RepoConfig::load(&ws).unwrap_or_default();
            for decl in ws_cfg.caches.values().chain(project_cfg.caches.values()) {
                let candidate = ws.join(&decl.path);
                record_symlink_cache_scope(&candidate, &raw_caches, &canon_caches, &mut referenced)?;
            }
            scan_workspace_cache_symlinks(&ws, &raw_caches, &canon_caches, &mut referenced)?;
        }

        Ok(referenced)
    }

    /// Collect the stacked tracked file map (`main` first, then upper layers) for `layer_heads`.
    fn collect_heads_files(
        &self,
        layer_heads: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, FlatFile>> {
        let mut combined = BTreeMap::new();
        let layers = self.list_layers()?;
        for layer in &layers {
            let Some(oid) = layer_heads.get(&layer.name) else {
                continue;
            };
            let Some(commit) = self.get_commit(oid)? else {
                continue;
            };
            if let Ok(files) = self.read_commit_files(&commit) {
                for (rel, f) in files {
                    combined.insert(rel, f);
                }
            }
        }
        Ok(combined)
    }

    fn is_managed_cache_symlink(&self, p: &Path) -> bool {
        if let Ok(meta) = fs::symlink_metadata(p) {
            if meta.file_type().is_symlink() {
                if let Ok(t) = fs::read_link(p) {
                    return t.starts_with(self.project_dir.join("caches"));
                }
            }
        }
        false
    }

    /// Pre-flight check: fail if transitioning from `old_heads` to `new_heads` would overwrite
    /// an untracked file on disk.
    fn check_untracked_collisions(
        &self,
        line: &LineRecord,
        old_files: &BTreeMap<String, FlatFile>,
        new_files: &BTreeMap<String, FlatFile>,
    ) -> Result<()> {
        let root = Path::new(&line.path);
        for (rel, nf) in new_files {
            if old_files.contains_key(rel) {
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
                fs::read_link(&dst)
                    .map(|t| t.to_string_lossy().as_bytes() == nf.bytes.as_slice())
                    .unwrap_or(false)
            } else if meta.is_file() && !nf.symlink {
                fs::read(&dst)
                    .map(|b| b == nf.bytes)
                    .unwrap_or(false)
            } else {
                false
            };
            if !matches {
                bail!(
                    "untracked file '{rel}' in line '{}' would be overwritten; commit, move, or remove it first",
                    line.name
                );
            }
        }
        Ok(())
    }

    /// Refuse writing through any symlinked ancestor directory inside `root` (prevents a
    /// main-layer merge from following an uncommitted private-layer directory symlink outside
    /// the workspace).
    fn ensure_no_symlink_ancestors(root: &Path, rel: &str) -> Result<()> {
        let mut cur = root.to_path_buf();
        let parts: Vec<&str> = rel.split('/').collect();
        if parts.len() <= 1 {
            return Ok(());
        }
        for comp in &parts[..parts.len() - 1] {
            cur.push(comp);
            if let Ok(meta) = fs::symlink_metadata(&cur) {
                if meta.file_type().is_symlink() {
                    bail!(
                        "refusing to write '{rel}' through symlinked directory '{}'",
                        cur.display()
                    );
                }
            }
        }
        Ok(())
    }

    fn write_flat_file(dst: &Path, f: &FlatFile) -> Result<()> {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        if f.symlink {
            let target = String::from_utf8_lossy(&f.bytes).to_string();
            if let Ok(meta) = fs::symlink_metadata(dst) {
                if meta.file_type().is_symlink() {
                    if let Ok(cur) = fs::read_link(dst) {
                        if cur.to_string_lossy() == target {
                            return Ok(());
                        }
                    }
                    let _ = fs::remove_file(dst);
                } else if meta.is_dir() {
                    fs::remove_dir_all(dst)?;
                } else {
                    let _ = fs::remove_file(dst);
                }
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, dst)?;
        } else {
            // Skip rewriting if already identical on disk (preserves mtime for incremental builds).
            if let Ok(meta) = fs::symlink_metadata(dst) {
                if meta.is_file() {
                    if let Ok(cur) = fs::read(dst) {
                        #[cfg(unix)]
                        let cur_exec = (meta.permissions().mode() & 0o111) != 0;
                        #[cfg(unix)]
                        let want_exec = (f.mode & 0o111) != 0;
                        #[cfg(not(unix))]
                        let (cur_exec, want_exec) = (false, false);
                        if cur == f.bytes && cur_exec == want_exec {
                            return Ok(());
                        }
                    }
                } else if meta.file_type().is_symlink() {
                    let _ = fs::remove_file(dst);
                } else if meta.is_dir() {
                    fs::remove_dir_all(dst)?;
                }
            }
            fs::write(dst, &f.bytes)?;
            #[cfg(unix)]
            {
                let perm = if f.mode != 0 { f.mode & 0o777 } else { 0o644 };
                let _ = fs::set_permissions(dst, fs::Permissions::from_mode(perm));
            }
        }
        Ok(())
    }

    fn flat_file_same_content(a: &FlatFile, b: &FlatFile) -> bool {
        a.symlink == b.symlink && a.bytes == b.bytes && (a.mode & 0o111) == (b.mode & 0o111)
    }

    fn disk_matches_flat_file(dst: &Path, f: &FlatFile) -> bool {
        let Ok(meta) = fs::symlink_metadata(dst) else {
            return false;
        };
        if f.symlink {
            meta.file_type().is_symlink()
                && fs::read_link(dst)
                    .map(|t| t.to_string_lossy().as_bytes() == f.bytes.as_slice())
                    .unwrap_or(false)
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

    /// Pre-flight check: fail if transitioning from `old_files` to `new_files` would overwrite or
    /// delete a locally modified tracked file on disk.
    fn check_dirty_tracked_collisions(
        &self,
        line: &LineRecord,
        old_files: &BTreeMap<String, FlatFile>,
        new_files: &BTreeMap<String, FlatFile>,
        skip_non_main_router: Option<&LayerRouter>,
    ) -> Result<()> {
        let root = Path::new(&line.path);
        for (rel, of) in old_files {
            if let Some(r) = skip_non_main_router {
                if r.layer_for_path(rel) != "main" {
                    continue;
                }
            }
            let changed_or_deleted = match new_files.get(rel) {
                None => true,
                Some(nf) => !Self::flat_file_same_content(of, nf),
            };
            if !changed_or_deleted {
                continue;
            }
            let dst = root.join(rel);
            if self.is_managed_cache_symlink(&dst) {
                continue;
            }
            // If both trees deleted the path (missing on disk + absent in `new_files`) or disk
            // cleanly matches `old_files`, transition is safe. If `new_files` modifies a file
            // the user locally deleted on disk, refuse rather than silently recreating it.
            let missing_on_disk = dst.symlink_metadata().is_err();
            if (missing_on_disk && !new_files.contains_key(rel))
                || Self::disk_matches_flat_file(&dst, of)
            {
                continue;
            }
            // Also safe if disk already matches the target `new_files` content.
            if let Some(nf) = new_files.get(rel) {
                if Self::disk_matches_flat_file(&dst, nf) {
                    continue;
                }
            }
            bail!(
                "local uncommitted changes to '{rel}' in line '{}' would be overwritten; commit or stash them first",
                line.name
            );
        }
        Ok(())
    }

    /// Pre-flight check verifying that transitioning `line` from `old_heads` to `new_heads` will
    /// not overwrite any untracked file or locally modified tracked file.
    pub fn check_tree_transition_safe(
        &self,
        line: &LineRecord,
        old_heads: &BTreeMap<String, String>,
        new_heads: &BTreeMap<String, String>,
    ) -> Result<()> {
        let old_files = self.collect_heads_files(old_heads)?;
        let new_files = self.collect_heads_files(new_heads)?;
        let only_main_changed = old_heads
            .iter()
            .filter(|(k, _)| k.as_str() != "main")
            .eq(new_heads.iter().filter(|(k, _)| k.as_str() != "main"));
        let router = if only_main_changed {
            self.list_layers().ok().and_then(|ls| LayerRouter::from_layers(&ls).ok())
        } else {
            None
        };
        self.check_untracked_collisions(line, &old_files, &new_files)?;
        self.check_dirty_tracked_collisions(line, &old_files, &new_files, router.as_ref())?;
        Ok(())
    }

    /// Non-destructively transition a line's working tree from `old_heads` to `line.layer_heads`:
    /// deletes ONLY files tracked in `old_heads` that disappeared in `line.layer_heads`, updates
    /// ONLY tracked files that actually changed between `old_heads` and `line.layer_heads`, and
    /// ALWAYS preserves unrelated dirty edits, untracked files, and ignored build outputs.
    pub fn sync_line_workspace_from_trees(
        &self,
        line: &LineRecord,
        old_heads: &BTreeMap<String, String>,
    ) -> Result<()> {
        let root = Path::new(&line.path);
        fs::create_dir_all(root)?;
        let old_files = self.collect_heads_files(old_heads)?;
        let new_files = self.collect_heads_files(&line.layer_heads)?;
        // When only the `main` head changed, preserve any path owned by another layer (e.g.
        // `.env` retroactively moved into `private` via `layer create`) across collision checks,
        // deletions, and writes.
        let only_main_changed = old_heads
            .iter()
            .filter(|(k, _)| k.as_str() != "main")
            .eq(line.layer_heads.iter().filter(|(k, _)| k.as_str() != "main"));
        let router = if only_main_changed {
            self.list_layers().ok().and_then(|ls| LayerRouter::from_layers(&ls).ok())
        } else {
            None
        };
        self.check_untracked_collisions(line, &old_files, &new_files)?;
        self.check_dirty_tracked_collisions(line, &old_files, &new_files, router.as_ref())?;

        // Pre-flight symlink-ancestor check before mutating any file on disk.
        for (rel, f) in &new_files {
            if router.as_ref().is_some_and(|r| r.layer_for_path(rel) != "main") {
                continue;
            }
            if old_files.get(rel).is_some_and(|of| Self::flat_file_same_content(of, f)) {
                continue;
            }
            Self::ensure_no_symlink_ancestors(root, rel)?;
        }

        // 1. Remove files that were tracked in `old_files` and removed in `new_files`.
        for rel in old_files.keys() {
            if new_files.contains_key(rel) {
                continue;
            }
            if let Some(ref r) = router {
                if r.layer_for_path(rel) != "main" {
                    continue;
                }
            }
            let p = root.join(rel);
            if p.symlink_metadata().is_ok() && !self.is_managed_cache_symlink(&p) {
                if let Err(e) = fs::remove_file(&p) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        return Err(e).with_context(|| {
                            format!("remove deleted tracked file {}", p.display())
                        });
                    }
                }
                // Prune empty parent directories up to (not including) `root`.
                let mut cur = p.parent();
                while let Some(dir) = cur {
                    if dir == root || !dir.starts_with(root) {
                        break;
                    }
                    if fs::remove_dir(dir).is_err() {
                        break;
                    }
                    cur = dir.parent();
                }
            }
        }

        // 2. Write ONLY added or changed tracked files; leave unchanged tracked files untouched
        //    so unrelated local edits or local deletions in the working copy are NEVER overwritten!
        for (rel, f) in &new_files {
            if let Some(ref r) = router {
                if r.layer_for_path(rel) != "main" {
                    continue;
                }
            }
            let dst = root.join(rel);
            if let Some(of) = old_files.get(rel) {
                if Self::flat_file_same_content(of, f) {
                    continue;
                }
            }
            Self::write_flat_file(&dst, f)?;
        }
        Ok(())
    }

    /// Write all stacked `Layer`s (`main` first, then private layers on top) into the line folder
    /// without deleting untracked files or ignored build outputs.
    pub fn materialize_line_layers(&self, line: &LineRecord) -> Result<()> {
        let root = Path::new(&line.path);
        fs::create_dir_all(root)?;
        let new_files = self.collect_heads_files(&line.layer_heads)?;
        let mut parents = BTreeSet::new();
        for rel in new_files.keys() {
            if let Some(parent) = root.join(rel).parent() {
                parents.insert(parent.to_path_buf());
            }
        }
        for dir in parents {
            fs::create_dir_all(&dir)?;
        }
        let entries: Vec<(&String, &FlatFile)> = new_files.iter().collect();
        entries.par_iter().try_for_each(|(rel, f)| -> Result<()> {
            let dst = root.join(rel);
            Self::write_flat_file(&dst, f)
        })?;
        Ok(())
    }

    /// Refuse destructive `main`-layer tree operations (`merge`, `rebase`, `cherry-pick`, `revert`)
    /// when the target line has uncommitted `main`-layer changes. Uncommitted files in non-`main`
    /// layers (e.g. E2EE `private`) and paths retroactively re-routed out of `main` by `layer create`
    /// do not block `main` tree operations.
    pub fn ensure_line_clean_for_tree_op(&self, line_name: &str, op: &str) -> Result<()> {
        let st = self.status(line_name)?;
        let layers = self.list_layers().unwrap_or_default();
        let router = LayerRouter::from_layers(&layers).ok();
        let dirty: Vec<String> = st
            .changes_by_layer
            .get("main")
            .into_iter()
            .flat_map(|v| v.iter())
            .filter(|fs| fs.kind != FileChangeKind::Conflicted)
            .filter(|fs| {
                // Ignore `Deleted [main]` caused solely by a path moving to a non-main layer.
                !(fs.kind == FileChangeKind::Deleted
                    && router.as_ref().is_some_and(|r| r.layer_for_path(&fs.path) != "main"))
            })
            .map(|fs| fs.path.clone())
            .collect();
        if !dirty.is_empty() {
            let preview = dirty.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
            let suffix = if dirty.len() > 5 {
                format!(" (+{} more)", dirty.len() - 5)
            } else {
                String::new()
            };
            bail!(
                "line '{line_name}' has uncommitted changes ({preview}{suffix}); commit or stash them before {op}"
            );
        }
        Ok(())
    }

    /// Atomically clear `lines.pending_from_heads_json` ONLY if `layer_heads_json` still matches
    /// the heads that were just reconciled on disk (so a concurrent CAS winner's pending repair
    /// marker can never be cleared by an earlier writer).
    pub fn clear_workspace_sync_pending(
        &self,
        line_name: &str,
        reconciled_heads: &BTreeMap<String, String>,
    ) -> Result<()> {
        let heads_json = serde_json::to_string(reconciled_heads)?;
        self.db.write(|tx| {
            tx.execute(
                "UPDATE lines SET pending_from_heads_json = NULL
                 WHERE name = ?1 AND layer_heads_json = ?2",
                params![line_name, heads_json],
            )?;
            Ok(())
        })
    }

    /// If a previous atomic DB CAS committed a new head (`pending_from_heads_json IS NOT NULL`)
    /// but failed while syncing the working tree or `.git`, finish reconciling the workspace from
    /// the atomically recorded pre-CAS heads to the current DB head and clear the flag via CAS.
    pub fn repair_pending_workspace(&self, line_name: &str) -> Result<bool> {
        let pending_json: Option<String> = self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT pending_from_heads_json FROM lines WHERE name = ?1",
            )?;
            let mut rows = stmt.query(params![line_name])?;
            if let Some(r) = rows.next()? {
                Ok(r.get(0)?)
            } else {
                Ok(None)
            }
        })?;
        let Some(raw) = pending_json else {
            return Ok(false);
        };
        let from_heads: BTreeMap<String, String> = serde_json::from_str(&raw)
            .with_context(|| format!("parse pending_from_heads_json for line '{line_name}'"))?;
        if let Some(line) = self.get_line(line_name)? {
            self.sync_line_workspace_from_trees(&line, &from_heads)?;
            self.refresh_line_git(line_name)?;
            self.clear_workspace_sync_pending(line_name, &line.layer_heads)?;
        }
        Ok(true)
    }

    pub fn refresh_line_git(&self, line_name: &str) -> Result<()> {
        let Some(line) = self.get_line(line_name)? else { return Ok(()) };
        let line_dir = Path::new(&line.path);
        if !line_dir.is_dir() {
            return Ok(());
        }
        let main_refs = self.list_refs(Some("main"), None)?;
        let mut map = BTreeMap::new();
        for r in main_refs {
            let oid = GitOid::from_hex(&r.target_oid)
                .with_context(|| format!("invalid main ref OID '{}' for '{}'", r.target_oid, r.name))?;
            map.insert(r.name, oid);
        }
        let head = match line.layer_heads.get("main") {
            Some(s) => Some(
                GitOid::from_hex(s)
                    .with_context(|| format!("invalid main head OID '{s}' for line '{line_name}'"))?,
            ),
            None => None,
        };
        let dot_git = line_dir.join(".git");
        let packs_dir = self.git_packs_dir();
        let extra_alts = if packs_dir.is_dir() { vec![packs_dir] } else { Vec::new() };
        sync_line_dot_git_with_alternates(
            line_dir,
            &dot_git,
            &self.pool,
            &line.name,
            head.as_ref(),
            &map,
            &extra_alts,
        )
    }

    // -------------------------------------------------------------------------
    // Working-Copy Scanning, Status, Overlap Radar, Diff, Commit (ADR-0003/0004)
    // -------------------------------------------------------------------------

    /// Scan current workspace files partitioned by their owning `Layer` (respecting `.gitignore`).
    pub fn scan_line_workspace(&self, line: &LineRecord) -> Result<BTreeMap<String, BTreeMap<String, FlatFile>>> {
        let root = Path::new(&line.path);
        let layers = self.list_layers()?;
        let router = LayerRouter::from_layers(&layers)?;
        let mut cache_paths: HashSet<String> = self
            .load_repo_config()
            .unwrap_or_default()
            .caches
            .values()
            .map(|c| c.path.clone())
            .collect();
        let line_cfg = RepoConfig::load(root).unwrap_or_default();
        for c in line_cfg.caches.values() {
            cache_paths.insert(c.path.clone());
        }

        let mut by_layer: BTreeMap<String, BTreeMap<String, FlatFile>> = BTreeMap::new();
        for l in &layers {
            by_layer.insert(l.name.clone(), BTreeMap::new());
        }

        // Load gitignore rules if present
        let mut gi_builder = ignore::gitignore::GitignoreBuilder::new(root);
        let gi_path = root.join(".gitignore");
        if gi_path.is_file() {
            let _ = gi_builder.add(&gi_path);
        }
        let gi = gi_builder.build().ok();
        let tracked = if gi.is_some() {
            self.tracked_git_paths(line, "main")?
        } else {
            (HashSet::new(), HashSet::new())
        };

        #[allow(clippy::too_many_arguments)]
        fn walk_dir(
            root: &Path,
            dir: &Path,
            router: &LayerRouter,
            cache_paths: &HashSet<String>,
            gi: Option<&ignore::gitignore::Gitignore>,
            tracked: &(HashSet<String>, HashSet<String>),
            by_layer: &mut BTreeMap<String, BTreeMap<String, FlatFile>>,
        ) -> Result<()> {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                let fname = entry.file_name().to_string_lossy().to_string();
                if fname == ".git" || fname == ".layr-cache" {
                    continue;
                }
                let rel = path.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
                if cache_paths.contains(&rel) {
                    continue;
                }
                let meta = fs::symlink_metadata(&path)?;
                let is_dir = meta.is_dir() && !meta.file_type().is_symlink();

                // Private layer files are ALWAYS tracked even if `.gitignore` ignores `.env*`!
                let owner_layer = router.layer_for_path(&rel).to_string();
                if owner_layer == "main" {
                    if let Some(g) = gi {
                        // Git never ignores a tracked path: keep committed files and the
                        // directories that contain them.
                        let is_tracked = if is_dir { tracked.1.contains(&rel) } else { tracked.0.contains(&rel) };
                        if !is_tracked && g.matched_path_or_any_parents(&path, is_dir).is_ignore() {
                            continue;
                        }
                    }
                }

                if meta.file_type().is_symlink() {
                    let target = fs::read_link(&path)?.to_string_lossy().to_string();
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    by_layer.entry(owner_layer).or_default().insert(
                        rel,
                        FlatFile { mode: 0o120000, bytes: target.into_bytes(), symlink: true, mtime },
                    );
                } else if is_dir {
                    walk_dir(root, &path, router, cache_paths, gi, tracked, by_layer)?;
                } else if meta.is_file() {
                    let bytes = fs::read(&path)?;
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    #[cfg(unix)]
                    let mode = meta.permissions().mode() & 0o777;
                    #[cfg(not(unix))]
                    let mode = 0o644;
                    by_layer.entry(owner_layer).or_default().insert(
                        rel,
                        FlatFile { mode, bytes, symlink: false, mtime },
                    );
                }
            }
            Ok(())
        }

        if root.is_dir() {
            walk_dir(root, root, &router, &cache_paths, gi.as_ref(), &tracked, &mut by_layer)?;
        }
        Ok(by_layer)
    }

    pub fn status(&self, line_name: &str) -> Result<StatusReport> {
        self.repair_pending_workspace(line_name)?;
        let line = self.get_line(line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        let current = self.scan_line_workspace(&line)?;
        let mut changes_by_layer: BTreeMap<String, Vec<FileStatus>> = BTreeMap::new();
        let mut all_dirty: Vec<String> = Vec::new();

        for (layer_name, cur_files) in &current {
            let (base_files, head_has_conflicts) = match line.layer_heads.get(layer_name) {
                Some(oid) => match self.get_commit(oid)? {
                    Some(c) => (self.read_commit_files(&c).unwrap_or_default(), c.has_conflicts),
                    None => (BTreeMap::new(), false),
                },
                None => (BTreeMap::new(), false),
            };
            let mut layer_changes = Vec::new();
            let all_paths: BTreeSet<&String> = cur_files.keys().chain(base_files.keys()).collect();
            for p in all_paths {
                match (base_files.get(p), cur_files.get(p)) {
                    (None, Some(cf)) => {
                        let kind = if !cf.symlink && contains_conflict_markers(&cf.bytes) {
                            FileChangeKind::Conflicted
                        } else {
                            FileChangeKind::Added
                        };
                        layer_changes.push(FileStatus { path: p.clone(), layer: layer_name.clone(), kind });
                        all_dirty.push(p.clone());
                    }
                    (Some(_), None) => {
                        layer_changes.push(FileStatus {
                            path: p.clone(),
                            layer: layer_name.clone(),
                            kind: FileChangeKind::Deleted,
                        });
                        all_dirty.push(p.clone());
                    }
                    (Some(bf), Some(cf)) => {
                        if bf.bytes != cf.bytes || bf.symlink != cf.symlink || (bf.mode & 0o111) != (cf.mode & 0o111) {
                            let kind = if !cf.symlink && contains_conflict_markers(&cf.bytes) {
                                FileChangeKind::Conflicted
                            } else {
                                FileChangeKind::Modified
                            };
                            layer_changes.push(FileStatus { path: p.clone(), layer: layer_name.clone(), kind });
                            all_dirty.push(p.clone());
                        } else if head_has_conflicts && !cf.symlink && contains_conflict_markers(&cf.bytes) {
                            // Unedited conflict markers right after a conflicted merge/rebase MUST show as Conflicted!
                            layer_changes.push(FileStatus {
                                path: p.clone(),
                                layer: layer_name.clone(),
                                kind: FileChangeKind::Conflicted,
                            });
                            all_dirty.push(p.clone());
                        }
                    }
                    (None, None) => {}
                }
            }
            if !layer_changes.is_empty() {
                changes_by_layer.insert(layer_name.clone(), layer_changes);
            }
        }

        // Persist exact dirty set in short WAL tx so sibling lines see overlaps in O(dirty)!
        let dirty_json = serde_json::to_string(&all_dirty)?;
        self.db.write(|tx| {
            tx.execute("UPDATE lines SET dirty_paths_json = ?1 WHERE name = ?2", params![dirty_json, line_name])?;
            Ok(())
        })?;

        // O(dirty + unlanded) overlap radar across other local lines
        let my_dirty: HashSet<&str> = all_dirty.iter().map(|s| s.as_str()).collect();
        let mut overlaps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if !my_dirty.is_empty() {
            for other in self.list_lines()? {
                if other.name == line_name {
                    continue;
                }
                for dp in other.dirty_paths.iter().chain(other.unlanded_paths.iter()) {
                    if my_dirty.contains(dp.as_str()) {
                        let entry = overlaps.entry(dp.clone()).or_default();
                        if !entry.contains(&other.name) {
                            entry.push(other.name.clone());
                        }
                    }
                }
            }
        }

        Ok(StatusReport {
            line: line.name,
            layer_heads: line.layer_heads,
            changes_by_layer,
            overlaps,
            unlanded_paths: line.unlanded_paths,
            base_ahead: 0,
            ahead_commits: Vec::new(),
            base_behind: 0,
            latest_checkpoint: None,
            checks_at_head: Vec::new(),
            next: Vec::new(),
        })
    }

    pub fn diff(&self, line_name: &str, layer_filter: Option<&str>) -> Result<String> {
        self.diff_paths(line_name, layer_filter, &[])
    }

    pub fn diff_paths(
        &self,
        line_name: &str,
        layer_filter: Option<&str>,
        path_filters: &[String],
    ) -> Result<String> {
        let line = self.get_line(line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        let current = self.scan_line_workspace(&line)?;
        let mut out = String::new();
        for (layer_name, cur_files) in &current {
            if let Some(f) = layer_filter {
                if f != layer_name {
                    continue;
                }
            }
            let base_files = match line.layer_heads.get(layer_name) {
                Some(oid) => match self.get_commit(oid)? {
                    Some(c) => self.read_commit_files(&c).unwrap_or_default(),
                    None => BTreeMap::new(),
                },
                None => BTreeMap::new(),
            };
            let all_paths: BTreeSet<&String> = cur_files.keys().chain(base_files.keys()).collect();
            for p in all_paths {
                if !path_filters.is_empty()
                    && !path_filters
                        .iter()
                        .any(|f| p == f || p.starts_with(&format!("{f}/")))
                {
                    continue;
                }
                let old = base_files.get(p).map(|f| f.bytes.as_slice()).unwrap_or(&[]);
                let new = cur_files.get(p).map(|f| f.bytes.as_slice()).unwrap_or(&[]);
                if old != new {
                    out.push_str(&unified_diff(p, old, new));
                }
            }
        }
        Ok(out)
    }

    /// Working-copy-as-commit (`layr commit -m "..."`):
    /// - No mandatory `add` ceremony; optional partial commit via `opts.paths`.
    /// - Enforces Commit-Message Leak Guard (ADR-0003): refuses mixing `public` and `private`
    ///   changes under a single commit message unless `--layer <name>` or `--allow-mixed` is passed.
    pub fn commit(&self, line_name: &str, opts: CommitOptions) -> Result<Vec<CommitRecord>> {
        if opts.message.trim().is_empty() {
            bail!("commit message cannot be empty (pass -m <message>)");
        }
        let st = self.status(line_name)?;
        let mut line = self.get_line(line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;

        // Apply `opts.paths` BEFORE checking dirty layers so committing a single `main` path
        // never trips the ADR-0003 leak guard over an unrelated dirty file in `private`.
        let path_filter: Option<Vec<String>> = if opts.paths.is_empty() {
            None
        } else {
            Some(
                opts.paths
                    .iter()
                    .map(|p| p.trim_start_matches("./").trim_end_matches('/').to_string())
                    .filter(|p| !p.is_empty())
                    .collect(),
            )
        };
        let path_matches = |p: &str| -> bool {
            match &path_filter {
                None => true,
                Some(filters) => filters
                    .iter()
                    .any(|f| p == f || p.starts_with(&format!("{f}/"))),
            }
        };
        let layer_has_matching_changes = |l: &str| -> bool {
            st.changes_by_layer
                .get(l)
                .is_some_and(|items| items.iter().any(|it| path_matches(&it.path)))
        };

        let mut dirty_layers: Vec<String> = match &opts.layer {
            Some(l) => {
                if layer_has_matching_changes(l) || opts.amend {
                    vec![l.clone()]
                } else {
                    bail!("nothing to commit in layer '{l}'");
                }
            }
            None => st
                .changes_by_layer
                .keys()
                .filter(|l| layer_has_matching_changes(l))
                .cloned()
                .collect(),
        };

        if dirty_layers.is_empty() && opts.amend {
            if line.layer_heads.contains_key("main") {
                dirty_layers.push("main".to_string());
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

        let before = self.snapshot_state_json()?;
        let scanned = self.scan_line_workspace(&line)?;

        let mut created = Vec::new();
        let (default_name, author_email) = self.global_cfg.commit_identity();
        let author_name = opts.author.clone().unwrap_or(default_name);

        for layer_name in &dirty_layers {
            let base_files = match line.layer_heads.get(layer_name) {
                Some(oid) => match self.get_commit(oid)? {
                    Some(c) => self.read_commit_files(&c).unwrap_or_default(),
                    None => BTreeMap::new(),
                },
                None => BTreeMap::new(),
            };
            let cur_files = scanned.get(layer_name).cloned().unwrap_or_default();
            let target_files = if path_filter.is_none() {
                cur_files
            } else {
                let mut merged = base_files.clone();
                let candidate_paths: BTreeSet<String> = base_files
                    .keys()
                    .chain(cur_files.keys())
                    .filter(|p| path_matches(p))
                    .cloned()
                    .collect();
                for p in candidate_paths {
                    if let Some(cf) = cur_files.get(&p) {
                        merged.insert(p, cf.clone());
                    } else {
                        merged.remove(&p);
                    }
                }
                merged
            };

            let rec = if layer_name == "main" {
                let (parents, cid) = if opts.amend {
                    if let Some(head_oid) = line.layer_heads.get("main") {
                        let hc = self.get_commit(head_oid)?.ok_or_else(|| anyhow!("missing head commit"))?;
                        let ps: Vec<GitOid> = hc.parents.iter().filter_map(|p| GitOid::from_hex(p).ok()).collect();
                        (ps, Some(hc.change_id))
                    } else {
                        (Vec::new(), Some(line.change_id.clone()))
                    }
                } else {
                    let ps = line
                        .layer_heads
                        .get("main")
                        .and_then(|s| GitOid::from_hex(s).ok())
                        .into_iter()
                        .collect();
                    (ps, Some(line.change_id.clone()))
                };
                self.create_main_commit(&target_files, parents, &opts.message, &author_name, &author_email, cid, None)?
            } else if self.layer_uses_git_objects(layer_name) {
                let (parents, cid) = if opts.amend {
                    if let Some(head_oid) = line.layer_heads.get(layer_name) {
                        let hc = self.get_commit(head_oid)?.ok_or_else(|| anyhow!("missing layer head commit"))?;
                        let ps: Vec<GitOid> = hc.parents.iter().filter_map(|p| GitOid::from_hex(p).ok()).collect();
                        (ps, Some(hc.change_id))
                    } else {
                        (Vec::new(), None)
                    }
                } else {
                    let ps = line
                        .layer_heads
                        .get(layer_name)
                        .and_then(|s| GitOid::from_hex(s).ok())
                        .into_iter()
                        .collect();
                    (ps, None)
                };
                let on_base = line.layer_heads.get("main").and_then(|s| GitOid::from_hex(s).ok());
                self.create_git_layer_commit(
                    layer_name,
                    &target_files,
                    parents,
                    on_base,
                    &opts.message,
                    &author_name,
                    &author_email,
                    cid,
                    None,
                )?
            } else {
                let parents: Vec<ObjectId> = if opts.amend {
                    if let Some(head_oid) = line.layer_heads.get(layer_name) {
                        let hc = self.get_commit(head_oid)?.ok_or_else(|| anyhow!("missing private head"))?;
                        hc.parents.iter().filter_map(|p| ObjectId::from_hex(p).ok()).collect()
                    } else {
                        Vec::new()
                    }
                } else {
                    line.layer_heads
                        .get(layer_name)
                        .and_then(|s| ObjectId::from_hex(s).ok())
                        .into_iter()
                        .collect()
                };
                let on_base = line.layer_heads.get("main").and_then(|s| GitOid::from_hex(s).ok());
                self.create_private_commit(
                    layer_name,
                    &target_files,
                    parents,
                    on_base,
                    &opts.message,
                    &format!("{author_name} <{author_email}>"),
                    None,
                )?
            };

            // Enforce protected ref rules when committing directly to a protected ref
            if layer_name == "main" {
                if let Some(ref_name) = &line.attached_ref {
                    self.ensure_ref_admits_commit(ref_name, &rec.oid)?;
                }
            }

            line.layer_heads.insert(layer_name.clone(), rec.oid.clone());
            let now = now_unix();
            self.db.write(|tx| {
                let ref_name = if layer_name == "main" {
                    line.attached_ref.clone().unwrap_or_else(|| format!("refs/heads/{line_name}"))
                } else {
                    format!("refs/layers/{layer_name}/heads/{line_name}")
                };
                tx.execute(
                    "INSERT INTO refs(layer, name, target_oid, immutable, updated_at) VALUES(?1, ?2, ?3, 0, ?4)
                     ON CONFLICT(layer, name) DO UPDATE SET target_oid=excluded.target_oid, updated_at=excluded.updated_at",
                    params![layer_name, ref_name, rec.oid, now],
                )?;
                Ok(())
            })?;
            created.push(rec);
        }

        // Open a fresh Change-ID for the next working copy commit and refresh unlanded paths
        // so sibling lines' overlap radar stays accurate immediately after `snap`.
        line.change_id = new_change_id();
        let unlanded = if line_name == "main" {
            Vec::new()
        } else {
            line.layer_heads
                .get("main")
                .map(|h| self.unlanded_paths_against_ref("refs/heads/main", h))
                .unwrap_or_default()
        };
        self.db.write(|tx| {
            tx.execute(
                "UPDATE lines SET layer_heads_json = ?1, change_id = ?2, dirty_paths_json = '[]', unlanded_paths_json = ?3 WHERE name = ?4",
                params![
                    serde_json::to_string(&line.layer_heads)?,
                    line.change_id,
                    serde_json::to_string(&unlanded)?,
                    line_name
                ],
            )?;
            Ok(())
        })?;
        self.refresh_line_git(line_name)?;
        let after = self.snapshot_state_json()?;
        self.record_op("commit", &format!("commit on {line_name}: {}", opts.message), &before, &after)?;
        Ok(created)
    }

    // -------------------------------------------------------------------------
    // Merge, Rebase, Cherry-Pick, Revert (First-Class Conflicts in Commits!)
    // -------------------------------------------------------------------------

    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare("SELECT parents_json FROM commits WHERE oid = ?1")?;
            let mut parents_of = |oid: &str| -> Result<Vec<String>> {
                let raw: Option<String> = stmt.query_row(params![oid], |r| r.get(0)).optional()?;
                Ok(raw
                    .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
                    .unwrap_or_default())
            };
            let mut anc_a = HashSet::new();
            let mut stack = vec![a.to_string()];
            while let Some(cur) = stack.pop() {
                if !anc_a.insert(cur.clone()) {
                    continue;
                }
                for p in parents_of(&cur)? {
                    stack.push(p);
                }
            }
            let mut q = std::collections::VecDeque::new();
            let mut seen = HashSet::new();
            q.push_back(b.to_string());
            while let Some(cur) = q.pop_front() {
                if !seen.insert(cur.clone()) {
                    continue;
                }
                if anc_a.contains(&cur) {
                    return Ok(Some(cur));
                }
                for p in parents_of(&cur)? {
                    q.push_back(p);
                }
            }
            Ok(None)
        })
    }

    /// Return true iff `ancestor_oid` is reachable from `descendant_oid` following all parents.
    pub fn is_ancestor(&self, ancestor_oid: &str, descendant_oid: &str) -> Result<bool> {
        if ancestor_oid == descendant_oid {
            return Ok(true);
        }
        self.db.read(|conn| {
            let mut stmt = conn.prepare("SELECT parents_json FROM commits WHERE oid = ?1")?;
            let mut q = std::collections::VecDeque::new();
            let mut seen = HashSet::new();
            q.push_back(descendant_oid.to_string());
            while let Some(cur) = q.pop_front() {
                if cur == ancestor_oid {
                    return Ok(true);
                }
                if !seen.insert(cur.clone()) {
                    continue;
                }
                let raw: Option<String> = stmt.query_row(params![&cur], |r| r.get(0)).optional()?;
                if let Some(ps) = raw.and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok()) {
                    for p in ps {
                        q.push_back(p);
                    }
                }
            }
            Ok(false)
        })
    }

    fn ancestors_of(&self, start_oid: &str) -> Result<HashSet<String>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare("SELECT parents_json FROM commits WHERE oid = ?1")?;
            let mut anc = HashSet::new();
            let mut q = std::collections::VecDeque::new();
            q.push_back(start_oid.to_string());
            while let Some(cur) = q.pop_front() {
                if !anc.insert(cur.clone()) {
                    continue;
                }
                let raw: Option<String> = stmt.query_row(params![&cur], |r| r.get(0)).optional()?;
                if let Some(ps) = raw.and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok()) {
                    for p in ps {
                        q.push_back(p);
                    }
                }
            }
            Ok(anc)
        })
    }

    fn merge_file_maps(
        &self,
        base: &BTreeMap<String, FlatFile>,
        ours: &BTreeMap<String, FlatFile>,
        theirs: &BTreeMap<String, FlatFile>,
    ) -> (BTreeMap<String, FlatFile>, Vec<String>, Vec<layr_api::ConflictHunk>, Vec<String>) {
        let mut out = BTreeMap::new();
        let mut conflicted = Vec::new();
        let mut hunks = Vec::new();
        let mut auto_resolved = Vec::new();
        let paths: BTreeSet<&String> = base.keys().chain(ours.keys()).chain(theirs.keys()).collect();
        for p in paths {
            match (base.get(p), ours.get(p), theirs.get(p)) {
                (Some(b), Some(o), Some(t)) if Self::flat_file_same_content(b, o) => {
                    out.insert(p.clone(), t.clone());
                }
                (Some(b), Some(o), Some(t)) if Self::flat_file_same_content(b, t) => {
                    out.insert(p.clone(), o.clone());
                }
                (_, Some(o), Some(t)) if Self::flat_file_same_content(o, t) => {
                    out.insert(p.clone(), o.clone());
                }
                (Some(b), Some(o), Some(t)) => {
                    if o.symlink != t.symlink {
                        conflicted.push(p.clone());
                        out.insert(p.clone(), o.clone());
                    } else {
                        let res = merge_3way(&b.bytes, &o.bytes, &t.bytes);
                        if res.has_conflicts {
                            conflicted.push(p.clone());
                            hunks.extend(extract_conflict_hunks(p, &res.content));
                        } else if res.auto_resolved {
                            auto_resolved.push(p.clone());
                        }
                        let mode = if o.mode == b.mode { t.mode } else { o.mode };
                        out.insert(
                            p.clone(),
                            FlatFile { mode, bytes: res.content, symlink: o.symlink, mtime: now_unix() },
                        );
                    }
                }
                (None, Some(o), Some(t)) => {
                    if o.symlink != t.symlink {
                        conflicted.push(p.clone());
                        out.insert(p.clone(), o.clone());
                    } else {
                        let res = merge_3way(&[], &o.bytes, &t.bytes);
                        if res.has_conflicts {
                            conflicted.push(p.clone());
                            hunks.extend(extract_conflict_hunks(p, &res.content));
                        } else if res.auto_resolved {
                            auto_resolved.push(p.clone());
                        }
                        out.insert(
                            p.clone(),
                            FlatFile { mode: o.mode, bytes: res.content, symlink: o.symlink, mtime: now_unix() },
                        );
                    }
                }
                (None, Some(o), None) => {
                    out.insert(p.clone(), o.clone());
                }
                (None, None, Some(t)) => {
                    out.insert(p.clone(), t.clone());
                }
                (Some(b), Some(o), None) => {
                    // Deleted on theirs: keep if modified on ours (conflict), else delete
                    if !Self::flat_file_same_content(o, b) {
                        conflicted.push(p.clone());
                        let res = merge_3way(&b.bytes, &o.bytes, &[]);
                        hunks.extend(extract_conflict_hunks(p, &res.content));
                        out.insert(
                            p.clone(),
                            FlatFile { mode: o.mode, bytes: res.content, symlink: o.symlink, mtime: now_unix() },
                        );
                    }
                }
                (Some(b), None, Some(t)) => {
                    if !Self::flat_file_same_content(t, b) {
                        conflicted.push(p.clone());
                        let res = merge_3way(&b.bytes, &[], &t.bytes);
                        hunks.extend(extract_conflict_hunks(p, &res.content));
                        out.insert(
                            p.clone(),
                            FlatFile { mode: t.mode, bytes: res.content, symlink: t.symlink, mtime: now_unix() },
                        );
                    }
                }
                (Some(_), None, None) | (None, None, None) => {}
            }
        }
        (out, conflicted, hunks, auto_resolved)
    }

    /// Compute the merge candidate for merging `source_rev` into `line_name` on `Layer("main")`
    /// WITHOUT advancing the line head, protected ref, or modifying the working tree yet.
    ///
    /// Fails immediately if the line has uncommitted changes or if an incoming tracked file would
    /// overwrite an untracked file on disk.
    pub fn prepare_merge_candidate(&self, line_name: &str, source_rev: &str) -> Result<PreparedMerge> {
        self.prepare_merge_candidate_with_expect(line_name, source_rev, None)
    }

    /// Like `prepare_merge_candidate`, optionally enforcing an explicit expected target OID
    /// (`--expect`) before computing or checking the merge candidate, and carrying that base OID
    /// into `finish_prepared_merge`'s atomic compare-and-swap.
    pub fn prepare_merge_candidate_with_expect(
        &self,
        line_name: &str,
        source_rev: &str,
        expected_target_rev: Option<&str>,
    ) -> Result<PreparedMerge> {
        let line = self.get_line(line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        self.ensure_line_clean_for_tree_op(line_name, "merging")?;

        let theirs_oid = self
            .resolve_single_rev(Some(line_name), "main", source_rev)?
            .ok_or_else(|| anyhow!("cannot resolve '{source_rev}'"))?;
        let ours_oid = line
            .layer_heads
            .get("main")
            .cloned()
            .ok_or_else(|| anyhow!("line '{line_name}' has no commits yet"))?;

        let ref_name = line
            .attached_ref
            .clone()
            .unwrap_or_else(|| format!("refs/heads/{}", line.name));
        let base_ref_oid = self.get_ref("main", &ref_name)?.map(|r| r.target_oid);

        let expected_target_oid = if let Some(exp_rev) = expected_target_rev {
            let exp_oid = self
                .resolve_single_rev(Some(line_name), "main", exp_rev)?
                .ok_or_else(|| anyhow!("cannot resolve expected target '{exp_rev}'"))?;
            if ours_oid != exp_oid {
                bail!(
                    "expected target OID {exp_oid} does not match current line '{line_name}' head {ours_oid}; target untouched"
                );
            }
            if let Some(ref actual_ref) = base_ref_oid {
                if actual_ref != &exp_oid {
                    bail!(
                        "expected target OID {exp_oid} does not match current ref '{ref_name}' ({actual_ref}); target untouched"
                    );
                }
            }
            Some(exp_oid)
        } else {
            None
        };

        let before = self.snapshot_state_json()?;
        let old_heads = line.layer_heads.clone();
        let base_oid = self.merge_base(&ours_oid, &theirs_oid)?;

        // Fast-forward check
        if base_oid.as_deref() == Some(ours_oid.as_str()) {
            let mut candidate_heads = old_heads.clone();
            candidate_heads.insert("main".to_string(), theirs_oid.clone());
            let old_files = self.collect_heads_files(&old_heads)?;
            let new_files = self.collect_heads_files(&candidate_heads)?;
            self.check_untracked_collisions(&line, &old_files, &new_files)?;
            let has_conflicts = self
                .get_commit(&theirs_oid)?
                .map(|c| c.has_conflicts)
                .unwrap_or(false);
            return Ok(PreparedMerge {
                line_name: line_name.to_string(),
                source_rev: source_rev.to_string(),
                target_ref: line.attached_ref.clone(),
                base_oid: ours_oid,
                base_ref_oid,
                expected_target_oid,
                before_snapshot: before,
                old_heads,
                candidate_oid: theirs_oid,
                is_fast_forward: true,
                has_conflicts,
                conflicted_paths: Vec::new(),
                conflict_hunks: Vec::new(),
                auto_resolved_paths: Vec::new(),
                op_summary: format!("ff-merge {source_rev} into {line_name}"),
            });
        }

        let base_files = match &base_oid {
            Some(bo) => self.read_commit_files(&self.get_commit(bo)?.unwrap())?,
            None => BTreeMap::new(),
        };
        let ours_files = self.read_commit_files(&self.get_commit(&ours_oid)?.unwrap())?;
        let theirs_files = self.read_commit_files(&self.get_commit(&theirs_oid)?.unwrap())?;

        let (merged, conflicted, conflict_hunks, auto_resolved_paths) =
            self.merge_file_maps(&base_files, &ours_files, &theirs_files);
        let msg = format!("Merge {} into {line_name}", short_oid(&theirs_oid));
        let (identity_name, identity_email) = self.global_cfg.commit_identity();
        let commit = self.create_main_commit(
            &merged,
            vec![GitOid::from_hex(&ours_oid)?, GitOid::from_hex(&theirs_oid)?],
            &msg,
            &identity_name,
            &identity_email,
            None,
            None,
        )?;
        let mut candidate_heads = old_heads.clone();
        candidate_heads.insert("main".to_string(), commit.oid.clone());
        let old_files = self.collect_heads_files(&old_heads)?;
        let new_files = self.collect_heads_files(&candidate_heads)?;
        self.check_untracked_collisions(&line, &old_files, &new_files)?;

        Ok(PreparedMerge {
            line_name: line_name.to_string(),
            source_rev: source_rev.to_string(),
            target_ref: line.attached_ref.clone(),
            base_oid: ours_oid,
            base_ref_oid,
            expected_target_oid,
            before_snapshot: before,
            old_heads,
            candidate_oid: commit.oid,
            is_fast_forward: false,
            has_conflicts: !conflicted.is_empty() || commit.has_conflicts,
            conflicted_paths: conflicted,
            conflict_hunks,
            auto_resolved_paths,
            op_summary: msg,
        })
    }

    /// Finalize a prepared merge: enforces protected-ref invariants (`ensure_ref_admits_commit`),
    /// verifies that the target line/ref still points at the checked base OID (atomic CAS inside
    /// SQLite IMMEDIATE write transaction), non-destructively updates the working copy, refreshes
    /// `.git`, and records the op_log entry.
    pub fn finish_prepared_merge(&self, prep: PreparedMerge) -> Result<MergeResult> {
        let mut line = self
            .get_line(&prep.line_name)?
            .ok_or_else(|| anyhow!("line '{}' not found", prep.line_name))?;
        let expected_old = prep
            .expected_target_oid
            .as_deref()
            .unwrap_or(&prep.base_oid);
        let expected_ref_old: Option<&str> = match &prep.expected_target_oid {
            Some(exp) => Some(exp.as_str()),
            None => prep.base_ref_oid.as_deref(),
        };

        // Pre-flight verify target head & ref BEFORE touching the working tree.
        let cur_line_head = line.layer_heads.get("main").map(String::as_str);
        if cur_line_head != Some(expected_old) {
            bail!(
                "target line '{}' changed before merge finalized: expected {}, actual {}; target untouched",
                prep.line_name,
                expected_old,
                cur_line_head.unwrap_or("<none>")
            );
        }
        let ref_name = line
            .attached_ref
            .clone()
            .unwrap_or_else(|| format!("refs/heads/{}", line.name));
        let cur_ref_oid = self.get_ref("main", &ref_name)?.map(|r| r.target_oid);
        if let Some(exp_ref) = expected_ref_old {
            if cur_ref_oid.as_deref() != Some(exp_ref) {
                bail!(
                    "target ref '{ref_name}' changed before merge finalized: expected {exp_ref}, actual {}; target untouched",
                    cur_ref_oid.as_deref().unwrap_or("<missing>")
                );
            }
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

        line.layer_heads.insert("main".to_string(), prep.candidate_oid.clone());
        // Verify working-tree safety BEFORE taking the DB transaction, then atomically commit
        // the new head together with `pending_from_heads_json = prep.old_heads` inside ONE SQLite
        // IMMEDIATE CAS transaction. Clear `pending_from_heads_json` via CAS only after both
        // workspace sync and `.git` refresh succeed.
        self.check_tree_transition_safe(&line, &prep.old_heads, &line.layer_heads)?;
        self.update_line_main_head_cas(
            &line,
            &prep.old_heads,
            expected_old,
            expected_ref_old,
            &prep.candidate_oid,
        )?;
        self.sync_line_workspace_from_trees(&line, &prep.old_heads)?;
        self.refresh_line_git(&prep.line_name)?;
        self.clear_workspace_sync_pending(&prep.line_name, &line.layer_heads)?;
        let after = self.snapshot_state_json()?;
        self.record_op("merge", &prep.op_summary, &prep.before_snapshot, &after)?;
        Ok(MergeResult {
            commit_oid: prep.candidate_oid,
            base_oid: Some(expected_old.to_string()),
            has_conflicts: prep.has_conflicts,
            conflicted_paths: prep.conflicted_paths,
            conflict_hunks: prep.conflict_hunks,
            auto_resolved_paths: prep.auto_resolved_paths,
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
        let mut line = self.get_line(line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        self.ensure_line_clean_for_tree_op(line_name, "rebasing")?;

        let onto_oid = self
            .resolve_single_rev(Some(line_name), "main", onto_rev)?
            .ok_or_else(|| anyhow!("cannot resolve '{onto_rev}'"))?;
        let head_oid = line
            .layer_heads
            .get("main")
            .cloned()
            .ok_or_else(|| anyhow!("line '{line_name}' has no commits"))?;

        // If `onto_oid` is already an ancestor of `head_oid`, nothing to replay (preserves exact history & author!).
        if onto_oid == head_oid || self.is_ancestor(&onto_oid, &head_oid)? {
            if let Some(ref_name) = &line.attached_ref {
                self.ensure_ref_admits_commit(ref_name, &head_oid)?;
            }
            let has_conflicts = self
                .get_commit(&head_oid)?
                .map(|c| c.has_conflicts)
                .unwrap_or(false);
            return Ok(MergeResult {
                commit_oid: head_oid,
                base_oid: None,
                has_conflicts,
                conflicted_paths: Vec::new(),
                conflict_hunks: Vec::new(),
                auto_resolved_paths: Vec::new(),
            });
        }

        let before = self.snapshot_state_json()?;
        let old_heads = line.layer_heads.clone();
        let onto_ancestors = self.ancestors_of(&onto_oid)?;

        // Collect all non-merge commits reachable from `head_oid` NOT in `onto_ancestors`
        // in topological order (parents before children), properly handling merge commits
        // without ever walking back to the root of history.
        let mut chain: Vec<CommitRecord> = Vec::new();
        let mut visited: HashSet<String> = HashSet::new();
        enum Frame {
            Enter(String),
            Exit(CommitRecord),
        }
        let mut stack = vec![Frame::Enter(head_oid.clone())];
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Enter(oid) => {
                    if onto_ancestors.contains(&oid) || !visited.insert(oid.clone()) {
                        continue;
                    }
                    let c = self
                        .get_commit(&oid)?
                        .ok_or_else(|| anyhow!("missing commit {oid}"))?;
                    let parents = c.parents.clone();
                    stack.push(Frame::Exit(c));
                    // Push parents in reverse so first-parent is visited first.
                    for p in parents.into_iter().rev() {
                        if !onto_ancestors.contains(&p) && !visited.contains(&p) {
                            stack.push(Frame::Enter(p));
                        }
                    }
                }
                Frame::Exit(c) => {
                    if c.parents.len() <= 1 {
                        chain.push(c);
                    }
                }
            }
        }

        let mut new_tip = onto_oid;
        let mut all_conflicts = Vec::new();
        let mut all_auto = Vec::new();
        let mut final_merged: Option<BTreeMap<String, FlatFile>> = None;
        for c in chain {
            let parent_files = match c.parents.first() {
                Some(p) => self.read_commit_files(&self.get_commit(p)?.unwrap())?,
                None => BTreeMap::new(),
            };
            let c_files = self.read_commit_files(&c)?;
            let onto_files = self.read_commit_files(&self.get_commit(&new_tip)?.unwrap())?;
            let (merged, conflicted, _hunks, auto_res) =
                self.merge_file_maps(&parent_files, &onto_files, &c_files);
            for p in conflicted {
                if !all_conflicts.contains(&p) {
                    all_conflicts.push(p);
                }
            }
            for p in auto_res {
                if !all_auto.contains(&p) {
                    all_auto.push(p);
                }
            }
            let (fallback_name, fallback_email) = self.global_cfg.commit_identity();
            let (author_name, author_email) = parse_author_name_email(
                &c.author,
                &fallback_name,
                &fallback_email,
            );
            let rebased = self.create_main_commit(
                &merged,
                vec![GitOid::from_hex(&new_tip)?],
                &c.message,
                &author_name,
                &author_email,
                Some(c.change_id.clone()), // Preserve stable Change-ID across rebase!
                None,
            )?;
            new_tip = rebased.oid;
            final_merged = Some(merged);
        }

        // Extract conflict hunks from the final rebased tree so line coordinates match `new_tip`.
        let mut final_hunks = Vec::new();
        if let Some(ref fm) = final_merged {
            for p in &all_conflicts {
                if let Some(f) = fm.get(p) {
                    final_hunks.extend(extract_conflict_hunks(p, &f.bytes));
                }
            }
        }

        if let Some(ref_name) = &line.attached_ref {
            self.ensure_ref_admits_commit(ref_name, &new_tip)?;
        }
        line.layer_heads.insert("main".to_string(), new_tip.clone());
        self.sync_line_workspace_from_trees(&line, &old_heads)?;
        self.update_line_main_head(&line, &new_tip)?;
        self.refresh_line_git(line_name)?;
        let after = self.snapshot_state_json()?;
        self.record_op("rebase", &format!("rebase {line_name} onto {onto_rev}"), &before, &after)?;
        Ok(MergeResult {
            commit_oid: new_tip,
            base_oid: Some(head_oid),
            has_conflicts: !all_conflicts.is_empty(),
            conflicted_paths: all_conflicts,
            conflict_hunks: final_hunks,
            auto_resolved_paths: all_auto,
        })
    }

    pub fn cherry_pick(&self, line_name: &str, rev: &str) -> Result<MergeResult> {
        let mut line = self.get_line(line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        self.ensure_line_clean_for_tree_op(line_name, "cherry-picking")?;
        let pick_oid = self
            .resolve_single_rev(Some(line_name), "main", rev)?
            .ok_or_else(|| anyhow!("cannot resolve '{rev}'"))?;
        let head_oid = line
            .layer_heads
            .get("main")
            .cloned()
            .ok_or_else(|| anyhow!("line '{line_name}' has no commits"))?;
        let before = self.snapshot_state_json()?;
        let old_heads = line.layer_heads.clone();
        let pick_c = self.get_commit(&pick_oid)?.ok_or_else(|| anyhow!("commit not found"))?;
        let parent_files = match pick_c.parents.first() {
            Some(p) => self.read_commit_files(&self.get_commit(p)?.unwrap())?,
            None => BTreeMap::new(),
        };
        let pick_files = self.read_commit_files(&pick_c)?;
        let head_files = self.read_commit_files(&self.get_commit(&head_oid)?.unwrap())?;
        let (merged, conflicted, conflict_hunks, auto_resolved_paths) =
            self.merge_file_maps(&parent_files, &head_files, &pick_files);
        let (fallback_name, fallback_email) = self.global_cfg.commit_identity();
        let (author_name, author_email) = parse_author_name_email(
            &pick_c.author,
            &fallback_name,
            &fallback_email,
        );
        let rec = self.create_main_commit(
            &merged,
            vec![GitOid::from_hex(&head_oid)?],
            &pick_c.message,
            &author_name,
            &author_email,
            None,
            None,
        )?;
        if let Some(ref_name) = &line.attached_ref {
            self.ensure_ref_admits_commit(ref_name, &rec.oid)?;
        }
        line.layer_heads.insert("main".to_string(), rec.oid.clone());
        self.sync_line_workspace_from_trees(&line, &old_heads)?;
        self.update_line_main_head(&line, &rec.oid)?;
        self.refresh_line_git(line_name)?;
        let after = self.snapshot_state_json()?;
        self.record_op("cherry-pick", &format!("cherry-pick {rev} onto {line_name}"), &before, &after)?;
        Ok(MergeResult {
            commit_oid: rec.oid,
            base_oid: Some(head_oid),
            has_conflicts: !conflicted.is_empty(),
            conflicted_paths: conflicted,
            conflict_hunks,
            auto_resolved_paths,
        })
    }

    pub fn revert(&self, line_name: &str, rev: &str) -> Result<MergeResult> {
        let mut line = self.get_line(line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        self.ensure_line_clean_for_tree_op(line_name, "reverting")?;
        let rev_oid = self
            .resolve_single_rev(Some(line_name), "main", rev)?
            .ok_or_else(|| anyhow!("cannot resolve '{rev}'"))?;
        let head_oid = line
            .layer_heads
            .get("main")
            .cloned()
            .ok_or_else(|| anyhow!("line '{line_name}' has no commits"))?;
        let before = self.snapshot_state_json()?;
        let old_heads = line.layer_heads.clone();
        let rev_c = self.get_commit(&rev_oid)?.ok_or_else(|| anyhow!("commit not found"))?;
        let parent_files = match rev_c.parents.first() {
            Some(p) => self.read_commit_files(&self.get_commit(p)?.unwrap())?,
            None => BTreeMap::new(),
        };
        let rev_files = self.read_commit_files(&rev_c)?;
        let head_files = self.read_commit_files(&self.get_commit(&head_oid)?.unwrap())?;
        // Revert = 3-way merge with base=rev_files, ours=head_files, theirs=parent_files
        let (merged, conflicted, conflict_hunks, auto_resolved_paths) =
            self.merge_file_maps(&rev_files, &head_files, &parent_files);
        let msg = format!("Revert \"{}\"", rev_c.message.lines().next().unwrap_or(&rev_oid));
        let (identity_name, identity_email) = self.global_cfg.commit_identity();
        let rec = self.create_main_commit(
            &merged,
            vec![GitOid::from_hex(&head_oid)?],
            &msg,
            &identity_name,
            &identity_email,
            None,
            None,
        )?;
        if let Some(ref_name) = &line.attached_ref {
            self.ensure_ref_admits_commit(ref_name, &rec.oid)?;
        }
        line.layer_heads.insert("main".to_string(), rec.oid.clone());
        self.sync_line_workspace_from_trees(&line, &old_heads)?;
        self.update_line_main_head(&line, &rec.oid)?;
        self.refresh_line_git(line_name)?;
        let after = self.snapshot_state_json()?;
        self.record_op("revert", &msg, &before, &after)?;
        Ok(MergeResult {
            commit_oid: rec.oid,
            base_oid: Some(head_oid),
            has_conflicts: !conflicted.is_empty(),
            conflicted_paths: conflicted,
            conflict_hunks,
            auto_resolved_paths,
        })
    }

    fn update_line_main_head(&self, line: &LineRecord, new_oid: &str) -> Result<()> {
        let now = now_unix();
        let ref_name = line.attached_ref.clone().unwrap_or_else(|| format!("refs/heads/{}", line.name));
        let unlanded = if line.name == "main" {
            Vec::new()
        } else {
            self.unlanded_paths_against_ref("refs/heads/main", new_oid)
        };
        self.db.write(|tx| {
            tx.execute(
                "UPDATE lines SET layer_heads_json = ?1, dirty_paths_json = '[]', unlanded_paths_json = ?2 WHERE name = ?3",
                params![
                    serde_json::to_string(&line.layer_heads)?,
                    serde_json::to_string(&unlanded)?,
                    line.name
                ],
            )?;
            tx.execute(
                "INSERT INTO refs(layer, name, target_oid, immutable, updated_at) VALUES('main', ?1, ?2, 0, ?3)
                 ON CONFLICT(layer, name) DO UPDATE SET target_oid=excluded.target_oid, updated_at=excluded.updated_at",
                params![ref_name, new_oid, now],
            )?;
            Ok(())
        })
    }

    /// Atomically advance `line` and its target ref from `expected_old_oid` to `new_oid` inside a
    /// single SQLite IMMEDIATE transaction. Fails without modifying the DB if either the line head
    /// or the target ref moved concurrently.
    pub(crate) fn update_line_main_head_cas(
        &self,
        line: &LineRecord,
        old_heads: &BTreeMap<String, String>,
        expected_line_oid: &str,
        expected_ref_oid: Option<&str>,
        new_oid: &str,
    ) -> Result<()> {
        let now = now_unix();
        let ref_name = line.attached_ref.clone().unwrap_or_else(|| format!("refs/heads/{}", line.name));
        let old_heads_json = serde_json::to_string(old_heads)?;
        self.db.write(|tx| {
            let cur_heads_json: String = tx
                .query_row(
                    "SELECT layer_heads_json FROM lines WHERE name = ?1",
                    params![line.name],
                    |r| r.get(0),
                )
                .map_err(|_| anyhow!("line '{}' disappeared during merge", line.name))?;
            let cur_heads: BTreeMap<String, String> =
                serde_json::from_str(&cur_heads_json).unwrap_or_default();
            let cur_line_oid = cur_heads.get("main").map(String::as_str);
            if cur_line_oid != Some(expected_line_oid) {
                bail!(
                    "target line '{}' changed concurrently: expected {}, actual {}; target untouched",
                    line.name,
                    expected_line_oid,
                    cur_line_oid.unwrap_or("<none>")
                );
            }

            let cur_ref_oid: Option<String> = {
                let mut stmt = tx.prepare(
                    "SELECT target_oid FROM refs WHERE layer = 'main' AND name = ?1",
                )?;
                let mut rows = stmt.query(params![ref_name])?;
                if let Some(r) = rows.next()? {
                    Some(r.get(0)?)
                } else {
                    None
                }
            };
            match (expected_ref_oid, cur_ref_oid.as_deref()) {
                (Some(exp_ref), Some(actual)) if actual != exp_ref => {
                    bail!(
                        "target ref '{ref_name}' changed concurrently: expected {exp_ref}, actual {actual}; target untouched"
                    );
                }
                (Some(exp_ref), None) => {
                    bail!(
                        "target ref '{ref_name}' changed concurrently: expected {exp_ref}, actual <missing>; target untouched"
                    );
                }
                (Some(exp_ref), Some(_)) => {
                    let changed = tx.execute(
                        "UPDATE refs SET target_oid = ?1, updated_at = ?2
                         WHERE layer = 'main' AND name = ?3 AND target_oid = ?4",
                        params![new_oid, now, ref_name, exp_ref],
                    )?;
                    if changed != 1 {
                        bail!(
                            "atomic CAS failed for target ref '{ref_name}' (expected {exp_ref}); target untouched"
                        );
                    }
                }
                (None, Some(actual)) => {
                    bail!(
                        "target ref '{ref_name}' changed concurrently: expected <missing>, actual {actual}; target untouched"
                    );
                }
                (None, None) => {
                    tx.execute(
                        "INSERT INTO refs(layer, name, target_oid, immutable, updated_at) VALUES('main', ?1, ?2, 0, ?3)",
                        params![ref_name, new_oid, now],
                    )?;
                }
            }

            tx.execute(
                "UPDATE lines SET layer_heads_json = ?1, dirty_paths_json = '[]', pending_from_heads_json = ?2 WHERE name = ?3",
                params![serde_json::to_string(&line.layer_heads)?, old_heads_json, line.name],
            )?;
            Ok(())
        })
    }

    // -------------------------------------------------------------------------
    // Stash (thin convenience over Ref + Commit, ADR-0004)
    // -------------------------------------------------------------------------

    pub fn stash_push(&self, line_name: &str, message: Option<&str>) -> Result<String> {
        let line = self.get_line(line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        let saved_head = line.layer_heads.get("main").cloned();
        let msg = message.unwrap_or("WIP stash").to_string();
        let created = self.commit(line_name, CommitOptions { message: msg, layer: Some("main".to_string()), ..Default::default() })?;
        let stash_oid = created[0].oid.clone();
        let stash_ref = format!("refs/stash/{}", uuid::Uuid::now_v7().simple());
        self.set_ref("main", &stash_ref, &stash_oid, false)?;
        // Restore line head back to pre-stash commit without deleting ignored build outputs
        if let Some(prev) = saved_head {
            let mut l2 = self.get_line(line_name)?.unwrap();
            let stashed_heads = l2.layer_heads.clone();
            l2.layer_heads.insert("main".to_string(), prev.clone());
            self.update_line_main_head(&l2, &prev)?;
            self.sync_line_workspace_from_trees(&l2, &stashed_heads)?;
            self.refresh_line_git(line_name)?;
        }
        Ok(stash_ref)
    }

    pub fn stash_pop(&self, line_name: &str, stash_ref: Option<&str>) -> Result<MergeResult> {
        let line = self.get_line(line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        let stashes = self.list_refs(Some("main"), Some("refs/stash/"))?;
        let chosen = match stash_ref {
            Some(r) => stashes.into_iter().find(|s| s.name == r || s.name.ends_with(r)),
            None => stashes.into_iter().max_by(|a, b| {
                a.updated_at.cmp(&b.updated_at).then_with(|| a.name.cmp(&b.name))
            }),
        }
        .ok_or_else(|| anyhow!("no stash found"))?;

        let stash_c = self
            .get_commit(&chosen.target_oid)?
            .ok_or_else(|| anyhow!("stash commit '{}' not found", chosen.target_oid))?;
        let base_files = match stash_c.parents.first() {
            Some(p) => match self.get_commit(p)? {
                Some(pc) => self.read_commit_files(&pc)?,
                None => BTreeMap::new(),
            },
            None => BTreeMap::new(),
        };
        let stash_files = self.read_commit_files(&stash_c)?;
        let head_oid = line.layer_heads.get("main").cloned();
        let head_files = match &head_oid {
            Some(h) => match self.get_commit(h)? {
                Some(hc) => self.read_commit_files(&hc)?,
                None => BTreeMap::new(),
            },
            None => BTreeMap::new(),
        };

        // Determine the exact paths touched by the stashed diff so unrelated working-tree edits
        // are never clobbered or scanned.
        let mut stash_changed: BTreeSet<String> = BTreeSet::new();
        for rel in base_files.keys().chain(stash_files.keys()) {
            let same = match (base_files.get(rel), stash_files.get(rel)) {
                (Some(a), Some(b)) => Self::flat_file_same_content(a, b),
                (None, None) => true,
                _ => false,
            };
            if !same {
                stash_changed.insert(rel.clone());
            }
        }

        let (merged, conflicted, conflict_hunks, auto_resolved_paths) =
            self.merge_file_maps(&base_files, &head_files, &stash_files);

        let root = Path::new(&line.path);
        fs::create_dir_all(root)?;
        let router = self.list_layers().ok().and_then(|ls| LayerRouter::from_layers(&ls).ok());

        let deleted_paths: BTreeSet<&str> = stash_changed
            .iter()
            .filter(|rel| !merged.contains_key(rel.as_str()))
            .map(String::as_str)
            .collect();

        // Pre-flight checks before mutating any file on disk.
        for rel in &stash_changed {
            if let Some(ref r) = router {
                let layer = r.layer_for_path(rel);
                if layer != "main" {
                    bail!(
                        "stashed path '{rel}' is now routed to layer '{layer}', not 'main'; restore it manually or drop the stash"
                    );
                }
            }
            // Check symlink ancestors for BOTH writes and deletions so remove_file can never escape the workspace.
            Self::ensure_no_symlink_ancestors(root, rel)?;

            let dst = root.join(rel);
            let meta_opt = match dst.symlink_metadata() {
                Ok(m) => Some(m),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    // ENOTDIR is allowed ONLY when an ancestor path is itself being deleted in phase 1
                    // (e.g. stash replaces regular file `d` with `d/file`).
                    let ancestor_deleted = Path::new(rel)
                        .ancestors()
                        .skip(1)
                        .filter_map(|a| a.to_str())
                        .any(|a| !a.is_empty() && deleted_paths.contains(a));
                    if ancestor_deleted {
                        None
                    } else {
                        bail!("cannot apply stashed path '{rel}' in line '{line_name}': {e}");
                    }
                }
            };

            if let Some(hf) = head_files.get(rel) {
                let already_matches_target = merged
                    .get(rel)
                    .is_some_and(|mf| Self::disk_matches_flat_file(&dst, mf));
                let both_deleted = meta_opt.is_none() && !merged.contains_key(rel);
                if !both_deleted && !Self::disk_matches_flat_file(&dst, hf) && !already_matches_target {
                    bail!(
                        "local uncommitted changes to '{rel}' in line '{line_name}' would be overwritten by stash pop; commit or stash them first"
                    );
                }
            } else if let Some(ref md) = meta_opt {
                if md.is_dir() && merged.contains_key(rel) {
                    // Replacing a directory with a regular file is safe only if every file currently
                    // inside that directory is scheduled for deletion in phase 1.
                    if !Self::dir_entries_all_in(root, &dst, &deleted_paths)? {
                        bail!(
                            "directory '{rel}' in line '{line_name}' contains files that would be overwritten by stash pop"
                        );
                    }
                } else {
                    let already_matches_target = merged
                        .get(rel)
                        .is_some_and(|mf| Self::disk_matches_flat_file(&dst, mf));
                    if !already_matches_target {
                        bail!(
                            "untracked file '{rel}' in line '{line_name}' would be overwritten by stash pop"
                        );
                    }
                }
            }
        }

        // Apply the merged stash diff directly into the working tree without creating a commit
        // or moving the line head.
        // Phase 1: remove deleted paths FIRST (handles case-only renames on case-insensitive APFS
        // and directory-to-file swaps cleanly).
        for rel in &stash_changed {
            if merged.contains_key(rel) {
                continue;
            }
            let dst = root.join(rel);
            if dst.symlink_metadata().is_ok() && !self.is_managed_cache_symlink(&dst) {
                if let Err(e) = fs::remove_file(&dst) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        return Err(e).with_context(|| {
                            format!("remove stashed deleted file {}", dst.display())
                        });
                    }
                }
                let mut cur = dst.parent();
                while let Some(dir) = cur {
                    if dir == root || !dir.starts_with(root) {
                        break;
                    }
                    if fs::remove_dir(dir).is_err() {
                        break;
                    }
                    cur = dir.parent();
                }
            }
        }
        // Phase 2: write added/modified files (including conflict-marked files).
        for rel in &stash_changed {
            if let Some(f) = merged.get(rel) {
                Self::write_flat_file(&root.join(rel), f)?;
            }
        }

        // Only drop the stash ref when the working-tree restore completed without conflicts,
        // matching Git so conflicted stashes are never silently lost. Delete directly without
        // appending a misleading `ref_delete` op_log entry (undo cannot revert uncommitted disk edits).
        if conflicted.is_empty() {
            self.db.write(|tx| {
                tx.execute(
                    "DELETE FROM refs WHERE layer = 'main' AND name = ?1",
                    params![chosen.name],
                )?;
                Ok(())
            })?;
        }

        Ok(MergeResult {
            commit_oid: head_oid.unwrap_or_default(),
            base_oid: Some(chosen.target_oid),
            has_conflicts: !conflicted.is_empty(),
            conflicted_paths: conflicted,
            conflict_hunks,
            auto_resolved_paths,
        })
    }

    fn dir_entries_all_in(root: &Path, dir: &Path, allowed: &BTreeSet<&str>) -> Result<bool> {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(cur) = stack.pop() {
            for entry in fs::read_dir(&cur)? {
                let entry = entry?;
                let p = entry.path();
                let md = fs::symlink_metadata(&p)?;
                if md.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p
                        .strip_prefix(root)
                        .ok()
                        .and_then(|r| r.to_str())
                        .map(|s| s.replace('\\', "/"));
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
        }
        impl RevsetContext for Ctx<'_> {
            fn resolve_atom(&self, atom: &str) -> Result<Vec<String>> {
                match self.repo.resolve_single_rev(self.line, self.layer, atom)? {
                    Some(oid) => Ok(vec![oid]),
                    None => bail!("unknown revision '{atom}'"),
                }
            }
            fn parents(&self, oid: &str) -> Result<Vec<String>> {
                Ok(self.repo.get_commit(oid)?.map(|c| c.parents).unwrap_or_default())
            }
            fn all_commits(&self) -> Result<Vec<String>> {
                self.repo.db.read(|conn| {
                    let mut stmt = conn.prepare("SELECT oid FROM commits WHERE layer = ?1 ORDER BY timestamp DESC")?;
                    let rows = stmt.query_map(params![self.layer], |r| r.get(0))?;
                    let mut out = Vec::new();
                    for r in rows {
                        out.push(r?);
                    }
                    Ok(out)
                })
            }
            fn conflict_commits(&self) -> Result<Vec<String>> {
                self.repo.db.read(|conn| {
                    let mut stmt = conn.prepare(
                        "SELECT oid FROM commits WHERE layer = ?1 AND has_conflicts != 0 ORDER BY timestamp DESC",
                    )?;
                    let rows = stmt.query_map(params![self.layer], |r| r.get(0))?;
                    let mut out = Vec::new();
                    for r in rows {
                        out.push(r?);
                    }
                    Ok(out)
                })
            }
            fn mine_commits(&self) -> Result<Vec<String>> {
                let expected = format!(
                    "{} <{}>",
                    self.repo.global_cfg.peer.name, self.repo.global_cfg.peer.email
                );
                let name_prefix = format!("{} <", self.repo.global_cfg.peer.name);
                let (id_name, id_email) = self.repo.global_cfg.commit_identity();
                let id_expected = format!("{id_name} <{id_email}>");
                self.repo.db.read(|conn| {
                    let mut stmt = conn.prepare(
                        "SELECT oid, author FROM commits WHERE layer = ?1 ORDER BY timestamp DESC",
                    )?;
                    let rows = stmt.query_map(params![self.layer], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?;
                    let mut out = Vec::new();
                    for r in rows {
                        let (oid, author) = r?;
                        if author == expected
                            || author == id_expected
                            || author.starts_with(&name_prefix)
                            || author == self.repo.global_cfg.peer.name
                        {
                            out.push(oid);
                        }
                    }
                    Ok(out)
                })
            }
            fn author_commits(&self, pattern: &str) -> Result<Vec<String>> {
                let needle = pattern.to_lowercase();
                self.repo.db.read(|conn| {
                    let mut stmt = conn.prepare(
                        "SELECT oid, author FROM commits WHERE layer = ?1 ORDER BY timestamp DESC",
                    )?;
                    let rows = stmt.query_map(params![self.layer], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?;
                    let mut out = Vec::new();
                    for r in rows {
                        let (oid, author) = r?;
                        if author.to_lowercase().contains(&needle) {
                            out.push(oid);
                        }
                    }
                    Ok(out)
                })
            }
            fn grep_commits(&self, pattern: &str) -> Result<Vec<String>> {
                let needle = pattern.to_lowercase();
                let mut out = Vec::new();
                for oid in self.all_commits()? {
                    if let Some(c) = self.repo.get_commit(&oid)? {
                        if c.message.to_lowercase().contains(&needle) {
                            out.push(oid);
                        }
                    }
                }
                Ok(out)
            }
            fn file_commits(&self, prefix: &str) -> Result<Vec<String>> {
                let norm = crate::history::normalize_repo_path(prefix)?;
                let mut out = Vec::new();
                for oid in self.all_commits()? {
                    if let Some(c) = self.repo.get_commit(&oid)? {
                        if self.repo.commit_touches_path_prefix(&c, &norm)? {
                            out.push(oid);
                        }
                    }
                }
                Ok(out)
            }
        }
        eval_revset(&Ctx { repo: self, line: line_name, layer }, expr)
    }

    /// Return true iff `commit` modified, added, or deleted any path equal to or under `norm_prefix`.
    /// Fast path for Git layers: walks only the target directory/file tree entry OIDs vs first parent!
    pub fn commit_touches_path_prefix(&self, commit: &CommitRecord, norm_prefix: &str) -> Result<bool> {
        let dir_prefix = format!("{norm_prefix}/");
        if self.layer_uses_git_objects(&commit.layer) {
            let cur_oid = self.resolve_git_path_oid(&commit.tree_id, norm_prefix)?;
            let parent_oid = match commit.parents.first() {
                Some(p) => match self.get_commit(p)? {
                    Some(pc) if self.layer_uses_git_objects(&pc.layer) => {
                        self.resolve_git_path_oid(&pc.tree_id, norm_prefix)?
                    }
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

    fn resolve_git_path_oid(&self, root_tree_hex: &str, norm: &str) -> Result<Option<(GitOid, u32)>> {
        let mut cur_tree = GitOid::from_hex(root_tree_hex)?;
        let segments: Vec<&str> = norm.split('/').collect();
        for (idx, seg) in segments.iter().enumerate() {
            let (kind, body) = self.pool.get_git_object(&cur_tree)?;
            if kind != GitObjKind::Tree {
                return Ok(None);
            }
            let entries = decode_git_tree(&body)?;
            let Some(entry) = entries.into_iter().find(|e| e.name == *seg) else {
                return Ok(None);
            };
            if idx + 1 == segments.len() {
                return Ok(Some((entry.oid, entry.mode)));
            }
            if entry.mode != 0o040000 {
                return Ok(None);
            }
            cur_tree = entry.oid;
        }
        Ok(None)
    }

    /// Unified revision resolver: delegates directly to `resolve_exact_rev` (supporting `@`, `HEAD`,
    /// line names, refs, OID prefixes, Change-IDs, and `^`/`~N` parent suffixes everywhere).
    /// Returns `Ok(None)` only for missing revisions; propagates storage and ambiguity errors.
    pub fn resolve_single_rev(&self, line_name: Option<&str>, layer: &str, rev: &str) -> Result<Option<String>> {
        match self.resolve_exact_rev(line_name, layer, rev) {
            Ok(oid) => Ok(Some(oid)),
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("cannot resolve revision")
                    || msg.contains("has no head commit")
                    || msg.contains("has no parent #")
                    || msg.contains("not found")
                {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }

    pub fn log(&self, line_name: Option<&str>, layer: &str, revset_expr: Option<&str>, limit: usize) -> Result<Vec<CommitRecord>> {
        let oids = match revset_expr {
            Some(expr) => self.eval_revset(line_name, layer, expr)?,
            None => {
                // Walk first-parent chain from `@`
                let mut list = Vec::new();
                let mut cur = self.resolve_single_rev(line_name, layer, "@")?;
                let mut seen = HashSet::new();
                while let Some(oid) = cur {
                    if !seen.insert(oid.clone()) || list.len() >= limit {
                        break;
                    }
                    if let Some(c) = self.get_commit(&oid)? {
                        cur = c.parents.first().cloned();
                        list.push(oid);
                    } else {
                        break;
                    }
                }
                list
            }
        };
        let mut out = Vec::new();
        for oid in oids.into_iter().take(limit) {
            if let Some(c) = self.get_commit(&oid)? {
                out.push(c);
            }
        }
        Ok(out)
    }

    pub fn blame(&self, line_name: &str, rel_path: &str) -> Result<Vec<(String, String, usize, String)>> {
        let norm = crate::history::normalize_repo_path(rel_path)?;
        let layer = self.resolve_layer_for_path(&norm, None)?;
        let head_oid = self.resolve_exact_rev(Some(line_name), &layer, "@")?;
        let res = self.blame_at(&head_oid, &norm, None)?;
        Ok(res
            .rows
            .into_iter()
            .map(|r| (short_oid(&r.oid), r.author, r.line, r.text))
            .collect())
    }

    // -------------------------------------------------------------------------
    // Operation Log & Atomic Undo (ADR-0004)
    // -------------------------------------------------------------------------

    fn snapshot_state_json(&self) -> Result<String> {
        let refs = self.list_refs(None, None)?;
        let lines = self.list_lines()?;
        Ok(serde_json::to_string(&serde_json::json!({ "refs": refs, "lines": lines }))?)
    }

    fn record_op(&self, kind: &str, summary: &str, before_json: &str, after_json: &str) -> Result<()> {
        let op_id = uuid::Uuid::now_v7().to_string();
        let now = now_unix();
        self.db.write(|tx| {
            tx.execute(
                "INSERT INTO op_log(op_id, kind, summary, before_json, after_json, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![op_id, kind, summary, before_json, after_json, now],
            )?;
            Ok(())
        })
    }

    pub fn op_log(&self, limit: usize) -> Result<Vec<OpLogEntry>> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT seq, op_id, kind, summary, created_at FROM op_log ORDER BY seq DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], |r| {
                Ok(OpLogEntry {
                    seq: r.get(0)?,
                    op_id: r.get(1)?,
                    kind: r.get(2)?,
                    summary: r.get(3)?,
                    created_at: r.get(4)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    /// Atomically undo the latest operation from `op_log` (restoring refs + lines + workspaces).
    pub fn undo(&self) -> Result<OpLogEntry> {
        self.undo_expected(None)
    }

    /// Atomically undo the latest `op_log` entry, optionally asserting `expected_op_id` inside
    /// the write transaction so parallel agents never accidentally undo a sibling's operation.
    pub fn undo_expected(&self, expected_op_id: Option<&str>) -> Result<OpLogEntry> {
        let current_heads_by_line: BTreeMap<String, BTreeMap<String, String>> = self
            .list_lines()
            .unwrap_or_default()
            .into_iter()
            .map(|l| (l.name, l.layer_heads))
            .collect();

        let (entry, lines) = self.db.write(|tx| {
            let last: Option<(i64, String, String, String, String, String, i64)> = {
                let mut stmt = tx.prepare(
                    "SELECT seq, op_id, kind, summary, before_json, after_json, created_at FROM op_log ORDER BY seq DESC LIMIT 1",
                )?;
                let mut rows = stmt.query([])?;
                if let Some(r) = rows.next()? {
                    Some((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                } else {
                    None
                }
            };
            let (seq, op_id, kind, summary, before_json, after_json, created_at) =
                last.ok_or_else(|| anyhow!("nothing to undo (op_log is empty)"))?;

            if let Some(exp) = expected_op_id {
                if op_id != exp {
                    bail!(
                        "refused undo: latest op_id is '{op_id}' ({summary}), expected '{exp}' (another workspace operated concurrently; check `layr undo --log`)"
                    );
                }
                // Guard against an in-flight concurrent `set_ref` whose ref write committed
                // before its `op_log` entry was inserted.
                if let Ok(after_snap) = serde_json::from_str::<serde_json::Value>(&after_json) {
                    if let Ok(expected_refs) = serde_json::from_value::<Vec<RefRecord>>(after_snap["refs"].clone()) {
                        let expected_map: BTreeMap<(String, String), String> = expected_refs
                            .into_iter()
                            .map(|r| ((r.layer, r.name), r.target_oid))
                            .collect();
                        let mut cur_map: BTreeMap<(String, String), String> = BTreeMap::new();
                        let mut rstmt = tx.prepare("SELECT layer, name, target_oid FROM refs")?;
                        let rrows = rstmt.query_map([], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                        })?;
                        for rr in rrows {
                            let (l, n, o) = rr?;
                            cur_map.insert((l, n), o);
                        }
                        if cur_map != expected_map {
                            bail!(
                                "refused undo: refs diverged since op '{op_id}' (concurrent ref update in progress)"
                            );
                        }
                    }
                }
            }

            let snap: serde_json::Value = serde_json::from_str(&before_json)?;
            let refs: Vec<RefRecord> = serde_json::from_value(snap["refs"].clone())?;
            let lines: Vec<LineRecord> = serde_json::from_value(snap["lines"].clone())?;

            tx.execute("DELETE FROM refs", [])?;
            for r in &refs {
                tx.execute(
                    "INSERT INTO refs(layer, name, target_oid, immutable, updated_at) VALUES(?1, ?2, ?3, ?4, ?5)",
                    params![r.layer, r.name, r.target_oid, if r.immutable { 1 } else { 0 }, r.updated_at],
                )?;
            }
            tx.execute("DELETE FROM lines", [])?;
            for l in &lines {
                tx.execute(
                    "INSERT INTO lines(name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, unlanded_paths_json, created_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        l.name,
                        l.path,
                        l.mount_kind,
                        serde_json::to_string(&l.layer_heads)?,
                        l.active_epoch as i64,
                        l.attached_ref,
                        l.change_id,
                        serde_json::to_string(&l.dirty_paths)?,
                        serde_json::to_string(&l.unlanded_paths)?,
                        l.created_at
                    ],
                )?;
            }
            tx.execute("DELETE FROM op_log WHERE seq = ?1", params![seq])?;
            Ok((OpLogEntry { seq, op_id, kind, summary, created_at }, lines))
        })?;

        for l in &lines {
            if let Some(prev_heads) = current_heads_by_line.get(&l.name) {
                self.sync_line_workspace_from_trees(l, prev_heads)?;
            } else {
                self.materialize_line_layers(l)?;
            }
            self.refresh_line_git(&l.name)?;
        }
        Ok(entry)
    }

    // -------------------------------------------------------------------------
    // Git Remote Sync (`git://`, strictly Layer("main") ONLY!)
    // -------------------------------------------------------------------------

    pub fn push_to_git_remote(&self, remote_url: &str, branch: &str) -> Result<GitOid> {
        self.push_to_git_remote_with_lease(remote_url, branch, None)
    }

    pub fn push_to_git_remote_with_lease(
        &self,
        remote_url: &str,
        branch: &str,
        expected_old_oid: Option<&GitOid>,
    ) -> Result<GitOid> {
        let ref_name = if branch.starts_with("refs/") { branch.to_string() } else { format!("refs/heads/{branch}") };
        let r = self
            .get_ref("main", &ref_name)?
            .ok_or_else(|| anyhow!("ref '{ref_name}' not found in public layer 'main'"))?;
        let oid = GitOid::from_hex(&r.target_oid)?;
        git_push_public_with_lease(&self.pool, remote_url, &oid, &ref_name, expected_old_oid)?;
        Ok(oid)
    }

    pub fn fetch_from_git_remote(&self, remote_url: &str, branch: &str) -> Result<GitOid> {
        self.fetch_from_git_remote_named(None, remote_url, branch)
    }

    /// Fetch `branch` from a Git remote, always recording `refs/remotes/<remote>/<branch>` (when
    /// `remote_name` is given) and advancing local `refs/heads/<branch>` ONLY if absent or a
    /// strict fast-forward — NEVER rewinding a local branch that is ahead or diverged.
    pub fn fetch_from_git_remote_named(
        &self,
        remote_name: Option<&str>,
        remote_url: &str,
        branch: &str,
    ) -> Result<GitOid> {
        let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        let ref_name = if branch.starts_with("refs/") {
            branch.to_string()
        } else {
            format!("refs/heads/{branch}")
        };
        let (tip, imported) = git_fetch_public(&self.pool, remote_url, &ref_name)?;
        self.index_imported_git_commits(&imported, &tip)?;
        let tip_hex = tip.to_hex();

        if let Some(rname) = remote_name {
            self.set_ref("main", &format!("refs/remotes/{rname}/{short_branch}"), &tip_hex, false)?;
        }

        let should_update_local = match self.get_ref("main", &ref_name)? {
            None => true,
            Some(existing) => {
                existing.target_oid == tip_hex || self.is_ancestor(&existing.target_oid, &tip_hex)?
            }
        };
        if should_update_local {
            self.set_ref("main", &ref_name, &tip_hex, false)?;
        }
        Ok(tip)
    }

    pub fn import_from_git_dir(&self, git_dir: &Path, ref_name: &str) -> Result<GitOid> {
        let out = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(git_dir)
            .args(["rev-parse", ref_name])
            .output()
            .context("git rev-parse")?;
        if !out.status.success() {
            bail!("git rev-parse {ref_name} failed in {}", git_dir.display());
        }
        let tip = GitOid::from_hex(std::str::from_utf8(&out.stdout)?)?;
        let imported = import_git_dir_objects(git_dir, &self.pool, &tip)?;
        self.index_imported_git_commits(&imported, &tip)?;
        self.set_ref("main", "refs/heads/main", &tip.to_hex(), false)?;
        if let Some(mut line) = self.get_line("main")? {
            line.layer_heads.insert("main".to_string(), tip.to_hex());
            self.update_line_main_head(&line, &tip.to_hex())?;
            self.materialize_line_layers(&line)?;
            self.refresh_line_git("main")?;
        }
        Ok(tip)
    }

    /// Import an existing local Git repository (`git_dir`, either a working tree or bare `.git`
    /// directory) as a `visibility = "git"` stacked access layer (ADR-0009).
    ///
    /// Detects `origin` via `git -C <git_dir> remote get-url origin` when `remote_url` is `None`,
    /// creates the Git layer, imports all objects reachable from `HEAD` into `self.pool`, indexes
    /// its commits under `layer = name`, and sets `refs/layers/<name>/heads/main` to `HEAD`.
    pub fn import_git_layer(
        &self,
        name: &str,
        patterns: Vec<String>,
        git_dir: &Path,
        remote_url: Option<String>,
    ) -> Result<(LayerRecord, String)> {
        if name == "main" || name.is_empty() {
            bail!("invalid git layer name '{name}'");
        }
        if !git_dir.exists() {
            bail!("git repository path does not exist: {}", git_dir.display());
        }

        // Resolve canonical `.git` dir (handles both working trees and bare repositories).
        let gd_out = std::process::Command::new("git")
            .arg("-C")
            .arg(git_dir)
            .args(["rev-parse", "--absolute-git-dir"])
            .output()
            .with_context(|| format!("git rev-parse --absolute-git-dir in {}", git_dir.display()))?;
        if !gd_out.status.success() {
            bail!(
                "not a valid git repository at {}: {}",
                git_dir.display(),
                String::from_utf8_lossy(&gd_out.stderr).trim()
            );
        }
        let resolved_git_dir = PathBuf::from(String::from_utf8_lossy(&gd_out.stdout).trim());

        // Resolve HEAD commit OID before creating layer metadata.
        let head_out = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&resolved_git_dir)
            .args(["rev-parse", "--verify", "HEAD"])
            .output()
            .with_context(|| format!("git rev-parse HEAD in {}", git_dir.display()))?;
        if !head_out.status.success() {
            bail!(
                "git rev-parse HEAD failed in {}: {}",
                git_dir.display(),
                String::from_utf8_lossy(&head_out.stderr).trim()
            );
        }
        let tip = GitOid::from_hex(std::str::from_utf8(&head_out.stdout)?)?;

        // Detect `origin` remote URL when not explicitly supplied.
        let resolved_remote = match remote_url {
            Some(url) if !url.trim().is_empty() => Some(url),
            _ => {
                let rem_out = std::process::Command::new("git")
                    .arg("-C")
                    .arg(git_dir)
                    .args(["remote", "get-url", "origin"])
                    .output()
                    .ok();
                rem_out.and_then(|o| {
                    if o.status.success() {
                        let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                        if s.is_empty() { None } else { Some(s) }
                    } else {
                        None
                    }
                })
            }
        };

        let layer = self.create_git_layer(name, patterns, resolved_remote)?;

        // Import all reachable canonical Git objects (commits, trees, blobs) into `self.pool`.
        let _imported = import_git_dir_objects(&resolved_git_dir, &self.pool, &tip)?;

        // Index all commits reachable from HEAD under `layer = name` (including any already in pool).
        let rev_list = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&resolved_git_dir)
            .args(["rev-list", &tip.to_hex()])
            .output()
            .with_context(|| format!("git rev-list in {}", git_dir.display()))?;
        if !rev_list.status.success() {
            bail!(
                "git rev-list failed in {}: {}",
                git_dir.display(),
                String::from_utf8_lossy(&rev_list.stderr).trim()
            );
        }
        let mut commit_oids = Vec::new();
        for line in String::from_utf8_lossy(&rev_list.stdout).lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                commit_oids.push(GitOid::from_hex(trimmed)?);
            }
        }
        if !commit_oids.contains(&tip) {
            commit_oids.push(tip);
        }
        self.index_git_commits_for_layer(name, &commit_oids)?;

        let tip_hex = tip.to_hex();
        self.set_ref(name, &format!("refs/layers/{name}/heads/main"), &tip_hex, false)?;
        Ok((layer, tip_hex))
    }

    /// Push a canonical Git-backed layer (`main` or `visibility = "git"`) to its dedicated Git
    /// remote (ADR-0009). Each Git-backed layer owns an isolated commit DAG containing ONLY files
    /// routed to that layer, guaranteeing zero cross-layer leakage.
    pub fn push_layer_to_git_remote(
        &self,
        layer_name: &str,
        remote_url: &str,
        branch: &str,
    ) -> Result<GitOid> {
        if layer_name == "main" {
            return self.push_to_git_remote(remote_url, branch);
        }
        if !self.layer_uses_git_objects(layer_name) {
            bail!("layer '{layer_name}' is not git-backed (visibility must be 'git' or 'public')");
        }
        let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        let local_ref = format!("refs/layers/{layer_name}/heads/{short_branch}");
        let r = self
            .get_ref(layer_name, &local_ref)?
            .or(self.get_ref(layer_name, &format!("refs/layers/{layer_name}/heads/main"))?)
            .ok_or_else(|| anyhow!("no local ref found for git layer '{layer_name}'"))?;
        let oid = GitOid::from_hex(&r.target_oid)?;
        let remote_ref = if branch.starts_with("refs/") {
            branch.to_string()
        } else {
            format!("refs/heads/{short_branch}")
        };
        git_push_public(&self.pool, remote_url, &oid, &remote_ref)?;
        Ok(oid)
    }

    /// Fetch a canonical Git-backed upper layer (`visibility = "git"`) from its dedicated Git
    /// remote, index its commits under `layer = layer_name` (parsing any `Layr-Base:` trailer),
    /// and advance `refs/layers/<layer_name>/heads/<branch>` if absent or fast-forward.
    pub fn fetch_layer_from_git_remote(
        &self,
        layer_name: &str,
        remote_url: &str,
        branch: &str,
    ) -> Result<GitOid> {
        if layer_name == "main" {
            return self.fetch_from_git_remote(remote_url, branch);
        }
        let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        let remote_ref = if branch.starts_with("refs/") {
            branch.to_string()
        } else {
            format!("refs/heads/{short_branch}")
        };
        let (tip, imported) = git_fetch_public(&self.pool, remote_url, &remote_ref)?;
        let mut all = imported;
        if !all.contains(&tip) {
            all.push(tip);
        }
        self.index_git_commits_for_layer(layer_name, &all)?;
        let tip_hex = tip.to_hex();
        let local_ref = format!("refs/layers/{layer_name}/heads/{short_branch}");
        let should_update_local = match self.get_ref(layer_name, &local_ref)? {
            None => true,
            Some(existing) => {
                existing.target_oid == tip_hex || self.is_ancestor(&existing.target_oid, &tip_hex)?
            }
        };
        if should_update_local {
            self.set_ref(layer_name, &local_ref, &tip_hex, false)?;
        }
        Ok(tip)
    }

    /// Index a batch of canonical Git commit objects from `self.pool` into SQLite under `main`.
    pub fn index_git_commits(&self, oids: &[GitOid]) -> Result<usize> {
        self.index_git_commits_for_layer("main", oids)
    }

    /// Index a batch of canonical Git commit objects from `self.pool` into SQLite under
    /// `layer_name` (`main` or any `visibility = "git"` stacked access layer).
    pub fn index_git_commits_for_layer(&self, layer_name: &str, oids: &[GitOid]) -> Result<usize> {
        let mut seen = HashSet::with_capacity(oids.len());
        let mut rows = Vec::new();
        for &oid in oids {
            if !seen.insert(oid) {
                continue;
            }
            if let Ok((GitObjKind::Commit, raw)) = self.pool.get_git_object(&oid) {
                if let Ok(gc) = decode_git_commit(&raw) {
                    let parent_strs: Vec<String> = gc.parents.iter().map(|p| p.to_hex()).collect();
                    let parents_json = serde_json::to_string(&parent_strs)?;
                    let cid = gc.change_id.unwrap_or_else(|| format!("git-{}", oid.short()));
                    let author = format!("{} <{}>", gc.author_name, gc.author_email);
                    let on_base = if layer_name == "main" {
                        None
                    } else {
                        extract_layr_base_trailer(&gc.message)
                    };
                    rows.push((
                        oid.to_hex(),
                        cid,
                        parents_json,
                        gc.tree.to_hex(),
                        on_base,
                        author,
                        gc.message.into_bytes(),
                        gc.timestamp,
                        raw,
                    ));
                }
            }
        }
        if rows.is_empty() {
            return Ok(0);
        }
        self.db.write(|tx| {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO commits(oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, timestamp, raw_git)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10)",
            )?;
            let mut indexed = 0usize;
            for (oid_hex, cid, parents_json, tree_hex, on_base, author, msg_bytes, timestamp, raw) in &rows {
                indexed += stmt.execute(params![
                    oid_hex,
                    layer_name,
                    cid,
                    parents_json,
                    tree_hex,
                    on_base,
                    author,
                    msg_bytes,
                    timestamp,
                    raw
                ])?;
            }
            Ok(indexed)
        })
    }

    fn index_imported_git_commits(&self, oids: &[GitOid], tip: &GitOid) -> Result<()> {
        let mut all = oids.to_vec();
        if !all.contains(tip) {
            all.push(*tip);
        }
        self.index_git_commits(&all)?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Cross-Project Garbage Collection (ADR-0002)
    // -------------------------------------------------------------------------

    pub fn gc_all_projects(home: impl AsRef<Path>, grace: Duration) -> Result<GcReport> {
        let home = home.as_ref();
        let pool = ObjectPool::open(home.join("objects"))?;
        let mut live_blobs = HashSet::new();
        let mut live_git = HashSet::new();

        for pname in Self::list_projects(home)? {
            let repo = Self::open(home, &pname)?;
            repo.collect_live_objects(&mut live_blobs, &mut live_git)?;
        }
        pool.sweep_unreferenced(&live_blobs, &live_git, grace)
    }

    pub fn collect_live_objects(
        &self,
        live_blobs: &mut HashSet<ObjectId>,
        live_git: &mut HashSet<GitOid>,
    ) -> Result<()> {
        let keys = self.layer_keys().unwrap_or_default();
        self.db.read(|conn| {
            // 1. All commits referenced by any ref or line
            let mut roots: Vec<(String, String)> = Vec::new();
            {
                let mut stmt = conn.prepare("SELECT layer, target_oid FROM refs")?;
                for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                    roots.push(row?);
                }
            }
            {
                let mut stmt = conn.prepare("SELECT layer_heads_json FROM lines")?;
                for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                    if let Ok(map) = serde_json::from_str::<BTreeMap<String, String>>(&row?) {
                        for (l, oid) in map {
                            roots.push((l, oid));
                        }
                    }
                }
            }
            let mut visited = HashSet::new();
            let mut stack = roots;
            while let Some((layer, oid)) = stack.pop() {
                if !visited.insert((layer.clone(), oid.clone())) {
                    continue;
                }
                if let Some(c) = self.get_commit(&oid)? {
                    for p in &c.parents {
                        stack.push((layer.clone(), p.clone()));
                    }
                    if self.layer_uses_git_objects(&layer) || c.oid.len() == 40 {
                        if let Ok(go) = GitOid::from_hex(&c.oid) {
                            live_git.insert(go);
                        }
                        if let Ok(gt) = GitOid::from_hex(&c.tree_id) {
                            collect_git_tree_oids(&self.pool, &gt, live_git);
                        }
                    } else {
                        if let Ok(po) = ObjectId::from_hex(&c.oid) {
                            live_blobs.insert(po);
                        }
                        if let Ok(pt) = ObjectId::from_hex(&c.tree_id) {
                            live_blobs.insert(pt);
                            if let Some(key) = keys.get(&layer) {
                                if let Ok(raw) = self.pool.get_private_object(key, &layer, "tree", &pt) {
                                    if let Ok(tree) = Tree::decode(&raw) {
                                        for e in tree.entries.values() {
                                            if let Some(bid) = e.object_id {
                                                live_blobs.insert(bid);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // 2. Cache trees & action cache
            {
                let mut stmt = conn.prepare("SELECT tree_id FROM cache_entries")?;
                for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                    if let Ok(tid) = ObjectId::from_hex(&row?) {
                        collect_cache_tree_oids(&self.pool, &tid, live_blobs);
                    }
                }
            }
            {
                let mut stmt = conn.prepare("SELECT object_id FROM action_cache")?;
                for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                    if let Ok(oid) = ObjectId::from_hex(&row?) {
                        live_blobs.insert(oid);
                    }
                }
            }
            // 3. Attachment blobs
            {
                let mut stmt = conn.prepare("SELECT blobs_json FROM attachments")?;
                for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                    if let Ok(list) = serde_json::from_str::<Vec<String>>(&row?) {
                        for s in list {
                            if let Ok(oid) = ObjectId::from_hex(&s) {
                                live_blobs.insert(oid);
                            }
                        }
                    }
                }
            }
            Ok(())
        })
    }
}

fn collect_git_tree_oids(pool: &ObjectPool, oid: &GitOid, out: &mut HashSet<GitOid>) {
    if !out.insert(*oid) {
        return;
    }
    if let Ok((GitObjKind::Tree, raw)) = pool.get_git_object(oid) {
        if let Ok(entries) = decode_git_tree(&raw) {
            for e in entries {
                if e.is_dir() {
                    collect_git_tree_oids(pool, &e.oid, out);
                } else {
                    out.insert(e.oid);
                }
            }
        }
    }
}

fn collect_cache_tree_oids(pool: &ObjectPool, id: &ObjectId, out: &mut HashSet<ObjectId>) {
    if !out.insert(*id) {
        return;
    }
    if let Ok(raw) = pool.get_blob(id) {
        if let Ok(tree) = Tree::decode(&raw) {
            for e in tree.entries.values() {
                if let Some(sub) = e.object_id {
                    if e.kind == EntryKind::Dir {
                        collect_cache_tree_oids(pool, &sub, out);
                    } else {
                        out.insert(sub);
                    }
                }
            }
        }
    }
}

fn extract_layr_base_trailer(message: &str) -> Option<String> {
    for line in message.lines().rev() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Layr-Base:") {
            let candidate = rest.trim();
            if GitOid::from_hex(candidate).is_ok() {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

fn normalize_pin_glob(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    while let Some(rest) = s.strip_prefix('/') {
        s = rest.to_string();
    }
    while s.ends_with('/') {
        s.pop();
    }
    s
}

pub fn short_oid(s: &str) -> String {
    s.chars().take(10).collect()
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn record_symlink_cache_scope(
    link_path: &Path,
    raw_caches: &Path,
    canon_caches: &Path,
    out: &mut HashSet<String>,
) -> Result<()> {
    let meta = match fs::symlink_metadata(link_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("stat {}", link_path.display())),
    };
    if !meta.file_type().is_symlink() {
        return Ok(());
    }
    let raw_target = match fs::read_link(link_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("read_link {}", link_path.display())),
    };
    let resolved = if raw_target.is_absolute() {
        raw_target
    } else {
        link_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(raw_target)
    };
    let lexical = normalize_lexical_path(&resolved);
    let canon = fs::canonicalize(&resolved).ok();

    let extract_scope = |p: &Path, base: &Path| -> Option<String> {
        let rel = p.strip_prefix(base).ok()?;
        match rel.components().next() {
            Some(std::path::Component::Normal(seg)) => Some(seg.to_string_lossy().to_string()),
            _ => None,
        }
    };

    if let Some(scope) = extract_scope(&lexical, raw_caches)
        .or_else(|| extract_scope(&lexical, canon_caches))
        .or_else(|| canon.as_deref().and_then(|c| extract_scope(c, canon_caches)))
    {
        out.insert(scope);
    }
    Ok(())
}

fn scan_workspace_cache_symlinks(
    dir: &Path,
    raw_caches: &Path,
    canon_caches: &Path,
    out: &mut HashSet<String>,
) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("scan workspace {}", dir.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("read entry in {}", dir.display()))?;
        let fname = entry.file_name();
        if fname.to_string_lossy() == ".git" {
            continue;
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
        };
        if meta.file_type().is_symlink() {
            record_symlink_cache_scope(&path, raw_caches, canon_caches, out)?;
        } else if meta.is_dir() {
            scan_workspace_cache_symlinks(&path, raw_caches, canon_caches, out)?;
        }
    }
    Ok(())
}
