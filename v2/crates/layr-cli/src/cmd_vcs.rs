use crate::context::CliCtx;
use crate::host_vfs::{
    host_health, host_try_checkpoint, host_try_fork, host_try_fsmonitor, host_try_mount_line,
    host_try_overlaps, host_try_rollback, host_try_switch_base, host_try_unmount_line,
    host_try_who_else, ForkLineRequest, MountLineRequest,
};
use anyhow::{anyhow, bail, Result};
use layr_core::{
    now_unix, short_oid, unified_diff, CommitOptions, FileChangeKind, Repo, RepoConfig,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

pub fn cmd_init(ctx: &CliCtx, name: Option<String>, from_git: Option<PathBuf>) -> Result<()> {
    let project_name = name.unwrap_or_else(|| {
        from_git
            .as_deref()
            .and_then(|p| p.file_name())
            .or_else(|| ctx.cwd.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "project".to_string())
    });

    let repo = Repo::init(&ctx.home, &project_name)?;
    let main_line = repo
        .get_line("main")?
        .ok_or_else(|| anyhow!("main line missing after init"))?;

    if let Some(git_src) = from_git {
        let git_dir = if git_src.join(".git").is_dir() {
            git_src.join(".git")
        } else {
            git_src.clone()
        };
        if !git_dir.is_dir() {
            bail!("git repository not found at {}", git_src.display());
        }
        let oid = repo.import_from_git_dir(&git_dir, "HEAD")?;
        // Refresh main line head & materialize
        let mut line = repo.get_line("main")?.unwrap();
        line.layer_heads.insert("main".into(), oid.to_hex());
        repo.db.write(|tx| {
            tx.execute(
                "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'main'",
                rusqlite::params![serde_json::to_string(&line.layer_heads)?],
            )?;
            Ok(())
        })?;
        repo.set_ref("main", "refs/heads/main", &oid.to_hex(), false)?;
        repo.materialize_line_layers(&line)?;
        repo.refresh_line_git("main")?;
        let (uncommitted, gitignored) = if git_src.join(".git").is_dir() {
            scan_git_working_tree_unimported(&git_src)
        } else {
            (Vec::new(), Vec::new())
        };
        if ctx.json {
            println!(
                "{}",
                serde_json::json!({
                    "project": project_name,
                    "path": main_line.path,
                    "imported_oid": oid.to_hex(),
                    "skipped_uncommitted": uncommitted,
                    "skipped_gitignored": gitignored,
                })
            );
        } else {
            println!("Initialized Layr v2 project '{project_name}' from Git ({})", short_oid(&oid.to_hex()));
            println!("  main line: {}", main_line.path);
            if !uncommitted.is_empty() || !gitignored.is_empty() {
                eprintln!(
                    "warning: --from-git imported committed Git history only; local files remain in {} (not copied):",
                    git_src.display()
                );
                if !uncommitted.is_empty() {
                    let preview: Vec<&str> = uncommitted.iter().take(10).map(|s| s.as_str()).collect();
                    let extra = uncommitted.len().saturating_sub(preview.len());
                    eprintln!(
                        "  uncommitted ({}): {}{}",
                        uncommitted.len(),
                        preview.join(", "),
                        if extra > 0 { format!(" (+{extra} more)") } else { String::new() }
                    );
                }
                if !gitignored.is_empty() {
                    let preview: Vec<&str> = gitignored.iter().take(10).map(|s| s.as_str()).collect();
                    let extra = gitignored.len().saturating_sub(preview.len());
                    eprintln!(
                        "  gitignored ({}): {}{}",
                        gitignored.len(),
                        preview.join(", "),
                        if extra > 0 { format!(" (+{extra} more)") } else { String::new() }
                    );
                }
                eprintln!(
                    "  Keep '{}' until you migrate needed local/private files (e.g. via `layr layer create private --visibility private`).",
                    git_src.display()
                );
            }
        }
        return Ok(());
    }

    if ctx.json {
        println!(
            "{}",
            serde_json::json!({
                "project": project_name,
                "path": main_line.path,
            })
        );
    } else {
        println!("Initialized Layr v2 project '{project_name}'");
        println!("  main line: {}", main_line.path);
    }
    Ok(())
}

pub fn query_status(ctx: &CliCtx) -> Result<(String, layr_api::StatusReport)> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let mut st = repo.status(&line)?;
    // Merge live O(dirty) overlaps from running LayrFS host if available
    if let Some(live_overlaps) = host_try_overlaps(&ctx.home, &repo.project, &line) {
        for (p, siblings) in live_overlaps {
            let entry = st.overlaps.entry(p).or_default();
            for s in siblings {
                if !entry.contains(&s) {
                    entry.push(s);
                }
            }
        }
    }

    // Enrich with fast handoff fields so agents orient in 1 call.
    // 1. Latest 1ms checkpoint on this line (independent of HEAD; supports FUSE & native).
    let line_rec = repo.get_line(&line).ok().flatten();
    let ckpt_root = repo.project_dir.join("checkpoints").join(&line);
    let native_ckpt = load_cli_checkpoints(&ckpt_root).into_iter().last();
    if let Some(ref lr) = line_rec {
        if lr.mount_kind == "fuse" && lr.active_epoch > 0 {
            let fuse_epoch = lr.active_epoch as u32;
            let label = native_ckpt
                .as_ref()
                .filter(|m| m.epoch == fuse_epoch)
                .and_then(|m| m.label.clone());
            st.latest_checkpoint = Some(layr_api::CheckpointBrief {
                epoch: fuse_epoch,
                label,
            });
        } else if let Some(last) = native_ckpt {
            st.latest_checkpoint = Some(layr_api::CheckpointBrief {
                epoch: last.epoch,
                label: last.label,
            });
        }
    } else if let Some(last) = native_ckpt {
        st.latest_checkpoint = Some(layr_api::CheckpointBrief {
            epoch: last.epoch,
            label: last.label,
        });
    }

    if let Some(head_oid) = st.layer_heads.get("main").cloned() {
        // 2. DAG-accurate divergence vs main (uses fast single-conn merge_base + ancestor check).
        if line != "main" {
            if let Ok(Some(main_ref)) = repo.get_ref("main", "refs/heads/main") {
                let main_oid = main_ref.target_oid;
                if head_oid == main_oid {
                    st.unlanded_paths.clear();
                } else if let Ok(Some(mb)) = repo.merge_base(&main_oid, &head_oid) {
                    if mb == head_oid {
                        // Already merged/fast-forwarded into main (including merge-parent landings).
                        st.unlanded_paths.clear();
                    }
                    // Count ahead commits along first-parent from head to merge-base.
                    let mut ahead_count = 0usize;
                    let mut cur = head_oid.clone();
                    let mut seen_a = std::collections::HashSet::new();
                    while cur != mb && seen_a.insert(cur.clone()) {
                        let Some(c) = repo.get_commit(&cur)? else { break };
                        ahead_count += 1;
                        if st.ahead_commits.len() < 3 {
                            let subj = c.message.lines().next().unwrap_or("").trim().to_string();
                            st.ahead_commits.push(layr_api::CompactCommit {
                                oid: short_oid(&cur),
                                subject: subj,
                            });
                        }
                        let Some(p) = c.parents.first().cloned() else { break };
                        cur = p;
                    }
                    st.base_ahead = ahead_count;
                    // Count behind commits along first-parent from main to merge-base (capped at 1000).
                    let mut behind_count = 0usize;
                    let mut mcur = main_oid;
                    let mut seen_b = std::collections::HashSet::new();
                    while mcur != mb && behind_count < 1000 && seen_b.insert(mcur.clone()) {
                        let Some(c) = repo.get_commit(&mcur)? else { break };
                        behind_count += 1;
                        let Some(p) = c.parents.first().cloned() else { break };
                        mcur = p;
                    }
                    st.base_behind = behind_count;
                }
            }
        }

        // 3. Authoritative latest check results directly on this line's HEAD commit
        //    (matches protected-ref tie-breaking: on equal created_at, failure overrides pass).
        if let Ok(atts) = layr_collab::list_attachments(
            &repo,
            Some("commit"),
            Some(&head_oid),
            Some(layr_collab::AttachmentKind::Check),
        ) {
            let mut by_name: BTreeMap<String, (i64, Option<i64>)> = BTreeMap::new();
            for att in atts {
                let name = att
                    .payload
                    .get("check")
                    .or_else(|| att.payload.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                let exit_code = att
                    .payload
                    .get("exit_code")
                    .and_then(|v| v.as_i64())
                    .or_else(|| {
                        att.payload.get("status").and_then(|v| v.as_str()).map(|s| {
                            if s.eq_ignore_ascii_case("pass") || s.eq_ignore_ascii_case("ok") {
                                0
                            } else {
                                1
                            }
                        })
                    });
                let replace = match by_name.get(&name) {
                    None => true,
                    Some((prev_ts, prev_code)) => {
                        att.created_at > *prev_ts
                            || (att.created_at == *prev_ts && *prev_code == Some(0) && exit_code != Some(0))
                    }
                };
                if replace {
                    by_name.insert(name, (att.created_at, exit_code));
                }
            }
            for (name, (_ts, exit_code)) in by_name {
                st.checks_at_head.push(layr_api::CheckBrief { name, exit_code });
            }
        }
    }

    // 4. Compute 0-2 exact next-action hints from state.
    let has_conflicts = st
        .changes_by_layer
        .values()
        .flatten()
        .any(|f| f.kind == FileChangeKind::Conflicted);
    let dirty_layers: Vec<&String> = st
        .changes_by_layer
        .iter()
        .filter(|(_, items)| !items.is_empty())
        .map(|(layer, _)| layer)
        .collect();
    if has_conflicts {
        st.next.push("resolve conflicts, then `layr snap \"fix: resolve conflicts\"`".into());
    } else if dirty_layers.len() > 1 {
        for layer in dirty_layers.into_iter().take(2) {
            st.next.push(format!("layr snap --layer {layer} \"<message>\""));
        }
    } else if dirty_layers.len() == 1 {
        st.next.push("layr snap \"<message>\"".into());
        if st.base_behind > 0 {
            st.next.push("layr git rebase main".into());
        }
    } else if line != "main" && st.base_ahead > 0 {
        if st.base_behind > 0 {
            st.next.push("layr git rebase main".into());
        }
        st.next.push("layr land".into());
    } else if line != "main" && st.base_behind > 0 {
        st.next.push("layr git rebase main".into());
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
            let canon_p = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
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

pub fn cmd_status(ctx: &CliCtx, path: Option<String>) -> Result<()> {
    if let Some(p) = path {
        let repo = ctx.open_repo()?;
        let line = ctx.active_line();
        if let Some(norm) = resolve_cli_repo_path(ctx, &repo, &line, &p)? {
            return cmd_who_else(ctx, norm);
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
        println!("Working copy clean.");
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
        println!("\nOverlap radar (live edits in sibling lines):");
        for (path, siblings) in &st.overlaps {
            println!("  ~ {path}  also dirty in: {}", siblings.join(", "));
        }
    }
    if !st.next.is_empty() {
        println!("Next:    {}", st.next.join("  |  "));
    }
    Ok(())
}

fn matches_path_filters(path: &str, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    filters.iter().any(|f| {
        path == f || path.starts_with(&format!("{f}/"))
    })
}

pub fn query_diff(
    ctx: &CliCtx,
    rev1: Option<&str>,
    rev2: Option<&str>,
    layer: Option<&str>,
    raw_paths: &[String],
) -> Result<String> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let mut norm_paths = Vec::new();
    for raw in raw_paths {
        if let Some(p) = resolve_cli_repo_path(ctx, &repo, &line, raw)? {
            norm_paths.push(p);
        }
    }
    if let (Some(r1), Some(r2)) = (rev1, rev2) {
        let lname = layer.unwrap_or("main");
        let o1 = repo.resolve_exact_rev(Some(&line), lname, r1)?;
        let o2 = repo.resolve_exact_rev(Some(&line), lname, r2)?;
        let c1 = repo.get_commit(&o1)?.ok_or_else(|| anyhow!("commit {o1} not found"))?;
        let c2 = repo.get_commit(&o2)?.ok_or_else(|| anyhow!("commit {o2} not found"))?;
        let f1 = repo.read_commit_files(&c1)?;
        let f2 = repo.read_commit_files(&c2)?;
        let mut all_paths = std::collections::BTreeSet::new();
        for k in f1.keys().chain(f2.keys()) {
            if matches_path_filters(k, &norm_paths) {
                all_paths.insert(k.clone());
            }
        }
        let mut out = String::new();
        for p in all_paths {
            let a = f1.get(&p).map(|f| f.bytes.as_slice()).unwrap_or(&[]);
            let b = f2.get(&p).map(|f| f.bytes.as_slice()).unwrap_or(&[]);
            if a != b {
                out.push_str(&unified_diff(&p, a, b));
            }
        }
        return Ok(out);
    }
    repo.diff_paths(&line, layer, &norm_paths)
}

pub fn cmd_diff(
    ctx: &CliCtx,
    rev1: Option<String>,
    rev2: Option<String>,
    layer: Option<String>,
    paths: Vec<String>,
) -> Result<()> {
    let d = query_diff(ctx, rev1.as_deref(), rev2.as_deref(), layer.as_deref(), &paths)?;
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({
            "rev1": rev1,
            "rev2": rev2,
            "layer": layer,
            "paths": paths,
            "diff": d,
        }));
    }
    print!("{d}");
    Ok(())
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
    let commits = repo.commit(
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
    // If line is live-mounted via `layr2 host`, switch its lower base atomically (preserving managed links!)
    if let Ok(Some(updated_line)) = repo.get_line(&line) {
        if updated_line.mount_kind == "fuse" {
            let _ = host_try_switch_base(
                &ctx.home,
                &repo.project,
                &line,
                now_unix(),
                updated_line.layer_heads,
            );
        }
    }
    if ctx.json {
        println!("{}", serde_json::to_string(&commits)?);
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
    pub paths: Vec<String>,
}

impl LogFilter {
    pub fn is_empty(&self) -> bool {
        self.author.is_none()
            && self.since.is_none()
            && self.until.is_none()
            && self.grep.is_none()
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
        out.push(c);
        Ok(out.len() >= limit)
    };

    if let Some(expr) = revset {
        for oid in repo.eval_revset(Some(&line), layer, expr)? {
            if let Some(c) = repo.get_commit(&oid)? {
                if check_commit(c)? {
                    break;
                }
            }
        }
    } else {
        // Stream first-parent history from `@` with no arbitrary 50k cap.
        let mut cur = repo.resolve_single_rev(Some(&line), layer, "@")?;
        let mut seen = std::collections::HashSet::new();
        while let Some(oid) = cur {
            if !seen.insert(oid.clone()) {
                break;
            }
            let Some(c) = repo.get_commit(&oid)? else { break };
            cur = c.parents.first().cloned();
            if check_commit(c)? {
                break;
            }
        }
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
        println!("{}", serde_json::to_string(&commits)?);
        return Ok(());
    }
    if commits.is_empty() {
        println!("(no commits in layer '{layer}')");
        return Ok(());
    }
    for c in &commits {
        let conf = if c.has_conflicts { " [CONFLICT]" } else { "" };
        println!(
            "{}  [{}] ({}) {}{}",
            short_oid(&c.oid),
            c.layer,
            c.author,
            c.message.lines().next().unwrap_or(""),
            conf
        );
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
            println!("{}", serde_json::to_string(&file.into_dto())?);
        } else {
            let stdout = io::stdout();
            let mut lock = stdout.lock();
            lock.write_all(&file.bytes)?;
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
            println!("{}", serde_json::to_string(&blame)?);
        } else {
            // Preserve legacy tuple array format when neither `--rev` nor `--layer` is supplied.
            let legacy: Vec<(String, String, usize, String)> = blame
                .rows
                .iter()
                .map(|r| (short_oid(&r.oid), r.author.clone(), r.line, r.text.clone()))
                .collect();
            println!("{}", serde_json::to_string(&legacy)?);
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
    repo.who_else(&line, &norm, live.as_ref())
}

pub fn cmd_who_else(ctx: &CliCtx, path: String) -> Result<()> {
    let rep = query_who_else(ctx, &path)?;
    if ctx.json {
        return ctx.emit_json(&rep);
    }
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
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let norm = resolve_cli_repo_path(ctx, &repo, &line, path)?
        .ok_or_else(|| anyhow!("path '{path}' refers to the workspace root, not a file"))?;
    let layer = repo.resolve_layer_for_path(&norm, explicit_layer)?;
    let oid = repo.resolve_exact_rev(Some(&line), &layer, rev)?;
    let mut rep = layr_collab::explain_why(&repo, &oid, &norm, range)?;
    // Embed active sibling edits/unlanded/queued status so pre-edit context takes 1 call.
    match query_who_else(ctx, &norm) {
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
    println!("{} @ {} [{}]{}", rep.path, short_oid(&rep.oid), rep.layer, range_hdr);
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
            "  {}  {} ({}) — {}",
            spans_str.join(","),
            short_oid(&origin.oid),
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

pub fn cmd_merge(
    ctx: &CliCtx,
    rev: Option<String>,
    queue: bool,
    target_ref: Option<String>,
    title: Option<String>,
    expect: Option<String>,
) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let rev_expr = rev.as_deref().unwrap_or("@");
    if queue {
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
        if ctx.json {
            println!("{}", serde_json::to_string(&ch)?);
        } else {
            println!("Queued change {} ({}) -> {}", ch.id, short_oid(&ch.head_oid), ch.target_ref);
        }
        return Ok(());
    }
    // Predictable, unambiguous target routing:
    // - Explicit `--target <t>`: must resolve to an existing destination line (never silently fall back!).
    // - No `--target` and caller omitted `rev` (i.e. `layr land` from a feature line): land `@` into `main`.
    // - No `--target` and caller passed an explicit `<rev>` (e.g. `cd lines/int && layr land topic`):
    //   merge `<rev>` into the CURRENT active line (`int`), independent of OID equality!
    let (merge_dest_line, merge_src_rev) = match target_ref {
        Some(t) => {
            let tb = t.strip_prefix("refs/heads/").unwrap_or(&t);
            if repo.get_line(tb)?.is_none() {
                bail!("target line '{tb}' not found (from --target '{t}')");
            }
            if tb == line {
                (line.clone(), rev_expr.to_string())
            } else {
                let resolved_src = repo.resolve_exact_rev(Some(&line), "main", rev_expr)?;
                (tb.to_string(), resolved_src)
            }
        }
        None if rev.is_none() && line != "main" && repo.get_line("main")?.is_some() => {
            let resolved_src = repo.resolve_exact_rev(Some(&line), "main", "@")?;
            ("main".to_string(), resolved_src)
        }
        None => (line.clone(), rev_expr.to_string()),
    };
    let prep = repo.prepare_merge_candidate_with_expect(&merge_dest_line, &merge_src_rev, expect.as_deref())?;
    // Never poison a target line (e.g. `main` or an integration line) with a `[CONFLICT]` commit
    // when landing remotely from a feature line: check both new merge conflicts AND pre-existing
    // conflict markers carried by the candidate commit!
    if merge_dest_line != line && prep.has_conflicts {
        let detail = if prep.conflicted_paths.is_empty() {
            "candidate commit still contains unresolved conflict markers".to_string()
        } else {
            format!("conflicts in: {}", prep.conflicted_paths.join(", "))
        };
        bail!(
            "cannot land into '{merge_dest_line}' cleanly — {detail}. '{merge_dest_line}' left untouched; run `layr git rebase {merge_dest_line}` in '{line}' to resolve, then `layr land`."
        );
    }
    // If the target ref is protected and requires checks, automatically execute any missing
    // required checks against the candidate commit BEFORE advancing the protected ref (ADR-0008).
    if let Some(ref ref_name) = prep.target_ref {
        if let Some(prot) = repo.get_protection(ref_name)? {
            if prep.has_conflicts {
                bail!(
                    "ref '{ref_name}' is protected and refuses merge {} with unresolved conflicts in: {}",
                    short_oid(&prep.candidate_oid),
                    prep.conflicted_paths.join(", ")
                );
            }
            let missing_checks = repo.missing_required_checks(ref_name, &prep.candidate_oid)?;
            for req_check in missing_checks {
                let res = layr_run::run_workspace(
                    &repo,
                    layr_run::RunSpec {
                        rev: prep.candidate_oid.clone(),
                        line_context: Some(line.clone()),
                        check_name: Some(req_check.clone()),
                        save_caches: true,
                        ..Default::default()
                    },
                )?;
                if res.exit_code != 0 {
                    bail!(
                        "protected ref '{ref_name}': required check '{req_check}' failed (exit {}) on {}; ref unchanged",
                        res.exit_code,
                        short_oid(&prep.candidate_oid)
                    );
                }
            }
            if prot.require_approval {
                // `ensure_ref_admits_commit` inside `finish_prepared_merge` verifies approval attachment.
            }
        }
    }
    let res = repo.finish_prepared_merge(prep)?;
    if ctx.json {
        println!("{}", serde_json::to_string(&res)?);
        return Ok(());
    }
    if res.has_conflicts {
        println!(
            "Merged into {} with conflicts in: {}",
            res.commit_oid,
            res.conflicted_paths.join(", ")
        );
    } else {
        println!("Merged cleanly -> {}", res.commit_oid);
    }
    Ok(())
}

pub fn cmd_rebase(ctx: &CliCtx, onto: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let res = repo.rebase(&line, &onto)?;
    if ctx.json {
        println!("{}", serde_json::to_string(&res)?);
        return Ok(());
    }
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

pub fn cmd_stash_pop(ctx: &CliCtx, stash_ref: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let res = repo.stash_pop(&line, stash_ref.as_deref())?;
    if ctx.json {
        return ctx.emit_json(&res);
    }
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
        println!("{}", serde_json::to_string(&refs)?);
        return Ok(());
    }
    for r in refs {
        println!("{} -> {}", r.name, short_oid(&r.target_oid));
    }
    Ok(())
}

pub fn cmd_cherry_pick(ctx: &CliCtx, rev: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let res = repo.cherry_pick(&line, &rev)?;
    if ctx.json {
        return ctx.emit_json(&res);
    }
    println!(
        "Cherry-picked {rev} -> {} (conflicts={})",
        short_oid(&res.commit_oid),
        res.has_conflicts
    );
    Ok(())
}

pub fn cmd_revert(ctx: &CliCtx, rev: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let res = repo.revert(&line, &rev)?;
    if ctx.json {
        return ctx.emit_json(&res);
    }
    println!(
        "Reverted {rev} -> {} (conflicts={})",
        short_oid(&res.commit_oid),
        res.has_conflicts
    );
    Ok(())
}

pub fn cmd_undo(ctx: &CliCtx, expected_op_id: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let op = repo.undo_expected(expected_op_id.as_deref())?;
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
        println!("{}", serde_json::to_string(&ops)?);
        return Ok(());
    }
    for op in ops {
        println!("{}  [{}] {}", op.op_id, op.kind, op.summary);
    }
    Ok(())
}

pub fn cmd_line_new(
    ctx: &CliCtx,
    name: String,
    from: Option<String>,
    attach_path: Option<PathBuf>,
    no_private: bool,
    read_only: bool,
    allow_write: Vec<String>,
    deny_write: Vec<String>,
) -> Result<()> {
    let repo = ctx.open_repo()?;
    let write_policy = layr_vfs_core::WritePolicy {
        read_only,
        allow_write,
        deny_write,
    };

    // Fast zero-copy LayrFS path when `layr2 host` is live with Linux FUSE3!
    let live_fuse = attach_path.is_none()
        && host_health(&ctx.home)
            .map(|h| h.vfs_backend.starts_with("linux-fuse3"))
            .unwrap_or(false);

    if live_fuse {
        if repo.get_line(&name)?.is_some() {
            bail!("line '{name}' already exists");
        }
        let mut layer_heads = BTreeMap::new();
        let main_head = if let Some(ref rev) = from {
            Some(
                repo.resolve_single_rev(None, "main", rev)?
                    .ok_or_else(|| anyhow!("cannot resolve revision '{rev}'"))?,
            )
        } else {
            repo.get_ref("main", "refs/heads/main")?.map(|r| r.target_oid)
        };
        if let Some(ref oid) = main_head {
            layer_heads.insert("main".to_string(), oid.clone());
        }
        if !no_private {
            for l in repo.list_layers()? {
                if l.name == "main" {
                    continue;
                }
                if let Some(r) = repo.get_ref(&l.name, &format!("refs/layers/{}/heads/main", l.name))? {
                    layer_heads.insert(l.name, r.target_oid);
                }
            }
        }

        let mount_point = repo.project_dir.join("lines").join(&name);
        let state_dir = repo.project_dir.join("vfs-state").join(&name);
        fs::create_dir_all(&mount_point)?;
        fs::create_dir_all(&state_dir)?;

        // Native `.git` directory outside FUSE + ManagedLink inside FUSE (0% VFS overhead for git!)
        let native_git = repo.project_dir.join("git").join(format!("{name}.git"));
        fs::create_dir_all(&native_git)?;
        if let Some(ref main_oid) = main_head {
            let head_git_oid = layr_objects::GitOid::from_hex(main_oid)
                .map_err(|e| anyhow!("invalid main head OID '{main_oid}' for line '{name}': {e}"))?;
            let mut all_main_refs = BTreeMap::new();
            for r in repo.list_refs(Some("main"), None)? {
                let o = layr_objects::GitOid::from_hex(&r.target_oid)
                    .map_err(|e| anyhow!("invalid main ref OID '{}' for '{}': {e}", r.target_oid, r.name))?;
                all_main_refs.insert(r.name, o);
            }
            layr_core::sync_line_dot_git_with_alternates(
                &native_git,
                &native_git,
                &repo.pool,
                "main",
                Some(&head_git_oid),
                &all_main_refs,
                &[repo.git_packs_dir()],
            )?;
        }
        let mut managed_links = BTreeMap::new();
        managed_links.insert(".git".to_string(), native_git.to_string_lossy().to_string());

        // Prepare warm caches declared in `layr.toml` natively on host + ManagedLink inside FUSE!
        let mut baseline_mtime = now_unix().saturating_sub(3);
        let mut fuse_bump_paths: Vec<String> = Vec::new();
        let mut fuse_fail_closed = false;
        if let Some(ref main_oid) = main_head {
            if let Ok(Some(commit)) = repo.get_commit(main_oid) {
                baseline_mtime = commit.timestamp.min(baseline_mtime);
                if let Ok(files) = repo.read_commit_files(&commit) {
                    if let Some(toml_file) = files.get("layr.toml") {
                        if let Ok(rcfg) = std::str::from_utf8(&toml_file.bytes)
                            .ok()
                            .and_then(|s| toml::from_str::<RepoConfig>(s).ok())
                            .ok_or(())
                        {
                            for (cname, decl) in &rcfg.caches {
                                let native_cache = layr_cache::cache_native_dir(
                                    &repo.project_dir,
                                    &name,
                                    cname,
                                    &decl.path,
                                );
                                fs::create_dir_all(&native_cache)?;
                                let plat = layr_cache::PlatformKey::for_adapter(&decl.adapter);
                                if let Ok(Some(warm)) =
                                    layr_cache::CacheManager::find_warm_cache(&repo, main_oid, cname, &plat)
                                {
                                    let unpacked = repo
                                        .project_dir
                                        .join("caches/_unpacked")
                                        .join(warm.tree_id.to_hex());
                                    if !unpacked.is_dir() {
                                        let tmp = repo.project_dir.join("caches/_unpacked").join(
                                            format!(".tmp-{}", uuid::Uuid::now_v7().simple()),
                                        );
                                        let _ = repo.pool.checkout_cache_tree(&warm.tree_id, &tmp);
                                        let _ = fs::rename(&tmp, &unpacked);
                                    }
                                    if unpacked.is_dir() {
                                        let _ = layr_objects::reflink_dir(&unpacked, &native_cache);
                                        let adapter = layr_cache::adapter_for_name(&decl.adapter);
                                        let origin = layr_cache::CacheOriginMeta::load(&native_cache)
                                            .ok()
                                            .flatten();
                                        let rctx = layr_cache::RelocateContext {
                                            old_root: origin
                                                .as_ref()
                                                .and_then(|o| o.origin_root.as_deref())
                                                .map(PathBuf::from),
                                            new_root: mount_point.clone(),
                                            cache_dir: native_cache.clone(),
                                            cache_rel_path: decl.path.clone(),
                                            baseline_mtime: origin
                                                .as_ref()
                                                .map(|o| o.baseline_mtime)
                                                .unwrap_or(warm.baseline_mtime),
                                        };
                                        match adapter.relocate(&rctx) {
                                            Ok(rep) => {
                                                let eff = rep.baseline_mtime.unwrap_or_else(|| {
                                                    layr_cache::clamp_baseline_mtime(warm.baseline_mtime)
                                                });
                                                // Lower-layer unchanged files get `eff - 1` (< cache baseline)
                                                baseline_mtime = eff.saturating_sub(1);
                                                if warm.commit_oid != *main_oid
                                                    && matches!(
                                                        decl.adapter.to_ascii_lowercase().as_str(),
                                                        "cargo" | "rust" | "ninja" | "gn"
                                                    )
                                                {
                                                    match layr_cache::diff_commit_changed_paths(
                                                        &repo,
                                                        &warm.commit_oid,
                                                        main_oid,
                                                    ) {
                                                        Ok(Some((_unchanged, changed))) => {
                                                            fuse_bump_paths.extend(changed);
                                                        }
                                                        _ => {
                                                            fuse_fail_closed = true;
                                                        }
                                                    }
                                                }
                                            }
                                            Err(_) => {
                                                let _ = fs::remove_dir_all(&native_cache);
                                                let _ = fs::create_dir_all(&native_cache);
                                            }
                                        }
                                    }
                                }
                                managed_links.insert(
                                    decl.path.clone(),
                                    native_cache.to_string_lossy().to_string(),
                                );
                            }
                        }
                    }
                }
            }
        }
        if fuse_fail_closed {
            // Fail closed: lower-layer files appear newer than clamped cache baseline
            baseline_mtime = now_unix();
        }

        let unlanded = layer_heads
            .get("main")
            .map(|h| repo.unlanded_paths_against_ref("refs/heads/main", h))
            .unwrap_or_default();
        let line = layr_core::LineRecord {
            name: name.clone(),
            path: mount_point.to_string_lossy().to_string(),
            mount_kind: "fuse".to_string(),
            layer_heads: layer_heads.clone(),
            active_epoch: 0,
            attached_ref: None,
            change_id: layr_core::new_change_id(),
            dirty_paths: Vec::new(),
            unlanded_paths: unlanded,
            created_at: now_unix(),
        };
        repo.db.write(|tx| {
            tx.execute(
                "INSERT INTO lines(name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, unlanded_paths_json, created_at)
                 VALUES(?1, ?2, ?3, ?4, 0, NULL, ?5, '[]', ?6, ?7)",
                rusqlite::params![
                    line.name,
                    line.path,
                    line.mount_kind,
                    serde_json::to_string(&line.layer_heads)?,
                    line.change_id,
                    serde_json::to_string(&line.unlanded_paths)?,
                    line.created_at,
                ],
            )?;
            Ok(())
        })?;

        let mreq = MountLineRequest {
            project: repo.project.clone(),
            line_name: name.clone(),
            mount_point: line.path.clone(),
            state_dir: state_dir.to_string_lossy().to_string(),
            baseline_mtime,
            managed_links,
            layer_heads,
            use_uring: true,
            write_policy: write_policy.clone(),
        };
        host_try_mount_line(&ctx.home, &mreq)?;

        // For ancestor-inherited warm caches in FUSE3, bump mtime ONLY on paths changed
        // between the warm ancestor and this commit so Cargo/Ninja never false-Fresh.
        if !fuse_fail_closed && !fuse_bump_paths.is_empty() {
            let bump_ts = std::time::UNIX_EPOCH
                + std::time::Duration::from_secs(now_unix().max(baseline_mtime + 3) as u64);
            for rel in &fuse_bump_paths {
                let p = mount_point.join(rel);
                if let Ok(f) = fs::OpenOptions::new().write(true).open(&p) {
                    let _ = f.set_modified(bump_ts);
                }
            }
        }

        if ctx.json {
            println!("{}", serde_json::to_string(&line)?);
        } else {
            println!("Created live FUSE3 line '{}' at {}", line.name, line.path);
        }
        return Ok(());
    }

    let line = repo.line_new_with_options(&name, from.as_deref(), attach_path.as_deref(), !no_private)?;
    // Materialize warm caches declared in layr.toml automatically!
    let rcfg = RepoConfig::load(Path::new(&line.path)).unwrap_or_default();
    if let Some(head_oid) = line.layer_heads.get("main") {
        for (_cname, decl) in &rcfg.caches {
            let _ = layr_cache::CacheManager::materialize_into_line(&repo, &name, decl, head_oid);
        }
    }
    // Keep macOS FSKit project manifest up to date when running on macOS
    if cfg!(target_os = "macos") {
        let state_dir = repo.project_dir.join("vfs-state").join(&name);
        let _ = crate::host_vfs::write_macos_fskit_manifest(
            &ctx.home,
            &MountLineRequest {
                project: repo.project.clone(),
                line_name: name.clone(),
                mount_point: line.path.clone(),
                state_dir: state_dir.to_string_lossy().to_string(),
                baseline_mtime: now_unix(),
                managed_links: BTreeMap::new(),
                layer_heads: line.layer_heads.clone(),
                use_uring: false,
                write_policy,
            },
        );
    }
    if ctx.json {
        println!("{}", serde_json::to_string(&line)?);
    } else {
        println!("Created line '{}' at {}", line.name, line.path);
    }
    Ok(())
}

pub fn cmd_line_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let lines = repo.list_lines()?;
    if ctx.json {
        println!("{}", serde_json::to_string(&lines)?);
        return Ok(());
    }
    for l in lines {
        let head = l
            .layer_heads
            .get("main")
            .map(|h| short_oid(h))
            .unwrap_or_else(|| "empty".into());
        println!(
            "{:<18} {:<10} dirty={:<3} {}",
            l.name,
            head,
            l.dirty_paths.len(),
            l.path
        );
    }
    Ok(())
}

pub fn cmd_line_delete(ctx: &CliCtx, name: String, force: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    let _ = host_try_unmount_line(&ctx.home, &repo.project, &name);
    repo.line_delete(&name, force)?;
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({ "closed": name, "force": force }));
    }
    println!("Deleted line '{name}'");
    Ok(())
}

pub fn cmd_line_fork(ctx: &CliCtx, dst: String, from_line: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let src = from_line.unwrap_or_else(|| ctx.active_line());

    if let Some(src_line) = repo.get_line(&src)? {
        if src_line.mount_kind == "fuse"
            && host_health(&ctx.home)
                .map(|h| h.vfs_backend.starts_with("linux-fuse3"))
                .unwrap_or(false)
        {
            let dst_mount = repo.project_dir.join("lines").join(&dst);
            let dst_state = repo.project_dir.join("vfs-state").join(&dst);
            let dst_git = repo.project_dir.join("git").join(format!("{dst}.git"));
            fs::create_dir_all(&dst_mount)?;
            fs::create_dir_all(&dst_state)?;
            fs::create_dir_all(&dst_git)?;
            let mut dst_links = BTreeMap::new();
            dst_links.insert(".git".to_string(), dst_git.to_string_lossy().to_string());

            let req = ForkLineRequest {
                project: repo.project.clone(),
                src_line: src.clone(),
                dst_line: dst.clone(),
                dst_mount_point: dst_mount.to_string_lossy().to_string(),
                dst_state_dir: dst_state.to_string_lossy().to_string(),
                dst_managed_links: dst_links,
            };
            if host_try_fork(&ctx.home, &req)? {
                let forked = layr_core::LineRecord {
                    name: dst.clone(),
                    path: dst_mount.to_string_lossy().to_string(),
                    mount_kind: "fuse".to_string(),
                    layer_heads: src_line.layer_heads,
                    active_epoch: 0,
                    attached_ref: None,
                    change_id: layr_core::new_change_id(),
                    dirty_paths: Vec::new(),
                    unlanded_paths: src_line.unlanded_paths.clone(),
                    created_at: now_unix(),
                };
                repo.db.write(|tx| {
                    tx.execute(
                        "INSERT INTO lines(name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, unlanded_paths_json, created_at)
                         VALUES(?1, ?2, 'fuse', ?3, 0, NULL, ?4, '[]', ?5, ?6)",
                        rusqlite::params![
                            forked.name,
                            forked.path,
                            serde_json::to_string(&forked.layer_heads)?,
                            forked.change_id,
                            serde_json::to_string(&forked.unlanded_paths)?,
                            forked.created_at,
                        ],
                    )?;
                    Ok(())
                })?;
                if ctx.json {
                    println!("{}", serde_json::to_string(&forked)?);
                } else {
                    println!("Forked live FUSE3 line '{src}' -> '{}' at {}", forked.name, forked.path);
                }
                return Ok(());
            }
        }
    }

    let forked = repo.line_fork(&src, &dst)?;
    if ctx.json {
        println!("{}", serde_json::to_string(&forked)?);
    } else {
        println!("Forked line '{src}' -> '{}' at {}", forked.name, forked.path);
    }
    Ok(())
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct CliCheckpointMeta {
    epoch: u32,
    created_at: i64,
    label: Option<String>,
    deleted_paths: Vec<String>,
}

fn load_cli_checkpoints(dir: &Path) -> Vec<CliCheckpointMeta> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path().join(".checkpoint.json");
            if let Ok(raw) = fs::read_to_string(&p) {
                if let Ok(m) = serde_json::from_str::<CliCheckpointMeta>(&raw) {
                    out.push(m);
                }
            }
        }
    }
    out.sort_by_key(|m| m.epoch);
    out
}

