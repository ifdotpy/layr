use crate::cmd_collab::{
    CacheOutcomes, cache_outcome, print_attachments, print_caches, report_missing, warm_line, warm_line_best_effort,
    warm_line_mode,
};
use crate::cmd_node::cmd_node_unmount;
use crate::cmd_surface::{CloseArgs, ForkOptions};
use crate::context::{CliCtx, canon_or, clip_chars, preview};
#[cfg(unix)]
use crate::host_vfs;
use crate::host_vfs::{
    Detach, ForkLineRequest, MountLineRequest, SwitchBaseStatus, delete_with_fskit_manifest, fskit_live_dirty_all, fskit_monitor,
    fskit_volume, has_live_vfs_control, host_health, host_try_checkpoint, host_try_fork, host_try_fsmonitor, host_try_mount_line,
    host_try_recover_line, host_try_rollback, host_try_switch_base, host_try_unmount_line, host_try_who_else_verified,
    host_unmount_checked, mount_fskit, trigger_trash_reap, write_macos_fskit_manifest,
};
use crate::jobs;
use CloseOutcome::*;
use ErrorKind::*;
use ExpectedTip::*;
use FileChangeKind::*;
use LandOutcome::{Preview, Queued};
use anyhow::{Context, Error, Result, anyhow, bail};
use clap::Args;
use layr_api::{BlameAtRev, CheckBrief, CheckpointBrief, StatusReport, WhoElseReport, WhyReport};
use layr_cache::{CacheManager, store::prepare_fuse_caches};
use layr_collab::{
    AttachmentKind, AttachmentRecord, ChangeRecord, add_note, check_non_check_gate, explain_why, list_attachments, notes_for_path,
};
use layr_core::conflict::Diff;
use layr_core::git::{FSMONITOR_OFFLINE_NOTICE, live_fsmonitor_hook, mark_index_fsmonitor_valid};
use layr_core::git_remotes::{GIT_ORIGIN_KEY, origin_setting_ok, sync_git_info_exclude};
use layr_core::repo::MergeTargetChanged;
use layr_core::{
    ArchiveCandidate, CloneProjectGuard, CommitOptions, CommitRecord, ConflictStop, FileChangeKind, FlatFile, LayerVisibility,
    LineRecord, LiveLower, MAIN_LAYER, MergeResult, OpLogEntry, RawFileAtRev, Repo, RepoConfig, UnionMerge, add_union_merges,
    format_age, new_change_id, normalize_repo_path, now_unix, path_is_within, resolve_line_git_dir, shell_quote_arg, short_oid,
};
use layr_net::{decode_box_public, find_peer_in_home, get_peer, grant_caps, open_home_peers_db};
use layr_objects::{GitObjKind, fsutil::write_file_atomic, reflink_file};
use layr_run::{GateCaches, Job, RunSpec};
use layr_vfs_core::{JournalOp, MetadataJournal, WritePolicy, overlap::fsmonitor_position};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, to_string, to_value};
use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs::{self, create_dir_all, read_dir, remove_file, symlink_metadata};
use std::io::{ErrorKind, Write};
use std::mem;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use toml::Table;

fn warn_full_scan(reason: &str) {
    eprintln!("layr: read every file of this live line: {reason}");
}

fn ckpt_dir(repo: &Repo, lr: &LineRecord) -> PathBuf {
    repo.project_dir.join("checkpoints").join(lr.storage_key())
}

fn effective_config(repo: &Repo, line: &str) -> Result<RepoConfig> {
    let p = repo.get_line(line)?.map(|l| PathBuf::from(l.path));
    repo.load_effective_config(p.as_deref())
}

fn fmt_opt_oid(oid: Option<&str>) -> String {
    oid.map(short_oid).unwrap_or_else(|| "<none>".into())
}

pub fn cmd_init(ctx: &CliCtx, name: Option<String>, from_git: Option<PathBuf>) -> Result<()> {
    let project_name = name.unwrap_or_else(|| {
        from_git
            .as_deref()
            .and_then(Path::file_name)
            .or_else(|| ctx.cwd.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".into())
    });
    // An import reserves the project: until it succeeds no command opens it, and a failure removes it.
    let guard = from_git.is_some().then(|| CloneProjectGuard::reserve(&ctx.home, &project_name)).transpose()?;
    let repo = match &guard {
        Some(g) => Repo::init_reserved(&ctx.home, &project_name, g)?,
        None => Repo::init(&ctx.home, &project_name)?,
    };
    #[cfg(target_os = "macos")]
    host_vfs::ensure_fskit_manifest(&repo)?;
    if let (Some(git_src), Some(guard)) = (from_git, guard) {
        let worktree = git_src.join(".git").try_exists()?;
        let git_dir = if worktree { resolve_line_git_dir(&git_src)? } else { git_src.clone() };
        if !git_dir.is_dir() {
            bail!("git repository not found at {}", git_src.display());
        }
        let oid = repo.import_new_project_from_git(&git_dir, "HEAD", &guard)?;
        guard.commit();
        let main_line = repo.require_line(MAIN_LAYER)?;
        let (caches, cache_warning) = warm_line_best_effort(&repo, &main_line);
        let (uncommitted, gitignored) = if worktree { scan_git_working_tree_unimported(&git_src) } else { Default::default() };
        let mut body = json!({
            "project": project_name, "path": main_line.path, "imported_oid": oid.to_hex(),
            "skipped_uncommitted": uncommitted, "skipped_gitignored": gitignored, "caches": caches,
        });
        if let Some(ref w) = cache_warning {
            body["cache_warning"] = json!(w);
        }
        return ctx.emit_or(&body, || {
            println!("Initialized Layr v2 project '{project_name}' from Git ({})\n  main line: {}", short_oid(&oid.to_hex()), main_line.path);
            print_caches(&caches);
            if let Some(w) = cache_warning {
                eprintln!("warning: imported project, but could not warm main caches: {w}");
            }
            if !uncommitted.is_empty() || !gitignored.is_empty() {
                eprintln!(
                    "warning: --from-git imported committed Git history only; local files remain in {} (not copied):",
                    git_src.display()
                );
                for (label, list) in [("uncommitted", &uncommitted), ("gitignored", &gitignored)] {
                    if !list.is_empty() {
                        eprintln!("  {label} ({}): {}", list.len(), preview(list, 10));
                    }
                }
                eprintln!(
                    "  Keep '{}' until you migrate needed local/private files (e.g. via `layr layer create private --visibility private`).",
                    git_src.display()
                );
            }
        });
    }
    let main_line = repo.require_line(MAIN_LAYER)?;
    ctx.emit_or(&json!({ "project": project_name, "path": main_line.path }), || {
        println!("Initialized Layr v2 project '{project_name}'\n  main line: {}", main_line.path);
    })
}

pub fn query_status(ctx: &CliCtx, all_overlaps: bool) -> Result<(String, StatusReport)> {
    let (repo, line) = ctx.open_repo_line()?;
    let is_live = repo.get_line(&line)?.is_some_and(|l| l.mount_kind == "fuse");
    let (own, own_gap) = if !is_live {
        (None, None)
    } else {
        match host_try_fsmonitor(&ctx.home, &repo.project, &line, "0").map(|fm| fm.live_lower()) {
            None => (None, Some("the LayrFS host did not answer for this line".to_owned())),
            Some(Ok((trees, dirty))) => (Some(LiveLower { trees, dirty: dirty.into_iter().collect() }), None),
            Some(Err(reason)) => (None, Some(reason)),
        }
    };
    // One request for every live sibling on an FSKit volume; a FUSE host answers per line. Sent
    // only when the radar asks: a clean line has no path to check.
    let all_live = OnceCell::new();
    let mut st = repo.status_with_options(
        &line,
        all_overlaps,
        |name| {
            let lr = repo.get_line(name).ok().flatten()?;
            let (lower, dirty) = match all_live.get_or_init(|| fskit_live_dirty_all(&ctx.home, &repo.project)) {
                Some(all) => {
                    let d = all.get(name)?;
                    (d.lower.clone(), d.dirty_paths.clone())
                }
                None => host_try_fsmonitor(&ctx.home, &repo.project, name, "0")?.live_lower().ok()?,
            };
            (repo.line_head_trees(&lr).ok().as_ref() == Some(&lower)).then(|| dirty.into_iter().collect())
        },
        own,
    )?;
    if let (Some(reason), Some(gap)) = (st.full_scan_reason.as_mut(), own_gap) {
        *reason = gap;
    }

    if let Some(lr) = repo.get_line(&line)? {
        if lr.mount_kind == "native" {
            check_native_view(&repo, &lr)?;
        }
        st.latest_checkpoint = load_cli_checkpoints_checked(&ckpt_dir(&repo, &lr))
            .0
            .pop()
            .map(|c| CheckpointBrief { epoch: c.epoch, label: c.label })
            .or_else(|| {
                (lr.mount_kind == "fuse" && lr.active_epoch > 0)
                    .then_some(CheckpointBrief { epoch: lr.active_epoch as u32, label: None })
            });
    }
    if let Some(head) = st.layer_heads.get(MAIN_LAYER) {
        // Keep the most recent result. A failure at the same timestamp wins.
        let mut latest = BTreeMap::new();
        for att in list_attachments(&repo, Some("commit"), Some(head), Some(AttachmentKind::Check))? {
            let p = att.payload;
            let name = p["check"].as_str().or_else(|| p["name"].as_str()).unwrap_or("unknown");
            let code = p["exit_code"].as_i64().or_else(|| {
                p["status"].as_str().map(|s| i64::from(!s.eq_ignore_ascii_case("pass") && !s.eq_ignore_ascii_case("ok")))
            });
            let rank = (att.created_at, code != Some(0));
            let entry = latest.entry(name.to_owned()).or_insert((rank, code));
            if rank > entry.0 {
                *entry = (rank, code);
            }
        }
        st.checks_at_head = latest.into_iter().map(|(name, (_, exit_code))| CheckBrief { name, exit_code }).collect();
    }

    let mut dirty = st.changes_by_layer.iter().filter(|(_, files)| !files.is_empty()).map(|(layer, _)| layer);
    let layers = (dirty.next(), dirty.next());
    if st.head_has_conflicts || st.changes_by_layer.values().flatten().any(|f| f.kind == Conflicted) {
        st.next.push("resolve conflicts, then `layr snap --amend`".into());
    } else if let (Some(a), Some(b)) = layers {
        for layer in [a, b] {
            st.next.push(format!("layr snap --layer {layer} -m \"<message>\""));
        }
    } else {
        if layers.0.is_some_and(|layer| layer == MAIN_LAYER)
            && !st.changes_by_layer[MAIN_LAYER].iter().any(|f| f.path == "layr.toml")
            && let Some(head) = st.layer_heads.get(MAIN_LAYER)
            && let Ok(cfg) = repo.load_effective_config_at_commit(Some(head))
            && st.layer_heads.iter().all(|(layer, id)| repo.is_layer_head_readable(layer, id))
        {
            let mut local = cfg.checks.iter().filter(|(_, c)| c.peer.is_none() && !c.command.trim().is_empty());
            if let Some((name, _)) = local.next() {
                if local.next().is_none()
                    && !name.is_empty()
                    && !name.starts_with('-')
                    && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
                {
                    st.next.push(format!("layr run --work --check {name}"));
                } else {
                    st.next.push(
                        "choose a local check from layr.toml or project config for `layr run --work --check <name>`".into(),
                    );
                }
            }
        }
        if layers.0.is_some() {
            st.next.push("layr snap -m \"<message>\"".into());
        }
        // `main` names the line; on the `main` line itself only the ref is the target.
        if st.base_behind > 0 {
            st.next.push(if line == MAIN_LAYER { "layr git rebase refs/heads/main" } else { "layr git rebase main" }.into());
        }
        if layers.0.is_none() && line != MAIN_LAYER && st.base_ahead > 0 {
            st.next.push("layr land --preview".into());
        }
    }
    Ok((repo.project, st))
}

/// Resolve a user/agent-supplied file path into a normalized repo-relative path.
/// Handles absolute paths inside the active line directory, subdirectory-relative paths from `ctx.cwd`,
/// and returns `Ok(None)` when the path refers to the workspace root itself (e.g. `.` or `line.path`).
pub(crate) fn resolve_cli_repo_path(ctx: &CliCtx, repo: &Repo, line_name: &str, raw: &str) -> Result<Option<String>> {
    if raw.is_empty() {
        return Ok(None);
    }
    let slash_norm = |p: &Path| normalize_repo_path(&layr_core::path_to_repo_rel(p));
    if let Ok(Some(line)) = repo.get_line(line_name) {
        let line_root = Path::new(&line.path);
        let (canon_root, canon_cwd) = (canon_or(line_root), canon_or(&ctx.cwd));
        let cwd_rel_opt = canon_cwd.strip_prefix(&canon_root).ok().filter(|r| !r.as_os_str().is_empty());

        if matches!(raw, "." | "./") {
            return cwd_rel_opt.map(slash_norm).transpose();
        }

        let p = Path::new(raw);
        if p.is_absolute() {
            // Resolve the closest existing parent, keeping deleted paths and
            // the final symlink itself relative to the workspace.
            let mut dir = if p.file_name().is_some() { p.parent().unwrap_or(p) } else { p };
            let canon_p = loop {
                match fs::canonicalize(dir) {
                    Ok(base) => break base.join(p.strip_prefix(dir)?),
                    Err(e)
                        if e.kind() == NotFound
                            && let Some(parent) = dir.parent() =>
                    {
                        dir = parent
                    }
                    Err(e) => return Err(e.into()),
                }
            };
            if let Ok(rel) = canon_p.strip_prefix(&canon_root) {
                return if rel.as_os_str().is_empty() { Ok(None) } else { Ok(Some(slash_norm(rel)?)) };
            }
            bail!("path '{raw}' is outside workspace '{}'", canon_root.display());
        } else if let Some(cwd_rel) = cwd_rel_opt {
            // Explicitly relative paths (`./foo`) always resolve lexically against `ctx.cwd`;
            // bare paths resolve against `ctx.cwd` when they don't exist at the repo root.
            let explicit_rel = raw.starts_with("./") || raw.starts_with(".\\");
            let candidate = cwd_rel.join(p);
            let (exists_cwd, exists_root) =
                (line_root.join(&candidate).symlink_metadata().is_ok(), line_root.join(p).symlink_metadata().is_ok());
            let deleted_in_cwd = !exists_cwd
                && !exists_root
                && slash_norm(&candidate).ok().is_some_and(|norm| {
                    let prefix = format!("{norm}/");
                    repo.status(&line.name).ok().is_some_and(|st| {
                        st.changes_by_layer.values().flatten().any(|f| f.path == norm || f.path.starts_with(&prefix))
                    })
                });
            if explicit_rel || (exists_cwd && !exists_root) || deleted_in_cwd {
                return Ok(Some(slash_norm(&candidate)?));
            }
        }
    } else if matches!(raw, "." | "./") {
        return Ok(None);
    }
    Ok(Some(normalize_repo_path(raw)?))
}

pub(crate) fn resolve_cli_paths(ctx: &CliCtx, repo: &Repo, line: &str, raw: &[String]) -> Result<Vec<String>> {
    raw.iter().filter_map(|p| resolve_cli_repo_path(ctx, repo, line, p).transpose()).collect()
}

/// Lines whose working files the overlap radar could not read.
const NOT_CHECKED: &str = "Overlaps not checked (folder missing, unmounted or unreadable)";

/// Overlap radar rows `(relation, sibling lines, files)`: files that overlap the same lines share a row.
fn overlap_rows(st: &StatusReport) -> Vec<(&'static str, Vec<&str>, Vec<&str>)> {
    let mut rows: Vec<(&str, Vec<&str>, Vec<&str>)> = vec![];
    let mut row_of = HashMap::new();
    for (path, siblings) in &st.overlaps {
        let saved: Vec<_> = st.unlanded_overlaps.get(path).into_iter().flatten().map(String::as_str).collect();
        // A set pays off only for a long list.
        let set: Option<HashSet<_>> = (saved.len() > 8).then(|| saved.iter().copied().collect());
        let dirty = siblings
            .iter()
            .map(String::as_str)
            .filter(|s| !set.as_ref().map_or_else(|| saved.contains(s), |set| set.contains(s)))
            .collect();
        for (relation, lines) in [("also dirty in", dirty), ("unlanded in", saved)] {
            if lines.is_empty() {
                continue;
            }
            let row = *row_of.entry((relation, lines.clone())).or_insert(rows.len());
            if row == rows.len() {
                rows.push((relation, lines, vec![]));
            }
            rows[row].2.push(path);
        }
    }
    rows
}

pub fn cmd_status(ctx: &CliCtx, paths: Vec<String>, all_overlaps: bool) -> Result<()> {
    if !paths.is_empty() {
        let (repo, line) = ctx.open_repo_line()?;
        let norms = resolve_cli_paths(ctx, &repo, &line, &paths)?;
        let reps = norms.iter().map(|n| query_who_else(&repo, &line, n)).collect::<Result<Vec<_>>>()?;
        if !reps.is_empty() {
            if ctx.json {
                return ctx.emit_one_or_many(&reps);
            }
            for (i, rep) in reps.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                print_who_else_human(rep);
            }
            return Ok(());
        }
    }
    let (project, st) = query_status(ctx, all_overlaps)?;
    ctx.emit_or(&st, || {
        let mut heads = st.layer_heads.clone();
        let head = heads.remove(MAIN_LAYER).map_or_default(|h| format!("  Head: {}", short_oid(&h)));
        println!("Project: {project}  Line: {}{head}", st.line);
        if !heads.is_empty() {
            let layers: Vec<_> = heads.iter().map(|(l, oid)| format!("{l}@{}", short_oid(oid))).collect();
            println!("Layers:  {}", layers.join("  "));
        }
        if let Some(ref w) = st.git_head_warning {
            println!("Warning: {w}");
        }
        if st.base_ahead > 0 || st.base_behind > 0 {
            println!("vs main: {} ahead, {} behind", st.base_ahead, st.base_behind);
        }
        if let Some(ref ck) = st.latest_checkpoint {
            println!("Ckpt:    epoch {}{}", ck.epoch, ck.label.as_deref().map_or_default(|l| format!(" ({l})")));
        }
        if st.changes_by_layer.values().all(Vec::is_empty) {
            if st.head_has_conflicts {
                println!("HEAD has unresolved conflicts (e.g. file/directory conflict) — resolve and run `layr snap --amend`.");
            } else {
                println!("Working copy clean.");
            }
        } else {
            let mut order: Vec<(&str, &Vec<_>)> =
                st.changes_by_layer.get(MAIN_LAYER).into_iter().map(|v| (MAIN_LAYER, v)).collect();
            order.extend(st.changes_by_layer.iter().filter(|(l, _)| l.as_str() != MAIN_LAYER).map(|(l, v)| (l.as_str(), v)));
            for (layer, items) in order {
                let tag = if layer == MAIN_LAYER { String::new() } else { format!("[{layer}] ") };
                for e in items {
                    let p = if layer == MAIN_LAYER && e.path.starts_with('[') { format!("./{}", e.path) } else { e.path.clone() };
                    println!("  {} {tag}{p}", change_code(&e.kind));
                }
            }
        }
        let max = if all_overlaps { usize::MAX } else { 3 };
        let mut hidden = st.uncovered_lines.len() > max;
        if !st.overlaps.is_empty() || !st.stale_overlap_lines.is_empty() {
            println!("\nOverlap radar:");
            for (relation, lines, paths) in overlap_rows(&st) {
                // One or two files keep a row each.
                for files in paths.chunks(if paths.len() > 2 { paths.len() } else { 1 }) {
                    println!("  ~ {}  {relation}: {}", preview(files, max), preview(&lines, max));
                }
                hidden |= paths.len() > max || lines.len() > max;
            }
            if !st.stale_overlap_lines.is_empty() {
                println!(
                    "  ({} inactive >7d: {} — pass --all-overlaps)",
                    st.stale_overlap_lines.len(),
                    preview(&st.stale_overlap_lines, max)
                );
            }
            if !st.unrecorded_overlap_lines.is_empty() {
                println!(
                    "  ({} with no recorded activity, maybe inactive — run `layr sys sweep` once to record it)",
                    st.unrecorded_overlap_lines.len()
                );
            }
        }
        if !st.uncovered_lines.is_empty() {
            println!("{NOT_CHECKED}: {}", preview(&st.uncovered_lines, max));
        }
        if hidden {
            println!("(names shortened — pass --all-overlaps)");
        }
        if let Some(reason) = &st.full_scan_reason {
            warn_full_scan(reason);
        }
        if !st.next.is_empty() {
            println!("Next:    {}", st.next.join("  |  "));
        }
    })
}

