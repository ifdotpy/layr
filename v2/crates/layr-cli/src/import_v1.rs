//! Non-destructive migrator from Layr v1 (`LAYR_ROOT`) stores or Git repositories
//! into Layr v2 (`~/.layr`).
//!
//! Strictly READ-ONLY on the source v1 store — opens `layr.sqlite` with
//! `SQLITE_OPEN_READ_ONLY` and never mutates, deletes, or locks v1 files.

use crate::context::CliCtx;
use anyhow::{anyhow, bail, Context, Result};
use layr_cache::{CacheManager, PlatformKey};
use layr_core::{
    collect_commit_history, collect_snapshot_objects, import_git_objects_batch, short_oid,
    CacheDecl, CacheSyncPolicy, CheckDecl, GlobalConfig, ProtectDecl, RemotePolicyConfig, Repo,
    SyncMode,
};
use layr_objects::{git_hash, reflink_file, GitObjKind, GitOid};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_RECENT_LINE_DAYS: i64 = 14;
const SKIP_DIR_NAMES: &[&str] = &[
    ".git",
    ".layr-git",
    ".layr-times",
    "target",
    "node_modules",
    "out",
    "artifacts",
    "chromium",
    "__pycache__",
];

#[derive(clap::Args, Clone, Debug)]
pub struct MigrateV1Options {
    pub path: PathBuf,
    #[arg(long = "project-name")]
    pub project_name: Option<String>,
    #[arg(long, value_delimiter = ',')]
    pub lines: Vec<String>,
    #[arg(long)]
    pub all_lines: bool,
    #[arg(long, default_value_t = 50_000)]
    pub history_depth: usize,
    #[arg(long)]
    pub skip_caches: bool,
    #[arg(long)]
    pub skip_packs: bool,
    #[arg(long)]
    pub no_materialize: bool,
    #[arg(long)]
    pub verify: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct MigratedLineReport {
    pub name: String,
    pub commit_oid: String,
    pub dirty_files_copied: usize,
    pub path: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct MigrateV1Report {
    pub project: String,
    pub source: String,
    pub main_oid: Option<String>,
    pub commits_indexed: usize,
    pub objects_imported: usize,
    pub packfiles_reflinked: usize,
    pub lines_migrated: Vec<MigratedLineReport>,
    pub tags_migrated: usize,
    pub checks_migrated: Vec<String>,
    pub remotes_migrated: Vec<(String, String)>,
    pub caches_migrated: Vec<String>,
    pub verified_files: Option<usize>,
    pub elapsed_ms: u64,
}

struct V1Target {
    project_name: String,
    git_dir: PathBuf,
    layr_sqlite: Option<PathBuf>,
    lines_dir: Option<PathBuf>,
    is_v1_store: bool,
}

struct V1LineRow {
    name: String,
    head_state: String,
    head_display: Option<String>,
    time_ms: i64,
}

struct V1Metadata {
    lines: Vec<V1LineRow>,
    config: BTreeMap<String, String>,
    tags: Vec<(String, Option<String>)>,
    git_map: BTreeMap<String, String>,
}

/// Migrate a Layr v1 store (`<v1_root>/projects/<project>`) or bare/non-bare Git directory
/// into Layr v2 without modifying or locking the source.
pub fn cmd_migrate_v1(ctx: &CliCtx, opts: MigrateV1Options) -> Result<()> {
    let targets = discover_v1_targets(&opts.path, opts.project_name.as_deref())?;
    if targets.is_empty() {
        bail!(
            "no migratable Layr v1 project or Git repository found at {}",
            opts.path.display()
        );
    }

    let mut reports = Vec::new();
    for target in targets {
        let report = migrate_one_target(ctx, &target, &opts)?;
        reports.push(report);
    }

    if ctx.json {
        ctx.emit_json(&reports)?;
    } else {
        for r in &reports {
            println!(
                "Migrated project '{}' from {} in {} ms",
                r.project, r.source, r.elapsed_ms
            );
            println!(
                "  main:      {}",
                r.main_oid
                    .as_deref()
                    .map(short_oid)
                    .unwrap_or_else(|| "empty".into())
            );
            println!(
                "  history:   {} commits indexed, {} objects imported, {} packfiles reflinked",
                r.commits_indexed, r.objects_imported, r.packfiles_reflinked
            );
            println!("  lines ({}):", r.lines_migrated.len());
            for l in &r.lines_migrated {
                println!(
                    "    - {:<32} {} (dirty={}, path={})",
                    l.name,
                    short_oid(&l.commit_oid),
                    l.dirty_files_copied,
                    l.path
                );
            }
            if !r.checks_migrated.is_empty() {
                println!("  checks:    {}", r.checks_migrated.join(", "));
            }
            if !r.remotes_migrated.is_empty() {
                for (name, url) in &r.remotes_migrated {
                    println!("  remote:    {name} -> {url}");
                }
            }
            if !r.caches_migrated.is_empty() {
                println!("  caches:    {}", r.caches_migrated.join(", "));
            }
            if let Some(n) = r.verified_files {
                println!("  verified:  PASS ({n} files match v1 main 100% by canonical Git SHA-1)");
            }
        }
    }
    Ok(())
}

fn migrate_one_target(
    ctx: &CliCtx,
    target: &V1Target,
    opts: &MigrateV1Options,
) -> Result<MigrateV1Report> {
    let started = Instant::now();
    let repo = Repo::init(&ctx.home, &target.project_name)?;
    let all_refs = list_git_refs(&target.git_dir)?;

    let v1_meta = match (&target.layr_sqlite, target.is_v1_store) {
        (Some(db_path), true) => {
            // Never silently degrade a Layr v1 store to plain Git when meta/db/layr.sqlite is
            // missing or unreadable (e.g. root-owned mode 0700).
            if let Err(e) = fs::File::open(db_path) {
                bail!(
                    "cannot read Layr v1 database {}: {e}; refusing to silently degrade to plain Git (fix permissions or run with read access to the v1 store)",
                    db_path.display()
                );
            }
            Some(read_v1_sqlite_metadata(db_path)?)
        }
        (Some(db_path), false) if db_path.is_file() => Some(read_v1_sqlite_metadata(db_path)?),
        (None, true) => {
            bail!(
                "Layr v1 store detected for project '{}' without readable meta/db/layr.sqlite; refusing to silently degrade to plain Git",
                target.project_name
            );
        }
        _ => None,
    };

    // 1. Resolve which lines + commits to migrate.
    let mut selected_lines: Vec<(String, GitOid)> = Vec::new();
    let mut seen_line_names = BTreeSet::new();

    if let Some(ref meta) = v1_meta {
        let wanted_filter: HashSet<String> = opts.lines.iter().cloned().collect();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let recent_cutoff_ms = now_ms - (DEFAULT_RECENT_LINE_DAYS * 86_400 * 1000);
        let non_hidden_count = meta
            .lines
            .iter()
            .filter(|l| !l.name.starts_with('.'))
            .count();

        for row in &meta.lines {
            if row.name.starts_with('.') {
                continue;
            }
            let include = if !wanted_filter.is_empty() {
                wanted_filter.contains(&row.name) || row.name == "main"
            } else if opts.all_lines || non_hidden_count <= 12 {
                true
            } else {
                row.name == "main" || row.time_ms >= recent_cutoff_ms
            };
            if !include || !seen_line_names.insert(row.name.clone()) {
                continue;
            }
            if let Some(oid) = resolve_v1_line_git_oid(&target.git_dir, &all_refs, meta, row) {
                selected_lines.push((row.name.clone(), oid));
            }
        }
    }

    // Plain Git repository fallback ONLY when the source is not a Layr v1 store.
    if selected_lines.is_empty() && !target.is_v1_store {
        for (ref_name, sha) in &all_refs {
            if let Some(branch) = ref_name.strip_prefix("refs/heads/") {
                if let Ok(oid) = GitOid::from_hex(sha) {
                    if seen_line_names.insert(branch.to_string()) {
                        selected_lines.push((branch.to_string(), oid));
                    }
                }
            }
        }
    }
    if !seen_line_names.contains("main") {
        if target.is_v1_store {
            if let Some(oid) = resolve_git_rev(&target.git_dir, "refs/heads/main") {
                selected_lines.insert(0, ("main".to_string(), oid));
                seen_line_names.insert("main".to_string());
            } else {
                bail!(
                    "Layr v1 store for project '{}' has no resolvable 'main' line in meta/db/layr.sqlite or refs/heads/main; refusing to guess from remote tracking refs",
                    target.project_name
                );
            }
        } else if let Some(oid) = resolve_git_rev(&target.git_dir, "refs/heads/main")
            .or_else(|| resolve_git_rev(&target.git_dir, "refs/remotes/github/main"))
            .or_else(|| resolve_git_rev(&target.git_dir, "HEAD"))
        {
            selected_lines.insert(0, ("main".to_string(), oid));
            seen_line_names.insert("main".to_string());
        }
    }
    // Ensure `main` is first.
    selected_lines.sort_by_key(|(name, _)| if name == "main" { 0 } else { 1 });

    let main_oid = selected_lines
        .iter()
        .find(|(n, _)| n == "main")
        .or_else(|| selected_lines.first())
        .map(|(_, oid)| *oid);

    // 2. Collect snapshot objects (commit + trees + blobs) for every migrated line tip
    //    plus historical commit objects up to `history_depth`, and stream them in ONE
    //    `git cat-file --batch` pipe!
    let mut object_oids: Vec<GitOid> = Vec::new();
    let mut tip_hexes: Vec<String> = Vec::new();
    let mut unique_tips = BTreeSet::new();

    for (_, oid) in &selected_lines {
        let hex = oid.to_hex();
        if unique_tips.insert(hex.clone()) {
            let snap = collect_snapshot_objects(&target.git_dir, &hex)
                .with_context(|| format!("collect snapshot objects for {hex}"))?;
            object_oids.extend(snap);
            tip_hexes.push(hex);
        }
    }

    let commit_history = if !tip_hexes.is_empty() && opts.history_depth > 0 {
        collect_commit_history(&target.git_dir, &tip_hexes, opts.history_depth)?
    } else {
        Vec::new()
    };
    object_oids.extend(commit_history.iter().copied());

    let imported_oids = import_git_objects_batch(&target.git_dir, &repo.pool, &object_oids)?;

    // 3. Index all imported historical commits in ONE SQLite transaction.
    let mut commit_set: Vec<GitOid> = commit_history;
    for (_, oid) in &selected_lines {
        commit_set.push(*oid);
    }
    let commits_indexed = repo.index_git_commits(&commit_set)?;

    // 4. Reflink historical Git packfiles (`objects/pack/*`) and pack any reachable unpacked loose
    //    objects into `<v2-project>/git-packs/pack/` so native `.git/` in every v2 line is 100%
    //    self-contained with full historical commit/tree access and zero disk duplication!
    let packfiles_reflinked = if !opts.skip_packs {
        reflink_git_packfiles(&target.git_dir, &repo.git_packs_dir(), &tip_hexes)?
    } else {
        0
    };

    // 5. Register refs + tags.
    if let Some(oid) = main_oid {
        repo.set_ref("main", "refs/heads/main", &oid.to_hex(), false)?;
    }
    for (name, oid) in &selected_lines {
        if name != "main" {
            let _ = repo.set_ref("main", &format!("refs/heads/{name}"), &oid.to_hex(), false);
        }
    }
    let mut tags_migrated = 0usize;
    if let Some(ref meta) = v1_meta {
        for (tag_name, display_opt) in &meta.tags {
            if let Some(display) = display_opt {
                if let Some(sha) = all_refs.get(&format!("refs/layr/states/{display}")) {
                    let full = if tag_name.starts_with("refs/tags/") {
                        tag_name.clone()
                    } else {
                        format!("refs/tags/{tag_name}")
                    };
                    if repo.set_ref("main", &full, sha, true).is_ok() {
                        tags_migrated += 1;
                    }
                }
            }
        }
    }

    // 6. Create/update v2 lines + preserve uncommitted dirty files from v1 line working dirs.
    let mut lines_migrated = Vec::new();
    for (name, oid) in &selected_lines {
        let hex = oid.to_hex();
        let line = if name == "main" {
            let mut l = repo.get_line("main")?.ok_or_else(|| anyhow!("missing main line"))?;
            l.layer_heads.insert("main".into(), hex.clone());
            repo.db.write(|tx| {
                tx.execute(
                    "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'main'",
                    rusqlite::params![serde_json::to_string(&l.layer_heads)?],
                )?;
                Ok(())
            })?;
            l
        } else if let Some(mut existing) = repo.get_line(name)? {
            existing.layer_heads.insert("main".into(), hex.clone());
            repo.db.write(|tx| {
                tx.execute(
                    "UPDATE lines SET layer_heads_json = ?1 WHERE name = ?2",
                    rusqlite::params![serde_json::to_string(&existing.layer_heads)?, name],
                )?;
                Ok(())
            })?;
            existing
        } else {
            // Create line DB record pointing directly at `oid` (without forcing materialization if `--no-materialize`).
            let path = repo.project_dir.join("lines").join(name);
            fs::create_dir_all(&path)?;
            let mut heads = BTreeMap::new();
            heads.insert("main".to_string(), hex.clone());
            let now = layr_core::now_unix();
            let change_id = format!("chg-{}", uuid::Uuid::now_v7().simple());
            let attached_ref = format!("refs/heads/{name}");
            repo.db.write(|tx| {
                tx.execute(
                    "INSERT INTO lines(name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, storage_id, is_attached, created_at)
                     VALUES(?1, ?2, 'native', ?3, 0, ?4, ?5, '[]', ?6, 0, ?7)",
                    rusqlite::params![name, path.to_string_lossy().to_string(), serde_json::to_string(&heads)?, attached_ref, change_id, layr_core::Repo::new_line_storage_id(), now],
                )?;
                Ok(())
            })?;
            repo.get_line(name)?
                .ok_or_else(|| anyhow!("failed to read created line '{name}'"))?
        };

        let mut dirty_copied = 0usize;
        if !opts.no_materialize {
            repo.materialize_line_layers(&line)?;
            let _ = repo.refresh_line_git(&line.name);

            if let Some(ref v1_lines_root) = target.lines_dir {
                let v1_line_dir = v1_lines_root.join(name);
                if v1_line_dir.is_dir() {
                    dirty_copied =
                        copy_v1_dirty_files(&v1_line_dir, Path::new(&line.path)).unwrap_or(0);
                }
            }
        }

        lines_migrated.push(MigratedLineReport {
            name: line.name,
            commit_oid: hex,
            dirty_files_copied: dirty_copied,
            path: line.path,
        });
    }

    // 7. Migrate project config (checks, protected branches, remotes, caches).
    let mut rcfg = repo.load_project_local_config().unwrap_or_default();
    let mut gcfg = GlobalConfig::load_or_init(&ctx.home)?;
    let mut checks_migrated = Vec::new();
    let mut remotes_migrated = Vec::new();
    let mut caches_migrated = Vec::new();

    if let Some(ref meta) = v1_meta {
        for (k, raw_val) in &meta.config {
            let val_str = parse_v1_json_string(raw_val);
            if let Some(check_name) = k.strip_prefix("check.") {
                if !check_name.is_empty() && !val_str.is_empty() {
                    let normalized_cmd = strip_v1_env_prefix(&val_str);
                    rcfg.checks.insert(
                        check_name.to_string(),
                        CheckDecl {
                            command: normalized_cmd,
                            save_caches: false,
                            peer: None,
                            inputs: Vec::new(),
                        },
                    );
                    checks_migrated.push(check_name.to_string());
                }
            } else if k == "protect" {
                // Layr v1 format: {"main":{"check":["unit",...],"rewrite":"admin","update":"maintainer"}}
                if let Ok(map) = serde_json::from_str::<BTreeMap<String, serde_json::Value>>(raw_val) {
                    for (branch, obj) in map {
                        let req_checks: Vec<String> = obj
                            .get("check")
                            .or_else(|| obj.get("checks"))
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|x| x.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let require_approval = obj
                            .get("require_approval")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let ref_name = if branch.starts_with("refs/") {
                            branch.clone()
                        } else {
                            format!("refs/heads/{branch}")
                        };
                        let _ = repo.protect_ref(&ref_name, req_checks.clone(), require_approval);
                        rcfg.protect.insert(
                            branch,
                            ProtectDecl {
                                checks: req_checks,
                                require_approval,
                            },
                        );
                    }
                }
            } else if k == "checks.lines" {
                if let Ok(map) = serde_json::from_str::<BTreeMap<String, Vec<String>>>(raw_val) {
                    for (branch, req_checks) in map {
                        if !req_checks.is_empty() {
                            let ref_name = if branch.starts_with("refs/") {
                                branch.clone()
                            } else {
                                format!("refs/heads/{branch}")
                            };
                            let _ = repo.protect_ref(&ref_name, req_checks.clone(), false);
                            rcfg.protect.insert(
                                branch,
                                ProtectDecl {
                                    checks: req_checks,
                                    require_approval: false,
                                },
                            );
                        }
                    }
                }
            } else if let Some(rest) = k.strip_prefix("cloud.remote.").or_else(|| k.strip_prefix("remote.")) {
                if let Some(rname) = rest.strip_suffix(".url") {
                    if !rname.is_empty() && !val_str.is_empty() && !val_str.contains("store-move") {
                        let is_git_url = val_str.starts_with("git@")
                            || val_str.starts_with("ssh://")
                            || val_str.ends_with(".git")
                            || val_str.contains("github.com");
                        let safe_url = if is_git_url {
                            val_str.clone()
                        } else {
                            rewrite_s3_v2_prefix(&val_str, &target.project_name)
                        };
                        gcfg.remotes.insert(
                            rname.to_string(),
                            RemotePolicyConfig {
                                url: safe_url.clone(),
                                priority: if safe_url.starts_with("s3://") {
                                    20
                                } else if is_git_url {
                                    80
                                } else {
                                    50
                                },
                                caches: if is_git_url {
                                    CacheSyncPolicy::Never
                                } else {
                                    CacheSyncPolicy::OnDemand
                                },
                                layers: vec!["main".to_string()],
                                peer_id: None,
                                auth_token: None,
                                sync: SyncMode::Manual,
                            },
                        );
                        remotes_migrated.push((rname.to_string(), safe_url));
                    }
                }
            } else if k == layr_core::git_remotes::GIT_ORIGIN_KEY {
                if layr_core::git_remotes::origin_setting_ok(&val_str) {
                    rcfg.git.origin = Some(val_str.clone());
                }
            } else if k == "regenerable" {
                if let Ok(paths) = serde_json::from_str::<Vec<String>>(raw_val) {
                    for rel in paths {
                        let clean = rel.trim().trim_matches('/').to_string();
                        if clean.is_empty() {
                            continue;
                        }
                        let adapter = if clean == "target" || clean.ends_with("/target") {
                            "cargo"
                        } else if clean == "node_modules" || clean.ends_with("/node_modules") {
                            "npm"
                        } else {
                            "none"
                        };
                        let cname = clean.replace('/', "-");
                        rcfg.caches.entry(cname).or_insert_with(|| CacheDecl {
                            path: clean,
                            adapter: adapter.to_string(),
                            history: 3,
                            limit_gb: 100,
                        });
                    }
                }
            } else if let Some(rest) = k.strip_prefix("overlay.cache.") {
                if let Some(cname) = rest.strip_suffix(".folder") {
                    let clean = val_str.trim().trim_matches('/').to_string();
                    if !cname.is_empty() && !clean.is_empty() {
                        let adapter = if clean == "target" || clean.ends_with("/target") {
                            "cargo"
                        } else if clean == "node_modules" || clean.ends_with("/node_modules") {
                            "npm"
                        } else {
                            "none"
                        };
                        rcfg.caches.entry(cname.to_string()).or_insert_with(|| CacheDecl {
                            path: clean,
                            adapter: adapter.to_string(),
                            history: 3,
                            limit_gb: 100,
                        });
                    }
                }
            }
        }
    }

    // Also import Git remotes from `<v1_git>/config` (e.g., `github` -> `occam-tech/attar`)!
    for (rname, url) in parse_git_config_remotes(&target.git_dir) {
        if !gcfg.remotes.contains_key(&rname) {
            gcfg.remotes.insert(
                rname.clone(),
                RemotePolicyConfig {
                    url: url.clone(),
                    priority: 80,
                    caches: CacheSyncPolicy::Never,
                    layers: vec!["main".to_string()],
                    peer_id: None,
                    auth_token: None,
                    sync: SyncMode::Manual,
                },
            );
            remotes_migrated.push((rname, url));
        }
    }

    // 8. Optionally migrate warm cache directories from v1 `lines/main/`.
    if !opts.skip_caches {
        if let (Some(v1_lines_root), Some(oid)) = (&target.lines_dir, main_oid) {
            let v1_main = v1_lines_root.join("main");
            let main_hex = oid.to_hex();
            for (cname, rel_path, adapter) in [
                ("cargo-target", "target", "cargo"),
                ("artifacts", "artifacts", "none"),
                ("node-modules", "node_modules", "npm"),
            ] {
                let candidate = v1_main.join(rel_path);
                if candidate.is_dir() && dir_is_non_empty(&candidate) {
                    rcfg.caches
                        .entry(cname.to_string())
                        .or_insert_with(|| CacheDecl {
                            path: rel_path.to_string(),
                            adapter: adapter.to_string(),
                            history: 3,
                            limit_gb: 100,
                        });
                    let plat = PlatformKey::for_adapter(adapter);
                    if CacheManager::save_cache(&repo, &main_hex, cname, &candidate, adapter, &plat)
                        .is_ok()
                    {
                        caches_migrated.push(cname.to_string());
                    }
                }
            }
        }
    }

    repo.save_repo_config(&rcfg)?;
    gcfg.save(&ctx.home)?;
    // The lines were made before `git.origin` was saved: give their `.git/config` the remotes now.
    let _ = repo.sync_all_line_git_remotes();

    // 9. Cryptographic parity verification (`--verify`): compare every file in v1 `main` Git tree
    //    against v2 `main` Git tree in `ObjectPool`.
    let verified_files = if opts.verify {
        let Some(oid) = main_oid else {
            bail!(
                "--verify failed for project '{}': no main commit was migrated",
                target.project_name
            );
        };
        let count = verify_tree_parity(&target.git_dir, &repo, &oid)?;
        Some(count)
    } else {
        None
    };

    Ok(MigrateV1Report {
        project: target.project_name.clone(),
        source: target.git_dir.display().to_string(),
        main_oid: main_oid.map(|o| o.to_hex()),
        commits_indexed,
        objects_imported: imported_oids.len(),
        packfiles_reflinked,
        lines_migrated,
        tags_migrated,
        checks_migrated,
        remotes_migrated,
        caches_migrated,
        verified_files,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn discover_v1_targets(root: &Path, filter: Option<&str>) -> Result<Vec<V1Target>> {
    let mut out = Vec::new();

    // Case A: `<root>/projects/<name>` (standard Layr v1 store layout!)
    let projects_dir = root.join("projects");
    if projects_dir.is_dir() {
        for entry in fs::read_dir(&projects_dir)? {
            let entry = entry?;
            let pdir = entry.path();
            if !pdir.is_dir() {
                continue;
            }
            let pname = entry.file_name().to_string_lossy().to_string();
            if let Some(f) = filter {
                if pname != f {
                    continue;
                }
            }
            if let Some(git_dir) = find_git_dir_in_v1_project(&pdir) {
                let layr_sqlite = pdir.join("meta/db/layr.sqlite");
                let lines_dir = pdir.join("lines");
                let is_v1_store = pdir.join("meta").exists() || lines_dir.is_dir();
                out.push(V1Target {
                    project_name: pname,
                    git_dir,
                    layr_sqlite: if is_v1_store || layr_sqlite.is_file() {
                        Some(layr_sqlite)
                    } else {
                        None
                    },
                    lines_dir: lines_dir.is_dir().then_some(lines_dir),
                    is_v1_store,
                });
            }
        }
        return Ok(out);
    }

    // Case B: single v1 project dir or plain Git repo
    if let Some(git_dir) = find_git_dir_in_v1_project(root) {
        let pname = filter
            .map(str::to_string)
            .or_else(|| root.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_else(|| "imported".to_string());
        let layr_sqlite = root.join("meta/db/layr.sqlite");
        let lines_dir = root.join("lines");
        let is_v1_store = root.join("meta").exists();
        out.push(V1Target {
            project_name: pname,
            git_dir,
            layr_sqlite: if is_v1_store || layr_sqlite.is_file() {
                Some(layr_sqlite)
            } else {
                None
            },
            lines_dir: lines_dir.is_dir().then_some(lines_dir),
            is_v1_store,
        });
    }

    Ok(out)
}

fn find_git_dir_in_v1_project(dir: &Path) -> Option<PathBuf> {
    let candidates = [
        dir.join("git"),
        dir.join("repo.git"),
        dir.join(".git"),
        dir.join("lines/main/.git"),
        dir.to_path_buf(),
    ];
    for c in candidates {
        if c.join("HEAD").is_file() && c.join("objects").is_dir() {
            return Some(c);
        }
    }
    None
}

fn is_missing_table_err(e: &rusqlite::Error) -> bool {
    e.to_string().contains("no such table")
}

/// Strip leading Layr v1 store environment exports (`export LAYR_ROOT=... LAYR_SOCKET=... &&`)
/// when migrating a check command into Layr v2.
fn strip_v1_env_prefix(cmd: &str) -> String {
    let trimmed = cmd.trim();
    if let Some(idx) = trimmed.find("&&") {
        let head = trimmed[..idx].trim();
        let tail = trimmed[idx + 2..].trim();
        if !tail.is_empty()
            && (head.contains("LAYR_ROOT=") || head.contains("LAYR_SOCKET="))
            && head
                .split_whitespace()
                .all(|tok| tok == "export" || tok.starts_with("LAYR_ROOT=") || tok.starts_with("LAYR_SOCKET="))
        {
            return tail.to_string();
        }
    }
    trimmed.to_string()
}

fn read_v1_sqlite_metadata(db_path: &Path) -> Result<V1Metadata> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open v1 sqlite read-only: {}", db_path.display()))?;

    let mut lines = Vec::new();
    let mut stmt = conn
        .prepare(
            "SELECT l.name, l.head, s.display, COALESCE(l.time, 0)
             FROM lines l LEFT JOIN states s ON s.id = l.head
             WHERE COALESCE(l.deleted, 0) = 0
             ORDER BY CASE WHEN l.name = 'main' THEN 0 ELSE 1 END, l.time DESC",
        )
        .with_context(|| format!("query v1 lines table in {}", db_path.display()))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(V1LineRow {
                name: r.get(0)?,
                head_state: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                head_display: r.get(2)?,
                time_ms: r.get(3)?,
            })
        })
        .with_context(|| format!("read v1 lines rows in {}", db_path.display()))?;
    for r in rows {
        lines.push(r.with_context(|| format!("decode v1 line row in {}", db_path.display()))?);
    }

    // Read both unversioned keys and `@<uuidv7>` versioned project keys (choosing latest by UUIDv7).
    let mut config = BTreeMap::new();
    let mut versioned: BTreeMap<String, (String, String)> = BTreeMap::new();
    match conn.prepare("SELECT key, value FROM config WHERE value IS NOT NULL") {
        Ok(mut stmt) => {
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .with_context(|| format!("read v1 config rows in {}", db_path.display()))?;
            for row in rows {
                let (k, v) =
                    row.with_context(|| format!("decode v1 config row in {}", db_path.display()))?;
                if let Some((base, ver)) = k.rsplit_once('@') {
                    let replace = match versioned.get(base) {
                        None => true,
                        Some((prev_ver, _)) => ver > prev_ver.as_str(),
                    };
                    if replace {
                        versioned.insert(base.to_string(), (ver.to_string(), v));
                    }
                } else {
                    config.insert(k, v);
                }
            }
        }
        Err(e) if is_missing_table_err(&e) => {}
        Err(e) => return Err(e).with_context(|| format!("query v1 config table in {}", db_path.display())),
    }
    for (base, (_ver, val)) in versioned {
        config.entry(base).or_insert(val);
    }

    let mut tags = Vec::new();
    match conn.prepare(
        "SELECT t.name, s.display FROM tags t LEFT JOIN states s ON s.id = t.state WHERE COALESCE(t.deleted, 0) = 0",
    ) {
        Ok(mut stmt) => {
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                })
                .with_context(|| format!("read v1 tags rows in {}", db_path.display()))?;
            for r in rows {
                tags.push(r.with_context(|| format!("decode v1 tag row in {}", db_path.display()))?);
            }
        }
        Err(e) if is_missing_table_err(&e) => {}
        Err(e) => return Err(e).with_context(|| format!("query v1 tags table in {}", db_path.display())),
    }

    let mut git_map = BTreeMap::new();
    match conn.prepare("SELECT state, gcommit FROM git_map") {
        Ok(mut stmt) => {
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .with_context(|| format!("read v1 git_map rows in {}", db_path.display()))?;
            for row in rows {
                let (s, g) =
                    row.with_context(|| format!("decode v1 git_map row in {}", db_path.display()))?;
                git_map.insert(s, g);
            }
        }
        Err(e) if is_missing_table_err(&e) => {}
        Err(e) => return Err(e).with_context(|| format!("query v1 git_map table in {}", db_path.display())),
    }

    Ok(V1Metadata {
        lines,
        config,
        tags,
        git_map,
    })
}

fn resolve_v1_line_git_oid(
    git_dir: &Path,
    all_refs: &BTreeMap<String, String>,
    meta: &V1Metadata,
    row: &V1LineRow,
) -> Option<GitOid> {
    if let Some(ref display) = row.head_display {
        if let Some(sha) = all_refs.get(&format!("refs/layr/states/{display}")) {
            if let Ok(oid) = GitOid::from_hex(sha) {
                return Some(oid);
            }
        }
    }
    if let Some(sha) = meta.git_map.get(&row.head_state) {
        if let Ok(oid) = GitOid::from_hex(sha) {
            return Some(oid);
        }
    }
    if let Some(sha) = all_refs.get(&format!("refs/heads/{}", row.name)) {
        if let Ok(oid) = GitOid::from_hex(sha) {
            return Some(oid);
        }
    }
    if row.name == "main" {
        return resolve_git_rev(git_dir, "refs/remotes/github/main")
            .or_else(|| resolve_git_rev(git_dir, "HEAD"));
    }
    None
}

fn list_git_refs(git_dir: &Path) -> Result<BTreeMap<String, String>> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["show-ref"])
        .output()?;
    let mut map = BTreeMap::new();
    if !out.status.success() {
        return Ok(map);
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.split_whitespace();
        if let (Some(sha), Some(name)) = (parts.next(), parts.next()) {
            map.insert(name.to_string(), sha.to_string());
        }
    }
    Ok(map)
}