pub fn cmd_checkpoint_save(ctx: &CliCtx, message: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line_name = ctx.active_line();
    let line = repo
        .get_line(&line_name)?
        .ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
    // 1-ms stacked VFS checkpoint when live-mounted via `layr2 host`!
    if line.mount_kind == "fuse" {
        let label = message.clone().unwrap_or_default();
        if let Some(epoch) = host_try_checkpoint(&ctx.home, &repo.project, &line_name, &label) {
            repo.db.write(|tx| {
                tx.execute(
                    "UPDATE lines SET active_epoch = ?1 WHERE name = ?2",
                    rusqlite::params![epoch as i64, line_name],
                )?;
                Ok(())
            })?;
            if ctx.json {
                println!("{}", serde_json::json!({ "epoch": epoch, "live_vfs": true }));
            } else {
                println!("Saved 1-ms VFS checkpoint epoch {epoch} for live line '{line_name}'");
            }
            return Ok(());
        }
    }
    let ckpt_root = repo.project_dir.join("checkpoints").join(&line_name);
    fs::create_dir_all(&ckpt_root)?;
    let existing = load_cli_checkpoints(&ckpt_root);
    let next_epoch = existing.last().map(|m| m.epoch + 1).unwrap_or(1);
    let epoch_dir = ckpt_root.join(format!("e_{next_epoch}"));
    fs::create_dir_all(&epoch_dir)?;

    let root = PathBuf::from(&line.path);
    let st = repo.status(&line_name)?;
    let mut deleted_paths = Vec::new();
    for items in st.changes_by_layer.values() {
        for entry in items {
            if entry.kind == FileChangeKind::Deleted {
                deleted_paths.push(entry.path.clone());
                continue;
            }
            let src = root.join(&entry.path);
            let dst = epoch_dir.join(&entry.path);
            if let Ok(meta) = fs::symlink_metadata(&src) {
                if let Some(p) = dst.parent() {
                    fs::create_dir_all(p)?;
                }
                if meta.file_type().is_symlink() {
                    #[cfg(unix)]
                    {
                        let target = fs::read_link(&src)?;
                        let _ = fs::remove_file(&dst);
                        std::os::unix::fs::symlink(target, &dst)?;
                    }
                } else if meta.is_file() {
                    layr_objects::reflink_file(&src, &dst)?;
                }
            }
        }
    }
    let meta = CliCheckpointMeta {
        epoch: next_epoch,
        created_at: now_unix(),
        label: message,
        deleted_paths,
    };
    fs::write(epoch_dir.join(".checkpoint.json"), serde_json::to_vec_pretty(&meta)?)?;
    repo.db.write(|tx| {
        tx.execute(
            "UPDATE lines SET active_epoch = ?1 WHERE name = ?2",
            rusqlite::params![next_epoch as i64, line_name],
        )?;
        Ok(())
    })?;
    if ctx.json {
        println!("{}", serde_json::to_string(&meta)?);
    } else {
        println!(
            "Saved checkpoint epoch {} for line '{}'{}",
            meta.epoch,
            line_name,
            meta.label.as_deref().map(|l| format!(" ({l})")).unwrap_or_default()
        );
    }
    Ok(())
}