#[derive(Args, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct DiffArgs {
    rev1: Option<String>,
    rev2: Option<String>,
    #[arg(long)]
    layer: Option<String>,
    /// Filter by file or folder prefix
    #[arg(long, alias = "dir")]
    path: Option<String>,
    /// Show file stat summary only
    #[arg(long)]
    stat: bool,
    /// Disable auto-summary on large diffs
    #[arg(long)]
    full: bool,
    /// List numbered hunk ranges and their shared input ID
    #[arg(long)]
    compact: bool,
    /// Read one ID.N from --compact with the same revisions and paths
    #[arg(long)]
    hunk: Option<String>,
    /// Optional path filters after `--`
    #[arg(last = true)]
    paths: Vec<String>,
}

impl DiffArgs {
    pub fn render(mut self, ctx: &CliCtx, mcp: bool) -> Result<String> {
        if [self.compact, self.full, self.stat, self.hunk.is_some()].into_iter().filter(|x| *x).count() > 1 {
            bail!("choose one of compact, full, stat or hunk");
        }
        if mcp && [&self.path, &self.layer].into_iter().flatten().any(|v| v.trim().is_empty()) {
            bail!("path and layer must be nonempty when specified");
        }
        let (repo, line) = ctx.open_repo_line()?;
        let layer = self.layer.as_deref().filter(|s| !s.is_empty());
        let lname = layer.unwrap_or(MAIN_LAYER);
        if let Some(path) = self.path.filter(|s| !s.is_empty()) {
            self.paths.insert(0, path);
        }
        let exists = |path: &str| match ctx.cwd.join(path).symlink_metadata() {
            Ok(_) => Ok(true),
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) => Ok(false),
            Err(e) => Err(e),
        };
        let resolve = |r: &str| repo.resolve_single_rev(Some(&line), lname, r);
        let (base, target) = match (self.rev1.as_deref(), self.rev2.as_deref()) {
            (None, None) => (None, None),
            (None, Some(_)) => bail!("rev2 requires rev1"),
            (Some(range), None)
                if (mcp || range != "..")
                    && let Some((a, b)) = range.split_once("..") =>
            {
                let end = |r: &str| resolve(if r.is_empty() { "@" } else { r });
                end(a)?.zip(end(b)?).unzip()
            }
            (Some(a), b) => match resolve(a)? {
                Some(oid) => (Some(oid), b.map(|r| repo.resolve_exact_rev(Some(&line), lname, r)).transpose()?),
                None => (None, None),
            },
        };
        // CLI positional arguments can also be paths. MCP revision fields cannot.
        if base.is_none()
            && let Some(a) = self.rev1.as_deref()
        {
            if mcp || !self.paths.is_empty() || (self.rev2.is_some() && !exists(a)?) {
                bail!("unknown revision '{a}'; use -- for a deleted path");
            }
            self.paths.push(a.to_owned());
            self.paths.extend(self.rev2.iter().cloned());
        }
        let mut paths = vec![];
        for p in &self.paths {
            // Resolve parent components against the caller's directory. The absolute
            // path resolver enforces the workspace boundary and preserves leaf symlinks.
            let absolute;
            let path = if Path::new(p).components().any(|c| c == Component::ParentDir) {
                absolute = ctx.cwd.join(p);
                absolute.to_str().context("non-UTF-8 path")?
            } else {
                p
            };
            if let Some(p) = resolve_cli_repo_path(ctx, &repo, &line, path)? {
                paths.push(p);
            }
        }
        let selection = self
            .hunk
            .as_deref()
            .map(|id| -> Result<_> {
                let (key, n) = id.split_once('.').context("expected a hunk ID.N from --compact")?;
                Ok((key, n.parse::<usize>()?))
            })
            .transpose()?;
        let auto = !mcp && !self.full && !self.stat && !self.compact && selection.is_none() && self.paths.is_empty();
        let mut diff = Diff::new(self.compact || self.stat, selection.map(|(_, n)| n)).summaries(self.stat || auto, self.compact);
        repo.collect_diff_between(&line, layer, &paths, base.as_deref(), target.as_deref(), &mut diff)?;
        // A bare CLI path may have been deleted. In that case the diff identifies it.
        if base.is_none()
            && diff.files == 0
            && let Some(path) = &self.rev1
            && !exists(path)?
        {
            bail!("unknown revision or path '{path}'");
        }
        if let Some((id, _)) = selection
            && (id != diff.id() || diff.patch.is_empty())
        {
            bail!("stale or unknown hunk, refresh with --compact");
        }
        let bytes = diff.patch.len();
        let truncated = auto && (diff.files > 20 || bytes > 16_384);
        let mut body = if self.compact && diff.files > 0 {
            format!("hunk {}.N\n{}", diff.id(), diff.ranges)
        } else if self.stat || truncated {
            diff.stat
        } else {
            diff.patch
        };
        if !mcp && ctx.json {
            body = format!(
                "{}\n",
                json!({
                    "rev1": self.rev1, "rev2": self.rev2, "layer": self.layer, "paths": self.paths,
                    "files": diff.files, "truncated": truncated, "diff": body,
                })
            );
        } else if !mcp && truncated {
            body.push_str(&format!(
                "... (diff auto-summarized: {} files, {bytes} bytes; pass a path, --compact or --full)\n",
                diff.files
            ));
        }
        Ok(body)
    }
}

/// Shared snapshot + live LayrFS (FUSE3) base-switch helper used by CLI & MCP.
/// Always clears ONLY paths actually committed so unselected files, dirty sibling layers, and
/// `.gitignore`-matched local artifacts are preserved untouched.
pub fn execute_commit_and_sync(ctx: &CliCtx, repo: &Repo, line: &str, opts: CommitOptions) -> Result<Vec<CommitRecord>> {
    Ok(execute_commit_with_prev(ctx, repo, line, opts)?.0)
}

fn execute_commit_with_prev(
    ctx: &CliCtx,
    repo: &Repo,
    line: &str,
    mut opts: CommitOptions,
) -> Result<(Vec<CommitRecord>, BTreeMap<String, String>)> {
    let _ws_lock = repo.lock_line_workspace(line)?;
    let pre_line = repo.get_line(line)?;
    let prev_heads = pre_line.as_ref().map_or_default(|l| l.layer_heads.clone());
    let is_fuse = pre_line.as_ref().is_some_and(|l| l.mount_kind == "fuse");
    if is_fuse {
        let Some(fm) = host_try_fsmonitor(&ctx.home, &repo.project, line, "0") else {
            bail!("line '{line}' is an offline LayrFS line; start `layr host` before snapping");
        };
        match fm.live_lower() {
            Ok((trees, dirty)) => opts.live = Some(LiveLower { trees, dirty: dirty.into_iter().collect() }),
            Err(reason) => warn_full_scan(&reason),
        }
    } else if let Some(lr) = &pre_line {
        check_native_view(repo, lr)?;
    }
    // Say why every file is read, as `status` does, instead of falling back without a word.
    opts.full_scan_notice = Some(warn_full_scan);
    let commits = repo.commit_unlocked(line, opts)?;
    if is_fuse && let Ok(Some(updated_line)) = repo.get_line(line) {
        let clear_paths = repo.committed_changed_paths(&prev_heads, &updated_line.layer_heads, &commits);
        use SwitchBaseStatus::*;
        match host_try_switch_base(&ctx.home, &repo.project, line, now_unix(), updated_line.layer_heads, false, clear_paths) {
            Switched => {
                if let Ok(rd) = read_dir(repo.line_checkpoints_dir(line)) {
                    for e in rd.flatten() {
                        if e.file_name().to_str().is_some_and(|n| n.starts_with("v_") && n.ends_with(".meta.json")) {
                            let _ = remove_file(e.path());
                        }
                    }
                }
                let _ = set_line_active_epoch(repo, line, 0);
            }
            NotMounted => {}
            UnsupportedHost => {
                bail!("running LayrFS host is older than this CLI and does not support partial base switch; restart `layr host`");
            }
            Failed if has_live_vfs_control(&ctx.home, &repo.project) => {
                bail!("failed to switch live LayrFS base for line '{line}' after snap");
            }
            Failed => {}
        }
    }
    drop(_ws_lock);
    Ok((commits, prev_heads))
}

pub fn cmd_commit(
    ctx: &CliCtx,
    message: String,
    layer: Option<String>,
    amend: bool,
    allow_mixed: bool,
    paths: Vec<String>,
) -> Result<()> {
    let (repo, line) = ctx.open_repo_line()?;
    if paths.iter().any(String::is_empty) {
        bail!("path cannot be empty");
    }
    let norm_paths = resolve_cli_paths(ctx, &repo, &line, &paths)?;
    let (commits, prev_heads) = execute_commit_with_prev(
        ctx,
        &repo,
        &line,
        CommitOptions { message, layer, allow_mixed, amend, paths: norm_paths, ..Default::default() },
    )?;
    ctx.emit_or(&commits, || {
        for c in &commits {
            let base = c.on_base.as_ref().map_or_default(|b| format!(" (on base {})", short_oid(&b.to_hex())));
            let scope = if c.layer == MAIN_LAYER { line.clone() } else { format!("{line}/{}", c.layer) };
            println!("[{scope} {}]{base} {}", short_oid(&c.oid), c.message.lines().next().unwrap_or(""));
            let cmp = if amend { prev_heads.get(&c.layer).map(String::as_str) } else { c.parents.first().map(String::as_str) };
            match repo.commit_file_changes_from(c, cmp) {
                Ok(Some(mut files)) => {
                    files.sort_by_key(|(k, _)| match k {
                        Added => 0u8,
                        Modified => 1,
                        _ => 2,
                    });
                    for (k, p) in files.iter().take(20) {
                        println!("  {} {p}", change_code(k));
                    }
                    if files.len() > 20 {
                        println!("  ... (+{} more)", files.len() - 20);
                    }
                }
                Ok(None) => {}
                Err(e) => eprintln!("warning: could not list committed files: {e:#}"),
            }
        }
    })
}

fn change_code(kind: &FileChangeKind) -> &'static str {
    match kind {
        Added => "A",
        Modified => "M",
        Deleted => "D",
        Conflicted => "!",
    }
}

#[derive(Args, Clone, Debug, Default)]
pub struct LogFilter {
    #[arg(long)]
    pub author: Option<String>,
    /// On/after date (`YYYY-MM-DD`, RFC3339, unix, or `24h`/`7d`)
    #[arg(long)]
    pub since: Option<String>,
    /// On/before date
    #[arg(long)]
    pub until: Option<String>,
    /// Substring in commit message
    #[arg(long)]
    pub grep: Option<String>,
    /// Commits changing string occurrences
    #[arg(short = 'S', long = "pickaxe")]
    pub pickaxe: Option<String>,
    #[arg(last = true)]
    pub paths: Vec<String>,
}

fn parse_time_filter(raw: &str, end_of_day: bool) -> Result<i64> {
    let s = raw.trim();
    if let Ok(ts) = s.parse::<i64>() {
        return Ok(ts);
    }
    for (suffix, mult) in [("s", 1i64), ("m", 60), ("h", 3600), ("d", 86_400), ("w", 604_800)] {
        if let Some(num_s) = s.strip_suffix(suffix)
            && let Ok(n) = num_s.parse::<i64>()
        {
            return Ok(now_unix().saturating_sub(n.saturating_mul(mult)));
        }
    }
    if let Ok(ts) = s.parse::<jiff::Timestamp>() {
        return Ok(ts.as_second());
    }
    if let Ok(date) = jiff::civil::Date::strptime("%Y-%m-%d", s) {
        let dt = if end_of_day { date.at(23, 59, 59, 0) } else { date.at(0, 0, 0, 0) };
        return Ok(jiff::tz::Offset::UTC.to_timestamp(dt).map_err(|_| anyhow!("invalid date '{raw}'"))?.as_second());
    }
    bail!("invalid date/time '{raw}' (expected YYYY-MM-DD, RFC3339, unix seconds, or relative like 24h / 7d)")
}

pub fn query_log(ctx: &CliCtx, revset: Option<&str>, layer: &str, limit: usize, filter: &LogFilter) -> Result<Vec<CommitRecord>> {
    if limit == 0 {
        return Ok(vec![]);
    }
    let (repo, line) = ctx.open_repo_line()?;
    let trimmed = revset.map(str::trim).filter(|s| !s.is_empty());
    let is_compound = trimmed.is_some_and(|t| t.contains("..") || t.contains(['|', '&', '(']) || t.starts_with('~'));
    let since_ts = filter.since.as_deref().map(|s| parse_time_filter(s, false)).transpose()?;
    let until_ts = filter.until.as_deref().map(|s| parse_time_filter(s, true)).transpose()?;
    let author_lc = filter.author.as_deref().map(str::to_lowercase);
    let grep_lc = filter.grep.as_deref().map(str::to_lowercase);
    let norm_paths = resolve_cli_paths(ctx, &repo, &line, &filter.paths)?;
    let mut out = Vec::with_capacity(limit.min(64));
    let mut check_commit = |c: CommitRecord| -> Result<bool> {
        if since_ts.is_some_and(|s| c.timestamp < s)
            || until_ts.is_some_and(|u| c.timestamp > u)
            || author_lc.as_ref().is_some_and(|a| !c.author.to_lowercase().contains(a))
            || grep_lc.as_ref().is_some_and(|g| !c.message.to_lowercase().contains(g))
        {
            return Ok(false);
        }
        if !norm_paths.is_empty() {
            let mut hit = false;
            for p in &norm_paths {
                if repo.commit_touches_path_prefix(&c, p)? {
                    hit = true;
                    break;
                }
            }
            if !hit {
                return Ok(false);
            }
        }
        if let Some(needle) = filter.pickaxe.as_deref().filter(|s| !s.is_empty())
            && !repo.commit_matches_pickaxe(&c, needle, &norm_paths)?
        {
            return Ok(false);
        }
        out.push(c);
        Ok(out.len() >= limit)
    };
    let start = match trimmed {
        Some(expr) if is_compound => {
            for oid in repo.eval_revset(Some(&line), layer, expr)? {
                if let Some(c) = repo.get_commit(&oid)?
                    && check_commit(c)?
                {
                    break;
                }
            }
            return Ok(out);
        }
        Some(expr) => Some(repo.resolve_exact_rev(Some(&line), layer, expr)?),
        None => repo.resolve_single_rev(Some(&line), layer, "@")?,
    };
    let Some(start) = start else {
        return Ok(vec![]);
    };
    repo.log_first_parent_filtered(
        &start,
        layer,
        limit,
        since_ts,
        until_ts,
        author_lc.as_deref(),
        grep_lc.as_deref(),
        &norm_paths,
        filter.pickaxe.as_deref(),
    )
}

pub fn cmd_log(ctx: &CliCtx, revset: Option<String>, layer: String, limit: usize, filter: LogFilter) -> Result<()> {
    let commits = query_log(ctx, revset.as_deref(), &layer, limit, &filter)?;
    ctx.emit_or(&commits, || {
        if commits.is_empty() {
            println!("(no commits in layer '{layer}')");
            return;
        }
        for c in &commits {
            let conf = if c.has_conflicts { " [CONFLICT]" } else { "" };
            let date = jiff::Timestamp::from_second(c.timestamp).map_or_default(|t| t.strftime("%Y-%m-%d").to_string());
            println!(
                "{}  {} [{}] ({}) {}{}",
                short_oid(&c.oid),
                date,
                c.layer,
                c.author,
                c.message.lines().next().unwrap_or(""),
                conf
            );
        }
    })
}

/// The active line, repo-relative path and commit that `rev` names for `path` in its layer.
fn resolve_file_at(ctx: &CliCtx, path: &str, explicit_layer: Option<&str>, rev: &str) -> Result<(Repo, String, String, String)> {
    let (repo, line) = ctx.open_repo_line()?;
    let norm = resolve_cli_repo_path(ctx, &repo, &line, path)?
        .ok_or_else(|| anyhow!("path '{path}' refers to the workspace root, not a file"))?;
    let layer = repo.resolve_layer_for_path(&norm, explicit_layer)?;
    let oid = repo.resolve_exact_rev(Some(&line), &layer, rev)?;
    Ok((repo, line, norm, oid))
}

pub fn query_show_file(ctx: &CliCtx, rev: &str, path: &str, explicit_layer: Option<&str>) -> Result<RawFileAtRev> {
    let (repo, _, norm, oid) = resolve_file_at(ctx, path, explicit_layer, rev)?;
    repo.read_file_at(&oid, &norm)
}

pub(crate) fn compact_attachments_json(atts: &[AttachmentRecord]) -> Vec<Value> {
    atts.iter()
        .map(|a| json!({
            "id": a.id, "kind": a.kind.as_str(), "author_peer": a.author_peer, "payload": a.payload, "created_at": a.created_at,
        }))
        .collect()
}

pub(crate) fn query_show_commit(
    ctx: &CliCtx,
    rev: &str,
    layer: Option<&str>,
) -> Result<(CommitRecord, Vec<String>, Vec<AttachmentRecord>)> {
    let (repo, line) = ctx.open_repo_line()?;
    let oid = repo.resolve_exact_rev(Some(&line), layer.unwrap_or(MAIN_LAYER), rev)?;
    let c = repo.get_commit(&oid)?.ok_or_else(|| anyhow!("commit {oid} not found"))?;
    let changed_files =
        repo.commit_changed_paths(&c)?.unwrap_or_else(|| repo.read_commit_files(&c).map_or_default(|m| m.into_keys().collect()));
    let atts = list_attachments(&repo, Some("commit"), Some(&c.oid), None).unwrap_or_default();
    Ok((c, changed_files, atts))
}

pub fn cmd_show(ctx: &CliCtx, rev: String, layer: Option<String>) -> Result<()> {
    // Support `<rev>:<path>` exact-state file reading without materializing a workspace (#165).
    if let Some((rev_part, path_part)) = rev.split_once(':') {
        let file = query_show_file(ctx, if rev_part.is_empty() { "@" } else { rev_part }, path_part, layer.as_deref())?;
        return if ctx.json {
            ctx.emit_json(&file.into_dto())
        } else {
            crate::output(|out| out.write_all(&file.bytes));
            Ok(())
        };
    }
    let (c, changed_files, atts) = query_show_commit(ctx, &rev, layer.as_deref())?;
    ctx.emit_or(&json!({ "commit": c, "changed_files": changed_files, "attachments": compact_attachments_json(&atts) }), || {
        println!("commit {}\nlayer:     {}\nchange-id: {}\nauthor:    {}", c.oid, c.layer, c.change_id, c.author);
        if !c.parents.is_empty() {
            println!("parents:   {}", c.parents.join(" "));
        }
        if let Some(ref b) = c.on_base {
            println!("on-base:   {}", b.to_hex());
        }
        if c.has_conflicts {
            println!("status:    CONFLICTED");
        }
        println!("\n    {}\n\nChanged files ({}):", c.message.trim(), changed_files.len());
        for k in &changed_files {
            println!("  {k}");
        }
        print_attachments(&atts);
    })
}

pub fn query_blame_at(
    ctx: &CliCtx,
    rev: Option<&str>,
    path: &str,
    explicit_layer: Option<&str>,
    range: Option<(usize, usize)>,
) -> Result<BlameAtRev> {
    let (repo, _, norm, oid) = resolve_file_at(ctx, path, explicit_layer, rev.unwrap_or("@"))?;
    repo.blame_at(&oid, &norm, range)
}