fn resolve_git_rev(git_dir: &Path, rev: &str) -> Option<GitOid> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["rev-parse", "--verify", &format!("{rev}^{{commit}}")])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let hex = std::str::from_utf8(&out.stdout).ok()?.trim();
    GitOid::from_hex(hex).ok()
}

fn reflink_git_packfiles(
    v1_git_dir: &Path,
    v2_packs_root: &Path,
    tip_hexes: &[String],
) -> Result<usize> {
    let dst_pack = v2_packs_root.join("pack");
    let mut count = 0usize;
    let src_pack = v1_git_dir.join("objects/pack");
    if src_pack.is_dir() {
        fs::create_dir_all(&dst_pack)?;
        for entry in fs::read_dir(&src_pack)? {
            let entry = entry?;
            let sp = entry.path();
            if !sp.is_file() {
                continue;
            }
            let dp = dst_pack.join(entry.file_name());
            if !dp.exists() {
                reflink_file(&sp, &dp)?;
                count += 1;
            }
        }
    }
    // Also pack any reachable unpacked loose objects from v1 (strictly read-only on v1!)
    // into `<v2-project>/git-packs/pack/pack-v1-loose-*` so intermediate history is 100% self-contained.
    if !tip_hexes.is_empty() {
        let mut rev_cmd = Command::new("git");
        rev_cmd
            .arg("--git-dir")
            .arg(v1_git_dir)
            .args(["rev-list", "--objects", "--unpacked"]);
        for tip in tip_hexes {
            rev_cmd.arg(tip);
        }
        if let Ok(rev_out) = rev_cmd.output() {
            if rev_out.status.success() && !rev_out.stdout.is_empty() {
                fs::create_dir_all(&dst_pack)?;
                let mut pack_cmd = Command::new("git");
                pack_cmd
                    .arg("--git-dir")
                    .arg(v1_git_dir)
                    .args([
                        "pack-objects",
                        "--quiet",
                        "--delta-base-offset",
                        &dst_pack.join("pack-v1-loose").to_string_lossy(),
                    ])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                if let Ok(mut child) = pack_cmd.spawn() {
                    if let Some(mut stdin) = child.stdin.take() {
                        use std::io::Write;
                        let _ = stdin.write_all(&rev_out.stdout);
                    }
                    if let Ok(st) = child.wait() {
                        if st.success() {
                            count += 1;
                        }
                    }
                }
            }
        }
    }
    Ok(count)
}