pub fn cmd_checkpoint_rollback(ctx: &CliCtx, epoch: Option<u32>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line_name = ctx.active_line();
    let line = repo
        .get_line(&line_name)?
        .ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
    if line.mount_kind == "fuse" {
        if let Some(target) = host_try_rollback(
            &ctx.home,
            &repo.project,
            &line_name,
            epoch.map(u64::from),
        ) {
            repo.db.write(|tx| {
                tx.execute(
                    "UPDATE lines SET active_epoch = ?1 WHERE name = ?2",
                    rusqlite::params![target as i64, line_name],
                )?;
                Ok(())
            })?;
            if ctx.json {
                return ctx.emit_json(&serde_json::json!({ "line": line_name, "epoch": target, "vfs": "fuse" }));
            }
            println!("Rolled back live VFS line '{line_name}' to checkpoint epoch {target}");
            return Ok(());
        }
    }
    let ckpt_root = repo.project_dir.join("checkpoints").join(&line_name);
    let list = load_cli_checkpoints(&ckpt_root);
    let target = match epoch {
        Some(e) => e,
        None => list
            .last()
            .map(|m| m.epoch)
            .ok_or_else(|| anyhow!("no checkpoints saved for line '{line_name}'"))?,
    };
    let meta = list
        .iter()
        .find(|m| m.epoch == target)
        .ok_or_else(|| anyhow!("checkpoint epoch {target} not found"))?;
    let epoch_dir = ckpt_root.join(format!("e_{target}"));

    // Re-materialize base layers then overlay exact checkpoint snapshot files
    repo.materialize_line_layers(&line)?;
    let root = PathBuf::from(&line.path);
    copy_overlay_dir(&epoch_dir, &root)?;
    for rel in &meta.deleted_paths {
        let _ = fs::remove_file(root.join(rel));
    }
    repo.db.write(|tx| {
        tx.execute(
            "UPDATE lines SET active_epoch = ?1 WHERE name = ?2",
            rusqlite::params![target as i64, line_name],
        )?;
        Ok(())
    })?;
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({ "line": line_name, "epoch": target }));
    }
    println!("Rolled back line '{line_name}' to checkpoint epoch {target}");
    Ok(())
}