pub fn cmd_blame(ctx: &CliCtx, path: String, rev: Option<String>, layer: Option<String>) -> Result<()> {
    let blame = query_blame_at(ctx, rev.as_deref(), &path, layer.as_deref(), None)?;
    if ctx.json {
        if rev.is_some() || layer.is_some() {
            return ctx.emit_json(&blame);
        }
        // Preserve legacy tuple array format when neither `--rev` nor `--layer` is supplied.
        let legacy: Vec<_> = blame.rows.iter().map(|r| (short_oid(&r.oid), r.author.clone(), r.line, r.text.clone())).collect();
        return ctx.emit_json(&legacy);
    }
    for row in &blame.rows {
        println!("{} ({:<12} {:>4}) {}", short_oid(&row.oid), row.author, row.line, row.text);
    }
    if let Some(ref reason) = blame.truncated_reason {
        eprintln!("layr: blame history incomplete: {reason}");
    }
    Ok(())
}

/// Other lines that touch the repo-relative `path`, with the notes on it.
pub fn query_who_else(repo: &Repo, line: &str, path: &str) -> Result<WhoElseReport> {
    let mut rep = repo.who_else(line, path, host_try_who_else_verified(repo, path).as_ref())?;
    let layer = repo.resolve_layer_for_path(path, None).unwrap_or_else(|_| MAIN_LAYER.to_string());
    rep.notes = notes_for_path(repo, path, &layer).unwrap_or_default();
    Ok(rep)
}

/// The `#[serde(rename_all = "snake_case")]` variant name used in `--json` and human output.
fn snake_name(v: impl Serialize) -> String {
    to_string(&v).unwrap_or_default().trim_matches('"').to_owned()
}

fn print_who_else_human(rep: &WhoElseReport) {
    if rep.matches.is_empty() {
        println!("No other active lines have recorded edits to '{}'.", rep.path);
    } else {
        println!("Other active lines touching '{}' (excluding '{}'):", rep.path, rep.active_line);
        for m in &rep.matches {
            println!("  ~ {}  [{}]", m.line, snake_name(m.source));
        }
    }
    if !rep.uncovered_lines.is_empty() {
        println!("  {NOT_CHECKED}: {}", rep.uncovered_lines.join(", "));
    }
    for n in &rep.notes {
        let excerpt: String = n.body.lines().next().unwrap_or("").chars().take(240).collect();
        println!("  [{}] {}", n.tag, excerpt);
    }
}

/// Parse a 1-based inclusive `-L A,B` or `-L A-B` or `-L A` line range string.
pub fn parse_line_range(raw: &str) -> Result<(usize, usize)> {
    let trimmed = raw.trim();
    let parse = |s: &str, kind| s.trim().parse().map_err(|_| anyhow!("invalid {kind} '{s}'"));
    if let Some((a, b)) = trimmed.split_once(',').or_else(|| trimmed.split_once('-')) {
        Ok((parse(a, "start line")?, parse(b, "end line")?))
    } else {
        let line = parse(trimmed, "line number")?;
        Ok((line, line))
    }
}

pub fn query_why(
    ctx: &CliCtx,
    rev: &str,
    path: &str,
    explicit_layer: Option<&str>,
    range: Option<(usize, usize)>,
) -> Result<WhyReport> {
    let (repo, line, norm, oid) = resolve_file_at(ctx, path, explicit_layer, rev)?;
    let mut rep = explain_why(&repo, &oid, &norm, range)?;
    // Embed active sibling edits/unlanded/queued status so pre-edit context takes 1 call.
    let live = host_try_who_else_verified(&repo, &norm);
    match repo.who_else(&line, &norm, live.as_ref()) {
        Ok(who) => {
            rep.siblings = who.matches;
            rep.uncovered_siblings = who.uncovered_lines;
        }
        Err(e) => rep.uncovered_siblings.push(format!("<sibling-lookup-error: {e}>")),
    }
    Ok(rep)
}

fn excerpt_line(s: &str) -> String {
    clip_chars(s.lines().next().unwrap_or("").trim(), 280)
}

pub fn cmd_why(ctx: &CliCtx, path: String, rev: String, lines: Option<String>, layer: Option<String>) -> Result<()> {
    let range = lines.as_deref().map(parse_line_range).transpose()?;
    let rep = query_why(ctx, &rev, &path, layer.as_deref(), range)?;
    ctx.emit_or(&rep, || {
        let range_hdr = rep.range.map_or_default(|r| format!(" L{}-{}", r.start_line, r.end_line));
        println!("{} @ {} [{}]{range_hdr} (first parent)", rep.path, short_oid(&rep.oid), rep.layer);
        if rep.origins.is_empty() {
            println!("  (empty file — no lines attributed)");
        }
        for origin in &rep.origins {
            let spans = origin
                .spans
                .iter()
                .map(|s| {
                    if s.start_line == s.end_line {
                        format!("L{}", s.start_line)
                    } else {
                        format!("L{}-{}", s.start_line, s.end_line)
                    }
                })
                .collect::<Vec<_>>()
                .join(",");
            if origin.unresolved {
                println!("  {spans}  unknown (blame incomplete: {})", origin.subject);
                continue;
            }
            println!(
                "  {spans}  {}{} ({}) — {}",
                short_oid(&origin.oid),
                if origin.merge { " [merge]" } else { "" },
                origin.author,
                origin.subject
            );
            for ch in &origin.changes {
                let src = ch
                    .source_head_oid
                    .as_deref()
                    .filter(|&s| s != ch.head_oid)
                    .map(|s| format!(" from {}", short_oid(s)))
                    .unwrap_or_default();
                println!("      change {} [{} via {}{src}]: {}", ch.id, ch.status, snake_name(ch.basis), ch.title);
            }
            if origin.source_head_unrecorded {
                println!("      note: original pre-landing source head is unrecorded");
            }
            for rv in &origin.reviews {
                let ex = excerpt_line(&rv.body);
                let tail = if ex.is_empty() { String::new() } else { format!(": {ex}") };
                println!("      review [{}] by {}{tail}", rv.verdict, rv.author_peer);
            }
            for ck in &origin.checks {
                let status = match ck.exit_code {
                    Some(0) => "pass".into(),
                    Some(c) => format!("fail({c})"),
                    None => "unknown".into(),
                };
                println!("      check {} = {status} on {} [{}]", ck.name, short_oid(&ck.tested_oid), snake_name(ck.basis));
            }
            for note in &origin.notes {
                println!("      note [{}] by {}: {}", note.tag, note.author_peer, excerpt_line(&note.body));
            }
        }
        if !rep.path_notes.is_empty() {
            println!("\nNotes on '{}':", rep.path);
            for note in &rep.path_notes {
                println!("  [{}] by {}: {}", note.tag, note.author_peer, excerpt_line(&note.body));
            }
        }
        if !rep.siblings.is_empty() {
            let parts: Vec<_> = rep.siblings.iter().map(|m| format!("{} ({})", m.line, snake_name(m.source))).collect();
            println!("\nActive siblings on '{}': {}", rep.path, parts.join(", "));
        }
        if let Some(ref reason) = rep.truncated_reason {
            eprintln!("layr: why history incomplete: {reason}");
        }
    })
}

#[derive(Default)]
pub struct LandExtra {
    pub preview: bool,
    pub message: Option<String>,
    pub rebase: bool,
    pub close: bool,
    /// True only for legacy `layr merge`, which may materialize ADR-0004 conflicts on an unprotected active line.
    pub allow_conflicts: bool,
}

pub(crate) enum LandOutcome {
    Preview(Value, bool),
    Queued(ChangeRecord),
    Merged { result: MergeResult, closed_line: Option<String>, kept_open_reason: Option<String> },
}

pub(crate) fn execute_land(
    ctx: &CliCtx,
    rev: Option<String>,
    queue: bool,
    target_ref: Option<String>,
    title: Option<String>,
    expect: Option<String>,
    extra: LandExtra,
) -> Result<LandOutcome> {
    if extra.preview && (queue || title.is_some() || extra.rebase || extra.close || extra.message.is_some()) {
        bail!("preview cannot queue, snapshot, rebase or close a line");
    }
    let (repo, line) = ctx.open_repo_line()?;
    ctx.check_rev_in_active_line(&repo, expect.as_deref())?;
    let merge_dest_line = if queue {
        line.clone()
    } else if let Some(t) = &target_ref {
        let tb = t.strip_prefix("refs/heads/").unwrap_or(t);
        if repo.get_line(tb)?.is_none() {
            bail!("target line '{tb}' not found (from --target '{t}')");
        }
        tb.into()
    } else if (rev.is_none() || rev.as_deref() == Some(line.as_str()))
        && line != MAIN_LAYER
        && repo.get_line(MAIN_LAYER)?.is_some()
    {
        MAIN_LAYER.into()
    } else {
        line.clone()
    };
    if !queue && rev.as_deref() == Some(merge_dest_line.as_str()) {
        bail!("cannot land '{merge_dest_line}' into itself; pass a different source revision or `--target <line>`");
    }
    // Verify `--expect` BEFORE auto-committing dirty changes via `-m` on direct lands so a
    // stale expect leaves the source line untouched! (Queued changes store `expect` on the change
    // for dequeue-time verification.)
    let resolved_expect = if !queue && let Some(ref exp_rev) = expect {
        if exp_rev.trim().is_empty() {
            bail!("revision is empty");
        }
        let exp_oid = repo.resolve_exact_rev(Some(&merge_dest_line), MAIN_LAYER, exp_rev)?;
        let actual = main_head(&repo, &merge_dest_line)?;
        if actual.as_deref() != Some(exp_oid.as_str()) {
            bail!(
                "expected target line '{merge_dest_line}' at {exp_oid}, actual {}; source untouched",
                actual.as_deref().unwrap_or("<missing>")
            );
        }
        Some(exp_oid)
    } else {
        None
    };
    // Check destination HEAD drift BEFORE `-m` auto-snap so a drifted target never leaves an
    // orphaned commit on the source line.
    if !queue && !extra.preview {
        repo.repair_pending_workspace(&merge_dest_line)?;
        repo.check_rev_git_head_synced(Some(&line), &merge_dest_line)?;
    }
    // Composite `-m`: auto-snapshot dirty `main` changes on the active line before landing/queueing.
    if let Some(msg) = extra.message {
        let (_, st) = query_status(ctx, false)?;
        if st.changes_by_layer.get(MAIN_LAYER).is_some_and(|v| !v.is_empty()) {
            execute_commit_and_sync(
                ctx,
                &repo,
                &line,
                CommitOptions { message: msg, layer: Some(MAIN_LAYER.into()), ..Default::default() },
            )?;
        }
    }
    let rev_expr = rev.as_deref().unwrap_or("@");
    if !extra.preview {
        repo.repair_pending_workspace(Repo::rev_line_name(Some(&line), rev_expr))?;
    }
    let check_source_clean = |expr: &str, resolved_oid: &str, strict_match: bool| -> Result<()> {
        let from = match expr {
            "@" | "HEAD" | "head" => line.as_str(),
            name => name.strip_prefix("refs/heads/").unwrap_or(name),
        };
        let Some(src) = repo.get_line(from)? else {
            return Ok(());
        };
        if extra.preview && src.name == merge_dest_line {
            bail!("cannot preview a line against itself");
        }
        let at_head = src.layer_heads.get(MAIN_LAYER).map(String::as_str) == Some(resolved_oid);
        if src.mount_kind == "lazy" || (strict_match && !at_head) {
            bail!("landing requires a hydrated source line '{from}' at {resolved_oid}");
        }
        if !at_head {
            return Ok(());
        }
        repo.ensure_line_clean_for_tree_op(&src.name, "landing")?;
        if extra.preview && repo.workspace_changes(&src.name)?.iter().any(|(l, v)| l != MAIN_LAYER && !v.is_empty()) {
            bail!("source line '{from}' has uncommitted changes; commit with `layr snap -m <message>` before landing");
        }
        Ok(())
    };
    if queue {
        let check_queue_range = |target_ref_name: &str, head_oid: &str| -> Result<()> {
            let target_oid = repo.get_ref(MAIN_LAYER, target_ref_name)?.map(|r| r.target_oid);
            let bases: Vec<&str> = target_oid.iter().map(String::as_str).collect();
            if let Some(bad) = repo.first_conflicted_in_range(&bases, head_oid)? {
                bail!(
                    "cannot queue into '{target_ref_name}' — commit {} in the landed range has unresolved conflicts; rewrite/squash or rebase cleanly first",
                    short_oid(&bad)
                );
            }
            Ok(())
        };
        if let Some(ref r) = rev
            && r.starts_with("ch-")
            && let Some(existing) = layr_collab::get_change(&repo, r)?
        {
            check_queue_range(&existing.target_ref, &existing.head_oid)?;
            return Ok(Queued(layr_collab::queue_change_with_expect(&repo, r, expect.as_deref())?));
        }
        repo.check_rev_git_head_synced(Some(&line), rev_expr)?;
        let raw_target = target_ref.unwrap_or_else(|| "refs/heads/main".into());
        // Normalize short target names (e.g. `--target main`) to full attached ref (`refs/heads/main`).
        let q_target = if raw_target.starts_with("refs/") {
            raw_target
        } else if let Some(l) = repo.get_line(&raw_target)? {
            l.attached_ref.unwrap_or_else(|| format!("refs/heads/{}", l.name))
        } else {
            format!("refs/heads/{raw_target}")
        };
        let oid = repo.resolve_exact_rev(Some(&line), MAIN_LAYER, rev_expr)?;
        check_source_clean(rev_expr, &oid, false)?;
        check_queue_range(&q_target, &oid)?;
        let ttl = title.unwrap_or_else(|| format!("Merge {} into {q_target}", short_oid(&oid)));
        let ch = layr_collab::open_change_with_expect(&repo, &oid, &q_target, expect.as_deref(), &ttl, "")?;
        return Ok(Queued(layr_collab::queue_change(&repo, &ch.id)?));
    }

    let source = rev.as_deref().unwrap_or(&line);
    repo.check_rev_git_head_synced(Some(&line), source)?;
    let rebase_source_line = if extra.rebase && source != merge_dest_line {
        if repo.get_line(source)?.is_none() {
            bail!("--rebase requires source '{source}' to be an existing line");
        }
        Some(source)
    } else {
        None
    };

    let max_attempts = if resolved_expect.is_none() && !extra.preview { 8 } else { 1 };
    let mut pinned_src_oid = repo.resolve_exact_rev(Some(&line), MAIN_LAYER, rev_expr)?;
    let (mut final_res, mut rebase_union) = (None, vec![]);
    for attempt in 0..max_attempts {
        if let Some(ref rb_line) = rebase_source_line {
            let stop = stop_rebase_on_conflicts(&repo, rb_line, None)?;
            let rb = repo.rebase_checked(rb_line, &merge_dest_line, Some(&pinned_src_oid), stop)?;
            rebase_union = rb.union_merged.clone();
            if rb.has_conflicts {
                if rb.conflicted_paths.is_empty() {
                    bail!("rebase onto '{merge_dest_line}' left unresolved conflicts; resolve in '{rb_line}' before landing");
                }
                bail!(
                    "rebase onto '{merge_dest_line}' hit conflicts in: {}; resolve in '{rb_line}' before landing",
                    rb.conflicted_paths.join(", ")
                );
            }
            pinned_src_oid = rb.commit_oid;
        }
        check_source_clean(rev_expr, &pinned_src_oid, extra.preview || (rev.is_none() && attempt == 0))?;
        let prep = match repo.prepare_merge_candidate_pinned(&merge_dest_line, &pinned_src_oid, resolved_expect.as_deref()) {
            Ok(p) => p,
            Err(e) if attempt + 1 < max_attempts && e.is::<MergeTargetChanged>() => continue,
            Err(e) => return Err(e),
        };
        let protection = prep.target_ref.as_deref().map(|r| repo.get_protection(r)).transpose()?.flatten();
        let allow_merge_conflicts = extra.allow_conflicts && merge_dest_line == line && protection.is_none();
        let range_conflict = if allow_merge_conflicts {
            None
        } else {
            let ref_base = prep.base_ref_oid.as_deref().unwrap_or(&prep.base_oid);
            // When syncing `main` into an unprotected feature line, ignore historical conflicted
            // commits that already live on `main` (Opus F3).
            let main_oid = (merge_dest_line != MAIN_LAYER && protection.is_none())
                .then(|| main_head(&repo, MAIN_LAYER).ok().flatten())
                .flatten();
            let mut bases = vec![prep.base_oid.as_str()];
            bases.extend(main_oid.as_deref());
            let mut found = repo.first_conflicted_in_range(&bases, &pinned_src_oid)?;
            if found.is_none() && ref_base != prep.base_oid {
                found = repo.first_conflicted_in_range(&[ref_base], &prep.base_oid)?;
            }
            found
        };
        if !extra.preview {
            if prep.has_conflicts && !allow_merge_conflicts {
                let detail = if prep.conflicted_paths.is_empty() {
                    "unresolved conflict markers".into()
                } else {
                    format!("conflicts in: {}", prep.conflicted_paths.join(", "))
                };
                bail!(
                    "cannot land into '{merge_dest_line}' cleanly — {detail}. '{merge_dest_line}' left untouched. Resolve in '{line}' before landing."
                );
            }
            if let Some(ref bad) = range_conflict {
                bail!(
                    "cannot land into '{merge_dest_line}' — commit {} in the landed range has unresolved conflicts; rewrite/squash or rebase cleanly before landing",
                    short_oid(bad)
                );
            }
        }
        let (mut checks, mut caches) = (BTreeMap::new(), GateCaches::default());
        let has_conflict = prep.has_conflicts || range_conflict.is_some();
        let mut failed = has_conflict;
        // A partial gate has no published cache outputs. Run it in order so
        // later checks see what their predecessors produced.
        if !has_conflict
            && let Some(prot) = &protection
            && (extra.preview || !repo.missing_required_checks(&prot.ref_name, &prep.candidate_oid)?.is_empty())
        {
            if extra.preview && prep.base_ref_oid.as_ref() != Some(&prep.base_oid) {
                bail!("target ref differs from target line");
            }
            for (i, name) in prot.checks.iter().enumerate() {
                let job = extra.preview.then(|| Job::new(&repo, None)).transpose()?.map(Arc::new);
                let res = caches.run(
                    &repo,
                    RunSpec {
                        job: job.clone(),
                        rev: prep.candidate_oid.clone(),
                        line_context: Some(line.clone()),
                        preview: extra.preview.then(|| prep.base_oid.clone()),
                        trusted_config_ref: Some(prot.ref_name.clone()),
                        check_name: Some(name.clone()),
                        save_caches: !extra.preview || i + 1 < prot.checks.len(),
                        ..Default::default()
                    },
                )?;
                if let Some(job) = job {
                    if res.commit_oid != prep.candidate_oid {
                        bail!("candidate changed during preview");
                    }
                    failed |= res.exit_code != 0;
                    let report = jobs::finish(&repo, &job, Ok((res, None)))?;
                    checks.insert(
                        name.clone(),
                        json!({"exit_code":report["exit_code"],"log_ref":report["log_ref"],"run_id":job.id}),
                    );
                } else if res.exit_code != 0 {
                    bail!(
                        "protected ref '{}': required check '{name}' failed (exit {}) on {}; ref unchanged",
                        prot.ref_name,
                        res.exit_code,
                        short_oid(&prep.candidate_oid)
                    );
                }
            }
        }
        if extra.preview {
            let status = if has_conflict {
                "conflict"
            } else if failed {
                "failed"
            } else if checks.is_empty() {
                "unchecked"
            } else {
                "passed"
            };
            let candidate = repo.get_commit(&prep.candidate_oid)?.context("preview candidate missing")?;
            let apply = (!failed).then_some(["land", &pinned_src_oid, "--target", &merge_dest_line, "--expect", &prep.base_oid]);
            return Ok(Preview(
                json!({
                    "status": status, "source_oid": pinned_src_oid, "target_oid": prep.base_oid, "candidate_oid": prep.candidate_oid,
                    "tree": candidate.tree_id, "target": merge_dest_line,
                    "conflicts": prep.conflicted_paths, "conflicted_commit": range_conflict, "checks": checks, "apply": apply,
                    "requires_approval": protection.is_some_and(|p| p.require_approval)
                }),
                failed,
            ));
        }
        match repo.finish_prepared_merge_with_caches(prep, &caches.roots()) {
            Ok(res) => {
                final_res = Some(res);
                break;
            }
            Err(e) if attempt + 1 < max_attempts && e.is::<MergeTargetChanged>() => continue,
            Err(e) => return Err(e),
        }
    }
    let mut res: MergeResult = final_res.expect("land attempt produced result");
    let merge_union = mem::take(&mut res.union_merged);
    res.union_merged = rebase_union;
    add_union_merges(&mut res.union_merged, merge_union);
    let source_name = source.strip_prefix("refs/heads/").unwrap_or(source);
    let source_line_name = if res.has_conflicts {
        None
    } else if source_name != merge_dest_line && repo.get_line(source_name)?.is_some() {
        Some(source_name.to_owned())
    } else if merge_dest_line != line {
        Some(line.clone())
    } else {
        None
    };
    if let Some(ref src_line) = source_line_name
        && let Err(err) = CacheManager::promote_landed_caches(&repo, src_line, &merge_dest_line, &pinned_src_oid, &res.commit_oid)
    {
        eprintln!("warning: landed cleanly, but cache promotion from '{src_line}' to '{merge_dest_line}' skipped: {err:#}");
    }
    let close_target = if !extra.close || res.has_conflicts { None } else { source_line_name.filter(|s| s != MAIN_LAYER) };
    let (mut closed_line, mut kept_open_reason) = (None, None);
    if let Some(target_to_close) = close_target {
        match close_line_checked_at_tip(ctx, &repo, &target_to_close, false, Main(&pinned_src_oid)) {
            Ok(Closed) => closed_line = Some(target_to_close),
            Ok(TipMoved(cur_tip)) => {
                kept_open_reason = Some(format!(
                    "kept '{target_to_close}' open: tip ({}) differs from landed revision ({})",
                    fmt_opt_oid(cur_tip.as_deref()),
                    short_oid(&pinned_src_oid)
                ))
            }
            Err(err) => kept_open_reason = Some(format!("kept '{target_to_close}' open: close failed after landing: {err:#}")),
        }
    }
    Ok(LandOutcome::Merged { result: res, closed_line, kept_open_reason })
}

