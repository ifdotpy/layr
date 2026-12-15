use crate::context::CliCtx;
use crate::host_vfs::{
    host_health, host_try_checkpoint, host_try_fork, host_try_fsmonitor, host_try_mount_line,
    host_try_rollback, host_try_switch_base, host_try_unmount_line,
    host_try_who_else, Detach,
    ForkLineRequest, MountLineRequest,
};
use anyhow::{anyhow, bail, Context, Result};
use layr_core::git_remotes::{origin_setting_ok, GIT_ORIGIN_KEY};
use layr_core::{
    now_unix, short_oid, CommitOptions, FileChangeKind, Repo,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

pub fn cmd_init(ctx: &CliCtx, name: Option<String>, from_git: Option<PathBuf>) -> Result<()> {
    let project_name = name.unwrap_or_else(|| {
        from_git.as_deref().and_then(|p| p.file_name()).or_else(|| ctx.cwd.file_name())
            .map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "project".to_string())
    });
    let repo = Repo::init(&ctx.home, &project_name)?;
    #[cfg(target_os = "macos")]
    crate::host_vfs::ensure_fskit_manifest(&repo)?;
    let main_line = repo.get_line(layr_core::MAIN_LAYER)?.ok_or_else(|| anyhow!("main line missing after init"))?;
    if let Some(git_src) = from_git {
        let git_dir = if git_src.join(".git").is_dir() { git_src.join(".git") } else { git_src.clone() };
        if !git_dir.is_dir() { bail!("git repository not found at {}", git_src.display()); }
        let oid = repo.import_from_git_dir(&git_dir, "HEAD")?;
        let mut line = repo.get_line(layr_core::MAIN_LAYER)?.unwrap();
        line.layer_heads.insert(layr_core::MAIN_LAYER.into(), oid.to_hex());
        repo.db.write(|tx| {
            tx.execute("UPDATE lines SET layer_heads_json = ?1 WHERE name = 'main'", rusqlite::params![serde_json::to_string(&line.layer_heads)?])?;
            Ok(())
        })?;
        repo.set_ref(layr_core::MAIN_LAYER, "refs/heads/main", &oid.to_hex(), false)?;
        repo.materialize_line_layers(&line)?;
        repo.refresh_line_git(layr_core::MAIN_LAYER)?;
        let (uncommitted, gitignored) = if git_src.join(".git").is_dir() { scan_git_working_tree_unimported(&git_src) } else { (Vec::new(), Vec::new()) };
        if ctx.json {
            return ctx.emit_json(&serde_json::json!({
                "project": project_name, "path": main_line.path, "imported_oid": oid.to_hex(),
                "skipped_uncommitted": uncommitted, "skipped_gitignored": gitignored,
            }));
        }
        println!("Initialized Layr v2 project '{project_name}' from Git ({})", short_oid(&oid.to_hex()));
        println!("  main line: {}", main_line.path);
        if !uncommitted.is_empty() || !gitignored.is_empty() {
            eprintln!("warning: --from-git imported committed Git history only; local files remain in {} (not copied):", git_src.display());
            for (label, list) in [("uncommitted", &uncommitted), ("gitignored", &gitignored)] {
                if !list.is_empty() {
                    let preview: Vec<&str> = list.iter().take(10).map(|s| s.as_str()).collect();
                    let extra = list.len().saturating_sub(preview.len());
                    eprintln!("  {label} ({}): {}{}", list.len(), preview.join(", "), if extra > 0 { format!(" (+{extra} more)") } else { String::new() });
                }
            }
            eprintln!("  Keep '{}' until you migrate needed local/private files (e.g. via `layr layer create private --visibility private`).", git_src.display());
        }
        return Ok(());
    }
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "project": project_name, "path": main_line.path })); }
    println!("Initialized Layr v2 project '{project_name}'");
    println!("  main line: {}", main_line.path);
    Ok(())
}

pub fn query_status(ctx: &CliCtx) -> Result<(String, layr_api::StatusReport)> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let mut st = repo.status_with_live(&line, |name| {
        let fm = host_try_fsmonitor(&ctx.home, &repo.project, name, "0")?;
        Some(fm.dirty_paths.unwrap_or(fm.paths).into_iter().collect())
    })?;

    if let Some(lr) = repo.get_line(&line)? {
        if lr.mount_kind == "native" { check_native_view(&repo, &lr)?; }
        let dir = repo.project_dir.join("checkpoints").join(lr.storage_key());
        st.latest_checkpoint = load_cli_checkpoints(&dir).pop()
            .map(|c| layr_api::CheckpointBrief { epoch: c.epoch, label: c.label })
            .or_else(|| (lr.mount_kind == "fuse" && lr.active_epoch > 0)
                .then_some(layr_api::CheckpointBrief { epoch: lr.active_epoch as u32, label: None }));
    }
    if let Some(head) = st.layer_heads.get("main") {
        // Keep the most recent result. A failure at the same timestamp wins.
        let mut latest = BTreeMap::new();
        for att in layr_collab::list_attachments(&repo, Some("commit"), Some(head), Some(layr_collab::AttachmentKind::Check))? {
            let p = att.payload;
            let name = p["check"].as_str().or_else(|| p["name"].as_str()).unwrap_or("unknown");
            let code = p["exit_code"].as_i64().or_else(|| p["status"].as_str().map(|s| {
                i64::from(!s.eq_ignore_ascii_case("pass") && !s.eq_ignore_ascii_case("ok"))
            }));
            let rank = (att.created_at, code != Some(0));
            let entry = latest.entry(name.to_owned()).or_insert((rank, code));
            if rank > entry.0 { *entry = (rank, code); }
        }
        st.checks_at_head = latest.into_iter().map(|(name, (_, exit_code))| layr_api::CheckBrief { name, exit_code }).collect();
    }

    let mut dirty = st.changes_by_layer.iter().filter(|(_, files)| !files.is_empty()).map(|(layer, _)| layer);
    let layers = (dirty.next(), dirty.next());
    if st.head_has_conflicts || st.changes_by_layer.values().flatten().any(|f| f.kind == FileChangeKind::Conflicted) {
        st.next.push("resolve conflicts, then `layr snap --amend`".into());
    } else if let (Some(a), Some(b)) = layers {
        for layer in [a, b] { st.next.push(format!("layr snap --layer {layer} \"<message>\"")); }
    } else {
        if layers.0.is_some_and(|layer| layer == "main")
            && !st.changes_by_layer["main"].iter().any(|f| f.path == "layr.toml")
            && let Some(head) = st.layer_heads.get("main")
            && let Ok(cfg) = repo.load_effective_config_at_commit(Some(head))
            && st.layer_heads.iter().all(|(layer, id)| repo.is_layer_head_readable(layer, id))
        {
            let mut local = cfg.checks.iter().filter(|(_, c)| c.peer.is_none() && !c.command.trim().is_empty());
            if let Some((name, _)) = local.next() {
                if local.next().is_none() && !name.is_empty() && !name.starts_with('-')
                    && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)) {
                    st.next.push(format!("layr run --work --check {name}"));
                } else {
                    st.next.push("choose a local check from layr.toml or project config for `layr run --work --check <name>`".into());
                }
            }
        }
        if layers.0.is_some() { st.next.push("layr snap \"<message>\"".into()); }
        // `main` names the line; on the `main` line itself only the ref is the target.
        if st.base_behind > 0 {
            st.next.push(if line == "main" { "layr git rebase refs/heads/main" } else { "layr git rebase main" }.into());
        }
        if layers.0.is_none() && line != "main" && st.base_ahead > 0 { st.next.push("layr land --preview".into()); }
    }
    Ok((repo.project, st))
}

/// Resolve a user/agent-supplied file path into a normalized repo-relative path.
/// Handles absolute paths inside the active line directory, subdirectory-relative paths from `ctx.cwd`,
/// and returns `Ok(None)` when the path refers to the workspace root itself (e.g. `.` or `line.path`).
pub(crate) fn resolve_cli_repo_path(
    ctx: &CliCtx,
    repo: &Repo,
    line_name: &str,
    raw: &str,
) -> Result<Option<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if let Ok(Some(line)) = repo.get_line(line_name) {
        let line_root = PathBuf::from(&line.path);
        let canon_root = fs::canonicalize(&line_root).unwrap_or_else(|_| line_root.clone());
        let canon_cwd = fs::canonicalize(&ctx.cwd).unwrap_or_else(|_| ctx.cwd.clone());
        let cwd_rel_opt = canon_cwd
            .strip_prefix(&canon_root)
            .ok()
            .filter(|r| !r.as_os_str().is_empty());

        if trimmed == "." || trimmed == "./" {
            return match cwd_rel_opt {
                Some(cwd_rel) => {
                    let s = cwd_rel.to_string_lossy().replace('\\', "/");
                    Ok(Some(layr_core::normalize_repo_path(&s)?))
                }
                None => Ok(None),
            };
        }

        let p = Path::new(trimmed);
        if p.is_absolute() {
            // Resolve the closest existing parent, keeping deleted paths and
            // the final symlink itself relative to the workspace.
            let mut dir = if p.file_name().is_some() { p.parent().unwrap_or(p) } else { p };
            let canon_p = loop {
                match fs::canonicalize(dir) {
                    Ok(base) => break base.join(p.strip_prefix(dir)?),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound && let Some(parent) = dir.parent() => dir = parent,
                    Err(e) => return Err(e.into()),
                }
            };
            if canon_p == canon_root {
                return Ok(None);
            }
            if let Ok(rel) = canon_p.strip_prefix(&canon_root) {
                let s = rel.to_string_lossy().replace('\\', "/");
                if s.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(layr_core::normalize_repo_path(&s)?));
            }
            bail!(
                "path '{raw}' is outside workspace '{}'",
                canon_root.display()
            );
        } else if let Some(cwd_rel) = cwd_rel_opt {
            // Explicitly relative paths (`./foo`) always resolve lexically against `ctx.cwd`;
            // bare paths resolve against `ctx.cwd` when they don't exist at the repo root.
            let explicit_rel = trimmed.starts_with("./") || trimmed.starts_with(".\\");
            let candidate = cwd_rel.join(p);
            if explicit_rel || (line_root.join(&candidate).exists() && !line_root.join(p).exists()) {
                let s = candidate.to_string_lossy().replace('\\', "/");
                return Ok(Some(layr_core::normalize_repo_path(&s)?));
            }
        }
    } else if trimmed == "." || trimmed == "./" {
        return Ok(None);
    }
    Ok(Some(layr_core::normalize_repo_path(trimmed)?))
}