pub fn cmd_checkpoint_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line_name = ctx.active_line();
    let ckpt_root = repo.project_dir.join("checkpoints").join(&line_name);
    let list = load_cli_checkpoints(&ckpt_root);
    if ctx.json {
        return ctx.emit_json(&list);
    }
    if list.is_empty() {
        println!("(no checkpoints for line '{line_name}')");
        return Ok(());
    }
    for m in list {
        println!(
            "epoch {:>3}  ts={}  {}",
            m.epoch,
            m.created_at,
            m.label.as_deref().unwrap_or("")
        );
    }
    Ok(())
}

fn copy_overlay_dir(src: &Path, dst: &Path) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let fname = entry.file_name();
        if fname == ".checkpoint.json" || fname == ".epoch.json" || fname == ".tombstones" {
            continue;
        }
        let sp = entry.path();
        let dp = dst.join(&fname);
        let meta = fs::symlink_metadata(&sp)?;
        if meta.file_type().is_symlink() {
            if let Some(p) = dp.parent() {
                fs::create_dir_all(p)?;
            }
            #[cfg(unix)]
            {
                let target = fs::read_link(&sp)?;
                let _ = fs::remove_file(&dp);
                std::os::unix::fs::symlink(target, &dp)?;
            }
        } else if meta.is_dir() {
            fs::create_dir_all(&dp)?;
            copy_overlay_dir(&sp, &dp)?;
        } else if meta.is_file() {
            if let Some(p) = dp.parent() {
                fs::create_dir_all(p)?;
            }
            layr_objects::reflink_file(&sp, &dp)?;
        }
    }
    Ok(())
}