pub(crate) fn land_merged_json(result: &MergeResult, closed_line: Option<&str>, kept_open_reason: Option<&str>) -> Result<Value> {
    let mut v = to_value(result)?;
    if let Some(closed) = closed_line {
        v["closed_line"] = closed.into();
    }
    if let Some(note) = kept_open_reason {
        v["kept_open_reason"] = note.into();
    }
    Ok(v)
}

pub fn cmd_merge(
    ctx: &CliCtx,
    rev: Option<String>,
    queue: bool,
    target_ref: Option<String>,
    title: Option<String>,
    expect: Option<String>,
    extra: LandExtra,
) -> Result<i32> {
    match execute_land(ctx, rev, queue, target_ref, title, expect, extra)? {
        Preview(report, failed) => {
            ctx.emit_json(&report)?;
            return Ok(i32::from(failed));
        }
        Queued(ch) => {
            ctx.emit_or(&ch, || {
                let needs_review = ctx
                    .open_repo()
                    .ok()
                    .and_then(|r| check_non_check_gate(&r, &ch.target_ref, Some(&ch.id)).ok())
                    .is_some_and(|m| m.iter().any(|x| x == "review:approve"));
                let suffix = if needs_review { format!(" (needs `layr review approve {}`)", ch.id) } else { String::new() };
                println!("Queued change {} ({}) -> {}{suffix}", ch.id, short_oid(&ch.head_oid), ch.target_ref);
            })?;
        }
        LandOutcome::Merged { result: res, closed_line, kept_open_reason } => {
            let exit = i32::from(kept_open_reason.is_some());
            ctx.emit_or(&land_merged_json(&res, closed_line.as_deref(), kept_open_reason.as_deref())?, || {
                print_union_merged(&res.union_merged);
                if res.has_conflicts {
                    println!("Merged into {} with conflicts in: {}", res.commit_oid, res.conflicted_paths.join(", "));
                } else if let Some(closed) = closed_line {
                    println!("Merged cleanly -> {} (closed '{closed}')", res.commit_oid);
                } else if let Some(note) = kept_open_reason {
                    eprintln!("Merged cleanly -> {} ({note})", res.commit_oid);
                } else {
                    println!("Merged cleanly -> {}", res.commit_oid);
                }
            })?;
            return Ok(exit);
        }
    }
    Ok(0)
}

/// One line per file that `merge=union` merged, so no file changes without a report.
pub(crate) fn print_union_merged(list: &[UnionMerge]) {
    for u in list {
        println!("union-merged: {} ({} region{})", u.path, u.regions, if u.regions == 1 { "" } else { "s" });
    }
}

/// With `--json`, print a stop as JSON on stdout. The command still fails with exit code 1.
fn emit_conflict_stop(ctx: &CliCtx, err: Error) -> Error {
    if ctx.json
        && let Some(stop) = err.downcast_ref::<ConflictStop>()
    {
        let _ = ctx.emit_json(stop);
    }
    err
}

/// A result that did not stop: `stopped: false` next to `has_conflicts` and `conflicted_paths`.
fn emit_unstopped_json<T: Serialize>(ctx: &CliCtx, res: &T) -> Result<()> {
    let mut v = to_value(res)?;
    if let Some(obj) = v.as_object_mut() {
        obj.insert("stopped".into(), false.into());
    }
    ctx.emit_json(&v)
}

/// One greppable line for every operation that kept conflict markers.
fn print_conflicts_kept(how: &str, paths: &[String], has_conflicts: bool) {
    if has_conflicts {
        let list = if paths.is_empty() { "(unknown paths)".to_string() } else { paths.join(", ") };
        println!("conflicts {how} in: {list}");
    }
}

/// `--stop-on-conflicts`, or `[rebase] stop_on_conflicts` in the line's effective `layr.toml`.
fn stop_rebase_on_conflicts(repo: &Repo, line: &str, flag: Option<bool>) -> Result<bool> {
    match flag {
        Some(stop) => Ok(stop),
        None => Ok(effective_config(repo, line)?.rebase.stop_on_conflicts.unwrap_or(false)),
    }
}

fn run_conflict_op<T>(
    ctx: &CliCtx,
    stop_on_conflicts: Option<bool>,
    op: impl FnOnce(&Repo, &str, bool) -> Result<(MergeResult, T)>,
    human: impl FnOnce(&str, &MergeResult, T),
) -> Result<()> {
    let (repo, line) = ctx.open_repo_line()?;
    let stop = stop_rebase_on_conflicts(&repo, &line, stop_on_conflicts)?;
    let (res, extra) = op(&repo, &line, stop).map_err(|e| emit_conflict_stop(ctx, e))?;
    if ctx.json {
        return emit_unstopped_json(ctx, &res);
    }
    human(&line, &res, extra);
    Ok(())
}

pub fn cmd_rebase(ctx: &CliCtx, onto: String, stop_on_conflicts: Option<bool>) -> Result<()> {
    run_conflict_op(
        ctx,
        stop_on_conflicts,
        |repo, line, stop| {
            let onto_oid = repo.resolve_exact_rev(Some(line), MAIN_LAYER, &onto)?;
            Ok((repo.rebase_with(line, &onto, stop)?, onto_oid))
        },
        |line, res, onto_oid| {
            if res.base_oid.is_none() {
                // only when the line already contains `onto`
                println!(
                    "Already up to date: line '{line}' already contains {onto} ({}); head stays at {}",
                    short_oid(&onto_oid),
                    short_oid(&res.commit_oid)
                );
                return;
            }
            print_union_merged(&res.union_merged);
            for oid in &res.dropped_commits {
                println!("dropped {}: its change is already in {onto}", short_oid(oid));
            }
            print_conflicts_kept("committed", &res.conflicted_paths, res.has_conflicts);
            if res.has_conflicts {
                println!(
                    "Rebased onto {onto} -> {} with conflicts in: {}",
                    short_oid(&res.commit_oid),
                    res.conflicted_paths.join(", ")
                );
            } else {
                println!("Rebased cleanly -> {}", short_oid(&res.commit_oid));
            }
        },
    )
}

pub fn cmd_stash_push(ctx: &CliCtx, message: Option<String>) -> Result<()> {
    let r = ctx.open_repo()?.stash_push(&ctx.active_line(), message.as_deref())?;
    ctx.emit_or(&json!({ "stash": r }), || println!("Saved stash {r}"))
}

pub fn cmd_stash_pop(ctx: &CliCtx, stash_ref: Option<String>, stop_on_conflicts: Option<bool>) -> Result<()> {
    run_conflict_op(
        ctx,
        stop_on_conflicts,
        |repo, line, stop| Ok((repo.stash_pop_with(line, stash_ref.as_deref(), stop)?, ())),
        |_, res, ()| {
            print_union_merged(&res.union_merged);
            print_conflicts_kept("written", &res.conflicted_paths, res.has_conflicts);
            if res.has_conflicts {
                println!("Restored stash into working tree with conflicts ({} file(s)); stash kept", res.conflicted_paths.len());
            } else {
                println!("Restored stash into working tree (head unchanged at {})", short_oid(&res.commit_oid));
            }
        },
    )
}

pub fn cmd_stash_list(ctx: &CliCtx) -> Result<()> {
    let refs = ctx.open_repo()?.list_refs(Some(MAIN_LAYER), Some("refs/stash/"))?;
    ctx.emit_or(&refs, || {
        for r in &refs {
            println!("{} -> {}", r.name, short_oid(&r.target_oid));
        }
    })
}

pub(crate) fn run_single_commit_op(
    ctx: &CliCtx,
    rev: &str,
    verb: &str,
    stop_on_conflicts: Option<bool>,
    op: impl FnOnce(&Repo, &str, &str, bool) -> Result<MergeResult>,
) -> Result<()> {
    run_conflict_op(
        ctx,
        stop_on_conflicts,
        |repo, line, stop| Ok((op(repo, line, rev, stop)?, ())),
        |_, res, ()| {
            print_union_merged(&res.union_merged);
            print_conflicts_kept("committed", &res.conflicted_paths, res.has_conflicts);
            println!("{verb} {rev} -> {} (conflicts={})", short_oid(&res.commit_oid), res.has_conflicts);
        },
    )
}

// Only public paths may be included in signed notes sent to peers.
fn line_rejection(repo: &Repo, line: &str) -> Result<(Option<String>, Vec<String>)> {
    let changes = repo.workspace_changes(line); // Repairs pending workspace updates before reading HEAD.
    let head = main_head(repo, line)?;
    let Ok(mut changes) = changes else { return Ok((head, vec![])) };
    let mut paths = head.as_deref().map_or_default(|h| repo.unlanded_paths_against_ref("refs/heads/main", h));
    paths.extend(changes.remove("main").into_iter().flatten().map(|e| e.path));
    Ok((head, paths))
}

fn main_head(repo: &Repo, line: &str) -> Result<Option<String>> {
    Ok(repo.get_line(line)?.and_then(|mut l| l.layer_heads.remove("main")))
}

fn record_rejection(repo: &Repo, head: Option<&str>, reason: &str, paths: Vec<String>) -> Result<()> {
    let (kind, id) = match head {
        Some(oid) if !oid.is_empty() => ("commit", oid),
        _ => ("ref", "refs/heads/main"),
    };
    add_note(repo, kind, id, "rejected", reason, &paths)?;
    Ok(())
}

/// Close and MCP checkpoint rollback annotate only discarded files. Empty paths
/// would attach a note to every file on a shared base commit.
pub(crate) fn discard<T>(
    repo: &Repo,
    line: &str,
    reason: Option<&str>,
    action: impl FnOnce() -> Result<T>,
) -> Result<(T, Option<Error>)> {
    let Some(reason) = reason.filter(|s| !s.trim().is_empty()) else {
        return Ok((action()?, None));
    };
    let (head, paths) = line_rejection(repo, line)?;
    let result = action()?;
    // A note failure must never prompt a retry of the successful action.
    let warning = if paths.is_empty() { None } else { record_rejection(repo, head.as_deref(), reason, paths).err() };
    Ok((result, warning))
}

/// Refuse a command that works on one line when it runs outside every line, or when its line does not exist.
pub(crate) fn require_ctx_line(ctx: &CliCtx, repo: &Repo, what: &str) -> Result<()> {
    match &ctx.line {
        Some(name) => {
            let line = repo.require_line(name)?;
            if ctx.explicit_line.is_none() && !path_is_within(&ctx.cwd, Path::new(&line.path)) {
                bail!("{what}, and {} is not inside line '{name}'; cd into a line folder or pass -l <line>", ctx.cwd.display());
            }
            Ok(())
        }
        None => bail!("{what}, and {} is not inside a line; cd into a line folder or pass -l <line>", ctx.cwd.display()),
    }
}

pub(crate) fn undo_with_fuse_sync(
    ctx: &CliCtx,
    repo: &Repo,
    expected_op_id: Option<&str>,
    reason: Option<&str>,
) -> Result<(OpLogEntry, Option<Error>)> {
    if ctx.explicit_line.is_some() || expected_op_id.is_none() {
        require_ctx_line(ctx, repo, "undo without `--op <id>` (MCP: expected_op_id) takes back an op of one line")?;
    }
    // Use the same before/after pair for live mounts and project-wide undo attribution.
    let reason = reason.filter(|s| !s.trim().is_empty());
    let before: BTreeMap<_, _> = repo
        .list_lines()
        .unwrap_or_default()
        .into_iter()
        .filter(|l| reason.is_some() || l.mount_kind == "fuse")
        .map(|l| (l.name, (l.mount_kind, l.layer_heads)))
        .collect();
    let op = repo.undo_expected_for_line(Some(&ctx.active_line()), expected_op_id)?;
    if matches!(op.kind.as_str(), "line_new" | "line_fork") {
        trigger_trash_reap(&ctx.home);
    }
    let mut moved = BTreeMap::new();
    let empty = BTreeMap::new();
    for l in repo.list_lines().unwrap_or_default() {
        let prior = before.get(&l.name);
        if reason.is_some()
            && let Some((_, heads)) = prior
            && let (Some(old), Some(new)) = (heads.get("main"), l.layer_heads.get("main"))
            && old != new
        {
            moved.insert(l.name.clone(), (old, new.clone()));
        }
        let prev_fuse = prior.filter(|(kind, _)| kind == "fuse").map(|(_, heads)| heads);
        if l.mount_kind == "fuse" && prev_fuse != Some(&l.layer_heads) {
            let prev = prev_fuse.unwrap_or(&empty);
            let mut clear = repo.committed_changed_paths(prev, &l.layer_heads, &[]);
            clear.extend(repo.committed_changed_paths(&l.layer_heads, prev, &[]));
            clear.sort();
            clear.dedup();
            let _ = host_try_switch_base(&ctx.home, &repo.project, &l.name, now_unix(), l.layer_heads, false, clear);
        }
    }
    let warning = reason.and_then(|reason| {
        let head =
            moved.values().next().map(|(_, oid)| oid.clone()).or_else(|| main_head(repo, &ctx.active_line()).ok().flatten());
        let mut paths = vec![];
        for (old, new) in moved.values() {
            if let Ok(Some(diff)) = repo.changed_paths_between(new, old) {
                paths.extend(diff);
            }
        }
        record_rejection(repo, head.as_deref(), reason, paths).err()
    });
    Ok((op, warning))
}

fn warn_reason_note(action: &str, err: Option<Error>) {
    if let Some(e) = err {
        eprintln!("warning: {action}, but failed to record --reason note: {e}");
    }
}

pub fn cmd_undo(ctx: &CliCtx, expected_op_id: Option<String>, reason: Option<&str>) -> Result<()> {
    let (op, warning) = undo_with_fuse_sync(ctx, &ctx.open_repo()?, expected_op_id.as_deref(), reason)?;
    warn_reason_note("undo succeeded", warning);
    ctx.emit_or(&op, || println!("Undid op {} [{}]: {}", op.op_id, op.kind, op.summary))
}

pub fn cmd_op_log(ctx: &CliCtx, limit: usize) -> Result<()> {
    let ops = ctx.open_repo()?.op_log(limit)?;
    ctx.emit_or(&ops, || {
        for op in &ops {
            println!("{}  [{}] {}", op.op_id, op.kind, op.summary);
        }
    })
}

/// RAII guard tracking directories atomically created by this operation (`fs::create_dir`),
/// guaranteeing pre-existing directories are never removed on rollback or concurrent races.
#[derive(Default)]
pub(crate) struct OwnedDirsGuard(Vec<PathBuf>);
impl OwnedDirsGuard {
    pub(crate) fn create_fresh(&mut self, p: &Path) -> Result<()> {
        if let Some(par) = p.parent() {
            create_dir_all(par)?;
        }
        fs::create_dir(p).map_err(|e| {
            if e.kind() == AlreadyExists {
                anyhow!("refusing to overwrite occupied destination '{}'", p.display())
            } else {
                e.into()
            }
        })?;
        self.0.push(p.to_path_buf());
        Ok(())
    }
    pub(crate) fn disarm(mut self) {
        self.0.clear();
    }
}
impl Drop for OwnedDirsGuard {
    fn drop(&mut self) {
        for p in self.0.iter().rev() {
            let _ = fs::remove_dir_all(p);
        }
    }
}

fn ensure_project_subdir_safe(repo: &Repo, sub: &str) -> Result<PathBuf> {
    let dir = repo.project_dir.join(sub);
    if dir.symlink_metadata().is_err() {
        create_dir_all(&dir)?;
    }
    repo.validated_project_subdir(sub).ok_or_else(|| anyhow!("refusing to use unsafe or symlinked project subdir '{sub}'"))
}

#[derive(Serialize)]
pub(crate) struct CreatedLine {
    #[serde(flatten)]
    pub line: LineRecord,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub caches: CacheOutcomes,
}

impl CreatedLine {
    pub(crate) fn emit(mut self, ctx: &CliCtx, repo: &Repo, verb: &str) -> Result<()> {
        if ctx.json {
            if let Some(head) = self.line.layer_heads.get(MAIN_LAYER) {
                self.line.unlanded_paths = repo.unlanded_paths_against_ref("refs/heads/main", head);
            }
            return ctx.emit_json(&self);
        }
        let kind = match (self.line.mount_kind.as_str(), self.line.is_attached) {
            ("fuse", true) => "live FSKit ",
            ("fuse", false) => "live FUSE3 ",
            _ => "",
        };
        println!("{verb} {kind}line '{}' at {}", self.line.name, self.line.path);
        print_caches(&self.caches);
        Ok(())
    }
}

/// A name for a new line. The words that list workspaces are refused here only: older lines can have them.
fn validate_new_line_name(name: &str) -> Result<()> {
    if matches!(name, "ls" | "list" | "lines") {
        bail!("'{name}' cannot be a workspace name; use `layr ls` to list workspaces");
    }
    Repo::validate_line_name(name)
}

pub(crate) fn create_line_with_policy(repo: &Repo, name: String, opts: ForkOptions) -> Result<CreatedLine> {
    validate_new_line_name(&name)?;
    let has_write_policy = opts.read_only || !opts.allow_write.is_empty() || !opts.deny_write.is_empty();
    let write_policy = WritePolicy { read_only: opts.read_only, allow_write: opts.allow_write, deny_write: opts.deny_write };
    // Retained work is restored into a local native copy on every platform.
    let replay = opts.from.as_deref().is_some_and(|r| r.starts_with("run:"));
    if replay && has_write_policy {
        bail!("run inputs cannot be combined with write-policy flags");
    }
    if !replay && opts.attach.is_none() {
        #[cfg(target_os = "macos")]
        host_vfs::ensure_fskit_manifest(repo)?;
        let volume = fskit_volume(repo)?;
        if volume.is_some() || host_health(&repo.home).is_some_and(|h| h.vfs_backend.starts_with("linux-fuse3")) {
            let heads = repo.initial_line_heads(&name, opts.from.as_deref(), !opts.no_private)?;
            return create_live_line(repo, name, heads, None, &opts.mount, write_policy, volume);
        }
    }
    if has_write_policy {
        bail!("write policy requires a live LayrFS host (Linux FUSE3 or a mounted macOS FSKit project)");
    }
    let fresh_checkout = opts.attach.is_none() && !replay;
    let (line, mut caches) = repo.create_native_line_prepared(
        &name,
        opts.from.as_deref(),
        opts.attach.as_deref(),
        !opts.no_private,
        None,
        |line, lowered| warm_line_mode(repo, line, &opts.mount, None, false, fresh_checkout, opts.from.as_deref(), Some(lowered)),
    )?;
    report_missing(&mut caches, &opts.mount);
    Ok(CreatedLine { line, caches })
}