pub fn cmd_status(ctx: &CliCtx, paths: Vec<String>) -> Result<()> {
    if !paths.is_empty() {
        let repo = ctx.open_repo()?;
        let line = ctx.active_line();
        let mut norms = Vec::new();
        for p in &paths {
            if let Some(norm) = resolve_cli_repo_path(ctx, &repo, &line, p)? {
                norms.push(norm);
            }
        }
        if norms.len() == 1 {
            return cmd_who_else(ctx, norms.remove(0));
        }
        if norms.len() > 1 {
            let mut reps = Vec::with_capacity(norms.len());
            for norm in norms {
                reps.push(query_who_else(ctx, &norm)?);
            }
            if ctx.json {
                return ctx.emit_json(&reps);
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
    let (project, st) = query_status(ctx)?;
    if ctx.json {
        return ctx.emit_json(&st);
    }
    println!("Project: {}  Line: {}", project, st.line);
    if !st.layer_heads.is_empty() {
        let heads: Vec<String> = st
            .layer_heads
            .iter()
            .map(|(l, oid)| format!("{l}@{}", short_oid(oid)))
            .collect();
        println!("Heads:   {}", heads.join("  "));
    }
    if st.base_ahead > 0 || st.base_behind > 0 {
        println!("vs main: {} ahead, {} behind", st.base_ahead, st.base_behind);
    }
    if let Some(ref ck) = st.latest_checkpoint {
        println!(
            "Ckpt:    epoch {}{}",
            ck.epoch,
            ck.label.as_deref().map(|l| format!(" ({l})")).unwrap_or_default()
        );
    }
    let total_changes: usize = st.changes_by_layer.values().map(|v| v.len()).sum();
    if total_changes == 0 {
        if st.head_has_conflicts {
            println!("HEAD has unresolved conflicts (e.g. file/directory conflict) — resolve and run `layr snap`.");
        } else {
            println!("Working copy clean.");
        }
    } else {
        for (layer, items) in &st.changes_by_layer {
            for e in items {
                let code = match e.kind {
                    FileChangeKind::Added => "A",
                    FileChangeKind::Modified => "M",
                    FileChangeKind::Deleted => "D",
                    FileChangeKind::Conflicted => "!",
                };
                println!("  {code} [{layer}] {}", e.path);
            }
        }
    }
    if !st.overlaps.is_empty() {
        println!("\nOverlap radar:");
        for (path, siblings) in &st.overlaps {
            let saved = st.unlanded_overlaps.get(path).map(Vec::as_slice).unwrap_or_default();
            let dirty: Vec<_> = siblings.iter().filter(|s| !saved.contains(s)).map(String::as_str).collect();
            if !dirty.is_empty() { println!("  ~ {path}  also dirty in: {}", dirty.join(", ")); }
            if !saved.is_empty() { println!("  ~ {path}  unlanded in: {}", saved.join(", ")); }
        }
    }
    if !st.uncovered_lines.is_empty() {
        println!("No live coverage: {}", st.uncovered_lines.join(", "));
    }
    if !st.next.is_empty() {
        println!("Next:    {}", st.next.join("  |  "));
    }
    Ok(())
}

#[derive(clap::Args, Debug, Default, serde::Deserialize)]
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
        let repo = ctx.open_repo()?;
        let line = ctx.active_line();
        let layer = self.layer.as_deref().filter(|s| !s.is_empty());
        let lname = layer.unwrap_or("main");
        if let Some(path) = self.path.filter(|s| !s.is_empty()) { self.paths.insert(0, path); }
        let exists = |path: &str| match ctx.cwd.join(path).symlink_metadata() {
            Ok(_) => Ok(true),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(false),
            Err(e) => Err(e),
        };
        let resolve = |r: &str| repo.resolve_single_rev(Some(&line), lname, r);
        let (base, target) = match (self.rev1.as_deref(), self.rev2.as_deref()) {
            (None, None) => (None, None),
            (None, Some(_)) => bail!("rev2 requires rev1"),
            (Some(range), None) if (mcp || range != "..") && let Some((a, b)) = range.split_once("..") => {
                let end = |r: &str| resolve(if r.is_empty() { "@" } else { r });
                end(a)?.zip(end(b)?).unzip()
            }
            (Some(a), b) => match resolve(a)? {
                Some(oid) => (Some(oid), b.map(|r| repo.resolve_exact_rev(Some(&line), lname, r)).transpose()?),
                None => (None, None),
            },
        };
        // CLI positional arguments can also be paths. MCP revision fields cannot.
        if base.is_none() && let Some(a) = self.rev1.as_deref() {
            if mcp || !self.paths.is_empty() || (self.rev2.is_some() && !exists(a)?) {
                bail!("unknown revision '{a}'; use -- for a deleted path");
            }
            self.paths.push(a.to_owned());
            self.paths.extend(self.rev2.iter().cloned());
        }
        let mut paths = Vec::new();
        for p in &self.paths {
            // Resolve parent components against the caller's directory. The absolute
            // path resolver enforces the workspace boundary and preserves leaf symlinks.
            let absolute;
            let path = if Path::new(p).components().any(|c| c == std::path::Component::ParentDir) {
                absolute = ctx.cwd.join(p);
                absolute.to_str().context("non-UTF-8 path")?
            } else { p };
            if let Some(p) = resolve_cli_repo_path(ctx, &repo, &line, path)? { paths.push(p); }
        }
        let selection = self.hunk.as_deref().map(|id| -> Result<_> {
            let (key, n) = id.split_once('.').ok_or_else(|| anyhow!("expected a hunk ID.N from --compact"))?;
            Ok((key, n.parse::<usize>()?))
        }).transpose()?;
        let auto = !mcp && !self.full && !self.stat && !self.compact && selection.is_none() && self.paths.is_empty();
        let mut diff = layr_core::conflict::Diff::new(self.compact || self.stat, selection.map(|(_, n)| n))
            .summaries(self.stat || auto, self.compact);
        repo.collect_diff_between(&line, layer, &paths, base.as_deref(), target.as_deref(), &mut diff)?;
        // A bare CLI path may have been deleted. In that case the diff identifies it.
        if base.is_none() && diff.files == 0 && let Some(path) = &self.rev1 && !exists(path)? {
            bail!("unknown revision or path '{path}'");
        }
        if let Some((id, _)) = selection && (id != diff.id() || diff.patch.is_empty()) {
            bail!("stale or unknown hunk, refresh with --compact");
        }
        let bytes = diff.patch.len();
        let truncated = auto && (diff.files > 20 || bytes > 16_384);
        let mut body = if self.compact && diff.files > 0 {
            format!("hunk {}.N\n{}", diff.id(), diff.ranges)
        } else if self.stat || truncated { diff.stat } else { diff.patch };
        if !mcp && ctx.json {
            body = format!("{}\n", serde_json::json!({
                "rev1": self.rev1, "rev2": self.rev2, "layer": self.layer, "paths": self.paths,
                "files": diff.files, "truncated": truncated, "diff": body,
            }));
        } else if !mcp && truncated {
            body.push_str(&format!("... (diff auto-summarized: {} files, {bytes} bytes; pass a path, --compact or --full)\n", diff.files));
        }
        Ok(body)
    }
}

/// Shared snapshot + live LayrFS (FUSE3) base-switch helper used by CLI & MCP.
/// Always clears ONLY paths actually committed so unselected files, dirty sibling layers, and
/// `.gitignore`-matched local artifacts are preserved untouched.
pub fn execute_commit_and_sync(
    ctx: &CliCtx,
    repo: &Repo,
    line: &str,
    opts: CommitOptions,
) -> Result<Vec<layr_core::CommitRecord>> {
    if opts.message.trim().is_empty() {
        bail!("commit message cannot be empty (pass -m <message>)");
    }
    let _ws_lock = repo.lock_line_workspace(line)?;
    let pre_line = repo.get_line(line)?;
    let prev_heads = pre_line.as_ref().map(|l| l.layer_heads.clone()).unwrap_or_default();
    let is_fuse = pre_line.as_ref().is_some_and(|l| l.mount_kind == "fuse");
    if is_fuse && host_try_fsmonitor(&ctx.home, &repo.project, line, "0").is_none() {
        bail!("line '{line}' is an offline LayrFS line; start `layr host` before snapping");
    }
    if let Some(lr) = &pre_line && !is_fuse { check_native_view(repo, lr)?; }
    let commits = repo.commit_unlocked(line, opts)?;
    if is_fuse {
        if let Ok(Some(updated_line)) = repo.get_line(line) {
            let clear_paths = repo.committed_changed_paths(&prev_heads, &updated_line.layer_heads, &commits);
            let ts = now_unix();
            match host_try_switch_base(&ctx.home, &repo.project, line, ts, updated_line.layer_heads, false, clear_paths) {
                crate::host_vfs::SwitchBaseStatus::Switched => {
                    let ckpt_root = repo.line_checkpoints_dir(line);
                    if let Ok(rd) = fs::read_dir(&ckpt_root) {
                        for e in rd.flatten() {
                            if e.file_name().to_str().is_some_and(|n| n.starts_with("v_") && n.ends_with(".meta.json")) {
                                let _ = fs::remove_file(e.path());
                            }
                        }
                    }
                    let _ = set_line_active_epoch(repo, line, 0);
                }
                crate::host_vfs::SwitchBaseStatus::NotMounted => {}
                crate::host_vfs::SwitchBaseStatus::UnsupportedHost => {
                    bail!("running LayrFS host is older than this CLI and does not support partial base switch; restart `layr host`");
                }
                crate::host_vfs::SwitchBaseStatus::Failed => {
                    if crate::host_vfs::has_live_vfs_control(&ctx.home, &repo.project) {
                        bail!("failed to switch live LayrFS base for line '{line}' after snap");
                    }
                }
            }
        }
    }
    drop(_ws_lock);
    if line == "main" { repo.sync_main_mirrors(); }
    Ok(commits)
}

pub fn cmd_commit(
    ctx: &CliCtx,
    message: String,
    layer: Option<String>,
    amend: bool,
    allow_mixed: bool,
    paths: Vec<String>,
) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let mut norm_paths = Vec::with_capacity(paths.len());
    for raw in paths {
        if let Some(p) = resolve_cli_repo_path(ctx, &repo, &line, &raw)? {
            norm_paths.push(p);
        }
    }
    let commits = execute_commit_and_sync(
        ctx,
        &repo,
        &line,
        CommitOptions {
            message,
            layer,
            allow_mixed,
            amend,
            paths: norm_paths,
            ..Default::default()
        },
    )?;
    if ctx.json {
        ctx.emit_json(&commits)?;
        return Ok(());
    }
    for c in &commits {
        let base_note = c
            .on_base
            .as_ref()
            .map(|b| format!(" (on base {})", short_oid(&b.to_hex())))
            .unwrap_or_default();
        println!(
            "[{} {}]{} {}",
            c.layer,
            short_oid(&c.oid),
            base_note,
            c.message.lines().next().unwrap_or("")
        );
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct LogFilter {
    pub author: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub grep: Option<String>,
    pub pickaxe: Option<String>,
    pub paths: Vec<String>,
}

impl LogFilter {
    pub fn is_empty(&self) -> bool {
        self.author.is_none()
            && self.since.is_none()
            && self.until.is_none()
            && self.grep.is_none()
            && self.pickaxe.as_deref().is_none_or(str::is_empty)
            && self.paths.is_empty()
    }
}

fn parse_time_filter(raw: &str, end_of_day: bool) -> Result<i64> {
    let s = raw.trim();
    if let Ok(ts) = s.parse::<i64>() {
        return Ok(ts);
    }
    for (suffix, mult) in [("s", 1i64), ("m", 60), ("h", 3600), ("d", 86_400), ("w", 604_800)] {
        if let Some(num_s) = s.strip_suffix(suffix) {
            if let Ok(n) = num_s.parse::<i64>() {
                return Ok(now_unix().saturating_sub(n.saturating_mul(mult)));
            }
        }
    }
    if let Ok(ts) = s.parse::<jiff::Timestamp>() {
        return Ok(ts.as_second());
    }
    if let Ok(date) = jiff::civil::Date::strptime("%Y-%m-%d", s) {
        let dt = if end_of_day {
            date.at(23, 59, 59, 0)
        } else {
            date.at(0, 0, 0, 0)
        };
        let ts = jiff::tz::Offset::UTC
            .to_timestamp(dt)
            .map_err(|_| anyhow!("invalid date '{raw}'"))?;
        return Ok(ts.as_second());
    }
    bail!("invalid date/time '{raw}' (expected YYYY-MM-DD, RFC3339, unix seconds, or relative like 24h / 7d)")
}

pub fn query_log(
    ctx: &CliCtx,
    revset: Option<&str>,
    layer: &str,
    limit: usize,
    filter: &LogFilter,
) -> Result<Vec<layr_core::CommitRecord>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    if filter.is_empty() {
        return repo.log(Some(&line), layer, revset, limit);
    }
    let since_ts = match filter.since.as_deref() {
        Some(s) => Some(parse_time_filter(s, false)?),
        None => None,
    };
    let until_ts = match filter.until.as_deref() {
        Some(s) => Some(parse_time_filter(s, true)?),
        None => None,
    };
    let author_lc = filter.author.as_deref().map(|s| s.to_lowercase());
    let grep_lc = filter.grep.as_deref().map(|s| s.to_lowercase());
    let mut norm_paths = Vec::new();
    for raw in &filter.paths {
        if let Some(p) = resolve_cli_repo_path(ctx, &repo, &line, raw)? {
            norm_paths.push(p);
        }
    }
    let mut out = Vec::with_capacity(limit.min(64));
    let mut check_commit = |c: layr_core::CommitRecord| -> Result<bool> {
        if let Some(s) = since_ts {
            if c.timestamp < s {
                return Ok(false);
            }
        }
        if let Some(u) = until_ts {
            if c.timestamp > u {
                return Ok(false);
            }
        }
        if let Some(ref a) = author_lc {
            if !c.author.to_lowercase().contains(a) {
                return Ok(false);
            }
        }
        if let Some(ref g) = grep_lc {
            if !c.message.to_lowercase().contains(g) {
                return Ok(false);
            }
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

    if let Some(expr) = revset {
        let trimmed = expr.trim();
        let is_compound_revset = trimmed.contains("..")
            || trimmed.contains('|')
            || trimmed.contains('&')
            || trimmed.contains('(')
            || trimmed.starts_with('~');
        if !is_compound_revset {
            let start = repo.resolve_exact_rev(Some(&line), layer, trimmed)?;
            return repo.log_first_parent_filtered(
                &start, layer, limit, since_ts, until_ts, author_lc.as_deref(), grep_lc.as_deref(), &norm_paths, filter.pickaxe.as_deref(),
            );
        }
        for oid in repo.eval_revset(Some(&line), layer, expr)? {
            if let Some(c) = repo.get_commit(&oid)? && check_commit(c)? { break; }
        }
    } else if let Some(start) = repo.resolve_single_rev(Some(&line), layer, "@")? {
        // Fast single-connection first-parent walk with tree-path OID caching.
        return repo.log_first_parent_filtered(
            &start, layer, limit, since_ts, until_ts, author_lc.as_deref(), grep_lc.as_deref(), &norm_paths, filter.pickaxe.as_deref(),
        );
    }
    Ok(out)
}

pub fn cmd_log(
    ctx: &CliCtx,
    revset: Option<String>,
    layer: String,
    limit: usize,
    filter: LogFilter,
) -> Result<()> {
    let commits = query_log(ctx, revset.as_deref(), &layer, limit, &filter)?;
    if ctx.json {
        ctx.emit_json(&commits)?;
        return Ok(());
    }
    if commits.is_empty() {
        println!("(no commits in layer '{layer}')");
        return Ok(());
    }
    for c in &commits {
        let conf = if c.has_conflicts { " [CONFLICT]" } else { "" };
        let date = jiff::Timestamp::from_second(c.timestamp).map(|t| t.strftime("%Y-%m-%d").to_string()).unwrap_or_default();
        println!("{}  {} [{}] ({}) {}{}", short_oid(&c.oid), date, c.layer, c.author, c.message.lines().next().unwrap_or(""), conf);
    }
    Ok(())
}

pub fn query_show_file(
    ctx: &CliCtx,
    rev: &str,
    path: &str,
    explicit_layer: Option<&str>,
) -> Result<layr_core::RawFileAtRev> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let norm = resolve_cli_repo_path(ctx, &repo, &line, path)?
        .ok_or_else(|| anyhow!("path '{path}' refers to the workspace root, not a file"))?;
    let layer = repo.resolve_layer_for_path(&norm, explicit_layer)?;
    let oid = repo.resolve_exact_rev(Some(&line), &layer, rev)?;
    repo.read_file_at(&oid, &norm)
}

pub(crate) fn compact_attachments_json(atts: &[layr_collab::AttachmentRecord]) -> Vec<serde_json::Value> {
    atts.iter()
        .map(|a| {
            serde_json::json!({
                "id": a.id,
                "kind": a.kind.as_str(),
                "author_peer": a.author_peer,
                "payload": a.payload,
                "created_at": a.created_at,
            })
        })
        .collect()
}

pub fn cmd_show(ctx: &CliCtx, rev: String, layer: Option<String>) -> Result<()> {
    // Support `<rev>:<path>` exact-state file reading without materializing a workspace (#165).
    if let Some((rev_part, path_part)) = rev.split_once(':') {
        let rev_expr = if rev_part.is_empty() { "@" } else { rev_part };
        let file = query_show_file(ctx, rev_expr, path_part, layer.as_deref())?;
        if ctx.json {
            ctx.emit_json(&file.into_dto())?;
        } else {
            crate::output(|out| out.write_all(&file.bytes));
        }
        return Ok(());
    }

    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let layer_name = layer.unwrap_or_else(|| "main".to_string());
    let oid = repo.resolve_exact_rev(Some(&line), &layer_name, &rev)?;
    let c = repo.get_commit(&oid)?.ok_or_else(|| anyhow!("commit {oid} not found"))?;
    let changed_files = match repo.commit_changed_paths(&c)? {
        Some(paths) => paths,
        None => repo
            .read_commit_files(&c)
            .map(|m| m.into_keys().collect())
            .unwrap_or_default(),
    };
    let atts = layr_collab::list_attachments(&repo, Some("commit"), Some(&c.oid), None).unwrap_or_default();
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({
            "commit": c,
            "changed_files": changed_files,
            "attachments": compact_attachments_json(&atts),
        }));
    }
    println!("commit {}", c.oid);
    println!("layer:     {}", c.layer);
    println!("change-id: {}", c.change_id);
    println!("author:    {}", c.author);
    if !c.parents.is_empty() {
        println!("parents:   {}", c.parents.join(" "));
    }
    if let Some(ref b) = c.on_base {
        println!("on-base:   {}", b.to_hex());
    }
    if c.has_conflicts {
        println!("status:    CONFLICTED");
    }
    println!("\n    {}\n", c.message.trim());
    println!("Changed files ({}):", changed_files.len());
    for k in &changed_files {
        println!("  {k}");
    }
    if !atts.is_empty() {
        println!("\nAttachments ({}):", atts.len());
        for a in &atts {
            println!("  [{}] {} by {} -> {}", a.kind.as_str(), a.id, a.author_peer, a.payload);
        }
    }
    Ok(())
}