pub fn cmd_ref_set(ctx: &CliCtx, name: String, rev: String, layer: String, immutable: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let oid = repo
        .resolve_single_rev(Some(&line), &layer, &rev)?
        .ok_or_else(|| anyhow!("cannot resolve '{rev}'"))?;
    if layer == "main" {
        repo.ensure_ref_admits_commit(&name, &oid)?;
    }
    repo.set_ref(&layer, &name, &oid, immutable)?;
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({ "layer": layer, "name": name, "oid": oid, "immutable": immutable }));
    }
    println!("Set {layer}:{name} -> {}", short_oid(&oid));
    Ok(())
}

pub fn cmd_ref_list(ctx: &CliCtx, layer: Option<String>, prefix: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let refs = repo.list_refs(layer.as_deref(), prefix.as_deref())?;
    if ctx.json {
        println!("{}", serde_json::to_string(&refs)?);
        return Ok(());
    }
    for r in refs {
        let imm = if r.immutable { " [immutable]" } else { "" };
        println!("{:<10} {:<32} {}{}", r.layer, r.name, short_oid(&r.target_oid), imm);
    }
    Ok(())
}

pub fn cmd_ref_delete(ctx: &CliCtx, name: String, layer: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    repo.delete_ref(&layer, &name)?;
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({ "deleted": true, "layer": layer, "name": name }));
    }
    println!("Deleted {layer}:{name}");
    Ok(())
}