pub fn cmd_line_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    if ctx.json {
        return ctx.emit_json(&repo.line_summaries()?);
    }
    for l in repo.list_lines()? {
        let head = l.layer_heads.get(MAIN_LAYER).map(|h| short_oid(h)).unwrap_or_else(|| "empty".into());
        println!("{:<18} {:<10} last_dirty={:<3} {}", l.name, head, l.dirty_paths.len(), l.path);
    }
    let archived = repo.list_archived_lines()?.len();
    if archived > 0 {
        println!("({archived} archived lines not shown: `layr sys archive --list`)");
    }
    Ok(())
}

fn check_offline_state(repo: &Repo, line: &LineRecord) -> Result<()> {
    let dir = repo.project_dir.join("vfs-state").join(line.storage_key());
    let (journal, epochs) = (dir.join("journal.bin"), dir.join("epochs"));
    if journal.try_exists()?
        && MetadataJournal::read_complete_ops(&journal)?.iter().any(|op| !matches!(op, JournalOp::ManagedLink { .. }))
    {
        bail!("line '{}' has offline LayrFS state, mount it and preserve the edits first", line.name);
    }
    if epochs.try_exists()? {
        for entry in read_dir(epochs)? {
            let files = entry?.path().join("files");
            if files.try_exists()? && read_dir(files)?.next().is_some() {
                bail!("line '{}' has offline LayrFS files, mount it and preserve the edits first", line.name);
            }
        }
    }
    Ok(())
}

// Older macOS clients exposed a native checkout and an independent writable
// FSKit upper under the same name. A native scan cannot see the latter.
fn check_native_view(repo: &Repo, line: &LineRecord) -> Result<Option<String>> {
    if !repo.has_legacy_fskit_view(line)? {
        return Ok(None);
    }
    let Some(fm) = fskit_monitor(repo, &line.name)? else {
        check_offline_state(repo, line)?;
        return Ok(None);
    };
    fm.require_writable_open_tracking()?;
    if !fm.dirty_paths.unwrap_or(fm.paths).is_empty() {
        bail!("line '{}' has unsaved FSKit edits, copy them out of the volume first", line.name);
    }
    Ok(Some(fm.token))
}

enum ExpectedTip<'a> {
    Any,
    Main(&'a str),
    Merged(&'a LineRecord),
}

fn line_heads_merged_into_main(repo: &Repo, l: &LineRecord) -> Result<bool> {
    let main_heads = repo.require_line(MAIN_LAYER)?.layer_heads;
    if !l.layer_heads.contains_key(MAIN_LAYER) {
        bail!("missing main head");
    }
    l.layer_heads.iter().try_fold(true, |ok, (layer, tip)| {
        if !ok {
            return Ok(false);
        }
        let target = main_heads
            .get(layer)
            .cloned()
            .or_else(|| repo.get_ref(layer, &format!("refs/layers/{layer}/heads/main")).ok().flatten().map(|r| r.target_oid));
        target.map_or(Ok(false), |t| repo.is_ancestor(tip, &t).with_context(|| format!("verify layer '{layer}'")))
    })
}

enum CloseOutcome {
    Closed,
    TipMoved(Option<String>),
}

pub(crate) fn close_line_checked(ctx: &CliCtx, repo: &Repo, name: &str, force: bool) -> Result<()> {
    let _ = close_line_checked_at_tip(ctx, repo, name, force, Any)?;
    Ok(())
}

/// Close line `name` cleanly. Verifies the expected `main` tip or merged source generation
/// under coordinated workspace locks; returns `TipMoved` without closing if anything moved.
fn close_line_checked_at_tip(
    ctx: &CliCtx,
    repo: &Repo,
    name: &str,
    force: bool,
    expected: ExpectedTip<'_>,
) -> Result<CloseOutcome> {
    if name == MAIN_LAYER {
        bail!("cannot delete primary line 'main'");
    }
    let tip_moved = |lr: &LineRecord| -> Result<Option<CloseOutcome>> {
        let cur = lr.layer_heads.get(MAIN_LAYER).cloned();
        Ok(match expected {
            Any => None,
            Main(exp) => (cur.as_deref() != Some(exp)).then_some(TipMoved(cur)),
            Merged(orig) => {
                let same_gen = lr.change_id == orig.change_id
                    && lr.storage_id == orig.storage_id
                    && lr.created_at == orig.created_at
                    && lr.layer_heads == orig.layer_heads;
                (!same_gen || !repo.line_moved_since_creation(lr)? || !line_heads_merged_into_main(repo, lr)?)
                    .then_some(TipMoved(cur))
            }
        })
    };
    let acquire_locks = || -> Result<Vec<layr_core::repo::LineWorkspaceGuard>> {
        let mut names = vec![name];
        if matches!(expected, Merged(_)) {
            names.push(MAIN_LAYER);
        }
        names.sort_unstable();
        names.into_iter().map(|n| repo.lock_line_workspace(n)).collect()
    };
    let mut ws_lock = acquire_locks()?;
    let mut lr = repo.require_line(name)?;
    if let Some(moved) = tip_moved(&lr)? {
        return Ok(moved);
    }
    let native = lr.mount_kind != "fuse";
    let closed = |ws_lock| {
        drop(ws_lock);
        trigger_trash_reap(&ctx.home);
        Ok(Closed)
    };
    if native && !repo.has_legacy_fskit_view(&lr)? {
        if !force {
            repo.check_line_clean_for_delete_unlocked(name)?;
        }
        repo.delete_checked_line(name, force)?;
        return closed(ws_lock);
    }
    let refresh_token = |lr: &LineRecord| -> Result<Option<String>> {
        if native {
            if force { Ok(None) } else { check_native_view(repo, lr) }
        } else if lr.is_attached {
            let token = fskit_monitor(repo, name)?.map(|fm| fm.token);
            if token.is_none() && !force {
                bail!("mount the FSKit project before closing '{name}'");
            }
            Ok(token)
        } else {
            Ok(host_try_fsmonitor(&ctx.home, &repo.project, name, "0").map(|fm| fm.token))
        }
    };
    let mut token = refresh_token(&lr)?;
    if !native && !lr.is_attached && !force && token.is_none() {
        if lr.storage_id.is_none() {
            bail!(
                "line '{name}' is a legacy LayrFS line (no storage id) and cannot be remounted to verify cleanliness; pass --force to close it"
            );
        }
        let orig_id = (lr.storage_id.clone(), lr.mount_kind.clone(), lr.is_attached);
        drop(ws_lock);
        let recovered = host_try_recover_line(&ctx.home, &repo.project, name)?;
        ws_lock = acquire_locks()?;
        lr = repo.require_line(name)?;
        if (lr.storage_id.clone(), lr.mount_kind.clone(), lr.is_attached) != orig_id {
            bail!("line '{name}' was replaced concurrently while recovering; retry");
        }
        if let Some(moved) = tip_moved(&lr)? {
            return Ok(moved);
        }
        if recovered {
            token = refresh_token(&lr)?;
        }
    }
    use Detach::*;
    let mut attempt = 0;
    let detached = loop {
        attempt += 1;
        if !force {
            if !native && token.is_none() {
                bail!(
                    "line '{name}' is an offline LayrFS line; start or restart `layr host` to verify cleanliness or pass --force"
                );
            }
            // On a mounted line the scan sees ignored files and reverted edits.
            repo.check_line_clean_for_delete_unlocked(name)?;
        }
        let expected = (!force).then_some(token.as_deref()).flatten();
        match host_unmount_checked(&ctx.home, &repo.project, name, expected)? {
            Stale if attempt < 3 => token = refresh_token(&lr)?,
            Stale => bail!("line '{name}' kept changing concurrently while closing; retry"),
            d => break d,
        }
    };
    if detached == Absent && token.is_some() {
        bail!("failed to unmount live LayrFS line '{name}', refusing to delete active mount");
    }
    #[cfg(target_os = "linux")]
    if detached == Absent
        && !native
        && !lr.is_attached
        && force
        && let Some(lines_dir) = repo.validated_project_subdir("lines")
    {
        host_vfs::recovery::detach_dead_mount(&lines_dir.join(name), &format!("{}/{name}", repo.project))?;
    }
    if !force && detached != Checked {
        if native {
            // Legacy native FSKit close: always recheck detached journal when detach was not
            // token-verified (including when the view started offline and mounted mid-scan).
            check_offline_state(repo, &lr)?;
        } else if token.is_some() {
            let hint = if lr.is_attached { "update the FSKit extension" } else { "restart host" };
            bail!("detached live LayrFS line '{name}' without verifying token; {hint} or pass --force");
        }
    }
    // Re-check external native Git state after detach (Git writes bypass FUSE fsmonitor).
    if !force && !native {
        repo.check_line_git_clean_unlocked(&lr).with_context(|| {
            format!("line '{name}' was detached and is now offline; restart `layr host` to remount it or pass --force")
        })?;
    }
    delete_with_fskit_manifest(repo, name, force)?;
    closed(ws_lock)
}

fn validate_expect_tip(exp: &str) -> Result<&str> {
    if !(exp.len() == 40 || exp.len() == 64) || !exp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        bail!("invalid --expect-tip '{exp}': expected a full 40- or 64-character lowercase hex commit OID");
    }
    Ok(exp)
}

pub(crate) fn main_line_dir(repo: &Repo) -> String {
    repo.get_line(MAIN_LAYER)
        .ok()
        .flatten()
        .map(|m| m.path)
        .unwrap_or_else(|| repo.project_dir.join("lines/main").display().to_string())
}

pub(crate) fn refuse_close_if_cwd_inside(repo: &Repo, guard_cwd: Option<&Path>, name: &str) -> Result<()> {
    if let Some(orig) = guard_cwd
        && name != MAIN_LAYER
        && let Some(lr) = repo.get_line(name)?
        && !(lr.is_attached && lr.mount_kind != "fuse")
        && path_is_within(orig, Path::new(&lr.path))
    {
        bail!(
            "refusing to close line '{name}' while your shell's cwd is inside it (that would orphan cwd).\nRun:\n  cd {} && layr close {}",
            shell_quote_arg(&main_line_dir(repo)),
            shell_quote_arg(name),
        );
    }
    Ok(())
}

pub fn cmd_line_delete(
    ctx: &CliCtx,
    guard_cwd: Option<&Path>,
    name: String,
    force: bool,
    reason: Option<&str>,
    expect_tip: Option<&str>,
) -> Result<()> {
    let expected = expect_tip.map(validate_expect_tip).transpose()?;
    let repo = ctx.open_repo()?;
    refuse_close_if_cwd_inside(&repo, guard_cwd, &name)?;
    let exp_tip = expected.map_or(Any, Main);
    let (_, warning) = discard(&repo, &name, reason, || match close_line_checked_at_tip(ctx, &repo, &name, force, exp_tip)? {
        Closed => Ok(()),
        TipMoved(cur) => bail!(
            "kept '{name}' open: tip ({}) differs from --expect-tip ({})",
            fmt_opt_oid(cur.as_deref()),
            expected.map_or_default(short_oid)
        ),
    })?;
    warn_reason_note("line closed", warning);
    ctx.emit_or(&json!({ "closed": name, "force": force }), || println!("Deleted line '{name}'"))
}

pub fn cmd_close(ctx: &CliCtx, guard_cwd: Option<&Path>, a: CloseArgs) -> Result<()> {
    if let Some(pid) = a.pod_id {
        return cmd_node_unmount(ctx, a.socket, pid);
    }
    if a.merged {
        return cmd_close_merged(ctx, guard_cwd);
    }
    let name = a.name.context("specify a workspace name: `layr close <name>`")?;
    cmd_line_delete(ctx, guard_cwd, name, a.force, a.reason.as_deref(), a.expect_tip.as_deref())
}

pub fn cmd_close_merged(ctx: &CliCtx, guard_cwd: Option<&Path>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let (mut closed, mut skipped) = (Vec::<String>::new(), Vec::<(String, String)>::new());
    for l in repo.list_lines()?.into_iter().filter(|l| l.name != MAIN_LAYER) {
        if !repo.line_moved_since_creation(&l)? {
            continue;
        }
        match line_heads_merged_into_main(&repo, &l) {
            Err(e) => {
                skipped.push((l.name, format!("{e:#}")));
                continue;
            }
            Ok(false) => continue,
            Ok(true) => {}
        }
        let head = l.layer_heads.get(MAIN_LAYER).map(String::as_str);
        let res = refuse_close_if_cwd_inside(&repo, guard_cwd, &l.name).and_then(|()| {
            match close_line_checked_at_tip(ctx, &repo, &l.name, false, Merged(&l))? {
                Closed => Ok(()),
                TipMoved(cur) => {
                    bail!("changed concurrently ({} -> {})", fmt_opt_oid(head), fmt_opt_oid(cur.as_deref()))
                }
            }
        });
        match res {
            Ok(()) => closed.push(l.name),
            Err(e) => skipped.push((l.name, format!("{e:#}"))),
        }
    }
    let skipped_json: Vec<Value> = skipped.iter().map(|(n, why)| json!({ "name": n, "reason": why })).collect();
    ctx.emit_or(&json!({ "closed": closed, "skipped": skipped_json }), || {
        for n in &closed {
            println!("Deleted merged line '{n}'");
        }
        for (n, why) in &skipped {
            eprintln!("skipped '{n}': {why}");
        }
        if closed.is_empty() && skipped.is_empty() {
            println!("No merged lines to close.");
        }
    })
}

fn create_live_line(
    repo: &Repo,
    name: String,
    layer_heads: BTreeMap<String, String>,
    source: Option<&LineRecord>,
    mounts: &[String],
    write_policy: WritePolicy,
    volume: Option<PathBuf>,
) -> Result<CreatedLine> {
    let _locks = repo.lock_line_creation(&name, source)?;
    let sid = Repo::new_line_storage_id();
    let mut owned = OwnedDirsGuard::default();
    let mount = match &volume {
        Some(root) => root.join("lines").join(&name),
        None => {
            let dir = repo.create_line_dir(&name)?;
            owned.0.push(dir.clone());
            dir
        }
    };
    let state = ensure_project_subdir_safe(repo, "vfs-state")?.join(&sid);
    owned.create_fresh(&state)?;
    let line = LineRecord {
        name: name.clone(),
        path: mount.to_string_lossy().into_owned(),
        mount_kind: "fuse".into(),
        layer_heads,
        active_epoch: 0,
        attached_ref: Some(format!("refs/heads/{name}")),
        change_id: new_change_id(),
        dirty_paths: vec![],
        unlanded_paths: vec![],
        storage_id: Some(sid),
        is_attached: volume.is_some(),
        created_at: now_unix(),
        write_activity: Default::default(),
        write_activity_gen: 0,
        pending_workspace_op: false,
    };
    let head = line.layer_heads.get(MAIN_LAYER).map(String::as_str);
    let git = repo.prepare_fuse_git(&line)?;
    owned.0.push(git.clone());
    let exe = env::current_exe().context("locate the layr binary for core.fsmonitor")?;
    let hook = live_fsmonitor_hook(&exe, &repo.home, &repo.project, &line.name)?;
    let cache_existed = repo.project_dir.join("caches").join(&line.name).symlink_metadata().is_ok();
    let mut warm = prepare_fuse_caches(repo, &line.name, &mount, head, now_unix(), mounts, source)?;
    let mut managed_links = mem::take(&mut warm.managed_links);
    let cache_links: Vec<&str> = managed_links.keys().map(String::as_str).collect();
    sync_git_info_exclude(&git, &cache_links)?;
    managed_links.insert(".git".into(), git.to_string_lossy().into_owned());
    let mut req = MountLineRequest {
        project: repo.project.clone(),
        line_name: line.name.clone(),
        mount_point: line.path.clone(),
        state_dir: state.to_string_lossy().into_owned(),
        baseline_mtime: warm.baseline_mtime,
        managed_links,
        layer_heads: line.layer_heads.clone(),
        use_uring: volume.is_none(),
        write_policy,
    };
    let mount_res = if volume.is_some() {
        mount_fskit(&repo.home, &mut req, source.map(|s| s.name.as_str())).map(|()| true)
    } else if let Some(src) = source {
        host_try_fork(
            &repo.home,
            &ForkLineRequest {
                project: repo.project.clone(),
                src_line: src.name.clone(),
                dst_line: line.name.clone(),
                dst_mount_point: line.path.clone(),
                dst_state_dir: req.state_dir.clone(),
                dst_managed_links: mem::take(&mut req.managed_links),
            },
        )
    } else {
        host_try_mount_line(&repo.home, &req)
    };
    let mounted = match mount_res {
        Ok(v) => v,
        Err(e) => {
            // A lost or timed-out response may leave this state mounted. Never remove
            // backing dirs or recurse through a potentially live mountpoint.
            owned.disarm();
            fs::remove_dir_all(&git).with_context(|| format!("{e:#}; could not remove {}", git.display()))?;
            return Err(e);
        }
    };
    if !mounted {
        bail!("host declined live LayrFS line '{}'", line.name);
    }
    let result = (|| {
        if volume.is_some() && repo.vfs_offline(&line) {
            bail!("FSKit did not expose '{}' at {}", line.name, line.path);
        }
        warm.finish_line(repo, &line)?;
        if !cache_existed {
            repo.mark_line_cache_owner(&line);
        }
        let register = || repo.register_fuse_line(&line);
        if volume.is_some() { write_macos_fskit_manifest(&repo.home, &req, register) } else { register() }
    })();
    if let Err(e) = result {
        if !host_try_unmount_line(&repo.home, &repo.project, &line.name).unwrap_or(false) {
            owned.disarm();
            repo.abandon_fuse_git(&line).with_context(|| format!("{e:#}; could not release {}", git.display()))?;
        }
        return Err(e);
    }
    owned.disarm();
    // The new line's files are its head tree, which the index holds: Git may trust every entry
    // until the host reports a write. Without this the first `git status` reads every file.
    let written = || {
        host_try_fsmonitor(&repo.home, &repo.project, &line.name, "0")
            .and_then(|r| r.git_changes())
            .map(|(_, p)| p)
            .context("the LayrFS host did not list the line's writes, or does not track files open for writing")
    };
    match mark_index_fsmonitor_valid(Path::new(&line.path), &git, &hook, written) {
        Ok(None) => {}
        Ok(Some(why)) => eprintln!("warning: Git will check every file of '{}' once: {why}", line.name),
        Err(e) => bail!(
            "line '{}' was created, but its Git index may trust changed files: {e:#}\n\
            fix it with: git -C '{}' ls-files -z | git -C '{}' update-index -z --no-fsmonitor-valid --stdin",
            line.name,
            line.path,
            line.path
        ),
    }
    let mut caches = warm.reports.iter().map(|r| (r.cache_name.clone(), cache_outcome(r))).collect();
    report_missing(&mut caches, mounts);
    Ok(CreatedLine { line, caches })
}