pub fn query_blame_at(
    ctx: &CliCtx,
    rev: Option<&str>,
    path: &str,
    explicit_layer: Option<&str>,
    range: Option<(usize, usize)>,
) -> Result<layr_api::BlameAtRev> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let norm = resolve_cli_repo_path(ctx, &repo, &line, path)?
        .ok_or_else(|| anyhow!("path '{path}' refers to the workspace root, not a file"))?;
    let layer = repo.resolve_layer_for_path(&norm, explicit_layer)?;
    let oid = repo.resolve_exact_rev(Some(&line), &layer, rev.unwrap_or("@"))?;
    repo.blame_at(&oid, &norm, range)
}

pub fn cmd_blame(
    ctx: &CliCtx,
    path: String,
    rev: Option<String>,
    layer: Option<String>,
) -> Result<()> {
    let blame = query_blame_at(ctx, rev.as_deref(), &path, layer.as_deref(), None)?;
    if ctx.json {
        if rev.is_some() || layer.is_some() {
            ctx.emit_json(&blame)?;
        } else {
            // Preserve legacy tuple array format when neither `--rev` nor `--layer` is supplied.
            let legacy: Vec<(String, String, usize, String)> = blame
                .rows
                .iter()
                .map(|r| (short_oid(&r.oid), r.author.clone(), r.line, r.text.clone()))
                .collect();
            ctx.emit_json(&legacy)?;
        }
        return Ok(());
    }
    for row in &blame.rows {
        println!("{} ({:<12} {:>4}) {}", short_oid(&row.oid), row.author, row.line, row.text);
    }
    if let Some(ref reason) = blame.truncated_reason {
        eprintln!("layr: blame history incomplete: {reason}");
    }
    Ok(())
}

pub fn query_who_else(ctx: &CliCtx, path: &str) -> Result<layr_api::WhoElseReport> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let norm = resolve_cli_repo_path(ctx, &repo, &line, path)?
        .ok_or_else(|| anyhow!("path '{path}' refers to the workspace root, not a file"))?;
    let live = host_try_who_else(&ctx.home, &repo.project, &norm);
    let mut rep = repo.who_else(&line, &norm, live.as_ref())?;
    let layer = repo.resolve_layer_for_path(&norm, None).unwrap_or_else(|_| "main".to_string());
    rep.notes = layr_collab::notes_for_path(&repo, &norm, &layer).unwrap_or_default();
    Ok(rep)
}

fn print_who_else_human(rep: &layr_api::WhoElseReport) {
    if rep.matches.is_empty() {
        println!("No other active lines have recorded edits to '{}'.", rep.path);
    } else {
        println!("Other active lines touching '{}' (excluding '{}'):", rep.path, rep.active_line);
        for m in &rep.matches {
            let src = match m.source {
                layr_api::WhoElseSource::Live => "live",
                layr_api::WhoElseSource::WorkingTree => "working_tree",
                layr_api::WhoElseSource::Unlanded => "unlanded",
                layr_api::WhoElseSource::Queued => "queued",
                layr_api::WhoElseSource::LastStatus => "last_status",
            };
            println!("  ~ {}  [{src}]", m.line);
        }
    }
    if !rep.uncovered_lines.is_empty() {
        println!(
            "  (unmounted/offline siblings without live coverage: {})",
            rep.uncovered_lines.join(", ")
        );
    }
    for n in &rep.notes {
        let excerpt: String = n.body.lines().next().unwrap_or("").chars().take(240).collect();
        println!("  [{}] {}", n.tag, excerpt);
    }
}

pub fn cmd_who_else(ctx: &CliCtx, path: String) -> Result<()> {
    let rep = query_who_else(ctx, &path)?;
    if ctx.json {
        return ctx.emit_json(&rep);
    }
    print_who_else_human(&rep);
    Ok(())
}

/// Parse a 1-based inclusive `-L A,B` or `-L A-B` or `-L A` line range string.
pub fn parse_line_range(raw: &str) -> Result<(usize, usize)> {
    let trimmed = raw.trim();
    if let Some((a, b)) = trimmed.split_once(',').or_else(|| trimmed.split_once('-')) {
        let start: usize = a.trim().parse().map_err(|_| anyhow!("invalid start line '{a}'"))?;
        let end: usize = b.trim().parse().map_err(|_| anyhow!("invalid end line '{b}'"))?;
        Ok((start, end))
    } else {
        let line: usize = trimmed.parse().map_err(|_| anyhow!("invalid line number '{trimmed}'"))?;
        Ok((line, line))
    }
}

pub fn query_why(
    ctx: &CliCtx,
    rev: &str,
    path: &str,
    explicit_layer: Option<&str>,
    range: Option<(usize, usize)>,
) -> Result<layr_api::WhyReport> {
    let repo = Repo::open(&ctx.home, &ctx.require_project()?)?;
    let line = ctx.active_line();
    let norm = resolve_cli_repo_path(ctx, &repo, &line, path)?
        .ok_or_else(|| anyhow!("path '{path}' refers to the workspace root, not a file"))?;
    let layer = repo.resolve_layer_for_path(&norm, explicit_layer)?;
    let oid = repo.resolve_exact_rev(Some(&line), &layer, rev)?;
    let mut rep = layr_collab::explain_why(&repo, &oid, &norm, range)?;
    // Embed active sibling edits/unlanded/queued status so pre-edit context takes 1 call.
    let live = host_try_who_else(&ctx.home, &repo.project, &norm);
    match repo.who_else(&line, &norm, live.as_ref()) {
        Ok(who) => {
            rep.siblings = who.matches;
            rep.uncovered_siblings = who.uncovered_lines;
        }
        Err(e) => {
            rep.uncovered_siblings
                .push(format!("<sibling-lookup-error: {e}>"));
        }
    }
    Ok(rep)
}

pub fn cmd_why(
    ctx: &CliCtx,
    path: String,
    rev: String,
    lines: Option<String>,
    layer: Option<String>,
) -> Result<()> {
    let range = match lines {
        Some(ref s) => Some(parse_line_range(s)?),
        None => None,
    };
    let rep = query_why(ctx, &rev, &path, layer.as_deref(), range)?;
    if ctx.json {
        return ctx.emit_json(&rep);
    }
    let range_hdr = rep
        .range
        .map(|r| format!(" L{}-{}", r.start_line, r.end_line))
        .unwrap_or_default();
    println!("{} @ {} [{}]{} (first parent)", rep.path, short_oid(&rep.oid), rep.layer, range_hdr);
    if rep.origins.is_empty() {
        println!("  (empty file — no lines attributed)");
    }
    for origin in &rep.origins {
        let spans_str: Vec<String> = origin
            .spans
            .iter()
            .map(|s| {
                if s.start_line == s.end_line {
                    format!("L{}", s.start_line)
                } else {
                    format!("L{}-{}", s.start_line, s.end_line)
                }
            })
            .collect();
        if origin.unresolved {
            println!("  {}  unknown (blame incomplete: {})", spans_str.join(","), origin.subject);
            continue;
        }
        println!(
            "  {}  {}{} ({}) — {}",
            spans_str.join(","),
            short_oid(&origin.oid),
            if origin.merge { " [merge]" } else { "" },
            origin.author,
            origin.subject
        );
        for ch in &origin.changes {
            let basis = serde_json::to_string(&ch.basis).unwrap_or_default();
            let src_note = match ch.source_head_oid.as_deref() {
                Some(src) if src != ch.head_oid => format!(" from {}", short_oid(src)),
                _ => String::new(),
            };
            println!(
                "      change {} [{} via {}{}]: {}",
                ch.id,
                ch.status,
                basis.trim_matches('"'),
                src_note,
                ch.title
            );
        }
        if origin.source_head_unrecorded {
            println!("      note: original pre-landing source head is unrecorded");
        }
        let excerpt_line = |s: &str, max_chars: usize| -> String {
            let line = s.lines().next().unwrap_or("").trim();
            let count = line.chars().count();
            if count <= max_chars {
                line.to_string()
            } else {
                let head: String = line.chars().take(max_chars).collect();
                format!("{head}…")
            }
        };
        for rv in &origin.reviews {
            let excerpt = excerpt_line(&rv.body, 280);
            if excerpt.is_empty() {
                println!("      review [{}] by {}", rv.verdict, rv.author_peer);
            } else {
                println!("      review [{}] by {}: {}", rv.verdict, rv.author_peer, excerpt);
            }
        }
        for ck in &origin.checks {
            let status = match ck.exit_code {
                Some(0) => "pass".to_string(),
                Some(code) => format!("fail({code})"),
                None => "unknown".to_string(),
            };
            let basis = serde_json::to_string(&ck.basis).unwrap_or_default();
            println!(
                "      check {} = {} on {} [{}]",
                ck.name,
                status,
                short_oid(&ck.tested_oid),
                basis.trim_matches('"')
            );
        }
        for note in &origin.notes {
            let excerpt = excerpt_line(&note.body, 280);
            println!("      note [{}] by {}: {}", note.tag, note.author_peer, excerpt);
        }
    }
    if !rep.path_notes.is_empty() {
        println!("\nNotes on '{}':", rep.path);
        for note in &rep.path_notes {
            let line = note.body.lines().next().unwrap_or("").trim();
            let excerpt = if line.chars().count() <= 280 {
                line.to_string()
            } else {
                let head: String = line.chars().take(280).collect();
                format!("{head}…")
            };
            println!("  [{}] by {}: {}", note.tag, note.author_peer, excerpt);
        }
    }
    if !rep.siblings.is_empty() {
        let parts: Vec<String> = rep
            .siblings
            .iter()
            .map(|m| {
                let src = serde_json::to_string(&m.source).unwrap_or_default();
                format!("{} ({})", m.line, src.trim_matches('"'))
            })
            .collect();
        println!("\nActive siblings on '{}': {}", rep.path, parts.join(", "));
    }
    if let Some(ref reason) = rep.truncated_reason {
        eprintln!("layr: why history incomplete: {reason}");
    }
    Ok(())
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
    Preview(serde_json::Value, bool),
    Queued(layr_collab::ChangeRecord),
    Merged {
        result: layr_core::MergeResult,
        closed_line: Option<String>,
        kept_open_reason: Option<String>,
    },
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
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let merge_dest_line = if queue {
        line.clone()
    } else {
        match &target_ref {
            Some(t) => {
                let tb = t.strip_prefix("refs/heads/").unwrap_or(t);
                if repo.get_line(tb)?.is_none() {
                    bail!("target line '{tb}' not found (from --target '{t}')");
                }
                tb.to_string()
            }
            None if (rev.is_none() || rev.as_deref() == Some(line.as_str()))
                && line != "main"
                && repo.get_line("main")?.is_some() =>
            {
                "main".to_string()
            }
            None => line.clone(),
        }
    };
    if !queue && rev.as_deref() == Some(merge_dest_line.as_str()) {
        bail!("cannot land '{merge_dest_line}' into itself; pass a different source revision or `--target <line>`");
    }
    // Verify `--expect` BEFORE auto-committing dirty changes via `-m` on direct lands so a
    // stale expect leaves the source line untouched! (Queued changes store `expect` on the change
    // for dequeue-time verification.)
    if !queue {
        if let Some(ref exp_rev) = expect {
            if exp_rev.trim().is_empty() {
                bail!("revision is empty");
            }
            let exp_oid = repo.resolve_exact_rev(Some(&merge_dest_line), "main", exp_rev)?;
            let actual = repo
                .get_line(&merge_dest_line)?
                .and_then(|l| l.layer_heads.get("main").cloned());
            if actual.as_deref() != Some(exp_oid.as_str()) {
                bail!(
                    "expected target line '{merge_dest_line}' at {exp_oid}, actual {}; source untouched",
                    actual.as_deref().unwrap_or("<missing>")
                );
            }
        }
    }
    // Composite `-m`: auto-snapshot dirty `main` changes on the active line before landing/queueing.
    if let Some(msg) = extra.message {
        let (_, st) = query_status(ctx)?;
        if st.changes_by_layer.get(layr_core::MAIN_LAYER).is_some_and(|v| !v.is_empty()) {
            execute_commit_and_sync(
                ctx,
                &repo,
                &line,
                CommitOptions {
                    message: msg,
                    layer: Some(layr_core::MAIN_LAYER.to_string()),
                    ..Default::default()
                },
            )?;
        }
    }
    let rev_expr = rev.as_deref().unwrap_or("@");
    if queue {
        let check_queue_range = |target_ref_name: &str, head_oid: &str| -> Result<()> {
            let target_oid = repo.get_ref("main", target_ref_name)?.map(|r| r.target_oid);
            let bases: Vec<&str> = target_oid.iter().map(String::as_str).collect();
            if let Some(bad) = repo.first_conflicted_in_range(&bases, head_oid)? {
                bail!("cannot queue into '{target_ref_name}' — commit {} in the landed range has unresolved conflicts; rewrite/squash or rebase cleanly first", short_oid(&bad));
            }
            Ok(())
        };
        if let Some(ref r) = rev {
            if r.starts_with("ch-") && let Some(existing) = layr_collab::get_change(&repo, r)? {
                check_queue_range(&existing.target_ref, &existing.head_oid)?;
                let ch = layr_collab::queue_change_with_expect(&repo, r, expect.as_deref())?;
                return Ok(LandOutcome::Queued(ch));
            }
        }
        let raw_target = target_ref.unwrap_or_else(|| "refs/heads/main".to_string());
        // Normalize short target names (e.g. `--target main`) to full attached ref (`refs/heads/main`).
        let q_target = if raw_target.starts_with("refs/") {
            raw_target
        } else if let Some(l) = repo.get_line(&raw_target)? {
            l.attached_ref.unwrap_or_else(|| format!("refs/heads/{}", l.name))
        } else {
            format!("refs/heads/{raw_target}")
        };
        let oid = repo.resolve_exact_rev(Some(&line), "main", rev_expr)?;
        check_queue_range(&q_target, &oid)?;
        let ttl = title.unwrap_or_else(|| format!("Merge {} into {q_target}", short_oid(&oid)));
        let ch = layr_collab::open_change_with_expect(
            &repo,
            &oid,
            &q_target,
            expect.as_deref(),
            &ttl,
            "",
        )?;
        let ch = layr_collab::queue_change(&repo, &ch.id)?;
        return Ok(LandOutcome::Queued(ch));
    }

    let source = rev.as_deref().unwrap_or(&line);
    let rebase_source_line = if extra.rebase && source != merge_dest_line {
        if repo.get_line(source)?.is_none() {
            bail!("--rebase requires source '{source}' to be an existing line");
        }
        Some(source)
    } else { None };

    let max_attempts = if rebase_source_line.is_some() && expect.is_none() {
        3
    } else {
        1
    };
    let mut final_res = None;
    let mut landed_src_oid = String::new();
    let mut rebase_union = Vec::new();
    for attempt in 0..max_attempts {
        if let Some(ref rb_line) = rebase_source_line {
            let stop = stop_rebase_on_conflicts(&repo, rb_line, None)?;
            let rb = repo.rebase_with(rb_line, &merge_dest_line, stop)?;
            rebase_union = rb.union_merged.clone();
            if rb.has_conflicts {
                let detail = if rb.conflicted_paths.is_empty() {
                    format!("rebase onto '{merge_dest_line}' left unresolved conflicts; resolve in '{rb_line}' before landing")
                } else {
                    format!(
                        "rebase onto '{merge_dest_line}' hit conflicts in: {}; resolve in '{rb_line}' before landing",
                        rb.conflicted_paths.join(", ")
                    )
                };
                bail!("{detail}");
            }
        }
        let merge_src_rev = repo.resolve_exact_rev(Some(&line), "main", rev_expr)?;
        if extra.preview {
            let from = match rev_expr {
                "@" | "HEAD" | "head" => &line,
                name => name.strip_prefix("refs/heads/").unwrap_or(name),
            };
            if let Some(src) = repo.get_line(from)? {
                if src.name == merge_dest_line { bail!("cannot preview a line against itself"); }
                if src.mount_kind == "lazy" || src.layer_heads.get("main") != Some(&merge_src_rev)
                    || !repo.workspace_changes_unlocked(&src)?.is_empty()
                { bail!("preview requires a clean source line '{from}' at {merge_src_rev}"); }
            }
        }
        landed_src_oid = merge_src_rev.clone();
        let prep = repo.prepare_merge_candidate_with_expect(
            &merge_dest_line,
            &merge_src_rev,
            expect.as_deref(),
        )?;
        let protection = prep.target_ref.as_deref().map(|r| repo.get_protection(r)).transpose()?.flatten();
        let allow_merge_conflicts = extra.allow_conflicts && merge_dest_line == line && protection.is_none();
        let range_conflict = if allow_merge_conflicts {
            None
        } else {
            let ref_base = prep.base_ref_oid.as_deref().unwrap_or(&prep.base_oid);
            // When syncing `main` into an unprotected feature line, ignore historical conflicted
            // commits that already live on `main` (Opus F3).
            let main_head = (merge_dest_line != "main" && protection.is_none())
                .then(|| repo.get_line("main").ok().flatten().and_then(|l| l.layer_heads.get("main").cloned()))
                .flatten();
            let mut bases = vec![prep.base_oid.as_str()];
            if let Some(ref mh) = main_head { bases.push(mh.as_str()); }
            let mut found = repo.first_conflicted_in_range(&bases, &merge_src_rev)?;
            if found.is_none() && ref_base != prep.base_oid {
                found = repo.first_conflicted_in_range(&[ref_base], &prep.base_oid)?;
            }
            found
        };
        if !extra.preview {
            if prep.has_conflicts && !allow_merge_conflicts {
                let detail = if prep.conflicted_paths.is_empty() { "unresolved conflict markers".into() }
                    else { format!("conflicts in: {}", prep.conflicted_paths.join(", ")) };
                bail!("cannot land into '{merge_dest_line}' cleanly — {detail}. '{merge_dest_line}' left untouched. Resolve in '{line}' before landing.");
            }
            if let Some(ref bad) = range_conflict {
                bail!(
                    "cannot land into '{merge_dest_line}' — commit {} in the landed range has unresolved conflicts; rewrite/squash or rebase cleanly before landing",
                    short_oid(bad)
                );
            }
        }
        let mut checks = BTreeMap::new();
        let mut caches = layr_run::GateCaches::default();
        let has_conflict = prep.has_conflicts || range_conflict.is_some();
        let mut failed = has_conflict;
        // A partial gate has no published cache outputs. Run it in order so
        // later checks see what their predecessors produced.
        if !has_conflict && let Some(prot) = &protection
            && (extra.preview || !repo.missing_required_checks(&prot.ref_name, &prep.candidate_oid)?.is_empty())
        {
            if extra.preview && prep.base_ref_oid.as_ref() != Some(&prep.base_oid) {
                bail!("target ref differs from target line");
            }
            for (i, name) in prot.checks.iter().enumerate() {
                let job = extra.preview.then(|| layr_run::Job::new(&repo, None)).transpose()?.map(std::sync::Arc::new);
                let res = caches.run(&repo, layr_run::RunSpec {
                    job: job.clone(),
                    rev: prep.candidate_oid.clone(), line_context: Some(line.clone()),
                    preview: extra.preview.then(|| prep.base_oid.clone()),
                    trusted_config_ref: Some(prot.ref_name.clone()),
                    check_name: Some(name.clone()), save_caches: !extra.preview || i + 1 < prot.checks.len(),
                    ..Default::default()
                })?;
                if let Some(job) = job {
                    if res.commit_oid != prep.candidate_oid { bail!("candidate changed during preview"); }
                    failed |= res.exit_code != 0;
                    let report = crate::jobs::finish(&repo, &job, Ok((res, None)))?;
                    checks.insert(name.clone(), serde_json::json!({"exit_code":report["exit_code"],"log_ref":report["log_ref"],"run_id":job.id}));
                } else if res.exit_code != 0 {
                    bail!("protected ref '{}': required check '{name}' failed (exit {}) on {}; ref unchanged",
                        prot.ref_name, res.exit_code, short_oid(&prep.candidate_oid));
                }
            }
        }
        if extra.preview {
            let status = if has_conflict { "conflict" } else if failed { "failed" }
                else if checks.is_empty() { "unchecked" } else { "passed" };
            let candidate = repo.get_commit(&prep.candidate_oid)?.ok_or_else(|| anyhow!("preview candidate missing"))?;
            let apply = (!failed).then_some(["land", &merge_src_rev, "--target", &merge_dest_line, "--expect", &prep.base_oid]);
            return Ok(LandOutcome::Preview(serde_json::json!({
                "status": status, "source_oid": merge_src_rev, "target_oid": prep.base_oid, "candidate_oid": prep.candidate_oid,
                "tree": candidate.tree_id, "target": merge_dest_line,
                "conflicts": prep.conflicted_paths, "conflicted_commit": range_conflict, "checks": checks, "apply": apply,
                "requires_approval": protection.is_some_and(|p| p.require_approval)
            }), failed));
        }
        match repo.finish_prepared_merge_with_caches(prep, &caches.roots()) {
            Ok(res) => {
                final_res = Some(res);
                break;
            }
            Err(e) if attempt + 1 < max_attempts && e.is::<layr_core::repo::MergeTargetChanged>() => continue,
            Err(e) => return Err(e),
        }
    }
    let mut res: layr_core::MergeResult = final_res.expect("land attempt produced result");
    let merge_union = std::mem::take(&mut res.union_merged);
    res.union_merged = rebase_union;
    layr_core::add_union_merges(&mut res.union_merged, merge_union);
    let close_target = if !extra.close || res.has_conflicts { None }
        else if source != merge_dest_line && source != "main" && repo.get_line(source)?.is_some() { Some(source.to_owned()) }
        else if merge_dest_line != line && line != "main" { Some(line) }
        else { None };
    let mut closed_line = None;
    let mut kept_open_reason = None;
    if let Some(target_to_close) = close_target {
        match close_line_checked_at_tip(ctx, &repo, &target_to_close, false, Some(&landed_src_oid)) {
            Ok(CloseOutcome::Closed) => closed_line = Some(target_to_close),
            Ok(CloseOutcome::TipMoved(cur_tip)) => {
                kept_open_reason = Some(format!(
                    "kept '{target_to_close}' open: tip ({}) differs from landed revision ({})",
                    cur_tip.as_deref().map(short_oid).unwrap_or_else(|| "<none>".to_string()),
                    short_oid(&landed_src_oid)
                ));
            }
            Err(err) => {
                kept_open_reason = Some(format!(
                    "kept '{target_to_close}' open: close failed after landing: {err:#}"
                ));
            }
        }
    }
    Ok(LandOutcome::Merged {
        result: res,
        closed_line,
        kept_open_reason,
    })
}