fn copy_v1_dirty_files(v1_dir: &Path, v2_dir: &Path) -> Result<usize> {
    let mut copied = 0usize;
    walk_dirty_diff(v1_dir, v2_dir, v1_dir, &mut copied)?;
    Ok(copied)
}

fn walk_dirty_diff(root: &Path, v2_root: &Path, cur: &Path, copied: &mut usize) -> Result<()> {
    let entries = match fs::read_dir(cur) {
        Ok(rd) => rd,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if SKIP_DIR_NAMES.contains(&name.as_str()) {
            continue;
        }
        let sp = entry.path();
        let Ok(meta) = fs::symlink_metadata(&sp) else {
            continue;
        };
        if meta.file_type().is_dir() {
            walk_dirty_diff(root, v2_root, &sp, copied)?;
        } else if meta.file_type().is_file() {
            let Ok(rel) = sp.strip_prefix(root) else {
                continue;
            };
            let dp = v2_root.join(rel);
            let needs_copy = match fs::symlink_metadata(&dp) {
                Err(_) => true,
                Ok(dmeta) if dmeta.len() != meta.len() => true,
                Ok(_) => match (fs::read(&sp), fs::read(&dp)) {
                    (Ok(a), Ok(b)) => a != b,
                    _ => false,
                },
            };
            if needs_copy {
                if let Some(parent) = dp.parent() {
                    fs::create_dir_all(parent)?;
                }
                let _ = reflink_file(&sp, &dp);
                *copied += 1;
            }
        }
    }
    Ok(())
}