pub fn cmd_tag(ctx: &CliCtx, name: Option<String>, rev: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    if let Some(tag_name) = name {
        let line = ctx.active_line();
        let target = rev.unwrap_or_else(|| "@".to_string());
        let oid = repo
            .resolve_single_rev(Some(&line), "main", &target)?
            .ok_or_else(|| anyhow!("cannot resolve '{target}'"))?;
        let full = if tag_name.starts_with("refs/tags/") {
            tag_name
        } else {
            format!("refs/tags/{tag_name}")
        };
        repo.set_ref("main", &full, &oid, true)?;
        if ctx.json {
            return ctx.emit_json(&serde_json::json!({ "tag": full, "oid": oid }));
        }
        println!("Tagged {full} -> {}", short_oid(&oid));
    } else {
        cmd_ref_list(ctx, Some("main".into()), Some("refs/tags/".into()))?;
    }
    Ok(())
}

pub fn cmd_layer_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let _ = repo.sync_declared_layers_from_config(None);
    let layers = repo.list_layers()?;
    if ctx.json {
        println!("{}", serde_json::to_string(&layers)?);
        return Ok(());
    }
    let rcfg = repo.load_repo_config().unwrap_or_default();
    for l in layers {
        let extra = match (&l.visibility, &l.remote_url) {
            (layr_core::LayerVisibility::Git, Some(url)) => format!("remote={url}"),
            (layr_core::LayerVisibility::Git, None) => "remote=(local)".to_string(),
            (layr_core::LayerVisibility::Private, _) => format!("peers={}", l.wrapped_keys.len()),
            (layr_core::LayerVisibility::Asset, _) => {
                let cap = rcfg
                    .layers
                    .get(&l.name)
                    .and_then(|d| d.max_cache_gb)
                    .map(|gb| format!(" max_cache_gb={gb}GiB"))
                    .unwrap_or_default();
                format!("peers={}{cap}", l.wrapped_keys.len())
            }
            (layr_core::LayerVisibility::Public, _) => "base".to_string(),
        };
        println!(
            "{:<14} {:<10} paths={:?} {}",
            l.name,
            l.visibility.as_str(),
            l.paths,
            extra
        );
    }
    Ok(())
}