pub(crate) fn land_merged_json(
    result: &layr_core::MergeResult,
    closed_line: Option<String>,
    kept_open_reason: Option<String>,
) -> Result<serde_json::Value> {
    let mut v = serde_json::to_value(result)?;
    if let Some(closed) = closed_line { v["closed_line"] = closed.into(); }
    if let Some(note) = kept_open_reason { v["kept_open_reason"] = note.into(); }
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
        LandOutcome::Preview(report, failed) => {
            ctx.emit_json(&report)?;
            return Ok(i32::from(failed));
        }
        LandOutcome::Queued(ch) => {
            if ctx.json {
                ctx.emit_json(&ch)?;
            } else {
                let needs_review = ctx
                    .open_repo()
                    .ok()
                    .and_then(|r| layr_collab::check_non_check_gate(&r, &ch.target_ref, Some(&ch.id)).ok())
                    .is_some_and(|m| m.iter().any(|x| x == "review:approve"));
                if needs_review {
                    println!(
                        "Queued change {} ({}) -> {} (needs `layr review approve {}`)",
                        ch.id,
                        short_oid(&ch.head_oid),
                        ch.target_ref,
                        ch.id
                    );
                } else {
                    println!("Queued change {} ({}) -> {}", ch.id, short_oid(&ch.head_oid), ch.target_ref);
                }
            }
        }
        LandOutcome::Merged {
            result: res,
            closed_line,
            kept_open_reason,
        } => {
            if ctx.json {
                ctx.emit_json(&land_merged_json(&res, closed_line, kept_open_reason)?)?;
                return Ok(0);
            }
            print_union_merged(&res.union_merged);
            if res.has_conflicts {
                println!(
                    "Merged into {} with conflicts in: {}",
                    res.commit_oid,
                    res.conflicted_paths.join(", ")
                );
            } else if let Some(closed) = closed_line {
                println!("Merged cleanly -> {} (closed '{closed}')", res.commit_oid);
            } else if let Some(note) = kept_open_reason {
                println!("Merged cleanly -> {} ({note})", res.commit_oid);
            } else {
                println!("Merged cleanly -> {}", res.commit_oid);
            }
        }
    }
    Ok(0)
}

/// One line per file that `merge=union` merged, so no file changes without a report.
pub(crate) fn print_union_merged(list: &[layr_core::UnionMerge]) {
    for u in list {
        println!("union-merged: {} ({} region{})", u.path, u.regions, if u.regions == 1 { "" } else { "s" });
    }
}

/// `--stop-on-conflicts`, or `[rebase] stop_on_conflicts` in the line's effective `layr.toml`.
/// With `--json`, print a stop as JSON on stdout. The command still fails with exit code 1.
fn emit_conflict_stop(ctx: &CliCtx, err: anyhow::Error) -> anyhow::Error {
    if ctx.json && let Some(stop) = err.downcast_ref::<layr_core::ConflictStop>() {
        let _ = ctx.emit_json(stop);
    }
    err
}

/// A result that did not stop: `stopped: false` next to `has_conflicts` and `conflicted_paths`.
fn emit_unstopped_json<T: serde::Serialize>(ctx: &CliCtx, res: &T) -> Result<()> {
    let mut v = serde_json::to_value(res)?;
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

fn stop_rebase_on_conflicts(repo: &layr_core::Repo, line: &str, flag: Option<bool>) -> Result<bool> {
    if let Some(stop) = flag {
        return Ok(stop);
    }
    let path = repo.get_line(line)?.map(|l| PathBuf::from(l.path));
    Ok(repo.load_effective_config(path.as_deref())?.rebase.stop_on_conflicts.unwrap_or(false))
}

pub fn cmd_rebase(ctx: &CliCtx, onto: String, stop_on_conflicts: Option<bool>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let stop = stop_rebase_on_conflicts(&repo, &line, stop_on_conflicts)?;
    let res = repo.rebase_with(&line, &onto, stop).map_err(|e| emit_conflict_stop(ctx, e))?;
    if ctx.json {
        return emit_unstopped_json(ctx, &res);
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
    Ok(())
}

pub fn cmd_stash_push(ctx: &CliCtx, message: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let r = repo.stash_push(&line, message.as_deref())?;
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({ "stash": r }));
    }
    println!("Saved stash {r}");
    Ok(())
}

pub fn cmd_stash_pop(ctx: &CliCtx, stash_ref: Option<String>, stop_on_conflicts: Option<bool>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let stop = stop_rebase_on_conflicts(&repo, &line, stop_on_conflicts)?;
    let res = repo.stash_pop_with(&line, stash_ref.as_deref(), stop).map_err(|e| emit_conflict_stop(ctx, e))?;
    if ctx.json {
        return emit_unstopped_json(ctx, &res);
    }
    print_union_merged(&res.union_merged);
    print_conflicts_kept("written", &res.conflicted_paths, res.has_conflicts);
    if res.has_conflicts {
        println!(
            "Restored stash into working tree with conflicts ({} file(s)); stash kept",
            res.conflicted_paths.len()
        );
    } else {
        println!(
            "Restored stash into working tree (head unchanged at {})",
            short_oid(&res.commit_oid)
        );
    }
    Ok(())
}

pub fn cmd_stash_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let refs = repo.list_refs(Some("main"), Some("refs/stash/"))?;
    if ctx.json {
        ctx.emit_json(&refs)?;
        return Ok(());
    }
    for r in refs {
        println!("{} -> {}", r.name, short_oid(&r.target_oid));
    }
    Ok(())
}

fn run_single_commit_op(
    ctx: &CliCtx,
    rev: &str,
    verb: &str,
    stop_on_conflicts: Option<bool>,
    op: impl FnOnce(&Repo, &str, &str, bool) -> Result<layr_core::MergeResult>,
) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let stop = stop_rebase_on_conflicts(&repo, &line, stop_on_conflicts)?;
    let res = op(&repo, &line, rev, stop).map_err(|e| emit_conflict_stop(ctx, e))?;
    if ctx.json { return emit_unstopped_json(ctx, &res); }
    print_union_merged(&res.union_merged);
    print_conflicts_kept("committed", &res.conflicted_paths, res.has_conflicts);
    println!("{verb} {rev} -> {} (conflicts={})", short_oid(&res.commit_oid), res.has_conflicts);
    Ok(())
}

pub fn cmd_cherry_pick(ctx: &CliCtx, rev: String, stop_on_conflicts: Option<bool>) -> Result<()> {
    run_single_commit_op(ctx, &rev, "Cherry-picked", stop_on_conflicts, Repo::cherry_pick_with)
}

pub fn cmd_revert(ctx: &CliCtx, rev: String, stop_on_conflicts: Option<bool>) -> Result<()> {
    run_single_commit_op(ctx, &rev, "Reverted", stop_on_conflicts, Repo::revert_with)
}

// Only public paths may be included in signed notes sent to peers.
fn line_rejection(repo: &Repo, line: &str) -> Result<(Option<String>, Vec<String>)> {
    let changes = repo.workspace_changes(line); // Repairs pending workspace updates before reading HEAD.
    let head = main_head(repo, line)?;
    let Ok(mut changes) = changes else { return Ok((head, Vec::new())) };
    let mut paths = head.as_deref().map(|h| repo.unlanded_paths_against_ref("refs/heads/main", h)).unwrap_or_default();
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
    layr_collab::add_note(repo, kind, id, "rejected", reason, &paths)?;
    Ok(())
}