fn parse_v1_json_string(raw: &str) -> String {
    serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.trim().to_string())
}

fn rewrite_s3_v2_prefix(url: &str, project: &str) -> String {
    if url.starts_with("s3://") && !url.ends_with("-v2") {
        let trimmed = url.trim_end_matches('/');
        if trimmed.ends_with(&format!("/{project}")) {
            return format!("{trimmed}-v2");
        }
        return format!("{trimmed}/v2");
    }
    url.to_string()
}

fn parse_git_config_remotes(git_dir: &Path) -> Vec<(String, String)> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["config", "--get-regexp", r"^remote\..*\.url$"])
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut remotes = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.splitn(2, ' ');
        let Some(key) = parts.next() else { continue };
        let Some(url) = parts.next() else { continue };
        if let Some(name) = key
            .strip_prefix("remote.")
            .and_then(|s| s.strip_suffix(".url"))
        {
            remotes.push((name.to_string(), url.trim().to_string()));
        }
    }
    remotes
}

fn dir_is_non_empty(dir: &Path) -> bool {
    fs::read_dir(dir)
        .ok()
        .and_then(|mut rd| rd.next())
        .is_some()
}

fn verify_tree_parity(v1_git_dir: &Path, repo: &Repo, main_oid: &GitOid) -> Result<usize> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(v1_git_dir)
        .args(["ls-tree", "-r", "-z", &main_oid.to_hex()])
        .output()
        .context("git ls-tree for verification")?;
    if !out.status.success() {
        bail!(
            "verify failed: git ls-tree returned {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let mut v1_files: BTreeMap<String, String> = BTreeMap::new();
    for record in out.stdout.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let Some(tab) = record.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = std::str::from_utf8(&record[..tab])?;
        let path = String::from_utf8_lossy(&record[tab + 1..]).to_string();
        let mut parts = meta.split_whitespace();
        let mode = parts.next().unwrap_or("");
        let kind = parts.next().unwrap_or("");
        let oid = parts.next().unwrap_or("");
        if mode == "160000" || kind != "blob" {
            continue;
        }
        v1_files.insert(path, oid.to_string());
    }

    let commit = repo
        .get_commit(&main_oid.to_hex())?
        .ok_or_else(|| anyhow!("verify failed: main commit {} missing in v2", main_oid))?;
    let tree_oid = GitOid::from_hex(&commit.tree_id)?;
    let v2_files = repo.read_git_tree_flat(&tree_oid)?;

    if v1_files.len() != v2_files.len() {
        bail!(
            "verify parity mismatch: v1 has {} files, v2 has {} files",
            v1_files.len(),
            v2_files.len()
        );
    }
    for (path, v1_blob_oid) in &v1_files {
        let Some(f) = v2_files.get(path) else {
            bail!("verify parity mismatch: missing file '{path}' in v2");
        };
        let v2_blob_oid = git_hash(GitObjKind::Blob, &f.bytes).to_hex();
        if &v2_blob_oid != v1_blob_oid {
            bail!(
                "verify parity mismatch on '{path}': v1={v1_blob_oid}, v2={v2_blob_oid}"
            );
        }
    }
    Ok(v1_files.len())
}