pub fn cmd_layer_create(
    ctx: &CliCtx,
    name: String,
    paths: Vec<String>,
    remote: Option<String>,
    visibility: Option<String>,
    from_git: Option<PathBuf>,
    max_cache_gb: Option<u64>,
) -> Result<()> {
    let repo = ctx.open_repo()?;
    let vis = match visibility.as_deref() {
        Some("git") => "git",
        Some("private") => "private",
        Some("asset") => "asset",
        Some(other) => {
            bail!("invalid layer visibility '{other}' (expected 'git', 'private', or 'asset')")
        }
        None => {
            if remote.is_some() || from_git.is_some() {
                "git"
            } else {
                "private"
            }
        }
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
        "git" => {
            if let Some(git_path) = from_git {
                let (rec, tip) = repo.import_git_layer(&name, paths, &git_path, remote)?;
                (rec, Some(tip))
            } else {
                (repo.create_git_layer(&name, paths, remote)?, None)
            }
        }
        "asset" => (repo.create_asset_layer(&name, paths, max_cache_gb)?, None),
        _ => (repo.create_private_layer(&name, paths)?, None),
    };

    if ctx.json {
        println!("{}", serde_json::to_string(&l)?);
    } else if l.visibility == layr_core::LayerVisibility::Git {
        if let Some(tip) = imported_tip {
            println!(
                "Created git-backed access layer '{}' (imported tip={}, paths={:?}, remote={})",
                l.name,
                short_oid(&tip),
                l.paths,
                l.remote_url.as_deref().unwrap_or("(none)")
            );
        } else {
            println!(
                "Created git-backed access layer '{}' (paths={:?}, remote={})",
                l.name,
                l.paths,
                l.remote_url.as_deref().unwrap_or("(none)")
            );
        }
    } else if l.visibility == layr_core::LayerVisibility::Asset {
        let cap = max_cache_gb
            .map(|gb| format!(", max_cache_gb={gb}GiB"))
            .unwrap_or_default();
        println!("Created E2EE asset layer '{}' (paths={:?}{cap})", l.name, l.paths);
    } else {
        println!("Created encrypted layer '{}' (paths={:?})", l.name, l.paths);
    }
    Ok(())
}

pub fn cmd_layer_pin(ctx: &CliCtx, layer: String, path_glob: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let pin = repo.pin_layer_path(&layer, &path_glob)?;
    if ctx.json {
        println!("{}", serde_json::to_string(&pin)?);
    } else {
        println!("Pinned '{}' in layer '{}'", pin.path_glob, pin.layer);
    }
    Ok(())
}

pub fn cmd_layer_unpin(ctx: &CliCtx, layer: String, path_glob: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let removed = repo.unpin_layer_path(&layer, &path_glob)?;
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({ "layer": layer, "path_glob": path_glob, "removed": removed })
        );
    } else if removed {
        println!("Unpinned '{}' from layer '{}'", path_glob, layer);
    } else {
        println!("Pin '{}' not found in layer '{}'", path_glob, layer);
    }
    Ok(())
}

pub fn cmd_layer_pins(ctx: &CliCtx, layer: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let pins = repo.list_layer_pins(layer.as_deref())?;
    if ctx.json {
        println!("{}", serde_json::to_string(&pins)?);
        return Ok(());
    }
    if pins.is_empty() {
        println!("(no layer pins configured)");
        return Ok(());
    }
    for p in pins {
        println!("{:<14} {}", p.layer, p.path_glob);
    }
    Ok(())
}

pub fn cmd_layer_grant(ctx: &CliCtx, layer_name: String, peer_id: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let peer = layr_net::find_peer_in_home(&ctx.home, Some(&repo.project), &peer_id)?
        .ok_or_else(|| anyhow!("peer '{peer_id}' not found in local peers DB"))?;
    let box_pub = layr_net::decode_box_public(&peer.pub_box)?;
    repo.grant_layer_to_peer(&layer_name, &peer.peer_id, &box_pub)?;
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({ "layer": layer_name, "peer_id": peer.peer_id, "peer_name": peer.name }));
    }
    println!("Granted layer '{layer_name}' to peer '{}' ({})", peer.name, peer.peer_id);
    Ok(())
}