/// Close and MCP checkpoint rollback annotate only discarded files. Empty paths
/// would attach a note to every file on a shared base commit.
pub(crate) fn discard<T>(
    repo: &Repo, line: &str, reason: Option<&str>, action: impl FnOnce() -> Result<T>,
) -> Result<(T, Option<anyhow::Error>)> {
    let Some(reason) = reason.filter(|s| !s.trim().is_empty()) else { return Ok((action()?, None)); };
    let (head, paths) = line_rejection(repo, line)?;
    let result = action()?;
    // A note failure must never prompt a retry of the successful action.
    let warning = if paths.is_empty() { None } else { record_rejection(repo, head.as_deref(), reason, paths).err() };
    Ok((result, warning))
}

pub(crate) fn undo_with_fuse_sync(
    ctx: &CliCtx, repo: &Repo, expected_op_id: Option<&str>, reason: Option<&str>,
) -> Result<(layr_core::OpLogEntry, Option<anyhow::Error>)> {
    // Use the same before/after pair for live mounts and project-wide undo attribution.
    let reason = reason.filter(|s| !s.trim().is_empty());
    let before: BTreeMap<_, _> = repo.list_lines().unwrap_or_default().into_iter()
        .filter(|l| reason.is_some() || l.mount_kind == "fuse")
        .map(|l| (l.name, (l.mount_kind, l.layer_heads))).collect();
    let op = repo.undo_expected(expected_op_id)?;
    let mut moved = BTreeMap::new();
    let empty = BTreeMap::new();
    for l in repo.list_lines().unwrap_or_default() {
        let prior = before.get(&l.name);
        if reason.is_some() && let Some((_, heads)) = prior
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
            clear.sort(); clear.dedup();
            let _ = host_try_switch_base(&ctx.home, &repo.project, &l.name, now_unix(), l.layer_heads, false, clear);
        }
    }
    let warning = reason.and_then(|reason| {
        let head = moved.values().next().map(|(_, oid)| oid.clone())
            .or_else(|| main_head(repo, &ctx.active_line()).ok().flatten());
        let mut paths = Vec::new();
        for (old, new) in moved.values() {
            if let Ok(Some(diff)) = repo.changed_paths_between(new, old) { paths.extend(diff); }
        }
        record_rejection(repo, head.as_deref(), reason, paths).err()
    });
    Ok((op, warning))
}

pub fn cmd_undo(ctx: &CliCtx, expected_op_id: Option<String>, reason: Option<&str>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let (op, warning) = undo_with_fuse_sync(ctx, &repo, expected_op_id.as_deref(), reason)?;
    if let Some(e) = warning { eprintln!("warning: undo succeeded, but failed to record --reason note: {e}"); }
    if ctx.json {
        return ctx.emit_json(&op);
    }
    println!("Undid op {} [{}]: {}", op.op_id, op.kind, op.summary);
    Ok(())
}

pub fn cmd_op_log(ctx: &CliCtx, limit: usize) -> Result<()> {
    let repo = ctx.open_repo()?;
    let ops = repo.op_log(limit)?;
    if ctx.json {
        ctx.emit_json(&ops)?;
        return Ok(());
    }
    for op in ops {
        println!("{}  [{}] {}", op.op_id, op.kind, op.summary);
    }
    Ok(())
}

/// RAII guard tracking directories atomically created by this operation (`fs::create_dir`),
/// guaranteeing pre-existing directories are never removed on rollback or concurrent races.
pub(crate) struct OwnedDirsGuard(Vec<PathBuf>);
impl OwnedDirsGuard {
    pub(crate) fn new() -> Self { Self(Vec::new()) }
    pub(crate) fn create_fresh(&mut self, p: &Path) -> Result<()> {
        if let Some(par) = p.parent() { fs::create_dir_all(par)?; }
        fs::create_dir(p).map_err(|e| if e.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow!("refusing to overwrite occupied destination '{}'", p.display())
        } else { e.into() })?;
        self.0.push(p.to_path_buf());
        Ok(())
    }
    pub(crate) fn disarm(mut self) { self.0.clear(); }
}
impl Drop for OwnedDirsGuard {
    fn drop(&mut self) { for p in self.0.iter().rev() { let _ = fs::remove_dir_all(p); } }
}

fn ensure_project_subdir_safe(repo: &Repo, sub: &str) -> Result<PathBuf> {
    let dir = repo.project_dir.join(sub);
    if dir.symlink_metadata().is_err() { fs::create_dir_all(&dir)?; }
    repo.validated_project_subdir(sub).ok_or_else(|| anyhow!("refusing to use unsafe or symlinked project subdir '{sub}'"))
}

#[derive(serde::Serialize)]
pub(crate) struct CreatedLine {
    #[serde(flatten)]
    pub line: layr_core::LineRecord,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub caches: crate::cmd_collab::CacheOutcomes,
}

impl CreatedLine {
    pub(crate) fn emit(mut self, ctx: &CliCtx, repo: &Repo, verb: &str) -> Result<()> {
        if ctx.json {
            if let Some(head) = self.line.layer_heads.get("main") {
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
        crate::cmd_collab::print_caches(&self.caches);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn create_line_with_policy(
    repo: &Repo, mounts: &[String],
    name: String,
    from: Option<String>,
    attach_path: Option<PathBuf>,
    no_private: bool,
    read_only: bool,
    allow_write: Vec<String>,
    deny_write: Vec<String>,
) -> Result<CreatedLine> {
    layr_core::Repo::validate_line_name(&name)?;
    let has_write_policy = read_only || !allow_write.is_empty() || !deny_write.is_empty();
    let write_policy = layr_vfs_core::WritePolicy {
        read_only,
        allow_write,
        deny_write,
    };

    // Retained work is restored into a local native copy on every platform.
    let replay = from.as_deref().is_some_and(|r| r.starts_with("run:"));
    if replay && has_write_policy { bail!("run inputs cannot be combined with write-policy flags"); }
    if !replay && attach_path.is_none() {
        #[cfg(target_os = "macos")]
        crate::host_vfs::ensure_fskit_manifest(repo)?;
        let volume = crate::host_vfs::fskit_volume(repo)?;
        if volume.is_some() || host_health(&repo.home).is_some_and(|h| h.vfs_backend.starts_with("linux-fuse3")) {
            let heads = repo.initial_line_heads(&name, from.as_deref(), !no_private)?;
            return create_live_line(repo, name, heads, None, mounts, write_policy, volume);
        }
    }
    if has_write_policy {
        bail!("write policy requires a live LayrFS host (Linux FUSE3 or a mounted macOS FSKit project)");
    }
    let (line, mut caches) = repo.create_native_line(&name, from.as_deref(), attach_path.as_deref(), !no_private, None,
        |line| {
            let cache_existed = repo.project_dir.join("caches").join(&line.name).symlink_metadata().is_ok();
            let outcomes = crate::cmd_collab::warm_line(repo, line, mounts, None, false)?;
            if !cache_existed { repo.mark_line_cache_owner(line); }
            Ok(outcomes)
        })?;
    crate::cmd_collab::report_missing(&mut caches, mounts);
    Ok(CreatedLine { line, caches })
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_line_new(
    ctx: &CliCtx, name: String, from: Option<String>, attach_path: Option<PathBuf>,
    no_private: bool, read_only: bool, allow_write: Vec<String>, deny_write: Vec<String>, mounts: &[String],
) -> Result<()> {
    let repo = ctx.open_repo()?;
    create_line_with_policy(&repo, mounts, name, from, attach_path, no_private, read_only, allow_write, deny_write)?
        .emit(ctx, &repo, "Created")
}

pub fn cmd_line_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    if ctx.json { return ctx.emit_json(&repo.line_summaries()?); }
    for l in repo.list_lines()? {
        let head = l.layer_heads.get(layr_core::MAIN_LAYER).map(|h| short_oid(h)).unwrap_or_else(|| "empty".into());
        println!("{:<18} {:<10} last_dirty={:<3} {}", l.name, head, l.dirty_paths.len(), l.path);
    }
    Ok(())
}

fn check_offline_state(repo: &Repo, line: &layr_core::LineRecord) -> Result<()> {
    let dir = repo.project_dir.join("vfs-state").join(line.storage_key());
    let journal = dir.join("journal.bin");
    let epochs = dir.join("epochs");
    if journal.try_exists()? && layr_vfs_core::MetadataJournal::read_complete_ops(&journal)?
        .iter().any(|op| !matches!(op, layr_vfs_core::JournalOp::ManagedLink { .. })) {
        bail!("line '{}' has offline LayrFS state, mount it and preserve the edits first", line.name);
    }
    if epochs.try_exists()? {
        for entry in fs::read_dir(epochs)? {
            let files = entry?.path().join("files");
            if files.try_exists()? && fs::read_dir(files)?.next().is_some() {
                bail!("line '{}' has offline LayrFS files, mount it and preserve the edits first", line.name);
            }
        }
    }
    Ok(())
}

// Older macOS clients exposed a native checkout and an independent writable
// FSKit upper under the same name. A native scan cannot see the latter.
fn has_legacy_view(repo: &Repo, line: &layr_core::LineRecord) -> Result<bool> {
    if repo.project_dir.join("vfs-state").join(line.storage_key()).try_exists()? { return Ok(true); }
    let path = repo.project_dir.join("layrfs2-project.json");
    if !path.try_exists()? { return Ok(false); }
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
    let lines = manifest["lines"].as_array().context("invalid FSKit manifest")?;
    Ok(lines.iter().any(|entry| entry["name"] == line.name))
}

fn check_native_view(repo: &Repo, line: &layr_core::LineRecord) -> Result<Option<String>> {
    if !has_legacy_view(repo, line)? { return Ok(None); }
    let Some(fm) = crate::host_vfs::fskit_monitor(repo, &line.name)? else {
        check_offline_state(repo, line)?;
        return Ok(None);
    };
    if !fm.dirty_paths.unwrap_or(fm.paths).is_empty() {
        bail!("line '{}' has unsaved FSKit edits, copy them out of the volume first", line.name);
    }
    Ok(Some(fm.token))
}

enum CloseOutcome {
    Closed,
    TipMoved(Option<String>),
}

pub(crate) fn close_line_checked(ctx: &CliCtx, repo: &Repo, name: &str, force: bool) -> Result<()> {
    let _ = close_line_checked_at_tip(ctx, repo, name, force, None)?;
    Ok(())
}

/// Close line `name` cleanly. When `expected_tip` is `Some`, verifies `main` head matches
/// under the workspace lock; returns `TipMoved` without closing if it moved.
fn close_line_checked_at_tip(
    ctx: &CliCtx, repo: &Repo, name: &str, force: bool, expected_tip: Option<&str>,
) -> Result<CloseOutcome> {
    if name == layr_core::MAIN_LAYER { bail!("cannot delete primary line 'main'"); }
    let tip_moved = |lr: &layr_core::LineRecord| -> Option<CloseOutcome> {
        let exp = expected_tip?;
        let cur = lr.layer_heads.get("main").cloned();
        (cur.as_deref() != Some(exp)).then_some(CloseOutcome::TipMoved(cur))
    };
    let mut ws_lock = repo.lock_line_workspace(name)?;
    let mut lr = repo.get_line(name)?.ok_or_else(|| anyhow!("line '{name}' not found"))?;
    if let Some(moved) = tip_moved(&lr) { return Ok(moved); }
    let native = lr.mount_kind != "fuse";
    if native && !has_legacy_view(repo, &lr)? {
        // Probe reaper availability BEFORE the cleanliness check so no blocking HTTP wait widens
        // the window between checking cleanliness and deleting the line.
        let defer = host_health(&ctx.home).is_some_and(|h| h.trash_reaper);
        if !force { repo.check_line_clean_for_delete_unlocked(name)?; }
        repo.line_delete_with(name, true, defer)?;
        drop(ws_lock);
        if defer { crate::host_vfs::host_notify_reap(&ctx.home); }
        return Ok(CloseOutcome::Closed);
    }
    let refresh_token = |lr: &layr_core::LineRecord| -> Result<Option<String>> {
        if native {
            if force { Ok(None) } else { check_native_view(repo, lr) }
        } else if lr.is_attached {
            let token = crate::host_vfs::fskit_monitor(repo, name)?.map(|fm| fm.token);
            if token.is_none() && !force { bail!("mount the FSKit project before closing '{name}'"); }
            Ok(token)
        } else {
            Ok(host_try_fsmonitor(&ctx.home, &repo.project, name, "0").map(|fm| fm.token))
        }
    };
    let mut token = refresh_token(&lr)?;
    if !native && !lr.is_attached && !force && token.is_none() {
        if lr.storage_id.is_none() {
            bail!("line '{name}' is a legacy LayrFS line (no storage id) and cannot be remounted to verify cleanliness; pass --force to close it");
        }
        let orig_id = (lr.storage_id.clone(), lr.mount_kind.clone(), lr.is_attached);
        drop(ws_lock);
        let recovered = crate::host_vfs::host_try_recover_line(&ctx.home, &repo.project, name)?;
        ws_lock = repo.lock_line_workspace(name)?;
        lr = repo.get_line(name)?.ok_or_else(|| anyhow!("line '{name}' not found"))?;
        if (lr.storage_id.clone(), lr.mount_kind.clone(), lr.is_attached) != orig_id {
            bail!("line '{name}' was replaced concurrently while recovering; retry");
        }
        if let Some(moved) = tip_moved(&lr) { return Ok(moved); }
        if recovered { token = refresh_token(&lr)?; }
    }
    // Probe reaper availability BEFORE the final cleanliness check (no HTTP wait after detach).
    let defer = host_health(&ctx.home).is_some_and(|h| h.trash_reaper);
    let mut attempt = 0;
    let detached = loop {
        attempt += 1;
        if !force {
            if !native && token.is_none() {
                bail!("line '{name}' is an offline LayrFS line; start or restart `layr host` to verify cleanliness or pass --force");
            }
            // On a mounted line the scan sees ignored files and reverted edits.
            repo.check_line_clean_for_delete_unlocked(name)?;
        }
        let expected = if force { None } else { token.as_deref() };
        match crate::host_vfs::host_unmount_checked(&ctx.home, &repo.project, name, expected)? {
            Detach::Stale if attempt < 3 => token = refresh_token(&lr)?,
            Detach::Stale => bail!("line '{name}' kept changing concurrently while closing; retry"),
            d => break d,
        }
    };
    if detached == Detach::Absent && token.is_some() {
        bail!("failed to unmount live LayrFS line '{name}', refusing to delete active mount");
    }
    #[cfg(target_os = "linux")]
    if detached == Detach::Absent && !native && !lr.is_attached && force {
        if let Some(lines_dir) = repo.validated_project_subdir("lines") {
            let key = format!("{}/{name}", repo.project);
            crate::host_vfs::recovery::detach_dead_mount(&lines_dir.join(name), &key)?;
        }
    }
    if !force && detached != Detach::Checked {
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
    crate::host_vfs::delete_with_fskit_manifest(repo, name, defer)?;
    drop(ws_lock);
    if defer { crate::host_vfs::host_notify_reap(&ctx.home); }
    Ok(CloseOutcome::Closed)
}

fn validate_expect_tip(exp: &str) -> Result<&str> {
    if exp.len() != 40 || !exp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        bail!("invalid --expect-tip '{exp}': expected a full 40-character lowercase hex commit OID");
    }
    Ok(exp)
}

pub fn cmd_line_delete(
    ctx: &CliCtx, name: String, force: bool, reason: Option<&str>, expect_tip: Option<&str>,
) -> Result<()> {
    let expected = expect_tip.map(validate_expect_tip).transpose()?;
    let repo = ctx.open_repo()?;
    let (_, warning) = discard(&repo, &name, reason, || {
        match close_line_checked_at_tip(ctx, &repo, &name, force, expected)? {
            CloseOutcome::Closed => Ok(()),
            CloseOutcome::TipMoved(cur) => bail!(
                "kept '{name}' open: tip ({}) differs from --expect-tip ({})",
                cur.as_deref().map(short_oid).unwrap_or_else(|| "<none>".to_string()),
                expected.map(short_oid).unwrap_or_default()
            ),
        }
    })?;
    if let Some(e) = warning { eprintln!("warning: line closed, but failed to record --reason note: {e}"); }
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "closed": name, "force": force })); }
    println!("Deleted line '{name}'");
    Ok(())
}