pub(crate) fn fork_line(repo: &Repo, dst: String, name: String, mounts: &[String]) -> Result<CreatedLine> {
    validate_new_line_name(&dst)?;
    let src = repo.get_line(&name)?.ok_or_else(|| anyhow!("source line '{name}' not found"))?;
    if src.mount_kind == "fuse" {
        if host_try_fsmonitor(&repo.home, &repo.project, &name, "0").is_none() {
            bail!("cannot fork offline FUSE line '{name}'; start layr host first");
        }
        let volume = if src.is_attached {
            if repo.vfs_offline(&src) {
                bail!("remount the FSKit project at its original path before forking");
            }
            Some(fskit_volume(repo)?.context("mount the FSKit project before forking")?)
        } else {
            None
        };
        create_live_line(repo, dst, src.layer_heads.clone(), Some(&src), mounts, Default::default(), volume)
    } else {
        let token = check_native_view(repo, &src)?;
        let (line, mut caches) = repo.create_native_line(&dst, None, None, true, Some(&src), |line| {
            let caches = warm_line(repo, line, mounts, Some(&src), false)?;
            if token != check_native_view(repo, &src)? {
                bail!("input_changed: FSKit source changed while forking");
            }
            Ok(caches)
        })?;
        report_missing(&mut caches, mounts);
        Ok(CreatedLine { line, caches })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CliCheckpointMeta {
    epoch: u32,
    created_at: i64,
    label: Option<String>,
    deleted_paths: Vec<String>,
    #[serde(default)]
    base_heads: Option<BTreeMap<String, String>>,
    #[serde(default)]
    live_vfs: bool,
}

fn load_cli_checkpoints_checked(dir: &Path) -> (Vec<CliCheckpointMeta>, Vec<(String, String)>) {
    let (mut out, mut damaged, mut seen) = (vec![], vec![], HashSet::new());
    let Ok(rd) = read_dir(dir) else {
        return (out, damaged);
    };
    let entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    // Pass order: live VFS (`v_*.meta.json`), native sibling (`e_*.meta.json`), legacy (`e_*/.checkpoint.json`).
    let mut push = |name: String, path: PathBuf, force_live: Option<bool>| match fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str::<CliCheckpointMeta>(&s).map_err(|e| e.to_string()))
    {
        Ok(mut m) => {
            let has_tree = dir.join(format!("e_{}", m.epoch)).join("tree").is_dir();
            if force_live.is_none() && !m.live_vfs && m.base_heads.is_some() && !has_tree {
                damaged.push((name, format!("checkpoint epoch {} data directory is missing", m.epoch)));
                return;
            }
            m.live_vfs = force_live.unwrap_or(m.live_vfs || !has_tree);
            if seen.insert((m.live_vfs, m.epoch)) {
                out.push(m);
            }
        }
        Err(err) => damaged.push((name, err)),
    };
    for (prefix, force_live) in [("v_", Some(true)), ("e_", None)] {
        for p in &entries {
            if let Some(n) = p.file_name().and_then(|n| n.to_str())
                && n.starts_with(prefix)
                && n.ends_with(".meta.json")
            {
                push(n.to_owned(), p.clone(), force_live);
            }
        }
    }
    for p in &entries {
        let legacy = p.join(".checkpoint.json");
        if p.is_dir() && legacy.exists() {
            let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("checkpoint");
            push(format!("{n}/.checkpoint.json"), legacy, Some(false));
        }
    }
    out.sort_by_key(|m| (m.created_at, m.epoch, m.live_vfs));
    damaged.sort();
    (out, damaged)
}

/// The epoch in a checkpoint metadata name: `<kind>_<epoch>.meta.json` or `e_<epoch>/.checkpoint.json`.
fn checkpoint_epoch(name: &str, kind: char) -> Option<u64> {
    let rest = name.strip_prefix(kind)?.strip_prefix('_')?;
    rest.strip_suffix(".meta.json").or_else(|| rest.strip_suffix("/.checkpoint.json"))?.parse().ok()
}

fn set_line_active_epoch(repo: &Repo, line_name: &str, epoch: u64) -> Result<()> {
    repo.db.write(|tx| {
        tx.execute("UPDATE lines SET active_epoch = ?1 WHERE name = ?2", rusqlite::params![epoch as i64, line_name])?;
        Ok(())
    })
}

fn copy_entry_file(src: &Path, dst: &Path, meta: &fs::Metadata) -> Result<()> {
    if let Some(p) = dst.parent() {
        create_dir_all(p)?;
    }
    if meta.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let _ = remove_file(dst);
            std::os::unix::fs::symlink(fs::read_link(src)?, dst)?;
        }
    } else if meta.is_file() {
        reflink_file(src, dst)?;
    }
    Ok(())
}

pub(crate) fn execute_checkpoint_save(ctx: &CliCtx, message: Option<String>) -> Result<Value> {
    let (repo, line_name, line_pre) = ctx.open_line()?;
    let ckpt_root = ckpt_dir(&repo, &line_pre);
    let label = message.clone().unwrap_or_default();
    let _ws_lock = repo.lock_line_workspace(&line_name)?;
    if line_pre.mount_kind == "fuse" {
        create_dir_all(&ckpt_root)?;
        let probe = ckpt_root.join(format!(".probe.{}.{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        fs::write(&probe, b"")?;
        let _ = remove_file(&probe);
        let Some(epoch) = host_try_checkpoint(&ctx.home, &repo.project, &line_name, &label) else {
            bail!(
                "live LayrFS checkpoint failed for line '{line_name}'; ensure `layr host` is running and state directory is writable"
            );
        };
        let meta = CliCheckpointMeta {
            epoch: epoch as u32,
            created_at: now_unix(),
            label: message,
            live_vfs: true,
            ..Default::default()
        };
        fs::write(ckpt_root.join(format!("v_{epoch}.meta.json")), serde_json::to_vec_pretty(&meta)?)?;
        set_line_active_epoch(&repo, &line_name, epoch)?;
        return Ok(json!({ "epoch": epoch, "live_vfs": true, "line": line_name }));
    }
    repo.repair_pending_workspace_unlocked(&line_name)?;
    let line = repo.require_line(&line_name)?;
    if line.mount_kind == "lazy" {
        bail!("line '{line_name}' is a lazy (unmaterialized) clone; run `layr pull` to hydrate before creating checkpoints");
    }
    check_native_view(&repo, &line)?;
    create_dir_all(&ckpt_root)?;
    let mut next_epoch =
        load_cli_checkpoints_checked(&ckpt_root).0.iter().filter(|m| !m.live_vfs).map(|m| m.epoch).max().map_or(1, |e| e + 1);
    while ckpt_root.join(format!("e_{next_epoch}.meta.json")).exists() || ckpt_root.join(format!("e_{next_epoch}")).exists() {
        next_epoch += 1;
    }
    let tree_dir = ckpt_root.join(format!("e_{next_epoch}")).join("tree");
    create_dir_all(&tree_dir)?;
    let (root, mut deleted_paths) = (Path::new(&line.path), vec![]);
    for entry in repo.workspace_changes_unlocked(&line)?.values().flatten() {
        if entry.kind == Deleted {
            if root.join(&entry.path).symlink_metadata().is_err() {
                deleted_paths.push(entry.path.clone());
            }
            continue;
        }
        let (src, dst) = (root.join(&entry.path), tree_dir.join(&entry.path));
        if let Ok(meta) = symlink_metadata(&src) {
            copy_entry_file(&src, &dst, &meta)?;
        }
    }
    let meta = CliCheckpointMeta {
        epoch: next_epoch,
        created_at: now_unix(),
        label: message,
        deleted_paths,
        base_heads: Some(line.layer_heads),
        live_vfs: false,
    };
    fs::write(ckpt_root.join(format!("e_{next_epoch}.meta.json")), serde_json::to_vec_pretty(&meta)?)?;
    set_line_active_epoch(&repo, &line_name, u64::from(next_epoch))?;
    Ok(to_value(&meta)?)
}

pub fn cmd_checkpoint_save(ctx: &CliCtx, message: Option<String>) -> Result<()> {
    let val = execute_checkpoint_save(ctx, message)?;
    ctx.emit_or(&val, || {
        if val["live_vfs"] == true {
            println!("Saved 1-ms VFS checkpoint epoch {} for live line '{}'", val["epoch"], val["line"].as_str().unwrap_or(""));
        } else {
            let lbl = val["label"].as_str().map_or_default(|l| format!(" ({l})"));
            println!("Saved checkpoint epoch {} for line '{}'{}", val["epoch"], ctx.active_line(), lbl);
        }
    })
}

pub(crate) fn execute_checkpoint_rollback(ctx: &CliCtx, repo: &Repo, epoch: Option<u32>) -> Result<Value> {
    let line_name = ctx.active_line();
    let line_pre = repo.require_line(&line_name)?;
    let ckpt_root = ckpt_dir(repo, &line_pre);
    let _ws_lock = repo.lock_line_workspace(&line_name)?;
    if line_pre.mount_kind == "fuse" {
        let Some(target) = host_try_rollback(&ctx.home, &repo.project, &line_name, epoch.map(u64::from)) else {
            bail!("live LayrFS host failed to roll back line '{line_name}'; ensure `layr host` is running and epoch exists");
        };
        if let Ok(rd) = read_dir(&ckpt_root) {
            for e in rd.flatten() {
                let name = e.file_name();
                let Some(n) = name.to_str() else { continue };
                let live_ep = checkpoint_epoch(n, 'v').or_else(|| {
                    checkpoint_epoch(n, 'e').filter(|ep| {
                        let dir = ckpt_root.join(format!("e_{ep}"));
                        !dir.join("tree").is_dir() && !dir.join(".checkpoint.json").is_file()
                    })
                });
                if live_ep.is_some_and(|ep| ep > target) {
                    let _ = remove_file(e.path());
                }
            }
        }
        set_line_active_epoch(repo, &line_name, target)?;
        return Ok(json!({ "line": line_name, "epoch": target, "vfs": "fuse" }));
    }
    repo.repair_pending_workspace_unlocked(&line_name)?;
    let line = repo.require_line(&line_name)?;
    check_native_view(repo, &line)?;
    let (all_ckpts, damaged) = load_cli_checkpoints_checked(&ckpt_root);
    let list: Vec<CliCheckpointMeta> = all_ckpts.into_iter().filter(|m| !m.live_vfs).collect();
    let target = match epoch {
        Some(e) => e,
        None => {
            let best_valid = list.last().map(|m| m.epoch);
            let bad_newer = damaged
                .iter()
                .find(|(n, _)| checkpoint_epoch(n, 'e').is_none_or(|e| best_valid.is_none_or(|v| e >= u64::from(v))));
            if let Some((name, err)) = bad_newer {
                bail!(
                    "latest checkpoint metadata ({name}) is corrupt: {err}; pass --checkpoint <epoch> to roll back to an earlier valid checkpoint"
                );
            }
            best_valid.ok_or_else(|| anyhow!("no checkpoints saved for line '{line_name}'"))?
        }
    };
    let meta = list.iter().find(|m| m.epoch == target).ok_or_else(|| {
        if let Some((name, err)) = damaged.iter().find(|(n, _)| checkpoint_epoch(n, 'e') == Some(u64::from(target))) {
            anyhow!("checkpoint epoch {target} metadata ({name}) is corrupt: {err}")
        } else {
            anyhow!("checkpoint epoch {target} not found")
        }
    })?;
    let ep_dir = ckpt_root.join(format!("e_{target}"));
    let is_new_fmt = !ep_dir.join(".checkpoint.json").is_file()
        && ckpt_root.join(format!("e_{target}.meta.json")).is_file()
        && ep_dir.join("tree").is_dir();
    let src_dir = if is_new_fmt { ep_dir.join("tree") } else { ep_dir };
    if !src_dir.is_dir() {
        bail!("checkpoint epoch {target} data directory is missing: {}", src_dir.display());
    }
    let target_heads = meta.base_heads.as_ref().unwrap_or(&line.layer_heads);
    let root = Path::new(&line.path);
    let (changes, pre_activity) = repo.workspace_changes_readonly(&line)?;
    let (mut added_paths, mut dirty_tracked) = (vec![], vec![]);
    for (layer, entries) in changes {
        for entry in entries {
            if entry.kind == Added {
                added_paths.push(root.join(entry.path));
            } else {
                dirty_tracked.push((layer.clone(), entry.path));
            }
        }
    }
    let same_heads = target_heads == &line.layer_heads;
    let deleted_set: HashSet<_> = meta.deleted_paths.iter().map(String::as_str).collect();
    let mut removable: HashSet<_> = added_paths.iter().cloned().chain(meta.deleted_paths.iter().map(|r| root.join(r))).collect();
    let (mut restore_files, mut restore_gitlinks) = (BTreeMap::new(), vec![]);
    let full_restore = if same_heads {
        let mut head_commits = BTreeMap::new();
        for (l, oid) in target_heads {
            head_commits
                .insert(l.as_str(), repo.get_commit(oid)?.ok_or_else(|| anyhow!("missing commit {oid} for layer '{l}'"))?);
        }
        let mut priv_cache = BTreeMap::new();
        for (layer, rel) in &dirty_tracked {
            if deleted_set.contains(rel.as_str()) {
                continue;
            }
            let c = head_commits.get(layer.as_str()).ok_or_else(|| anyhow!("missing head commit for layer '{layer}'"))?;
            if layer == MAIN_LAYER || repo.layer_uses_git_objects(layer) || c.tree_id.len() == 40 {
                let Some((oid, mode)) = repo.resolve_git_path_oid(&c.tree_id, rel)? else {
                    bail!("tracked path '{rel}' missing from commit {}", c.oid);
                };
                if mode == 0o160000 {
                    restore_gitlinks.push(rel.clone());
                    continue;
                }
                let (GitObjKind::Blob, bytes) = repo.pool.get_git_object(&oid)? else {
                    bail!("expected Git blob for '{rel}' in commit {}", c.oid);
                };
                ensure_no_dir_collision(&root.join(rel), &removable)?;
                restore_files.insert(rel.clone(), FlatFile { mode: mode & 0o777, bytes, symlink: mode == 0o120000, mtime: 0 });
            } else {
                if !priv_cache.contains_key(layer) {
                    priv_cache.insert(layer.clone(), repo.read_commit_files(c)?);
                }
                let flat = priv_cache[layer]
                    .get(rel)
                    .ok_or_else(|| anyhow!("tracked path '{rel}' missing from private commit {}", c.oid))?
                    .clone();
                ensure_no_dir_collision(&root.join(rel), &removable)?;
                restore_files.insert(rel.clone(), flat);
            }
        }
        None
    } else {
        let (base_f, cur_f) = (repo.collect_heads_files(target_heads)?, repo.collect_heads_files(&line.layer_heads)?);
        let removed_old: Vec<_> = cur_f.keys().filter(|r| !base_f.contains_key(*r)).map(|r| root.join(r)).collect();
        removable.extend(removed_old.iter().cloned());
        for rel in base_f.keys() {
            ensure_no_dir_collision(&root.join(rel), &removable)?;
        }
        Some(removed_old)
    };
    check_overlay_collisions(&src_dir, root, is_new_fmt, &removable)?;
    repo.db.write(|tx| {
        if let Some(act) = pre_activity {
            Repo::record_write_activity_tx(tx, &line, act)?;
        }
        Repo::note_workspace_write_tx(tx, &line_name)
    })?;
    let remove_p = |p: &Path| {
        if p.symlink_metadata().is_ok() {
            let _ = remove_file(p);
            Repo::prune_empty_parents(root, p);
        }
    };
    for p in &added_paths {
        remove_p(p);
    }
    if let Some(removed_old) = full_restore {
        for p in &removed_old {
            remove_p(p);
        }
        let mut base_line = line.clone();
        base_line.layer_heads = target_heads.clone();
        repo.materialize_line_layers(&base_line)?;
    } else {
        for (rel, flat) in &restore_files {
            Repo::validate_workspace_rel_path(root, rel)?;
            repo.write_flat_file(&line, rel, flat)?;
        }
        for rel in &restore_gitlinks {
            Repo::validate_workspace_rel_path(root, rel)?;
            create_dir_all(root.join(rel))?;
        }
    }
    for rel in &meta.deleted_paths {
        remove_p(&root.join(rel));
    }
    copy_overlay_dir(&src_dir, root, is_new_fmt)?;
    repo.db.write(|tx| {
        tx.execute("UPDATE lines SET active_epoch = ?1 WHERE name = ?2", rusqlite::params![i64::from(target), line_name])?;
        Repo::note_workspace_write_tx(tx, &line_name)
    })?;
    Ok(json!({ "line": line_name, "epoch": target }))
}

pub fn cmd_checkpoint_rollback(ctx: &CliCtx, epoch: Option<u32>, reason: Option<&str>) -> Result<()> {
    let (repo, line) = ctx.open_repo_line()?;
    let reason = reason.filter(|s| !s.trim().is_empty());
    // CLI rollback includes both discarded and restored public paths.
    let mut paths = reason.and_then(|_| line_rejection(&repo, &line).ok()).unwrap_or_default().1;
    let val = execute_checkpoint_rollback(ctx, &repo, epoch)?;
    if let Some(reason) = reason {
        let note = line_rejection(&repo, &line).and_then(|(head, restored)| {
            paths.extend(restored);
            record_rejection(&repo, head.as_deref(), reason, paths)
        });
        warn_reason_note("undo succeeded", note.err());
    }
    ctx.emit_or(&val, || {
        let kind = if val.get("vfs").is_some() { "live VFS line" } else { "line" };
        println!("Rolled back {kind} '{}' to checkpoint epoch {}", val["line"].as_str().unwrap_or(""), &val["epoch"]);
    })
}

pub fn cmd_checkpoint_list(ctx: &CliCtx) -> Result<()> {
    let (repo, line_name) = ctx.open_repo_line()?;
    let (list, damaged) = load_cli_checkpoints_checked(&repo.line_checkpoints_dir(&line_name));
    for (name, err) in &damaged {
        eprintln!("warning: damaged checkpoint metadata '{name}': {err}");
    }
    ctx.emit_or(&list, || {
        if list.is_empty() {
            println!("(no checkpoints for line '{line_name}')");
        } else {
            for m in &list {
                println!("epoch {:>3}  ts={}  {}", m.epoch, m.created_at, m.label.as_deref().unwrap_or(""));
            }
        }
    })
}

fn dir_all_files_removable(dir: &Path, removable: &HashSet<PathBuf>) -> Result<bool> {
    for e in read_dir(dir)? {
        let p = e?.path();
        if symlink_metadata(&p)?.is_dir() {
            if !dir_all_files_removable(&p, removable)? {
                return Ok(false);
            }
        } else if !removable.contains(&p) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn ensure_no_dir_collision(dp: &Path, removable: &HashSet<PathBuf>) -> Result<()> {
    if symlink_metadata(dp).is_ok_and(|m| m.is_dir()) && !dir_all_files_removable(dp, removable)? {
        bail!("refusing checkpoint rollback: '{}' is a non-empty directory containing untracked or ignored files", dp.display());
    }
    Ok(())
}

fn walk_overlay_entries(
    src: &Path,
    dst: &Path,
    is_isolated_tree: bool,
    mut on_entry: impl FnMut(&Path, &Path, &fs::Metadata) -> Result<()>,
) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    for entry in read_dir(src)? {
        let entry = entry?;
        let fname = entry.file_name();
        if !is_isolated_tree && (fname == ".checkpoint.json" || fname == ".epoch.json" || fname == ".tombstones") {
            continue;
        }
        let (sp, dp) = (entry.path(), dst.join(&fname));
        on_entry(&sp, &dp, &symlink_metadata(&sp)?)?;
    }
    Ok(())
}

fn check_overlay_collisions(src: &Path, dst: &Path, is_isolated_tree: bool, removable: &HashSet<PathBuf>) -> Result<()> {
    walk_overlay_entries(src, dst, is_isolated_tree, |sp, dp, meta| {
        if meta.is_dir() {
            if dp.is_dir() {
                check_overlay_collisions(sp, dp, is_isolated_tree, removable)?;
            }
        } else {
            ensure_no_dir_collision(dp, removable)?;
        }
        Ok(())
    })
}

fn copy_overlay_dir(src: &Path, dst: &Path, is_isolated_tree: bool) -> Result<()> {
    walk_overlay_entries(src, dst, is_isolated_tree, |sp, dp, meta| {
        if meta.is_dir() {
            if symlink_metadata(dp).is_ok_and(|m| !m.is_dir()) {
                let _ = remove_file(dp);
            }
            create_dir_all(dp)?;
            copy_overlay_dir(sp, dp, is_isolated_tree)?;
        } else if meta.file_type().is_symlink() || meta.is_file() {
            if symlink_metadata(dp).is_ok_and(|m| m.is_dir()) {
                Repo::remove_empty_dir_tree(dp)?;
            }
            copy_entry_file(sp, dp, meta)?;
        }
        Ok(())
    })
}

pub fn cmd_ref_set(ctx: &CliCtx, name: String, rev: String, layer: String, immutable: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    let oid = repo.resolve_exact_rev(Some(&ctx.active_line()), &layer, &rev)?;
    if layer == MAIN_LAYER {
        repo.ensure_ref_admits_commit(&name, &oid)?;
    }
    repo.set_ref(&layer, &name, &oid, immutable)?;
    ctx.emit_or(&json!({ "layer": layer, "name": name, "oid": oid, "immutable": immutable }), || {
        println!("Set {layer}:{name} -> {}", short_oid(&oid))
    })
}

pub fn cmd_ref_list(ctx: &CliCtx, layer: Option<String>, prefix: Option<String>) -> Result<()> {
    let refs = ctx.open_repo()?.list_refs(layer.as_deref(), prefix.as_deref())?;
    ctx.emit_or(&refs, || {
        for r in &refs {
            println!(
                "{:<10} {:<32} {}{}",
                r.layer,
                r.name,
                short_oid(&r.target_oid),
                if r.immutable { " [immutable]" } else { "" }
            );
        }
    })
}

pub fn cmd_ref_delete(ctx: &CliCtx, name: String, layer: String) -> Result<()> {
    ctx.open_repo()?.delete_ref(&layer, &name)?;
    ctx.emit_or(&json!({ "deleted": true, "layer": layer, "name": name }), || println!("Deleted {layer}:{name}"))
}

pub fn cmd_tag(ctx: &CliCtx, name: Option<String>, rev: Option<String>) -> Result<()> {
    let Some(tag_name) = name else {
        return cmd_ref_list(ctx, Some(MAIN_LAYER.into()), Some("refs/tags/".into()));
    };
    let repo = ctx.open_repo()?;
    let oid = repo.resolve_exact_rev(Some(&ctx.active_line()), MAIN_LAYER, rev.as_deref().unwrap_or("@"))?;
    let full = if tag_name.starts_with("refs/tags/") { tag_name } else { format!("refs/tags/{tag_name}") };
    repo.set_ref(MAIN_LAYER, &full, &oid, true)?;
    ctx.emit_or(&json!({ "tag": full, "oid": oid }), || println!("Tagged {full} -> {}", short_oid(&oid)))
}

pub fn cmd_layer_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let layers = repo.list_layers()?;
    ctx.emit_or(&layers, || {
        use LayerVisibility::*;
        let rcfg = repo.load_repo_config().unwrap_or_default();
        for l in &layers {
            let extra = match (&l.visibility, &l.remote_url) {
                (Git, Some(url)) => format!("remote={url}"),
                (Git, None) => "remote=(local)".into(),
                (Private, _) => format!("peers={}", l.wrapped_keys.len()),
                (Asset, _) => format!(
                    "peers={}{}",
                    l.wrapped_keys.len(),
                    rcfg.layers
                        .get(&l.name)
                        .and_then(|d| d.max_cache_gb)
                        .map(|gb| format!(" max_cache_gb={gb}GiB"))
                        .unwrap_or_default()
                ),
                (Public, _) => "base".into(),
            };
            println!("{:<14} {:<10} paths={:?} {}", l.name, l.visibility.as_str(), l.paths, extra);
        }
    })
}

#[derive(Args, Debug, Clone)]
pub struct LayerCreateArgs {
    pub name: String,
    #[arg(long, value_delimiter = ',')]
    pub paths: Vec<String>,
    /// Dedicated Git remote URL for a Git-backed stacked access layer (`visibility = "git"`, ADR-0009)
    #[arg(long)]
    pub remote: Option<String>,
    /// Layer visibility: `git` (dedicated Git remote), `private` (client-side AEAD encrypted), or `asset` (E2EE large-asset layer)
    #[arg(long)]
    pub visibility: Option<String>,
    /// Shorthand alias for `--visibility private`
    #[arg(long, hide = true)]
    pub encrypted: bool,
    /// Import an existing local Git repository into a `visibility = "git"` layer
    #[arg(long)]
    pub from_git: Option<PathBuf>,
    /// Optional local cache limit in GiB for `visibility = "asset"` layers
    #[arg(long)]
    pub max_cache_gb: Option<u64>,
}

pub fn cmd_layer_create(ctx: &CliCtx, args: LayerCreateArgs) -> Result<()> {
    let LayerCreateArgs { name, paths, remote, visibility, encrypted, from_git, max_cache_gb } = args;
    let visibility = visibility.or_else(|| encrypted.then(|| "private".into()));
    let repo = ctx.open_repo()?;
    let vis = match visibility.as_deref() {
        Some(v @ ("git" | "private" | "asset")) => v,
        Some(other) => bail!("invalid layer visibility '{other}' (expected 'git', 'private', or 'asset')"),
        None if remote.is_some() || from_git.is_some() => "git",
        None => "private",
    };
    if vis != "git" && from_git.is_some() {
        bail!("--from-git is only valid for visibility='git' layers");
    }
    if vis != "git" && remote.is_some() {
        bail!("--remote is only valid for visibility='git' layers (ADR-0009)");
    }
    if vis != "asset" && max_cache_gb.is_some() {
        bail!("--max-cache-gb is only valid for visibility='asset' layers");
    }

    let (l, imported_tip) = match vis {
        "git" => match from_git {
            Some(git_path) => {
                let (rec, tip) = repo.import_git_layer(&name, paths, &git_path, remote)?;
                (rec, Some(tip))
            }
            None => (repo.create_git_layer(&name, paths, remote)?, None),
        },
        "asset" => (repo.create_asset_layer(&name, paths, max_cache_gb)?, None),
        _ => (repo.create_private_layer(&name, paths)?, None),
    };
    ctx.emit_or(&l, || {
        match l.visibility {
            LayerVisibility::Git => println!(
                "Created git-backed access layer '{}' ({}paths={:?}, remote={})",
                l.name,
                imported_tip.as_deref().map_or_default(|t| format!("imported tip={}, ", short_oid(t))),
                l.paths,
                l.remote_url.as_deref().unwrap_or("(none)")
            ),
            LayerVisibility::Asset => println!(
                "Created E2EE asset layer '{}' (paths={:?}{})",
                l.name,
                l.paths,
                max_cache_gb.map_or_default(|gb| format!(", max_cache_gb={gb}GiB"))
            ),
            _ => println!("Created encrypted layer '{}' (paths={:?})", l.name, l.paths),
        }
        if ctx.active_line() != MAIN_LAYER {
            println!("Note: updated layr.toml on 'main'; commit it there before landing.");
        }
    })
}

pub fn cmd_layer_grant(ctx: &CliCtx, layer_name: String, peer_id: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let peer = find_peer_in_home(&ctx.home, Some(&repo.project), &peer_id)?
        .ok_or_else(|| anyhow!("peer '{peer_id}' not found in local peers DB"))?;
    let box_pub = decode_box_public(&peer.pub_box)?;
    let home_db = open_home_peers_db(&ctx.home)?;
    let target_db = if get_peer(&home_db, &peer.peer_id)?.is_some() { &home_db } else { &repo.db };
    grant_caps(target_db, &peer.peer_id, &[format!("layer:{}/{layer_name}", repo.project)])?;
    repo.grant_layer_to_peer(&layer_name, &peer.peer_id, &box_pub)?;
    ctx.emit_or(&json!({ "layer": layer_name, "peer_id": peer.peer_id, "peer_name": peer.name }), || {
        println!("Granted layer '{layer_name}' to peer '{}' ({})", peer.name, peer.peer_id)
    })
}

pub fn cmd_watch(ctx: &CliCtx, once: bool, interval_ms: u64) -> Result<()> {
    let repo = ctx.open_repo()?;
    loop {
        let lines = repo.list_lines()?;
        let mut by_path = BTreeMap::<String, Vec<String>>::new();
        for l in &lines {
            if let Ok(changes) = repo.workspace_changes(&l.name) {
                for e in changes.into_values().flatten() {
                    by_path.entry(e.path).or_default().push(l.name.clone());
                }
            }
        }
        let overlaps: BTreeMap<_, _> = by_path.into_iter().filter(|(_, ls)| ls.len() > 1).collect();
        ctx.emit_or(&overlaps, || {
            if overlaps.is_empty() {
                println!("[watch] {} lines clean / zero overlaps", lines.len());
            } else {
                println!("[watch] {} overlapping path(s):", overlaps.len());
                for (p, ls) in &overlaps {
                    println!("  ! {p}  ({})", ls.join(", "));
                }
            }
        })?;
        if once || crate::OUTPUT_ERROR.get().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(interval_ms.max(250)));
    }
    Ok(())
}

/// The token `layr git fsmonitor` gives Git when the host does not answer. It is not a change log
/// position, so the next query always gets Git's `/` (check every file).
const OFFLINE_FSMONITOR_TOKEN: &str = "layr:offline";

/// Git `core.fsmonitor` v2 protocol hook (`ADR-0005`):
/// prints `<new_token>\0<changed_path_1>\0<changed_path_2>\0` to stdout.
pub fn cmd_fsmonitor(ctx: &CliCtx, _version: u32, token: String) -> Result<()> {
    if ctx.json {
        bail!("`git fsmonitor` answers in Git's hook protocol and has no JSON output");
    }
    let (repo, line) = ctx.open_repo_line()?;
    let live = host_try_fsmonitor(&ctx.home, &repo.project, &line, &token).and_then(|r| r.git_changes());
    if live.is_none() {
        eprintln!("{FSMONITOR_OFFLINE_NOTICE}");
    }
    let (new_token, paths) = git_fsmonitor_answer(&token, live);
    crate::output(|out| {
        write!(out, "{new_token}\0")?;
        for p in paths {
            write!(out, "{p}\0")?;
        }
        out.flush()
    });
    Ok(())
}

/// What Git gets for its `token`, given the host's answer `(new_token, paths)`.
///
/// The host lists changes only for a position of its current generation. Any other token Git
/// holds (empty, `"0"`, the offline token, an older generation, a legacy form) gets `/`, so Git
/// checks every file and never trusts a clean result from an interval the host did not see.
/// Without a host answer nothing says what changed: Git gets `/` and the offline token.
fn git_fsmonitor_answer(token: &str, live: Option<(String, Vec<String>)>) -> (String, Vec<String>) {
    let Some((new_token, paths)) = live else { return (OFFLINE_FSMONITOR_TOKEN.into(), vec!["/".into()]) };
    let generation = |t: &str| fsmonitor_position(t.trim()).map(|(g, _)| g);
    match (generation(token), generation(&new_token)) {
        (Some(asked), Some(now)) if asked == now => (new_token, paths),
        _ => (new_token, vec!["/".into()]),
    }
}

/// Resolve a revset (`@`, `main`, commit prefix, etc.) to its canonical commit OID.
pub fn cmd_rev_parse(ctx: &CliCtx, rev: String, layer: String, short: bool) -> Result<()> {
    let normalized = if matches!(rev.as_str(), "HEAD" | "head") { "@" } else { rev.as_str() };
    let oid = ctx
        .open_repo()?
        .resolve_single_rev(Some(&ctx.active_line()), &layer, normalized)?
        .ok_or_else(|| anyhow!("cannot resolve revision '{rev}' on layer '{layer}'"))?;
    let shown = if short { short_oid(&oid) } else { oid };
    ctx.emit_or(&json!({ "rev": rev, "layer": layer, "oid": shown }), || println!("{shown}"))
}

pub fn cmd_config_list(ctx: &CliCtx) -> Result<()> {
    let (repo, line) = ctx.open_repo_line()?;
    let mut cfg = effective_config(&repo, &line)?;
    // `git.origin` is a project-local setting only; a committed `[git]` table does not count.
    cfg.git = repo.load_project_local_config()?.git;
    ctx.emit_or(&cfg, || {
        for (name, c) in &cfg.checks {
            println!("check.{name}={}", c.command);
        }
        for (branch, p) in &cfg.protect {
            println!("protect.{branch}=checks:{:?},require_approval:{}", p.checks, p.require_approval);
        }
        for (name, cache) in &cfg.caches {
            let fmt_opt = |v: Option<u64>| v.map_or_else(|| "unset".into(), |n| n.to_string());
            println!(
                "cache.{name}=path:{},adapter:{},history:{},limit_gb:{}",
                cache.path,
                cache.adapter,
                fmt_opt(cache.history.map(|h| h as u64)),
                fmt_opt(cache.limit_gb)
            );
        }
        if let Some(url) = &cfg.git.origin {
            println!("{GIT_ORIGIN_KEY}={url}");
        }
        if let Some(days) = cfg.lines.archive_after_days {
            println!("{ARCHIVE_AFTER_DAYS_KEY}={days}");
        }
    })
}

/// Project-local `[lines] archive_after_days` (see `layr sys archive`).
const ARCHIVE_AFTER_DAYS_KEY: &str = "lines.archive_after_days";

/// `user.name` / `user.email` live in the machine config (`~/.layr/config.toml`, `[author]`).
pub(crate) fn author_config_field(key: &str) -> Option<&'static str> {
    match key {
        "user.name" | "author.name" => Some("name"),
        "user.email" | "author.email" => Some("email"),
        _ => None,
    }
}