pub fn cmd_watch(ctx: &CliCtx, once: bool, interval_ms: u64) -> Result<()> {
    let repo = ctx.open_repo()?;
    loop {
        let lines = repo.list_lines()?;
        let mut by_path: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for l in &lines {
            if let Ok(st) = repo.status(&l.name) {
                for items in st.changes_by_layer.values() {
                    for e in items {
                        by_path.entry(e.path.clone()).or_default().push(l.name.clone());
                    }
                }
            }
        }
        let overlaps: BTreeMap<String, Vec<String>> = by_path
            .into_iter()
            .filter(|(_, ls)| ls.len() > 1)
            .collect();
        if ctx.json {
            println!("{}", serde_json::to_string(&overlaps)?);
        } else if overlaps.is_empty() {
            println!("[watch] {} lines clean / zero overlaps", lines.len());
        } else {
            println!("[watch] {} overlapping path(s):", overlaps.len());
            for (p, ls) in &overlaps {
                println!("  ! {p}  ({})", ls.join(", "));
            }
        }
        if once {
            break;
        }
        thread::sleep(Duration::from_millis(interval_ms.max(250)));
    }
    Ok(())
}

/// Git `core.fsmonitor` v2 protocol hook (`ADR-0005`):
/// prints `<new_token>\0<changed_path_1>\0<changed_path_2>\0` to stdout.
pub fn cmd_fsmonitor(ctx: &CliCtx, _version: u32, token: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let mut out = io::stdout().lock();
    // O(dirty) microsecond query straight from live LayrFS `FsMonitorLog` when mounted!
    if let Some(live) = host_try_fsmonitor(&ctx.home, &repo.project, &line, &token) {
        write!(out, "{}\0", live.token)?;
        for p in live.paths {
            write!(out, "{p}\0")?;
        }
        out.flush()?;
        return Ok(());
    }
    let st = repo.status(&line)?;
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    write!(out, "{now_ns}\0")?;
    for items in st.changes_by_layer.values() {
        for e in items {
            write!(out, "{}\0", e.path)?;
        }
    }
    out.flush()?;
    Ok(())
}

/// Resolve a revset (`@`, `main`, commit prefix, etc.) to its canonical commit OID.
pub fn cmd_rev_parse(ctx: &CliCtx, rev: String, layer: String, short: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let normalized = if rev == "HEAD" || rev == "head" { "@" } else { rev.as_str() };
    let oid = repo
        .resolve_single_rev(Some(&line), &layer, normalized)?
        .ok_or_else(|| anyhow!("cannot resolve revision '{rev}' on layer '{layer}'"))?;
    let shown = if short { short_oid(&oid) } else { oid };
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "rev": rev,
                "layer": layer,
                "oid": shown,
            }))?
        );
    } else {
        println!("{shown}");
    }
    Ok(())
}

pub fn cmd_config_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line_path = repo.get_line(&ctx.active_line())?.map(|l| PathBuf::from(l.path));
    let cfg = repo.load_effective_config(line_path.as_deref())?;
    if ctx.json {
        println!("{}", serde_json::to_string(&cfg)?);
        return Ok(());
    }
    for (name, c) in &cfg.checks {
        println!("check.{name}={}", c.command);
    }
    for (branch, p) in &cfg.protect {
        println!(
            "protect.{branch}=checks:{:?},require_approval:{}",
            p.checks, p.require_approval
        );
    }
    for (name, cache) in &cfg.caches {
        println!(
            "cache.{name}=path:{},adapter:{},history:{},limit_gb:{}",
            cache.path, cache.adapter, cache.history, cache.limit_gb
        );
    }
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
    if ctx.json {
        println!("{}", serde_json::to_string(&serde_json::json!({ "key": key, "value": value }))?);
    } else {
        println!("{value}");
    }
    Ok(())
}

pub fn cmd_config_get(ctx: &CliCtx, key: String) -> Result<()> {
    if let Some(field) = author_config_field(&key) {
        let (name, email) = layr_core::GlobalConfig::load_or_init(&ctx.home)?.commit_identity();
        let value = if field == "name" { name } else { email };
        return print_config_value(ctx, &key, &value);
    }
    let repo = ctx.open_repo()?;
    let line_path = repo.get_line(&ctx.active_line())?.map(|l| PathBuf::from(l.path));
    let cfg = repo.load_effective_config(line_path.as_deref())?;
    let value = if let Some(name) = key.strip_prefix("check.") {
        cfg.checks
            .get(name)
            .map(|c| c.command.clone())
            .ok_or_else(|| anyhow!("config key '{key}' not found"))?
    } else if let Some(branch) = key.strip_prefix("protect.") {
        let p = cfg
            .protect
            .get(branch)
            .ok_or_else(|| anyhow!("config key '{key}' not found"))?;
        serde_json::to_string(p)?
    } else if let Some(name) = key.strip_prefix("cache.") {
        let c = cfg
            .caches
            .get(name)
            .ok_or_else(|| anyhow!("config key '{key}' not found"))?;
        serde_json::to_string(c)?
    } else {
        bail!("unsupported config key '{key}' (use check.<name>, protect.<ref>, cache.<name>, user.name, or user.email)");
    };
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({ "key": key, "value": value }))?
        );
    } else {
        println!("{value}");
    }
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
        if ctx.json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({ "ok": true, "key": key, "value": value }))?
            );
        } else {
            println!("Set {key} = {value}");
        }
        return Ok(());
    }
    let repo = ctx.open_repo()?;
    let mut cfg = repo.load_repo_config()?;
    if let Some(name) = key.strip_prefix("check.") {
        let entry = cfg
            .checks
            .entry(name.to_string())
            .or_insert_with(|| layr_core::CheckDecl {
                command: String::new(),
                save_caches: false,
                peer: None,
                inputs: Vec::new(),
            });
        entry.command = value.clone();
    } else {
        bail!("unsupported config set key '{key}' (supports check.<name>, user.name, user.email)");
    }
    repo.save_repo_config(&cfg)?;
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({ "ok": true, "key": key, "value": value }))?
        );
    } else {
        println!("Set {key} = {value}");
    }
    Ok(())
}

/// Inspect a local Git working tree before/after `--from-git` import to surface uncommitted
/// changes and non-build-cache gitignored paths that are NOT copied by Git history import.
fn scan_git_working_tree_unimported(git_src: &Path) -> (Vec<String>, Vec<String>) {
    let Ok(out) = std::process::Command::new("git")
        .arg("-C")
        .arg(git_src)
        .args(["status", "--porcelain", "--ignored=matching", "-uall"])
        .output()
    else {
        return (Vec::new(), Vec::new());
    };
    if !out.status.success() {
        return (Vec::new(), Vec::new());
    }
    const IGNORED_NOISE: &[&str] = &[
        ".DS_Store",
        "target",
        "node_modules",
        ".venv",
        "venv",
        "__pycache__",
        ".pytest_cache",
        ".mypy_cache",
        "dist",
        "build",
        ".next",
        ".turbo",
    ];
    let mut uncommitted = Vec::new();
    let mut gitignored = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if line.len() < 4 {
            continue;
        }
        let code = &line[..2];
        let path = line[3..].trim().trim_matches('"').to_string();
        if path.is_empty() {
            continue;
        }
        let top = path.trim_end_matches('/').split('/').next().unwrap_or("");
        if code == "!!" {
            if IGNORED_NOISE.contains(&top) || path.ends_with("/.DS_Store") {
                continue;
            }
            gitignored.push(path);
        } else {
            if path == ".DS_Store" || path.ends_with("/.DS_Store") {
                continue;
            }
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