fn create_live_line(repo: &Repo, name: String, layer_heads: BTreeMap<String, String>,
    source: Option<&layr_core::LineRecord>, mounts: &[String], write_policy: layr_vfs_core::WritePolicy,
    volume: Option<PathBuf>,
) -> Result<CreatedLine> {
    let _locks = repo.lock_line_creation(&name, source)?;
    let sid = Repo::new_line_storage_id();
    let mut owned = OwnedDirsGuard::new();
    let mount = match &volume {
        Some(root) => root.join("lines").join(&name),
        None => {
            let dir = repo.create_line_dir(&name)?;
            owned.0.push(dir.clone());
            dir
        }
    };
    let state = ensure_project_subdir_safe(repo, "vfs-state")?.join(&sid);
    let git = ensure_project_subdir_safe(repo, "git")?.join(format!("{sid}.git"));
    owned.create_fresh(&state)?;
    owned.create_fresh(&git)?;
    let line = layr_core::LineRecord {
        name, path: mount.to_string_lossy().into_owned(), mount_kind: "fuse".into(),
        layer_heads, active_epoch: 0, attached_ref: None, change_id: layr_core::new_change_id(),
        dirty_paths: Vec::new(), unlanded_paths: Vec::new(), storage_id: Some(sid), is_attached: volume.is_some(), created_at: now_unix(),
    };
    let head = line.layer_heads.get("main").map(String::as_str);
    repo.sync_workspace_git(&git, &git, &line.name, head)?;
    let cache_existed = repo.project_dir.join("caches").join(&line.name).symlink_metadata().is_ok();
    let mut warm = layr_cache::store::prepare_fuse_caches(repo, &line.name, &mount, head, now_unix(), mounts, source)?;
    let mut managed_links = std::mem::take(&mut warm.managed_links);
    managed_links.insert(".git".into(), git.to_string_lossy().into_owned());
    let state_dir = state.to_string_lossy().into_owned();
    let mut req = MountLineRequest {
        project: repo.project.clone(), line_name: line.name.clone(), mount_point: line.path.clone(),
        state_dir, baseline_mtime: warm.baseline_mtime, managed_links, layer_heads: line.layer_heads.clone(),
        use_uring: volume.is_none(), write_policy,
    };
    let mounted = if volume.is_some() {
        if let Err(e) = crate::host_vfs::mount_fskit(&repo.home, &mut req, source.map(|s| s.name.as_str())) {
            // A lost response may leave this state mounted. Do not remove
            // another line of the same name or unlink a live backing store.
            owned.disarm();
            return Err(e);
        }
        true
    } else if let Some(src) = source {
        host_try_fork(&repo.home, &ForkLineRequest {
            project: repo.project.clone(), src_line: src.name.clone(), dst_line: line.name.clone(),
            dst_mount_point: line.path.clone(), dst_state_dir: req.state_dir.clone(),
            dst_managed_links: std::mem::take(&mut req.managed_links),
        })?
    } else {
        host_try_mount_line(&repo.home, &req)?
    };
    if !mounted { bail!("host declined live LayrFS line '{}'", line.name); }
    let result = (|| {
        if volume.is_some() && repo.vfs_offline(&line) {
            bail!("FSKit did not expose '{}' at {}", line.name, line.path);
        }
        warm.finish_line(repo, &line)?;
        if !cache_existed { repo.mark_line_cache_owner(&line); }
        let register = || repo.register_fuse_line(&line);
        if volume.is_some() {
            crate::host_vfs::write_macos_fskit_manifest(&repo.home, &req, register)
        } else {
            register()
        }
    })();
    if let Err(e) = result {
        if !host_try_unmount_line(&repo.home, &repo.project, &line.name).unwrap_or(false) { owned.disarm(); }
        return Err(e);
    }
    owned.disarm();
    let mut caches = warm.reports.iter().map(|r| (r.cache_name.clone(), crate::cmd_collab::cache_outcome(r))).collect();
    crate::cmd_collab::report_missing(&mut caches, mounts);
    Ok(CreatedLine { line, caches })
}

pub fn cmd_line_fork(ctx: &CliCtx, dst: String, from_line: Option<String>, mounts: &[String]) -> Result<()> {
    let repo = ctx.open_repo()?;
    let name = from_line.unwrap_or_else(|| ctx.active_line());
    fork_line(&repo, dst, name, mounts)?.emit(ctx, &repo, "Forked")
}

pub(crate) fn fork_line(repo: &Repo, dst: String, name: String, mounts: &[String]) -> Result<CreatedLine> {
    Repo::validate_line_name(&dst)?;
    let src = repo.get_line(&name)?.ok_or_else(|| anyhow!("source line '{name}' not found"))?;
    if src.mount_kind == "fuse" {
        if host_try_fsmonitor(&repo.home, &repo.project, &name, "0").is_none() {
            bail!("cannot fork offline FUSE line '{name}'; start layr host first");
        }
        let volume = if src.is_attached {
            if repo.vfs_offline(&src) { bail!("remount the FSKit project at its original path before forking"); }
            Some(crate::host_vfs::fskit_volume(repo)?.context("mount the FSKit project before forking")?)
        } else { None };
        create_live_line(repo, dst, src.layer_heads.clone(), Some(&src), mounts, Default::default(), volume)
    } else {
        let token = check_native_view(repo, &src)?;
        let (line, mut caches) = repo.create_native_line(&dst, None, None, true, Some(&src), |line| {
            let cache_existed = repo.project_dir.join("caches").join(&line.name).symlink_metadata().is_ok();
            let caches = crate::cmd_collab::warm_line(repo, line, mounts, Some(&src), false)?;
            if !cache_existed { repo.mark_line_cache_owner(line); }
            if token != check_native_view(repo, &src)? { bail!("input_changed: FSKit source changed while forking"); }
            Ok(caches)
        })?;
        crate::cmd_collab::report_missing(&mut caches, mounts);
        Ok(CreatedLine { line, caches })
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct CliCheckpointMeta {
    epoch: u32,
    created_at: i64,
    label: Option<String>,
    deleted_paths: Vec<String>,
    #[serde(default)]
    base_heads: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default)]
    live_vfs: bool,
}

fn load_cli_checkpoints(dir: &Path) -> Vec<CliCheckpointMeta> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Ok(rd) = fs::read_dir(dir) {
        let entries: Vec<_> = rd.flatten().collect();
        // Live VFS checkpoints live in their own namespace (`v_<N>.meta.json`) so they never
        // collide with native checkpoints (`e_<N>.meta.json` + `e_<N>/tree`).
        for e in &entries {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue; };
            if name.starts_with("v_") && name.ends_with(".meta.json")
                && let Ok(raw) = fs::read_to_string(&p)
                && let Ok(mut m) = serde_json::from_str::<CliCheckpointMeta>(&raw)
            {
                m.live_vfs = true;
                if seen.insert((true, m.epoch)) { out.push(m); }
            }
        }
        // Native sibling metadata (`e_<N>.meta.json`); infer `live_vfs = true` for preceding-build
        // live metadata files that omitted `live_vfs` and have no `e_<N>/tree` payload directory.
        for e in &entries {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue; };
            if name.starts_with("e_") && name.ends_with(".meta.json")
                && let Ok(raw) = fs::read_to_string(&p)
                && let Ok(mut m) = serde_json::from_str::<CliCheckpointMeta>(&raw)
            {
                if !m.live_vfs && !dir.join(format!("e_{}", m.epoch)).join("tree").is_dir() {
                    m.live_vfs = true;
                }
                if seen.insert((m.live_vfs, m.epoch)) { out.push(m); }
            }
        }
        // Fallback for legacy v2.6.4 checkpoints stored as `e_<N>/.checkpoint.json`.
        for e in &entries {
            let p = e.path();
            if p.is_dir()
                && let Ok(raw) = fs::read_to_string(p.join(".checkpoint.json"))
                && let Ok(mut m) = serde_json::from_str::<CliCheckpointMeta>(&raw)
            {
                m.live_vfs = false;
                if seen.insert((false, m.epoch)) { out.push(m); }
            }
        }
    }
    out.sort_by_key(|m| (m.created_at, m.epoch, m.live_vfs));
    out
}

fn set_line_active_epoch(repo: &Repo, line_name: &str, epoch: u64) -> Result<()> {
    repo.db.write(|tx| {
        tx.execute("UPDATE lines SET active_epoch = ?1 WHERE name = ?2", rusqlite::params![epoch as i64, line_name])?;
        Ok(())
    })
}