pub fn cmd_config_get(ctx: &CliCtx, key: String) -> Result<()> {
    let value = if let Some(field) = author_config_field(&key) {
        let (name, email) = ctx.global_config()?.commit_identity();
        Some(if field == "name" { name } else { email })
    } else {
        let (repo, line) = ctx.open_repo_line()?;
        let effective = || effective_config(&repo, &line);
        if key == GIT_ORIGIN_KEY {
            repo.load_project_local_config()?.git.origin
        } else if key == ARCHIVE_AFTER_DAYS_KEY {
            repo.load_project_local_config()?.lines.archive_after_days.map(|d| d.to_string())
        } else if let Some(name) = key.strip_prefix("check.") {
            effective()?.checks.get(name).map(|c| c.command.clone())
        } else if let Some(branch) = key.strip_prefix("protect.") {
            effective()?.protect.get(branch).map(to_string).transpose()?
        } else if let Some(name) = key.strip_prefix("cache.") {
            effective()?.caches.get(name).map(to_string).transpose()?
        } else {
            bail!(
                "unsupported config key '{key}' (use check.<name>, protect.<ref>, cache.<name>, git.origin, lines.archive_after_days, user.name, or user.email)"
            );
        }
    };
    let value = value.ok_or_else(|| anyhow!("config key '{key}' not found"))?;
    ctx.emit_or(&json!({ "key": key, "value": value }), || println!("{value}"))
}

fn print_config_set(ctx: &CliCtx, key: &str, value: &str) -> Result<()> {
    ctx.emit_or(&json!({ "ok": true, "key": key, "value": value }), || println!("Set {key} = {value}"))
}

fn ensure_toml_table<'a>(table: &'a mut Table, key: &str, label: &str) -> Result<&'a mut Table> {
    table
        .entry(key)
        .or_insert_with(|| toml::Value::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| anyhow!("[{label}] in layr.toml is not a table"))
}

pub fn cmd_config_set(ctx: &CliCtx, key: String, value: String) -> Result<()> {
    if let Some(field) = author_config_field(&key) {
        let value = value.trim().to_string();
        if value.is_empty() {
            bail!("{key} must not be empty");
        }
        if field == "email" && !value.contains('@') {
            bail!("{key} must be an email address");
        }
        let mut cfg = ctx.global_config()?;
        let author = cfg.author.get_or_insert_with(Default::default);
        *(if field == "name" { &mut author.name } else { &mut author.email }) = value.clone();
        cfg.save(&ctx.home)?;
        return print_config_set(ctx, &key, &value);
    }
    let repo = ctx.open_repo()?;
    if key == GIT_ORIGIN_KEY {
        return set_git_origin(ctx, &repo, &key, value.trim());
    }
    if key == ARCHIVE_AFTER_DAYS_KEY {
        let v = value.trim();
        let days = if v.is_empty() || v == "0" {
            None
        } else {
            Some(v.parse::<u32>().with_context(|| format!("{key} must be a whole number of days"))?)
        };
        let mut cfg = repo.load_project_local_config()?;
        cfg.lines.archive_after_days = days;
        repo.save_repo_config(&cfg)?;
        return ctx.emit_or(&json!({ "ok": true, "key": key, "value": days }), || match days {
            Some(d) => println!("Set {key} = {d} (`layr sys sweep` archives lines inactive this long)"),
            None => println!("Removed {key}"),
        });
    }
    let Some(name) = key.strip_prefix("check.") else {
        bail!(
            "unsupported config set key '{key}' (supports check.<name>, git.origin, lines.archive_after_days, user.name, user.email)"
        );
    };
    // Patch only `checks.<name>.command` in `<project_dir>/layr.toml` so committed check fields
    // (`save_caches`, `peer`, `inputs`) and other local settings remain untouched.
    let local_path = repo.project_dir.join("layr.toml");
    let mut root: Table = if local_path.is_file() { toml::from_str(&fs::read_to_string(&local_path)?)? } else { Table::new() };
    let checks = ensure_toml_table(&mut root, "checks", "checks")?;
    let entry = ensure_toml_table(checks, name, &format!("checks.{name}"))?;
    entry.insert("command".into(), toml::Value::String(value.clone()));
    write_file_atomic(&local_path, toml::to_string_pretty(&root)?.as_bytes(), "toml", None, false)?;
    print_config_set(ctx, &key, &value)
}

/// `layr sys config set git.origin <url>`: the URL of `origin` in every line's `.git/config`. An
/// empty value removes the setting. The `.git/config` of each line changes at once.
fn set_git_origin(ctx: &CliCtx, repo: &Repo, key: &str, value: &str) -> Result<()> {
    if !value.is_empty() && !origin_setting_ok(value) {
        bail!(
            "{key} must be an https://, ssh:// or git:// URL, or user@host:path, without a password or a character that git config quotes"
        );
    }
    let mut cfg = repo.load_project_local_config()?;
    cfg.git.origin = (!value.is_empty()).then(|| value.to_string());
    repo.save_repo_config(&cfg)?;
    let lines = repo.sync_all_line_git_remotes()?;
    ctx.emit_or(&json!({ "ok": true, "key": key, "value": cfg.git.origin, "lines_updated": lines }), || {
        match &cfg.git.origin {
            Some(url) => println!("Set {key} = {url}"),
            None => println!("Removed {key}"),
        }
        if !lines.is_empty() {
            println!("Updated .git/config of {} line(s): {}", lines.len(), lines.join(", "));
        }
    })
}

/// Inspect a local Git working tree before/after `--from-git` import to surface uncommitted
/// changes and gitignored paths that are NOT copied by Git history import.
fn scan_git_working_tree_unimported(git_src: &Path) -> (Vec<String>, Vec<String>) {
    let Ok(out) = layr_core::git::local_git_cmd(Some(git_src), layr_core::git::LocalGitSubcmd::Status)
        .args(["--porcelain", "--ignored=matching", "-uall"])
        .output()
    else {
        return Default::default();
    };
    if !out.status.success() {
        return Default::default();
    }
    let (mut uncommitted, mut gitignored) = (vec![], vec![]);
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if line.len() < 4 {
            continue;
        }
        let (code, path) = (&line[..2], line[3..].trim().trim_matches('"').to_string());
        if path.is_empty() || path == ".DS_Store" || path.ends_with("/.DS_Store") {
            continue;
        }
        if code == "!!" {
            gitignored.push(path);
        } else {
            uncommitted.push(path);
        }
    }
    uncommitted.sort();
    gitignored.sort();
    (uncommitted, gitignored)
}