pub(crate) fn execute_checkpoint_save(ctx: &CliCtx, message: Option<String>) -> Result<serde_json::Value> {
    let repo = ctx.open_repo()?;
    let line_name = ctx.active_line();
    let line_pre = repo.get_line(&line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
    let ckpt_root = repo.project_dir.join("checkpoints").join(line_pre.storage_key());
    let label = message.clone().unwrap_or_default();
    if line_pre.mount_kind == "fuse" {
        let _ws_lock = repo.lock_line_workspace(&line_name)?;
        fs::create_dir_all(&ckpt_root)?;
        let probe = ckpt_root.join(format!(".probe.{}.{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        fs::write(&probe, b"")?;
        let _ = fs::remove_file(&probe);
        let Some(epoch) = host_try_checkpoint(&ctx.home, &repo.project, &line_name, &label) else {
            bail!("live LayrFS checkpoint failed for line '{line_name}'; ensure `layr host` is running and state directory is writable");
        };
        let meta = CliCheckpointMeta { epoch: epoch as u32, created_at: now_unix(), label: message, deleted_paths: Vec::new(), base_heads: None, live_vfs: true };
        fs::write(ckpt_root.join(format!("v_{epoch}.meta.json")), serde_json::to_vec_pretty(&meta)?)?;
        set_line_active_epoch(&repo, &line_name, epoch)?;
        return Ok(serde_json::json!({ "epoch": epoch, "live_vfs": true, "line": line_name }));
    }
    let _ws_lock = repo.lock_line_workspace(&line_name)?;
    repo.repair_pending_workspace_unlocked(&line_name)?;
    let line = repo.get_line(&line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
    if line.mount_kind == "lazy" {
        bail!("line '{line_name}' is a lazy (unmaterialized) clone; run `layr pull` to hydrate before creating checkpoints");
    }
    check_native_view(&repo, &line)?;
    fs::create_dir_all(&ckpt_root)?;
    let mut next_epoch = load_cli_checkpoints(&ckpt_root).iter().filter(|m| !m.live_vfs).map(|m| m.epoch).max().map(|e| e + 1).unwrap_or(1);
    while ckpt_root.join(format!("e_{next_epoch}.meta.json")).exists() || ckpt_root.join(format!("e_{next_epoch}")).exists() {
        next_epoch += 1;
    }
    let epoch_dir = ckpt_root.join(format!("e_{next_epoch}"));
    let tree_dir = epoch_dir.join("tree");
    if tree_dir.symlink_metadata().is_ok() { remove_stale_dir(&tree_dir)?; }
    fs::create_dir_all(&tree_dir)?;

    let root = PathBuf::from(&line.path);
    let mut deleted_paths = Vec::new();
    for entry in repo.workspace_changes_unlocked(&line)?.values().flatten() {
        if entry.kind == FileChangeKind::Deleted {
            if root.join(&entry.path).symlink_metadata().is_err() {
                deleted_paths.push(entry.path.clone());
            }
            continue;
        }
        let (src, dst) = (root.join(&entry.path), tree_dir.join(&entry.path));
        if let Ok(meta) = fs::symlink_metadata(&src) {
            if let Some(p) = dst.parent() { fs::create_dir_all(p)?; }
            if meta.file_type().is_symlink() {
                #[cfg(unix)]
                { let _ = fs::remove_file(&dst); std::os::unix::fs::symlink(fs::read_link(&src)?, &dst)?; }
            } else if meta.is_file() {
                layr_objects::reflink_file(&src, &dst)?;
            }
        }
    }
    let meta = CliCheckpointMeta { epoch: next_epoch, created_at: now_unix(), label: message, deleted_paths, base_heads: Some(line.layer_heads), live_vfs: false };
    fs::write(ckpt_root.join(format!("e_{next_epoch}.meta.json")), serde_json::to_vec_pretty(&meta)?)?;
    set_line_active_epoch(&repo, &line_name, u64::from(next_epoch))?;
    Ok(serde_json::to_value(&meta)?)
}

pub fn cmd_checkpoint_save(ctx: &CliCtx, message: Option<String>) -> Result<()> {
    let val = execute_checkpoint_save(ctx, message)?;
    if ctx.json { return ctx.emit_json(&val); }
    if val.get("live_vfs").and_then(|v| v.as_bool()) == Some(true) {
        println!("Saved 1-ms VFS checkpoint epoch {} for live line '{}'", val["epoch"], val["line"].as_str().unwrap_or(""));
    } else {
        let lbl = val.get("label").and_then(|v| v.as_str()).map(|l| format!(" ({l})")).unwrap_or_default();
        println!("Saved checkpoint epoch {} for line '{}'{}", val["epoch"], ctx.active_line(), lbl);
    }
    Ok(())
}

pub(crate) fn execute_checkpoint_rollback(ctx: &CliCtx, repo: &Repo, epoch: Option<u32>) -> Result<serde_json::Value> {
    let line_name = ctx.active_line();
    let line_pre = repo.get_line(&line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
    let ckpt_root = repo.project_dir.join("checkpoints").join(line_pre.storage_key());
    let _ws_lock = repo.lock_line_workspace(&line_name)?;
    if line_pre.mount_kind == "fuse" {
        let Some(target) = host_try_rollback(&ctx.home, &repo.project, &line_name, epoch.map(u64::from)) else {
            bail!("live LayrFS host failed to roll back line '{line_name}'; ensure `layr host` is running and epoch exists");
        };
        if let Ok(rd) = fs::read_dir(&ckpt_root) {
            for e in rd.flatten() {
                if let Some(n) = e.file_name().to_str() {
                    let live_ep = n.strip_prefix("v_").and_then(|s| s.strip_suffix(".meta.json")).and_then(|s| s.parse::<u64>().ok())
                        .or_else(|| {
                            let ep = n.strip_prefix("e_").and_then(|s| s.strip_suffix(".meta.json")).and_then(|s| s.parse::<u64>().ok())?;
                            (!ckpt_root.join(format!("e_{ep}")).join("tree").is_dir() && !ckpt_root.join(format!("e_{ep}")).join(".checkpoint.json").is_file()).then_some(ep)
                        });
                    if live_ep.is_some_and(|ep| ep > target) { let _ = fs::remove_file(e.path()); }
                }
            }
        }
        set_line_active_epoch(repo, &line_name, target)?;
        return Ok(serde_json::json!({ "line": line_name, "epoch": target, "vfs": "fuse" }));
    }
    repo.repair_pending_workspace_unlocked(&line_name)?;
    let line = repo.get_line(&line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
    check_native_view(repo, &line)?;
    let list: Vec<CliCheckpointMeta> = load_cli_checkpoints(&ckpt_root).into_iter().filter(|m| !m.live_vfs).collect();
    let target = match epoch {
        Some(e) => e,
        None => list.last().map(|m| m.epoch).ok_or_else(|| anyhow!("no checkpoints saved for line '{line_name}'"))?,
    };
    let meta = list.iter().find(|m| m.epoch == target).ok_or_else(|| anyhow!("checkpoint epoch {target} not found"))?;
    let ep_dir = ckpt_root.join(format!("e_{target}"));
    let is_new_fmt = !ep_dir.join(".checkpoint.json").is_file()
        && ckpt_root.join(format!("e_{target}.meta.json")).is_file()
        && ep_dir.join("tree").is_dir();
    let src_dir = if is_new_fmt { ep_dir.join("tree") } else { ep_dir };
    if !src_dir.is_dir() {
        bail!("checkpoint epoch {target} data directory is missing: {}", src_dir.display());
    }
    let target_heads = meta.base_heads.as_ref().unwrap_or(&line.layer_heads);
    // Pre-flight target and current head trees BEFORE deleting any local files so a missing
    // object never leaves the workspace partially wiped.
    let base_f = repo.collect_heads_files(target_heads)?;
    let cur_f = if target_heads != &line.layer_heads { Some(repo.collect_heads_files(&line.layer_heads)?) } else { None };
    let root = PathBuf::from(&line.path);
    let mut removable: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let added_paths: Vec<PathBuf> = repo.workspace_changes_unlocked(&line)?.into_values().flatten()
        .filter(|e| e.kind == FileChangeKind::Added)
        .map(|e| root.join(e.path))
        .collect();
    removable.extend(added_paths.iter().cloned());
    removable.extend(meta.deleted_paths.iter().map(|rel| root.join(rel)));
    if let Some(ref cf) = cur_f {
        for rel in cf.keys() { if !base_f.contains_key(rel) { removable.insert(root.join(rel)); } }
    }
    for rel in base_f.keys() {
        ensure_no_dir_collision(&root.join(rel), &removable)?;
    }
    check_overlay_collisions(&src_dir, &root, is_new_fmt, &removable)?;
    for p in &added_paths {
        if p.symlink_metadata().is_ok() { let _ = fs::remove_file(p); prune_empty_ancestors(&root, p); }
    }
    let mut base_line = line.clone();
    if let Some(cur_f) = cur_f {
        for rel in cur_f.keys() {
            if !base_f.contains_key(rel) {
                let p = root.join(rel);
                if p.symlink_metadata().is_ok() { let _ = fs::remove_file(&p); prune_empty_ancestors(&root, &p); }
            }
        }
        base_line.layer_heads = target_heads.clone();
    }
    repo.materialize_line_layers(&base_line)?;
    for rel in &meta.deleted_paths {
        let p = root.join(rel);
        let _ = fs::remove_file(&p);
        prune_empty_ancestors(&root, &p);
    }
    copy_overlay_dir(&src_dir, &root, is_new_fmt)?;
    set_line_active_epoch(repo, &line_name, u64::from(target))?;
    Ok(serde_json::json!({ "line": line_name, "epoch": target }))
}

pub fn cmd_checkpoint_rollback(ctx: &CliCtx, epoch: Option<u32>, reason: Option<&str>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let reason = reason.filter(|s| !s.trim().is_empty());
    // CLI rollback includes both discarded and restored public paths.
    let mut paths = reason.and_then(|_| line_rejection(&repo, &line).ok()).unwrap_or_default().1;
    let val = execute_checkpoint_rollback(ctx, &repo, epoch)?;
    if let Some(reason) = reason {
        let note = line_rejection(&repo, &line).and_then(|(head, restored)| {
            paths.extend(restored);
            record_rejection(&repo, head.as_deref(), reason, paths)
        });
        if let Err(e) = note { eprintln!("warning: undo succeeded, but failed to record --reason note: {e}"); }
    }
    if ctx.json { return ctx.emit_json(&val); }
    let (line_name, target) = (val["line"].as_str().unwrap_or(""), &val["epoch"]);
    let kind = if val.get("vfs").is_some() { "live VFS line" } else { "line" };
    println!("Rolled back {kind} '{line_name}' to checkpoint epoch {target}");
    Ok(())
}

fn remove_stale_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            if let Ok(m) = fs::symlink_metadata(&d) && !m.file_type().is_symlink() && m.is_dir() {
                let _ = fs::set_permissions(&d, fs::Permissions::from_mode(m.permissions().mode() | 0o700));
                if let Ok(rd) = fs::read_dir(&d) { stack.extend(rd.flatten().map(|e| e.path())); }
            }
        }
    }
    anyhow::Context::with_context(fs::remove_dir_all(dir), || format!("clean stale checkpoint dir {}", dir.display()))
}

pub fn cmd_checkpoint_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line_name = ctx.active_line();
    let list = load_cli_checkpoints(&repo.line_checkpoints_dir(&line_name));
    if ctx.json { return ctx.emit_json(&list); }
    if list.is_empty() { println!("(no checkpoints for line '{line_name}')"); return Ok(()); }
    for m in list { println!("epoch {:>3}  ts={}  {}", m.epoch, m.created_at, m.label.as_deref().unwrap_or("")); }
    Ok(())
}

fn prune_empty_ancestors(root: &Path, path: &Path) {
    let mut cur = path.parent();
    while let Some(d) = cur {
        if d == root || !d.starts_with(root) || fs::remove_dir(d).is_err() { break; }
        cur = d.parent();
    }
}

fn dir_all_files_removable(dir: &Path, removable: &std::collections::HashSet<PathBuf>) -> Result<bool> {
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        let m = fs::symlink_metadata(&p)?;
        if m.is_dir() && !m.file_type().is_symlink() {
            if !dir_all_files_removable(&p, removable)? { return Ok(false); }
        } else if !removable.contains(&p) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn ensure_no_dir_collision(dp: &Path, removable: &std::collections::HashSet<PathBuf>) -> Result<()> {
    if fs::symlink_metadata(dp).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) && !dir_all_files_removable(dp, removable)? {
        bail!("refusing checkpoint rollback: '{}' is a non-empty directory containing untracked or ignored files", dp.display());
    }
    Ok(())
}

fn check_overlay_collisions(src: &Path, dst: &Path, is_isolated_tree: bool, removable: &std::collections::HashSet<PathBuf>) -> Result<()> {
    if !src.is_dir() { return Ok(()); }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let fname = entry.file_name();
        if !is_isolated_tree && (fname == ".checkpoint.json" || fname == ".epoch.json" || fname == ".tombstones") { continue; }
        let (sp, dp) = (entry.path(), dst.join(&fname));
        let meta = fs::symlink_metadata(&sp)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            if dp.is_dir() { check_overlay_collisions(&sp, &dp, is_isolated_tree, removable)?; }
        } else {
            ensure_no_dir_collision(&dp, removable)?;
        }
    }
    Ok(())
}

fn copy_overlay_dir(src: &Path, dst: &Path, is_isolated_tree: bool) -> Result<()> {
    if !src.is_dir() { return Ok(()); }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let fname = entry.file_name();
        if !is_isolated_tree && (fname == ".checkpoint.json" || fname == ".epoch.json" || fname == ".tombstones") { continue; }
        let (sp, dp) = (entry.path(), dst.join(&fname));
        let meta = fs::symlink_metadata(&sp)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            if fs::symlink_metadata(&dp).is_ok_and(|m| !m.is_dir() || m.file_type().is_symlink()) { let _ = fs::remove_file(&dp); }
            fs::create_dir_all(&dp)?;
            copy_overlay_dir(&sp, &dp, is_isolated_tree)?;
        } else if meta.file_type().is_symlink() || meta.is_file() {
            if let Some(p) = dp.parent() { fs::create_dir_all(p)?; }
            if fs::symlink_metadata(&dp).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) { Repo::remove_empty_dir_tree(&dp)?; }
            if meta.file_type().is_symlink() {
                #[cfg(unix)]
                { let _ = fs::remove_file(&dp); std::os::unix::fs::symlink(fs::read_link(&sp)?, &dp)?; }
            } else {
                layr_objects::reflink_file(&sp, &dp)?;
            }
        }
    }
    Ok(())
}

pub fn cmd_ref_set(ctx: &CliCtx, name: String, rev: String, layer: String, immutable: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    let oid = repo.resolve_single_rev(Some(&ctx.active_line()), &layer, &rev)?.ok_or_else(|| anyhow!("cannot resolve '{rev}'"))?;
    if layer == "main" { repo.ensure_ref_admits_commit(&name, &oid)?; }
    repo.set_ref(&layer, &name, &oid, immutable)?;
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "layer": layer, "name": name, "oid": oid, "immutable": immutable })); }
    println!("Set {layer}:{name} -> {}", short_oid(&oid));
    Ok(())
}

pub fn cmd_ref_list(ctx: &CliCtx, layer: Option<String>, prefix: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let refs = repo.list_refs(layer.as_deref(), prefix.as_deref())?;
    if ctx.json { return ctx.emit_json(&refs); }
    for r in refs { println!("{:<10} {:<32} {}{}", r.layer, r.name, short_oid(&r.target_oid), if r.immutable { " [immutable]" } else { "" }); }
    Ok(())
}

pub fn cmd_ref_delete(ctx: &CliCtx, name: String, layer: String) -> Result<()> {
    ctx.open_repo()?.delete_ref(&layer, &name)?;
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "deleted": true, "layer": layer, "name": name })); }
    println!("Deleted {layer}:{name}");
    Ok(())
}

pub fn cmd_tag(ctx: &CliCtx, name: Option<String>, rev: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    if let Some(tag_name) = name {
        let target = rev.unwrap_or_else(|| "@".to_string());
        let oid = repo.resolve_single_rev(Some(&ctx.active_line()), layr_core::MAIN_LAYER, &target)?
            .ok_or_else(|| anyhow!("cannot resolve '{target}'"))?;
        let full = if tag_name.starts_with("refs/tags/") { tag_name } else { format!("refs/tags/{tag_name}") };
        repo.set_ref(layr_core::MAIN_LAYER, &full, &oid, true)?;
        if ctx.json { return ctx.emit_json(&serde_json::json!({ "tag": full, "oid": oid })); }
        println!("Tagged {full} -> {}", short_oid(&oid));
    } else {
        cmd_ref_list(ctx, Some(layr_core::MAIN_LAYER.into()), Some("refs/tags/".into()))?;
    }
    Ok(())
}

pub fn cmd_layer_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let layers = repo.list_layers()?;
    if ctx.json { return ctx.emit_json(&layers); }
    let rcfg = repo.load_repo_config().unwrap_or_default();
    for l in layers {
        let extra = match (&l.visibility, &l.remote_url) {
            (layr_core::LayerVisibility::Git, Some(url)) => format!("remote={url}"),
            (layr_core::LayerVisibility::Git, None) => "remote=(local)".to_string(),
            (layr_core::LayerVisibility::Private, _) => format!("peers={}", l.wrapped_keys.len()),
            (layr_core::LayerVisibility::Asset, _) => {
                let cap = rcfg.layers.get(&l.name).and_then(|d| d.max_cache_gb).map(|gb| format!(" max_cache_gb={gb}GiB")).unwrap_or_default();
                format!("peers={}{cap}", l.wrapped_keys.len())
            }
            (layr_core::LayerVisibility::Public, _) => "base".to_string(),
        };
        println!("{:<14} {:<10} paths={:?} {}", l.name, l.visibility.as_str(), l.paths, extra);
    }
    Ok(())
}

pub fn cmd_layer_create(
    ctx: &CliCtx, name: String, paths: Vec<String>, remote: Option<String>,
    visibility: Option<String>, from_git: Option<PathBuf>, max_cache_gb: Option<u64>,
) -> Result<()> {
    let repo = ctx.open_repo()?;
    let vis = match visibility.as_deref() {
        Some("git") => "git",
        Some("private") => "private",
        Some("asset") => "asset",
        Some(other) => bail!("invalid layer visibility '{other}' (expected 'git', 'private', or 'asset')"),
        None => if remote.is_some() || from_git.is_some() { "git" } else { "private" },
    };
    if vis != "git" && from_git.is_some() { bail!("--from-git is only valid for visibility='git' layers"); }
    if vis != "git" && remote.is_some() { bail!("--remote is only valid for visibility='git' layers (ADR-0009)"); }
    if vis != "asset" && max_cache_gb.is_some() { bail!("--max-cache-gb is only valid for visibility='asset' layers"); }

    let (l, imported_tip) = match vis {
        "git" => match from_git {
            Some(git_path) => { let (rec, tip) = repo.import_git_layer(&name, paths, &git_path, remote)?; (rec, Some(tip)) }
            None => (repo.create_git_layer(&name, paths, remote)?, None),
        },
        "asset" => (repo.create_asset_layer(&name, paths, max_cache_gb)?, None),
        _ => (repo.create_private_layer(&name, paths)?, None),
    };
    if ctx.json { return ctx.emit_json(&l); }
    match l.visibility {
        layr_core::LayerVisibility::Git => println!("Created git-backed access layer '{}' ({}paths={:?}, remote={})", l.name, imported_tip.as_deref().map(|t| format!("imported tip={}, ", short_oid(t))).unwrap_or_default(), l.paths, l.remote_url.as_deref().unwrap_or("(none)")),
        layr_core::LayerVisibility::Asset => println!("Created E2EE asset layer '{}' (paths={:?}{})", l.name, l.paths, max_cache_gb.map(|gb| format!(", max_cache_gb={gb}GiB")).unwrap_or_default()),
        _ => println!("Created encrypted layer '{}' (paths={:?})", l.name, l.paths),
    }
    Ok(())
}

pub fn cmd_layer_pin(ctx: &CliCtx, layer: String, path_glob: String) -> Result<()> {
    let pin = ctx.open_repo()?.pin_layer_path(&layer, &path_glob)?;
    if ctx.json { return ctx.emit_json(&pin); }
    println!("Pinned '{}' in layer '{}'", pin.path_glob, pin.layer);
    Ok(())
}

pub fn cmd_layer_unpin(ctx: &CliCtx, layer: String, path_glob: String) -> Result<()> {
    let removed = ctx.open_repo()?.unpin_layer_path(&layer, &path_glob)?;
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "layer": layer, "path_glob": path_glob, "removed": removed })); }
    if removed { println!("Unpinned '{path_glob}' from layer '{layer}'"); } else { println!("Pin '{path_glob}' not found in layer '{layer}'"); }
    Ok(())
}

pub fn cmd_layer_pins(ctx: &CliCtx, layer: Option<String>) -> Result<()> {
    let pins = ctx.open_repo()?.list_layer_pins(layer.as_deref())?;
    if ctx.json { return ctx.emit_json(&pins); }
    if pins.is_empty() { println!("(no layer pins configured)"); return Ok(()); }
    for p in pins { println!("{:<14} {}", p.layer, p.path_glob); }
    Ok(())
}

pub fn cmd_layer_grant(ctx: &CliCtx, layer_name: String, peer_id: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let peer = layr_net::find_peer_in_home(&ctx.home, Some(&repo.project), &peer_id)?
        .ok_or_else(|| anyhow!("peer '{peer_id}' not found in local peers DB"))?;
    let box_pub = layr_net::decode_box_public(&peer.pub_box)?;
    let cap = format!("layer:{}/{layer_name}", repo.project);
    let home_db = layr_net::open_home_peers_db(&ctx.home)?;
    if layr_net::get_peer(&home_db, &peer.peer_id)?.is_some() {
        layr_net::grant_caps(&home_db, &peer.peer_id, &[cap])?;
    } else {
        layr_net::grant_caps(&repo.db, &peer.peer_id, &[cap])?;
    }
    repo.grant_layer_to_peer(&layer_name, &peer.peer_id, &box_pub)?;
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "layer": layer_name, "peer_id": peer.peer_id, "peer_name": peer.name })); }
    println!("Granted layer '{layer_name}' to peer '{}' ({})", peer.name, peer.peer_id);
    Ok(())
}

pub fn cmd_watch(ctx: &CliCtx, once: bool, interval_ms: u64) -> Result<()> {
    let repo = ctx.open_repo()?;
    loop {
        let lines = repo.list_lines()?;
        let mut by_path: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for l in &lines {
            if let Ok(changes) = repo.workspace_changes(&l.name) {
                for e in changes.into_values().flatten() { by_path.entry(e.path).or_default().push(l.name.clone()); }
            }
        }
        let overlaps: BTreeMap<String, Vec<String>> = by_path.into_iter().filter(|(_, ls)| ls.len() > 1).collect();
        if ctx.json { ctx.emit_json(&overlaps)?; }
        else if overlaps.is_empty() { println!("[watch] {} lines clean / zero overlaps", lines.len()); }
        else {
            println!("[watch] {} overlapping path(s):", overlaps.len());
            for (p, ls) in &overlaps { println!("  ! {p}  ({})", ls.join(", ")); }
        }
        if once || crate::OUTPUT_ERROR.get().is_some() { break; }
        thread::sleep(Duration::from_millis(interval_ms.max(250)));
    }
    Ok(())
}

/// Git `core.fsmonitor` v2 protocol hook (`ADR-0005`):
/// prints `<new_token>\0<changed_path_1>\0<changed_path_2>\0` to stdout.
pub fn cmd_fsmonitor(ctx: &CliCtx, _version: u32, token: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let (new_token, paths) = if let Some(live) = host_try_fsmonitor(&ctx.home, &repo.project, &line, &token) {
        // On generation mismatch (remount/restart), emit Git's `/` full-invalidation marker.
        let req_gen = token.trim().strip_prefix("layr:").and_then(|r| r.split_once(':')).map(|(g, _)| g);
        let cur_gen = live.token.strip_prefix("layr:").and_then(|r| r.split_once(':')).map(|(g, _)| g);
        let paths = if !token.trim().is_empty() && token.trim() != "0" && req_gen != cur_gen {
            vec!["/".into()]
        } else {
            live.paths
        };
        (live.token, paths)
    } else {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let changes = repo.workspace_changes(&line)?;
        (now.as_nanos().to_string(), changes.into_values().flatten().map(|e| e.path).collect())
    };
    crate::output(|out| {
        write!(out, "{new_token}\0")?;
        for p in paths { write!(out, "{p}\0")?; }
        out.flush()
    });
    Ok(())
}

/// Resolve a revset (`@`, `main`, commit prefix, etc.) to its canonical commit OID.
pub fn cmd_rev_parse(ctx: &CliCtx, rev: String, layer: String, short: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    let normalized = if rev == "HEAD" || rev == "head" { "@" } else { rev.as_str() };
    let oid = repo.resolve_single_rev(Some(&ctx.active_line()), &layer, normalized)?
        .ok_or_else(|| anyhow!("cannot resolve revision '{rev}' on layer '{layer}'"))?;
    let shown = if short { short_oid(&oid) } else { oid };
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "rev": rev, "layer": layer, "oid": shown })); }
    println!("{shown}");
    Ok(())
}

pub fn cmd_config_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line_path = repo.get_line(&ctx.active_line())?.map(|l| PathBuf::from(l.path));
    let mut cfg = repo.load_effective_config(line_path.as_deref())?;
    // `git.origin` is a project-local setting only; a committed `[git]` table does not count.
    cfg.git = repo.load_project_local_config()?.git;
    if ctx.json { return ctx.emit_json(&cfg); }
    for (name, c) in &cfg.checks { println!("check.{name}={}", c.command); }
    for (branch, p) in &cfg.protect { println!("protect.{branch}=checks:{:?},require_approval:{}", p.checks, p.require_approval); }
    for (name, cache) in &cfg.caches { 
        let or_unset = |v: Option<String>| v.unwrap_or_else(|| "unset".into());
        println!("cache.{name}=path:{},adapter:{},history:{},limit_gb:{}", cache.path, cache.adapter,
            or_unset(cache.history.map(|h| h.to_string())), or_unset(cache.limit_gb.map(|g| g.to_string())));
    }
    if let Some(url) = &cfg.git.origin { println!("{GIT_ORIGIN_KEY}={url}"); }
    Ok(())
}

/// `user.name` / `user.email` live in the machine config (`~/.layr/config.toml`, `[author]`).
fn author_config_field(key: &str) -> Option<&'static str> {
    match key {
        "user.name" | "author.name" => Some("name"),
        "user.email" | "author.email" => Some("email"),
        _ => None,
    }
}

fn print_config_value(ctx: &CliCtx, key: &str, value: &str) -> Result<()> {
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "key": key, "value": value })); }
    println!("{value}");
    Ok(())
}

pub fn cmd_config_get(ctx: &CliCtx, key: String) -> Result<()> {
    if let Some(field) = author_config_field(&key) {
        let (name, email) = layr_core::GlobalConfig::load_or_init(&ctx.home)?.commit_identity();
        let value = if field == "name" { name } else { email };
        return print_config_value(ctx, &key, &value);
    }
    let repo = ctx.open_repo()?;
    if key == GIT_ORIGIN_KEY {
        let value = repo.load_project_local_config()?.git.origin.ok_or_else(|| anyhow!("config key '{key}' not found"))?;
        return print_config_value(ctx, &key, &value);
    }
    let line_path = repo.get_line(&ctx.active_line())?.map(|l| PathBuf::from(l.path));
    let cfg = repo.load_effective_config(line_path.as_deref())?;
    let value = if let Some(name) = key.strip_prefix("check.") {
        cfg.checks.get(name).map(|c| c.command.clone()).ok_or_else(|| anyhow!("config key '{key}' not found"))?
    } else if let Some(branch) = key.strip_prefix("protect.") {
        serde_json::to_string(cfg.protect.get(branch).ok_or_else(|| anyhow!("config key '{key}' not found"))?)?
    } else if let Some(name) = key.strip_prefix("cache.") {
        serde_json::to_string(cfg.caches.get(name).ok_or_else(|| anyhow!("config key '{key}' not found"))?)?
    } else {
        bail!("unsupported config key '{key}' (use check.<name>, protect.<ref>, cache.<name>, git.origin, user.name, or user.email)");
    };
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "key": key, "value": value })); }
    println!("{value}");
    Ok(())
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
        let mut cfg = layr_core::GlobalConfig::load_or_init(&ctx.home)?;
        let author = cfg.author.get_or_insert_with(Default::default);
        if field == "name" {
            author.name = value.clone();
        } else {
            author.email = value.clone();
        }
        cfg.save(&ctx.home)?;
        if ctx.json { return ctx.emit_json(&serde_json::json!({ "ok": true, "key": key, "value": value })); }
        println!("Set {key} = {value}");
        return Ok(());
    }
    let repo = ctx.open_repo()?;
    if key == GIT_ORIGIN_KEY {
        return set_git_origin(ctx, &repo, &key, value.trim());
    }
    let Some(name) = key.strip_prefix("check.") else {
        bail!("unsupported config set key '{key}' (supports check.<name>, git.origin, user.name, user.email)");
    };
    // Patch only `checks.<name>.command` in `<project_dir>/layr.toml` so committed check fields
    // (`save_caches`, `peer`, `inputs`) and other local settings remain untouched.
    let local_path = repo.project_dir.join("layr.toml");
    let mut root: toml::Table = if local_path.is_file() {
        toml::from_str(&fs::read_to_string(&local_path)?)?
    } else {
        toml::Table::new()
    };
    let checks = root.entry("checks").or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut().ok_or_else(|| anyhow!("[checks] in layr.toml is not a table"))?;
    let entry = checks.entry(name.to_string()).or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut().ok_or_else(|| anyhow!("[checks.{name}] in layr.toml is not a table"))?;
    entry.insert("command".into(), toml::Value::String(value.clone()));
    let rendered = toml::to_string_pretty(&root)?;
    let tmp = local_path.with_extension(format!("toml.tmp.{}", std::process::id()));
    fs::write(&tmp, rendered)?;
    fs::rename(&tmp, &local_path)?;
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "ok": true, "key": key, "value": value })); }
    println!("Set {key} = {value}");
    Ok(())
}

/// `layr sys config set git.origin <url>`: the URL of `origin` in every line's `.git/config`. An
/// empty value removes the setting. The `.git/config` of each line changes at once.
fn set_git_origin(ctx: &CliCtx, repo: &layr_core::Repo, key: &str, value: &str) -> Result<()> {
    if !value.is_empty() && !origin_setting_ok(value) {
        bail!("{key} must be an https://, ssh:// or git:// URL, or user@host:path, without a password or a character that git config quotes");
    }
    let mut cfg = repo.load_project_local_config()?;
    cfg.git.origin = (!value.is_empty()).then(|| value.to_string());
    repo.save_repo_config(&cfg)?;
    let lines = repo.sync_all_line_git_remotes()?;
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "ok": true, "key": key, "value": cfg.git.origin, "lines_updated": lines })); }
    match &cfg.git.origin {
        Some(url) => println!("Set {key} = {url}"),
        None => println!("Removed {key}"),
    }
    if !lines.is_empty() { println!("Updated .git/config of {} line(s): {}", lines.len(), lines.join(", ")); }
    Ok(())
}

/// Inspect a local Git working tree before/after `--from-git` import to surface uncommitted
/// changes and non-build-cache gitignored paths that are NOT copied by Git history import.
fn scan_git_working_tree_unimported(git_src: &Path) -> (Vec<String>, Vec<String>) {
    let Ok(out) = std::process::Command::new("git").arg("-C").arg(git_src).args(["status", "--porcelain", "--ignored=matching", "-uall"]).output() else {
        return (Vec::new(), Vec::new());
    };
    if !out.status.success() { return (Vec::new(), Vec::new()); }
    const IGNORED_NOISE: &[&str] = &[".DS_Store", "target", "node_modules", ".venv", "venv", "__pycache__", ".pytest_cache", ".mypy_cache", "dist", "build", ".next", ".turbo"];
    let (mut uncommitted, mut gitignored) = (Vec::new(), Vec::new());
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if line.len() < 4 { continue; }
        let (code, path) = (&line[..2], line[3..].trim().trim_matches('"').to_string());
        if path.is_empty() { continue; }
        let top = path.trim_end_matches('/').split('/').next().unwrap_or("");
        if code == "!!" {
            if !IGNORED_NOISE.contains(&top) && !path.ends_with("/.DS_Store") { gitignored.push(path); }
        } else if path != ".DS_Store" && !path.ends_with("/.DS_Store") {
            uncommitted.push(path);
        }
    }
    uncommitted.sort();
    gitignored.sort();
    (uncommitted, gitignored)
}

#[cfg(test)]
mod from_git_scan_tests {
    use super::scan_git_working_tree_unimported;
    use std::fs;
    use std::process::Command;

    #[test]
    fn scan_git_working_tree_reports_uncommitted_and_gitignored() {
        let dir = std::env::temp_dir().join(format!(
            "layr-from-git-scan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("interview/candidates")).unwrap();
        fs::create_dir_all(dir.join("target/debug")).unwrap();
        fs::write(dir.join(".gitignore"), "/interview/\n/target/\n.env\n.DS_Store\n").unwrap();
        fs::write(dir.join("README.md"), "v1\n").unwrap();

        let git = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@layr.local"]);
        git(&["config", "user.name", "Test"]);
        git(&["add", ".gitignore", "README.md"]);
        git(&["commit", "-q", "-m", "init"]);

        // Create uncommitted edit + untracked file + gitignored sensitive data + build noise
        fs::write(dir.join("README.md"), "v2-dirty\n").unwrap();
        fs::write(dir.join("draft.txt"), "untracked\n").unwrap();
        fs::write(dir.join("interview/candidates/notes.md"), "secret notes\n").unwrap();
        fs::write(dir.join(".env"), "SECRET=1\n").unwrap();
        fs::write(dir.join(".DS_Store"), "noise").unwrap();
        fs::write(dir.join("target/debug/bin"), "noise").unwrap();

        let (uncommitted, gitignored) = scan_git_working_tree_unimported(&dir);
        assert!(uncommitted.contains(&"README.md".to_string()), "got {uncommitted:?}");
        assert!(uncommitted.contains(&"draft.txt".to_string()), "got {uncommitted:?}");
        assert!(gitignored.contains(&"interview/".to_string()), "got {gitignored:?}");
        assert!(gitignored.contains(&".env".to_string()), "got {gitignored:?}");
        assert!(!gitignored.iter().any(|p| p.starts_with("target")), "noise leaked: {gitignored:?}");
        assert!(!gitignored.iter().any(|p| p.contains(".DS_Store")), "noise leaked: {gitignored:?}");

        let _ = fs::remove_dir_all(&dir);
    }
}