/// Bail with `"2 of 5 lines not archived:"` followed by one line per failure when `failed` is non-empty.
pub(crate) fn check_batch_failures(verb: &str, failed: &[(String, String)], total: usize) -> Result<()> {
    if failed.is_empty() {
        return Ok(());
    }
    let mut out = format!("{} of {total} lines not {verb}:", failed.len());
    for (name, why) in failed {
        out.push_str(&format!("\n  '{name}': {why}"));
    }
    bail!("{out}")
}

/// Result of one archive policy run (`layr sys archive` without names, `layr sys sweep`).
#[derive(Serialize)]
pub(crate) struct ArchivePlan {
    pub inactive_days: u32,
    pub applied: bool,
    pub archived: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub candidates: Vec<ArchiveCandidate>,
}

/// List lines inactive for `days` and, with `apply`, archive the ones that are not blocked.
pub(crate) fn run_archive_policy(ctx: &CliCtx, repo: &Repo, days: u32, apply: bool) -> Result<ArchivePlan> {
    let (cutoff, candidates) = repo.archive_candidates(i64::from(days) * 86_400, ctx.line.as_deref())?;
    let (mut archived, mut failed) = (vec![], vec![]);
    if apply {
        for c in candidates.iter().filter(|c| c.blocked.is_none()) {
            match repo.line_archive(&c.name, ctx.line.as_deref(), Some(cutoff)) {
                Ok(_) => archived.push(c.name.clone()),
                Err(e) => failed.push((c.name.clone(), format!("{e:#}"))),
            }
        }
    }
    Ok(ArchivePlan { inactive_days: days, applied: apply, archived, failed, candidates })
}

pub(crate) fn print_archive_plan(plan: &ArchivePlan) {
    let now = now_unix();
    let ready = plan.candidates.iter().filter(|c| c.blocked.is_none()).count();
    println!(
        "Lines inactive for {}+ days: {} ({ready} can be archived, {} blocked)",
        plan.inactive_days,
        plan.candidates.len(),
        plan.candidates.len() - ready
    );
    for c in &plan.candidates {
        let age = format_age(now - c.last_activity);
        let kept = if c.dirty_paths > 0 { format!(", {} changed files kept", c.dirty_paths) } else { String::new() };
        match &c.blocked {
            Some(why) => println!("  blocked        {:<24} last activity {age} ago: {why}", c.name),
            None if !plan.applied => println!("  would archive  {:<24} last activity {age} ago{kept}", c.name),
            None if plan.archived.contains(&c.name) => println!("  archived       {:<24} last activity {age} ago{kept}", c.name),
            None => {}
        }
    }
    for (name, why) in &plan.failed {
        println!("  failed         {name:<24} {why}");
    }
    if !plan.applied && ready > 0 {
        println!("Nothing changed. Pass --apply to archive them.");
    }
    if !plan.archived.is_empty() {
        println!("Restore a line with `layr sys restore <name>`.");
    }
}

fn run_batch_names<T, F>(names: &[String], mut f: F) -> (Vec<T>, Vec<(String, String)>)
where
    F: FnMut(&str) -> Result<T>,
{
    let (mut done, mut failed) = (vec![], vec![]);
    for name in names {
        match f(name) {
            Ok(v) => done.push(v),
            Err(e) => failed.push((name.clone(), format!("{e:#}"))),
        }
    }
    (done, failed)
}

/// `layr sys archive`: archive named lines; without names, show (or `--apply`) the inactivity policy.
pub fn cmd_archive(ctx: &CliCtx, names: Vec<String>, inactive_days: Option<u32>, apply: bool, list: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    if list {
        let archived = repo.list_archived_lines()?;
        return ctx.emit_or(&archived, || {
            if archived.is_empty() {
                println!("No archived lines.");
            }
            let now = now_unix();
            for a in &archived {
                println!(
                    "{:<24} archived {} ago, last activity {} ago, {} changed files kept  {}",
                    a.name,
                    format_age(now - a.archived_at),
                    format_age(now - a.last_activity),
                    a.dirty_paths,
                    a.archive_dir.display()
                );
            }
        });
    }
    if !names.is_empty() {
        let (done, failed) = run_batch_names(&names, |n| repo.line_archive(n, ctx.line.as_deref(), None));
        ctx.emit_or(&json!({ "archived": done, "failed": failed }), || {
            for a in &done {
                let kept = if a.dirty_paths > 0 { format!(" ({} changed files kept)", a.dirty_paths) } else { String::new() };
                println!("Archived line '{}'{kept} -> {}", a.name, a.archive_dir.display());
            }
            if !done.is_empty() {
                println!("Restore with `layr sys restore <name>`.");
            }
        })?;
        return check_batch_failures("archived", &failed, names.len());
    }
    let Some(days) = inactive_days.or(repo.load_project_local_config()?.lines.archive_after_days.filter(|d| *d > 0)) else {
        bail!("pass line names, or --inactive-days <N>, or set `layr sys config set lines.archive_after_days <N>`");
    };
    let plan = run_archive_policy(ctx, &repo, days, apply)?;
    ctx.emit_or(&plan, || print_archive_plan(&plan))?;
    check_batch_failures("archived", &plan.failed, plan.failed.len() + plan.archived.len())
}

/// `layr sys restore <name>...`: bring archived lines back exactly as they were archived.
pub fn cmd_restore(ctx: &CliCtx, names: Vec<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let (done, failed) = run_batch_names(&names, |n| repo.line_restore(n));
    ctx.emit_or(&json!({ "restored": done, "failed": failed }), || {
        for l in &done {
            println!("Restored line '{}' at {}", l.name, l.path);
        }
    })?;
    check_batch_failures("restored", &failed, names.len())
}

#[cfg(test)]
mod from_git_scan_tests {
    use super::scan_git_working_tree_unimported;
    use std::{
        fs::{self, create_dir_all},
        process::Command,
    };

    #[test]
    fn scan_git_working_tree_reports_uncommitted_and_gitignored() {
        let dir = std::env::temp_dir().join(format!(
            "layr-from-git-scan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        create_dir_all(dir.join("interview/candidates")).unwrap();
        create_dir_all(dir.join("target/debug")).unwrap();
        fs::write(dir.join(".gitignore"), "/interview/\n/target/\n.env\n.DS_Store\n").unwrap();
        fs::write(dir.join("README.md"), "v1\n").unwrap();
        let git = |args: &[&str]| {
            assert!(Command::new("git").arg("-C").arg(&dir).args(args).status().unwrap().success(), "git {args:?}")
        };
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "test@layr.local"],
            &["config", "user.name", "Test"],
            &["add", ".gitignore", "README.md"],
            &["commit", "-q", "-m", "init"],
        ] {
            git(args);
        }
        for (p, c) in [
            ("README.md", "v2-dirty\n"),
            ("draft.txt", "untracked\n"),
            ("interview/candidates/notes.md", "secret\n"),
            (".env", "SECRET=1\n"),
            (".DS_Store", "noise"),
            ("target/debug/bin", "noise"),
        ] {
            fs::write(dir.join(p), c).unwrap();
        }
        let (uncommitted, gitignored) = scan_git_working_tree_unimported(&dir);
        assert!(uncommitted.contains(&"README.md".into()) && uncommitted.contains(&"draft.txt".into()), "{uncommitted:?}");
        assert!(gitignored.contains(&"interview/".into()) && gitignored.contains(&".env".into()), "{gitignored:?}");
        assert!(gitignored.contains(&"target/".into()), "target/ must be reported in skipped_gitignored: {gitignored:?}");
        assert!(!gitignored.iter().any(|p| p.contains(".DS_Store")), "{gitignored:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod git_fsmonitor_answer_tests {
    use super::{OFFLINE_FSMONITOR_TOKEN, git_fsmonitor_answer};

    fn host(paths: &[&str]) -> Option<(String, Vec<String>)> {
        Some(("layr:7:9".into(), paths.iter().map(|p| p.to_string()).collect()))
    }

    #[test]
    fn only_a_position_of_the_current_generation_trusts_the_host_list() {
        assert_eq!(git_fsmonitor_answer("layr:7:3", host(&["a"])), ("layr:7:9".into(), vec!["a".into()]));
        for stale in ["", "0", OFFLINE_FSMONITOR_TOKEN, "layr:6:3", "layr:3", "builtin:fake"] {
            assert_eq!(git_fsmonitor_answer(stale, host(&["a"])).1, vec!["/".to_string()], "{stale:?}");
        }
    }

    #[test]
    fn no_host_answer_gives_the_offline_token_and_a_full_check() {
        assert_eq!(git_fsmonitor_answer("layr:7:3", None), (OFFLINE_FSMONITOR_TOKEN.into(), vec!["/".into()]));
    }

    #[test]
    fn close_merged_prunes_clean_merged_lines_and_keeps_fresh_unmerged_private_dirty_and_cwd() {
        let dir =
            std::env::temp_dir().join(format!("layr-close-merged-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        let home = dir.join("home");
        let repo = super::Repo::init(&home, "demo").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        std::fs::write(main_dir.join("base.txt"), "base\n").unwrap();
        repo.commit("main", super::CommitOptions { message: "base".into(), ..Default::default() }).unwrap();
        repo.create_private_layer("sec", vec!["secret/**".into()]).unwrap();
        let base = repo
            .commit("main", super::CommitOptions { message: "cfg".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap()[0]
            .oid
            .clone();
        std::fs::create_dir_all(main_dir.join("secret")).unwrap();
        std::fs::write(main_dir.join("secret/k.txt"), "s0\n").unwrap();
        repo.commit("main", super::CommitOptions { message: "sec".into(), layer: Some("sec".into()), ..Default::default() })
            .unwrap();

        // Helper: fork at `base`, commit a file, and land it into `main` so the line has moved & merged.
        let make_landed = |name: &str, file: &str| {
            let l = repo.line_new(name, Some(&base), None).unwrap();
            std::fs::write(std::path::Path::new(&l.path).join(file), format!("{name}\n")).unwrap();
            repo.commit(name, super::CommitOptions { message: format!("add {file}"), ..Default::default() }).unwrap();
            repo.merge("main", name).unwrap();
            l
        };
        let l_merged = make_landed("clean-merged", "m1.txt");
        let l_dirty = make_landed("dirty-merged", "m2.txt");
        std::fs::write(std::path::Path::new(&l_dirty.path).join("wip.txt"), "dirty\n").unwrap();
        let l_cwd = make_landed("cwd-merged", "m3.txt");
        let l_priv = make_landed("priv-ahead", "m4.txt");
        std::fs::create_dir_all(std::path::Path::new(&l_priv.path).join("secret")).unwrap();
        std::fs::write(std::path::Path::new(&l_priv.path).join("secret/k.txt"), "s1\n").unwrap();
        repo.commit(
            "priv-ahead",
            super::CommitOptions { message: "sec ahead".into(), layer: Some("sec".into()), ..Default::default() },
        )
        .unwrap();
        let cur_main = repo.require_line("main").unwrap().layer_heads["main"].clone();
        // A freshly forked line (or one rebased/FF-merged/stashed with zero commits of its own) must NOT be treated as merged!
        let l_fresh = repo.line_new("fresh-fork", Some(&cur_main), None).unwrap();
        let l_rebased = repo.line_new("rebased-empty", Some(&cur_main), None).unwrap();
        let l_ff = repo.line_new("ff-empty", Some(&cur_main), None).unwrap();
        let l_stashed = repo.line_new("stashed-empty", Some(&cur_main), None).unwrap();
        std::fs::write(std::path::Path::new(&l_stashed.path).join("tmp_stash.txt"), "s\n").unwrap();
        repo.stash_push(&l_stashed.name, Some("wip")).unwrap();
        std::fs::write(main_dir.join("main_adv.txt"), "adv\n").unwrap();
        repo.commit("main", super::CommitOptions { message: "advance main".into(), ..Default::default() }).unwrap();
        let adv_main = repo.require_line("main").unwrap().layer_heads["main"].clone();
        repo.rebase(&l_rebased.name, &adv_main).unwrap();
        repo.merge(&l_ff.name, &adv_main).unwrap();

        // A cherry-pick-only line that landed into main MUST be closed by `close --merged`.
        let l_cp_src = repo.line_new("cp-src", Some(&adv_main), None).unwrap();
        std::fs::write(std::path::Path::new(&l_cp_src.path).join("cp.txt"), "cp\n").unwrap();
        let cp_oid = repo.commit(&l_cp_src.name, super::CommitOptions { message: "cp".into(), ..Default::default() }).unwrap()[0]
            .oid
            .clone();
        repo.line_delete(&l_cp_src.name, true).unwrap();
        let l_cp = repo.line_new("cp-merged", Some(&adv_main), None).unwrap();
        repo.cherry_pick_with(&l_cp.name, &cp_oid, false).unwrap();
        let cp_head = repo.require_line(&l_cp.name).unwrap().layer_heads["main"].clone();
        repo.merge("main", &cp_head).unwrap();

        // An empty fork rebased onto a sibling or `origin/main` (ahead of local `main`) must stay open once `main` catches up.
        let l_sib = repo.line_new("sib-src", Some(&adv_main), None).unwrap();
        std::fs::write(std::path::Path::new(&l_sib.path).join("sib.txt"), "sib\n").unwrap();
        let sib_oid = repo.commit(&l_sib.name, super::CommitOptions { message: "sib".into(), ..Default::default() }).unwrap()[0]
            .oid
            .clone();
        repo.set_ref("main", "refs/remotes/origin/main", &sib_oid, false).unwrap();
        let l_rebased_remote = repo.line_new("rebased-origin", Some(&adv_main), None).unwrap();
        repo.rebase(&l_rebased_remote.name, "refs/remotes/origin/main").unwrap();
        repo.merge("main", &sib_oid).unwrap();
        let post_sib_main = repo.require_line("main").unwrap().layer_heads["main"].clone();

        // A genuine 2-parent merge-only integration line landed into main MUST be closed by `close --merged`.
        let l_m_a = repo.line_new("m-a", Some(&post_sib_main), None).unwrap();
        std::fs::write(std::path::Path::new(&l_m_a.path).join("ma.txt"), "a\n").unwrap();
        let ma_oid =
            repo.commit(&l_m_a.name, super::CommitOptions { message: "ma".into(), ..Default::default() }).unwrap()[0].oid.clone();
        repo.line_delete(&l_m_a.name, true).unwrap();
        let l_m_b = repo.line_new("m-b", Some(&post_sib_main), None).unwrap();
        std::fs::write(std::path::Path::new(&l_m_b.path).join("mb.txt"), "b\n").unwrap();
        let mb_oid =
            repo.commit(&l_m_b.name, super::CommitOptions { message: "mb".into(), ..Default::default() }).unwrap()[0].oid.clone();
        repo.line_delete(&l_m_b.name, true).unwrap();
        let l_merge_only = repo.line_new("merge-only", Some(&ma_oid), None).unwrap();
        repo.merge(&l_merge_only.name, &mb_oid).unwrap();
        let mo_head = repo.require_line(&l_merge_only.name).unwrap().layer_heads["main"].clone();
        repo.merge("main", &mo_head).unwrap();
        // Fast-forwarding a zero-commit fork to a historical 2-parent merge commit must NOT look like own work.
        let l_ff_hist_merge = repo.line_new("ff-hist-merge", Some(&ma_oid), None).unwrap();
        std::fs::write(main_dir.join("post_mo.txt"), "d\n").unwrap();
        repo.commit("main", super::CommitOptions { message: "advance past mo".into(), ..Default::default() }).unwrap();
        repo.merge(&l_merge_only.name, "main").unwrap();
        repo.merge(&l_ff_hist_merge.name, &mo_head).unwrap();

        let l_unmerged = repo.line_new("unmerged", Some(&mo_head), None).unwrap();
        std::fs::write(std::path::Path::new(&l_unmerged.path).join("u.txt"), "ahead\n").unwrap();
        repo.commit("unmerged", super::CommitOptions { message: "ahead".into(), ..Default::default() }).unwrap();

        // Private-layer concurrent commit must trigger TipMoved under ExpectedTip::Merged.
        let l_race = make_landed("priv-race", "m5.txt");
        let stale_race = repo.require_line(&l_race.name).unwrap();
        std::fs::create_dir_all(std::path::Path::new(&l_race.path).join("secret")).unwrap();
        std::fs::write(std::path::Path::new(&l_race.path).join("secret/k.txt"), "race\n").unwrap();
        repo.commit(
            &l_race.name,
            super::CommitOptions { message: "race sec".into(), layer: Some("sec".into()), ..Default::default() },
        )
        .unwrap();
        let ctx = super::CliCtx { home: home.clone(), project: Some("demo".into()), cwd: main_dir, ..Default::default() };
        assert!(matches!(
            super::close_line_checked_at_tip(&ctx, &repo, &l_race.name, false, super::ExpectedTip::Merged(&stale_race)).unwrap(),
            super::CloseOutcome::TipMoved(_)
        ));
        assert!(repo.get_line(&l_race.name).unwrap().is_some(), "line with concurrent private commit must stay open");

        // Concurrent replacement at identical heads must NOT delete the replacement!
        let l_repl = make_landed("repl-race", "m6.txt");
        let stale_repl = repo.require_line(&l_repl.name).unwrap();
        repo.line_delete(&l_repl.name, true).unwrap();
        let repl_new = repo.line_new(&l_repl.name, Some(&stale_repl.layer_heads["main"]), None).unwrap();
        assert!(matches!(
            super::close_line_checked_at_tip(&ctx, &repo, &l_repl.name, false, super::ExpectedTip::Merged(&stale_repl)).unwrap(),
            super::CloseOutcome::TipMoved(_)
        ));
        assert_eq!(repo.require_line(&l_repl.name).unwrap().change_id, repl_new.change_id);

        // Concurrent undo of merge on main must NOT delete the now-unmerged source!
        let l_undo = make_landed("undo-race", "m7.txt");
        let stale_undo = repo.require_line(&l_undo.name).unwrap();
        repo.undo().unwrap();
        assert!(matches!(
            super::close_line_checked_at_tip(&ctx, &repo, &l_undo.name, false, super::ExpectedTip::Merged(&stale_undo)).unwrap(),
            super::CloseOutcome::TipMoved(_)
        ));
        assert!(repo.get_line(&l_undo.name).unwrap().is_some(), "source whose merge was undone must stay open");

        super::cmd_close_merged(&ctx, Some(std::path::Path::new(&l_cwd.path))).unwrap();

        let remaining: std::collections::BTreeSet<String> = repo.list_lines().unwrap().into_iter().map(|l| l.name).collect();
        assert!(!remaining.contains(&l_merged.name), "clean merged line must be closed");
        assert!(!remaining.contains(&l_cp.name), "clean cherry-pick-only merged line must be closed");
        assert!(!remaining.contains(&l_merge_only.name), "genuine 2-parent merge-only merged line must be closed");
        assert!(!remaining.contains(&l_sib.name), "committed sibling line must be closed");
        assert!(remaining.contains("main"));
        assert!(remaining.contains(&l_fresh.name), "fresh fork with zero commits must be kept");
        assert!(remaining.contains(&l_rebased.name), "rebased zero-commit fork must be kept");
        assert!(remaining.contains(&l_rebased_remote.name), "empty fork rebased onto origin/main must be kept");
        assert!(remaining.contains(&l_ff.name), "FF-merged zero-commit fork must be kept");
        assert!(remaining.contains(&l_ff_hist_merge.name), "zero-commit fork FF-merged to historical merge commit must be kept");
        assert!(remaining.contains(&l_stashed.name), "stashed zero-commit fork must be kept");
        assert!(remaining.contains(&l_repl.name), "replaced fresh fork must be kept");
        assert!(remaining.contains(&l_undo.name), "line whose merge was undone must be kept");
        assert!(remaining.contains(&l_dirty.name), "dirty merged line must be kept");
        assert!(remaining.contains(&l_cwd.name), "cwd-inside merged line must be kept");
        assert!(remaining.contains(&l_unmerged.name), "unmerged line must be kept");
        assert!(remaining.contains(&l_priv.name), "line with unlanded private layer must be kept");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
