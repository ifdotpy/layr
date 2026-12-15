use crate::context::CliCtx;
use crate::host_vfs::{
    host_health, host_try_fsmonitor, host_try_mount_line, host_try_unmount_line, MountLineRequest,
};
use anyhow::{anyhow, bail, Result};
use layr_cache::{ActionCache, CacheManager, RustcActionCache, TestCache};
use layr_collab::{
    add_comment, add_review, attach_release_files, attach_screenshot, get_change,
    list_attachments, list_changes, open_change_with_expect, queue_change_with_expect,
    set_change_status, ChangeStatus,
};
use layr_core::{short_oid, Repo, RepoConfig};
use layr_run::{
    bisect, drain_merge_queue, drain_merge_queue_speculative, resolve_lease_mode,
    RunHost, RunSpec, SandboxPolicy, SpeculativeQueueOptions,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct FuseHost;

impl RunHost for FuseHost {
    fn mount(&self, repo: &Repo, line: &layr_core::LineRecord, warm: &mut layr_cache::FuseWarmCaches) -> Result<()> {
        if !host_try_mount_line(&repo.home, &MountLineRequest {
            project: repo.project.clone(), line_name: line.name.clone(), mount_point: line.path.clone(),
            state_dir: repo.project_dir.join("vfs-state").join(&line.name).to_string_lossy().into_owned(),
            baseline_mtime: warm.baseline_mtime, managed_links: std::mem::take(&mut warm.managed_links),
            layer_heads: line.layer_heads.clone(), use_uring: true, write_policy: Default::default(),
        })? { bail!("layr host unavailable; refusing to execute run in unmounted FUSE workspace"); }
        Ok(())
    }

    fn live(&self, repo: &Repo, id: &str) -> bool {
        host_try_fsmonitor(&repo.home, &repo.project, id, "0").is_some()
    }

    fn unmount(&self, repo: &Repo, id: &str) -> bool {
        host_try_unmount_line(&repo.home, &repo.project, id).unwrap_or(false)
    }
}

pub(crate) fn run_host(repo: &Repo) -> Option<&'static dyn RunHost> {
    host_health(&repo.home).filter(|h| h.vfs_backend.starts_with("linux-fuse3")).map(|_| &FuseHost as &dyn RunHost)
}

pub(crate) fn run_spec(ctx: &CliCtx, opts: crate::cmd_surface::UnifiedRunOptions) -> Result<RunSpec> {
    Ok(RunSpec {
        work: opts.work, rev: opts.rev.unwrap_or_else(|| "@".into()), line_context: Some(ctx.active_line()), command: opts.command,
        check_name: opts.check, on_peer: opts.on_peer, save_caches: opts.save_caches, keep_workspace: opts.keep,
        sandbox: SandboxPolicy {
            enabled: opts.sandbox, no_private: opts.no_private, no_network: opts.no_net, ..Default::default()
        },
        lease: resolve_lease_mode(opts.exclusive, opts.slots, opts.no_lease)?,
        ..Default::default()
    })
}

pub fn execute_run(ctx: &CliCtx, repo: &Repo, opts: crate::cmd_surface::UnifiedRunOptions, job: Option<std::sync::Arc<layr_run::Job>>) -> Result<(layr_run::RunResult, Option<String>)> {
    let host = run_host(repo);
    let freeze_on_fail = opts.freeze_on_fail;
    let remote = opts.remote.clone();
    let state_id = std::cell::OnceCell::new();
    let freeze = |root: &Path, spec: &RunSpec, code, managed: &BTreeMap<PathBuf, (PathBuf, i64)>| {
        let capture = layr_node::DebugFreezeSpec {
            project: repo.project.clone(), pod_id: None, node_socket: None,
            capture_dir: Some(root.into()), workspace: Some(root.into()),
            command: Some(spec.command.join(" ")), exit_code: Some(code),
            notes: Some("Captured failed run before cleanup".into()), remote_url: remote.clone(),
        };
        match layr_node::debug::debug_freeze_with_managed(&repo.home, &repo.pool, &capture, managed) {
            Ok(rep) => { let _ = state_id.set(rep.state_id); }
            Err(err) => eprintln!("warning: cannot freeze failed run: {err:#}"),
        }
    };
    let spec = RunSpec { job, ..run_spec(ctx, opts)? };
    let res = layr_run::run_with_host(repo, spec, host, freeze_on_fail.then_some(&freeze))?;
    if res.exit_code != 0 && freeze_on_fail && res.runner_peer != repo.global_cfg.peer.id {
        eprintln!("warning: remote run workspace unavailable for --freeze-on-fail");
    }
    Ok((res, state_id.into_inner()))
}

pub fn print_run(repo: &Repo, res: &layr_run::RunResult, state_id: Option<&str>) {
    if let Some(info) = &res.run {
        eprintln!("[{}] {}={} workspace={}{}", info.id, info.kind, short_oid(&info.tree), info.freshness,
            if info.cache_save_skipped { " cache publication skipped" } else { "" });
    }
    if res.skipped_unchanged {
        eprintln!(
            "[layr run] commit={} exit=0 SKIPPED_UNCHANGED (reused from {})",
            short_oid(&res.commit_oid),
            short_oid(res.reused_from_commit.as_deref().unwrap_or("")),
        );
        if let Some(ref att) = res.check_attachment_id {
            eprintln!("[layr run] signed check attachment: {att}");
        }
    } else {
        if let Some(id) = state_id { eprintln!("[layr run] frozen state_id={id}"); }
        if !res.stdout.is_empty() {
            print!("{}", res.stdout);
        }
        if !res.stderr.is_empty() {
            eprint!("{}", res.stderr);
        }
        let backend = if run_host(repo).is_some() && res.runner_peer == repo.global_cfg.peer.id { "/fuse3" } else { "" };
        eprintln!(
            "[layr run{backend}] commit={} peer={} exit={} duration={}ms caches_saved={}",
            short_oid(&res.commit_oid),
            res.runner_peer,
            res.exit_code,
            res.duration_ms,
            res.saved_caches.len()
        );
        if let Some(ref att) = res.check_attachment_id {
            eprintln!("[layr run] signed check attachment: {att}");
        }
        if let Some(ref ws) = res.workspace_path {
            eprintln!("[layr run] workspace kept at: {ws}");
        }
    }
}

pub fn execute_bisect(
    ctx: &CliCtx,
    good: &str,
    bad: &str,
    on_peer: Option<String>,
    command: Vec<String>,
) -> Result<layr_run::BisectResult> {
    let repo = ctx.open_repo()?;
    if command.is_empty() { bail!("bisect requires a test command after `--`"); }
    let line = ctx.active_line();
    let resolve = |rev: &str| repo.resolve_exact_rev(Some(&line), "main", rev);
    bisect(&repo, &resolve(good)?, &resolve(bad)?, command, on_peer)
}

pub fn execute_bisect_range(
    ctx: &CliCtx,
    range: &str,
    on_peer: Option<String>,
    command: Vec<String>,
) -> Result<layr_run::BisectResult> {
    let (good, bad) = range
        .split_once("..")
        .ok_or_else(|| anyhow!("--bisect expects `<good>..<bad>`, got '{range}'"))?;
    execute_bisect(ctx, good, bad, on_peer, command)
}

pub fn print_bisect(ctx: &CliCtx, res: &layr_run::BisectResult) -> Result<()> {
    if ctx.json {
        ctx.emit_json(res)?;
    } else {
        println!("First bad commit: {} (found in {} steps)", res.first_bad_oid, res.steps);
        for (oid, code) in &res.tested { println!("  {} -> exit {code}", short_oid(oid)); }
    }
    Ok(())
}

pub fn cmd_bisect(ctx: &CliCtx, good: String, bad: String, on_peer: Option<String>, command: Vec<String>) -> Result<()> {
    print_bisect(ctx, &execute_bisect(ctx, &good, &bad, on_peer, command)?)
}

pub fn cmd_change_open(
    ctx: &CliCtx,
    rev: String,
    target_ref: String,
    title: String,
    body: String,
    expect: Option<String>,
) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let oid = repo
        .resolve_single_rev(Some(&line), "main", &rev)?
        .ok_or_else(|| anyhow!("cannot resolve '{rev}'"))?;
    let ch = open_change_with_expect(&repo, &oid, &target_ref, expect.as_deref(), &title, &body)?;
    if ctx.json {
        ctx.emit_json(&ch)?;
    } else {
        println!("Opened change {} ({}) -> {}: {}", ch.id, short_oid(&ch.head_oid), ch.target_ref, ch.title);
    }
    Ok(())
}

pub fn cmd_change_list(ctx: &CliCtx, status: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let st = status.as_deref().map(ChangeStatus::from_str);
    let list = list_changes(&repo, st)?;
    if ctx.json {
        ctx.emit_json(&list)?;
        return Ok(());
    }
    for c in list {
        println!(
            "{}  [{:<6}]  {} -> {}  {}",
            c.id,
            c.status.as_str(),
            short_oid(&c.head_oid),
            c.target_ref,
            c.title
        );
    }
    Ok(())
}

pub fn cmd_change_show(ctx: &CliCtx, id: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let ch = get_change(&repo, &id)?.ok_or_else(|| anyhow!("change '{id}' not found"))?;
    let atts = list_attachments(&repo, Some("change"), Some(&ch.id), None)?;
    if ctx.json {
        println!("{}", serde_json::json!({ "change": ch, "attachments": atts }));
        return Ok(());
    }
    println!("Change:  {}", ch.id);
    println!("Status:  {}", ch.status.as_str());
    println!("Head:    {}", ch.head_oid);
    println!("Target:  {}", ch.target_ref);
    println!("Author:  {}", ch.author_peer);
    println!("Title:   {}", ch.title);
    if !ch.description.is_empty() {
        println!("\n{}", ch.description);
    }
    if !atts.is_empty() {
        println!("\nAttachments ({}):", atts.len());
        for a in atts {
            println!("  [{}] {} by {} -> {}", a.kind.as_str(), a.id, a.author_peer, a.payload);
        }
    }
    Ok(())
}

pub fn cmd_change_close(ctx: &CliCtx, id: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    set_change_status(&repo, &id, ChangeStatus::Closed, None)?;
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({ "id": id, "status": "closed" }));
    }
    println!("Closed change {id}");
    Ok(())
}

pub fn cmd_queue_add(ctx: &CliCtx, change_id: String, expect: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let ch = queue_change_with_expect(&repo, &change_id, expect.as_deref())?;
    if ctx.json {
        return ctx.emit_json(&ch);
    }
    println!("Queued change {} -> {}", ch.id, ch.target_ref);
    Ok(())
}

pub fn cmd_queue_list(ctx: &CliCtx) -> Result<()> {
    cmd_change_list(ctx, Some("queued".into()))
}

pub fn cmd_queue_run(
    ctx: &CliCtx,
    speculative: bool,
    max_parallel: usize,
    peers: Vec<String>,
) -> Result<()> {
    let repo = ctx.open_repo()?;
    let outcomes = if speculative {
        drain_merge_queue_speculative(
            &repo,
            SpeculativeQueueOptions {
                max_parallel,
                peers,
            },
        )?
    } else {
        drain_merge_queue(&repo)?
    };
    if ctx.json {
        ctx.emit_json(&outcomes)?;
        return Ok(());
    }
    if outcomes.is_empty() {
        println!("Merge queue empty.");
        return Ok(());
    }
    for o in outcomes {
        let status = if o.merged { "MERGED" } else { "BLOCKED" };
        println!(
            "{}  [{status}]  oid={}  warm_caches={}  {}",
            o.change_id,
            o.result_oid.as_deref().map(short_oid).unwrap_or_else(|| "-".into()),
            o.warm_caches_attached,
            o.reason
        );
        if o.merged {
            crate::cmd_vcs::print_union_merged(&o.union_merged);
        }
    }
    Ok(())
}

pub fn cmd_review(ctx: &CliCtx, change_id: String, verdict: String, body: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let att = add_review(&repo, &change_id, &verdict, &body)?;
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({
            "attachment_id": att.id,
            "change_id": change_id,
            "verdict": verdict,
        }));
    }
    println!("Recorded signed review {} (verdict={verdict}) on {change_id}", att.id);
    Ok(())
}

pub fn cmd_comment(ctx: &CliCtx, _target_kind: String, target_id: String, body: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let att = add_comment(&repo, &target_id, &body, None, None)?;
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({
            "attachment_id": att.id,
            "target_id": target_id,
        }));
    }
    println!("Recorded signed comment {} on {target_id}", att.id);
    Ok(())
}

pub fn cmd_release(ctx: &CliCtx, tag: String, rev: Option<String>, files: Vec<PathBuf>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let tag_ref = if tag.starts_with("refs/tags/") { tag } else { format!("refs/tags/{tag}") };
    if let Some(r) = rev {
        let oid = repo.resolve_single_rev(Some(&line), layr_core::MAIN_LAYER, &r)?.ok_or_else(|| anyhow!("cannot resolve '{r}'"))?;
        repo.set_ref(layr_core::MAIN_LAYER, &tag_ref, &oid, true)?;
    }
    let refs_paths: Vec<&Path> = files.iter().map(|p| p.as_path()).collect();
    let att = attach_release_files(&repo, &tag_ref, &refs_paths)?;
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "attachment_id": att.id, "tag_ref": tag_ref, "blobs": att.blobs.len() })); }
    println!("Published signed release attachment {} for {tag_ref} ({} blobs)", att.id, att.blobs.len());
    Ok(())
}

pub fn cmd_screenshot(ctx: &CliCtx, target_kind: String, target_id: String, file: PathBuf, caption: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let att = attach_screenshot(&repo, &target_kind, &target_id, &file, &caption)?;
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "attachment_id": att.id, "target_kind": target_kind, "target_id": target_id })); }
    println!("Attached signed screenshot {} to {target_kind}:{target_id}", att.id);
    Ok(())
}

pub fn cmd_protect(ctx: &CliCtx, ref_name: Option<String>, checks: Vec<String>, require_review: bool, clear: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    if let Some(rn) = ref_name {
        let full = if rn.starts_with("refs/") { rn } else { format!("refs/heads/{rn}") };
        if checks.is_empty() && !require_review && !clear {
            let (cur_checks, cur_rev) = repo.get_protection(&full)?.map(|p| (p.checks, p.require_approval)).unwrap_or_default();
            if ctx.json { return ctx.emit_json(&serde_json::json!({ "ref_name": full, "checks": cur_checks, "require_review": cur_rev })); }
            println!("{full:<28} checks={cur_checks:?}  require_review={cur_rev}");
            return Ok(());
        }
        let next_checks = if clear { Vec::new() } else { checks };
        let next_review = if clear { false } else { require_review };
        let mut rcfg = repo.load_project_local_config()?;
        if clear { repo.unprotect_ref(&full)?; } else { repo.protect_ref(&full, next_checks.clone(), next_review)?; }
        let short_branch = full.strip_prefix("refs/heads/").unwrap_or(&full).to_string();
        if clear { rcfg.protect.remove(&short_branch); }
        else { rcfg.protect.insert(short_branch, layr_core::ProtectDecl { checks: next_checks.clone(), require_approval: next_review }); }
        repo.save_repo_config(&rcfg)?;
        if ctx.json { return ctx.emit_json(&serde_json::json!({ "ref_name": full, "checks": next_checks, "require_review": next_review })); }
        println!("Protected {full} (checks={:?}, require_review={next_review})", next_checks);
    } else {
        let rows: Vec<(String, String, bool)> = repo.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT ref_name, checks_json, require_approval FROM protections ORDER BY ref_name",
            )?;
            let mapped = stmt.query_map([], |r| {
                let ra: i64 = r.get(2)?;
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, ra != 0))
            })?;
            let mut out = Vec::new();
            for row in mapped {
                out.push(row?);
            }
            Ok(out)
        })?;
        if ctx.json {
            let items: Vec<serde_json::Value> = rows
                .into_iter()
                .map(|(r, c, rev)| {
                    serde_json::json!({
                        "ref_name": r,
                        "checks": serde_json::from_str::<Vec<String>>(&c).unwrap_or_default(),
                        "require_review": rev,
                    })
                })
                .collect();
            return ctx.emit_json(&items);
        }
        for (r, c, rev) in rows {
            println!("{r:<28} checks={c}  require_review={rev}");
        }
    }
    Ok(())
}

/// A build restored for HEAD may backdate its inputs. Check the source
/// once, before sweeping or publishing any of the requested directories.
pub(crate) fn check_cache_source(
    repo: &layr_core::Repo, root: &Path, scope: Option<&str>, cfg: &layr_core::RepoConfig, name: Option<&str>,
) -> Result<()> {
    if !cfg.caches.iter().any(|(key, decl)| name.is_none_or(|n| n == key)
        && layr_cache::adapter_is_mtime_based(&decl.adapter) && root.join(&decl.path).is_dir())
    {
        return Ok(());
    }
    if let Some(line) = scope {
        if !repo.workspace_changes(line)?.is_empty() {
            bail!("cannot save a build for HEAD with unsaved changes; run `layr snap`, then rebuild and save");
        }
    } else {
        // A saved build is addressed by the checkout's HEAD, even when
        // another project below it has a cache with the same name.
        let prefix = Command::new("git").current_dir(root).args(["rev-parse", "--show-prefix"]).output()?;
        if !prefix.status.success() || !matches!(prefix.stdout.as_slice(), b"\n" | b"\r\n") {
            bail!("pass the Git root to --workspace and declare the build path relative to it");
        }
        let status = Command::new("git").current_dir(root)
            .args(["status", "--porcelain", "--untracked-files=normal", "--"])
            .args(cfg.caches.values().map(|d| format!(":(exclude,literal){}", d.path.trim_end_matches('/'))))
            .output()?;
        if !status.status.success() { bail!("cannot verify Git workspace: {}", String::from_utf8_lossy(&status.stderr)); }
        if !status.stdout.is_empty() {
            bail!("cannot save a build for HEAD with uncommitted changes; commit, then rebuild and save");
        }
    }
    Ok(())
}

pub fn cmd_cache_save(
    ctx: &CliCtx,
    name: Option<String>,
    sweep: bool,
    workspace: Option<PathBuf>,
    erofs: bool,
    erofs_only: bool,
) -> Result<()> {
    let external = workspace.is_some();
    let (repo, root, head) = if let Some(ws) = workspace {
        let root = fs::canonicalize(&ws)
            .map_err(|e| anyhow!("canonicalize workspace {}: {e}", ws.display()))?;
        let project = ctx
            .project
            .clone()
            .or_else(|| {
                root.file_name()
                    .and_then(|s| s.to_str())
                    .map(ToOwned::to_owned)
            })
            .ok_or_else(|| anyhow!("pass -p <project> (or a named workspace directory)"))?;
        let repo = layr_core::Repo::open(&ctx.home, &project)
            .or_else(|_| layr_core::Repo::init(&ctx.home, &project))?;
        let rev_out = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["rev-parse", "HEAD"])
            .output()
            .map_err(|e| anyhow!("git rev-parse HEAD in {}: {e}", root.display()))?;
        if !rev_out.status.success() {
            bail!(
                "git rev-parse HEAD failed in {}: {}",
                root.display(),
                String::from_utf8_lossy(&rev_out.stderr).trim()
            );
        }
        let head = String::from_utf8_lossy(&rev_out.stdout).trim().to_string();
        (repo, root, head)
    } else {
        let repo = ctx.open_repo()?;
        let line_name = ctx.active_line();
        let line = repo
            .get_line(&line_name)?
            .ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        let head = line
            .layer_heads
            .get("main")
            .cloned()
            .ok_or_else(|| anyhow!("line '{line_name}' has no main commit yet"))?;
        (repo, PathBuf::from(&line.path), head)
    };

    let mut rcfg = repo.load_effective_config(Some(&root))?;
    if rcfg.caches.is_empty() && external {
        let decl = layr_cache::adapters::workspace_cache(name.as_deref());
        rcfg.caches.insert(decl.path.clone(), decl);
    }

    let scope = (!external).then(|| ctx.active_line());
    check_cache_source(&repo, &root, scope.as_deref(), &rcfg, name.as_deref())?;
    let mut saved = 0usize;
    let mut results = Vec::new();
    for (cname, decl) in &rcfg.caches {
        if let Some(ref filter) = name {
            if filter != cname {
                continue;
            }
        }
        let dir = CacheManager::declared_dir(&repo, &root, scope.as_deref(), cname, decl)?;
        if dir.exists() {
            let platform = layr_cache::PlatformKey::for_workspace(&decl.adapter, &root);
            // Validate before a sweep can mutate the source. EROFS-only
            // skips the regular ingestion path and needs the same check.
            if sweep || erofs_only {
                layr_cache::CacheOriginMeta::check_save(&dir, Some(Path::new(&decl.path)), &platform)?;
            }
            if sweep {
                layr_cache::adapters::registry::check_runtime_gate(&decl.adapter, "sweep", &root)?;
                let srep = layr_cache::adapter_for_name(&decl.adapter).sweep(&dir)?;
                println!(
                    "Swept '{cname}': removed {} files, freed {:.2} MiB",
                    srep.removed_files,
                    srep.freed_bytes as f64 / (1024.0 * 1024.0)
                );
            }
            let mut entry = None;
            if !erofs_only {
                let e = CacheManager::save_declared(&repo, &root, scope.as_deref(), &head, cname, decl, &platform)?;
                if !ctx.json {
                    println!(
                        "Saved cache '{cname}' for {} ({} bytes, tree {})",
                        short_oid(&head),
                        e.bytes,
                        short_oid(&e.tree_id.to_hex())
                    );
                }
                entry = Some(e);
            }
            if erofs || erofs_only {
                let erofs_name = format!("{cname}-erofs");
                crate::cmd_node::save_erofs_cache_entry(
                    &repo,
                    &head,
                    &erofs_name,
                    &dir,
                    platform,
                    external.then(|| root.to_string_lossy().into_owned()),
                    None,
                )?;
            }
            // Evict only after every part of this save succeeded.
            if let Some(e) = entry {
                let eviction = CacheManager::evict_after_save(&repo, &e, decl.history, decl.limit_gb)?;
                if !ctx.json {
                    print_save_eviction(&eviction);
                }
                results.push(serde_json::json!({
                    "cache": cname, "commit": head, "bytes": e.bytes, "tree": e.tree_id.to_hex(), "eviction": eviction,
                }));
            }
            saved += 1;
        }
    }
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({ "saved": results }));
    }
    if saved == 0 {
        println!("No matching cache directories found in layr.toml / workspace '{}'.", root.display());
    }
    Ok(())
}

fn print_save_eviction(ev: &layr_cache::SaveEviction) {
    for e in &ev.evicted {
        println!(
            "evicted: {} {} ({} {}, {:.2} MiB): {}",
            e.cache_name, short_oid(&e.commit_oid), e.os, e.arch, e.bytes as f64 / (1024.0 * 1024.0), e.reason
        );
    }
    for p in &ev.in_use_skipped {
        println!("in use, skipped: {p}");
    }
}

pub fn cmd_cache_fetch_warm(
    ctx: &CliCtx,
    name: Option<String>,
    remote: String,
    workspace: PathBuf,
    cache_path: Option<String>,
    adapter: Option<String>,
    fallback_latest: bool,
) -> Result<()> {
    let project = ctx
        .project
        .clone()
        .or_else(|| {
            workspace
                .file_name()
                .and_then(|s| s.to_str())
                .map(ToOwned::to_owned)
        })
        .ok_or_else(|| anyhow!("pass -p <project> (or a named workspace directory)"))?;

    let rcfg = RepoConfig::load(&workspace).unwrap_or_default();
    let cname = name.unwrap_or_else(|| {
        if rcfg.caches.len() == 1 {
            rcfg.caches.keys().next().cloned().unwrap_or_else(|| "target".to_string())
        } else {
            "target".to_string()
        }
    });
    let decl = rcfg.caches.get(&cname).cloned().unwrap_or_else(|| layr_cache::adapters::workspace_cache(None));
    let eff_path = cache_path.unwrap_or(decl.path);
    let eff_adapter = adapter.unwrap_or(decl.adapter);

    let cfg = layr_core::GlobalConfig::load_or_init(&ctx.home)?;
    let (remote_url, auth_token) = if remote.contains("://") {
        let tok = cfg
            .remotes
            .values()
            .find(|r| r.url == remote)
            .and_then(|r| r.auth_token.clone())
            .or_else(|| std::env::var("LAYR_AUTH_TOKEN").ok().filter(|s| !s.is_empty()));
        (remote, tok)
    } else if let Some(policy) = cfg.remotes.get(&remote) {
        (policy.url.clone(), policy.auth_token.clone())
    } else {
        bail!("remote '{remote}' is neither a URL nor a configured global remote");
    };

    let rep = layr_net::stream_fetch_and_warm_cache(
        &ctx.home,
        &project,
        &remote_url,
        auth_token,
        &workspace,
        &cname,
        &eff_path,
        &eff_adapter,
        fallback_latest,
    )?;

    if ctx.json {
        ctx.emit_json(&rep)?;
    } else {
        println!(
            "Cache '{cname}': warm_hit={} exact={} cold_fallback={} native={} blobs={} bytes={} fetch_ms={} reloc_ms={} total_ms={}",
            rep.warm_hit,
            rep.exact_hit,
            rep.cold_fallback,
            rep.cache_dir.display(),
            rep.blobs_fetched,
            rep.bytes_written,
            rep.fetch_and_unpack_ms,
            rep.relocate_ms,
            rep.total_ms,
        );
        if let Some(ref diag) = rep.diagnostic {
            eprintln!("warning: {diag}");
        }
    }
    Ok(())
}

pub(crate) type CacheOutcomes = BTreeMap<String, String>;

pub(crate) fn cache_outcome(rep: &layr_cache::MaterializeReport) -> String {
    let kind = if rep.preserved { "preserved".into() }
    else if rep.exact_hit { "exact".into() }
    else if rep.warm_hit { format!("ancestor {}", short_oid(rep.inherited_from.as_deref().unwrap_or_default())) }
    else { "cold".to_string() };
    match &rep.diagnostic {
        Some(d) => format!("{kind}: {d}"),
        None if kind == "cold" => "cold: no entry".into(),
        None => kind,
    }
}

/// Resolve each declaration once, regardless of the requested output format. With `source`,
/// the root of a fork's source line, live copies are checked by their adapter and kept or
/// rejected, and only caches named in `names` are restored.
pub(crate) fn warm_line(
    repo: &layr_core::Repo, line: &layr_core::LineRecord, names: &[String], source: Option<&layr_core::LineRecord>,
    explicit: bool,
) -> Result<CacheOutcomes> {
    let root = Path::new(&line.path);
    let config = repo.load_effective_config(Some(root))?;
    let mut outcomes = BTreeMap::new();
    let mut batch = layr_cache::store::RestoreBatch::for_workspace(source.unwrap_or(line));
    batch.explicit = explicit;
    for (name, decl) in config.caches {
        let selected = layr_cache::restore_selected(names, &name, source.is_some());
        layr_core::Repo::validate_workspace_rel_path(root, &decl.path)?;
        let path = root.join(decl.path.trim_end_matches('/'));
        let has_head = line.layer_heads.contains_key("main");
        let restore = (selected && has_head).then_some(|batch: &mut _| CacheManager::restore_for_batch(repo, line, &name, &decl, &[], batch));
        let live = source.map(|from| (path.as_path(), Path::new(&from.path)));
        match CacheManager::adopt_or_restore(repo, &line.name, &name, &decl, live, root, &mut batch, restore)? {
            Some(rep) => {
                batch.include(&decl, &rep);
                outcomes.insert(name, cache_outcome(&rep));
            }
            None if selected => { outcomes.insert(name, "cold: no commit".into()); }
            None if source.is_none() => {
                if let Ok(dir) = CacheManager::declared_dir(repo, root, Some(&line.name), &name, &decl)
                    && dir.is_dir()
                {
                    batch.preserve(&decl, &dir, None);
                }
            }
            None => {}
        }
    }
    batch.finish(root);
    Ok(outcomes)
}

pub(crate) fn report_missing(outcomes: &mut CacheOutcomes, names: &[String]) {
    for name in names {
        if name != "all" || outcomes.is_empty() {
            outcomes.entry(name.clone()).or_insert_with(|| "undeclared".into());
        }
    }
}

pub(crate) fn print_caches(outcomes: &CacheOutcomes) {
    for (name, outcome) in outcomes { println!("Cache '{name}': {outcome}"); }
}

pub fn cmd_cache_warm(ctx: &CliCtx, name: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line_name = ctx.active_line();
    let line = repo.get_line(&line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
    let mut outcomes = warm_line(&repo, &line, name.as_slice(), None, true)?;
    report_missing(&mut outcomes, name.as_slice());
    if ctx.json { return ctx.emit_json(&outcomes); }
    print_caches(&outcomes);
    Ok(())
}

pub fn cmd_cache_stats(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let st = CacheManager::stats(&repo)?;
    let cc = ActionCache::stats(&repo.db)?;
    let rc = RustcActionCache::stats(&repo.db)?;
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({ "caches": st, "action_cache": cc, "rustc_cache": rc })
        );
        return Ok(());
    }
    println!(
        "Build caches: {} entries, {:.2} MiB total ({} unpacked trees)",
        st.cache_entry_count,
        st.total_bytes as f64 / (1024.0 * 1024.0),
        st.unpacked_dir_count
    );
    let mut extra = Vec::new();
    if cc.direct_hits > 0 {
        extra.push(format!("direct={}", cc.direct_hits));
    }
    if cc.remote_hits > 0 {
        extra.push(format!("remote={}", cc.remote_hits));
    }
    if cc.remote_errors > 0 {
        extra.push(format!("remote_errors={}", cc.remote_errors));
    }
    if extra.is_empty() {
        println!(
            "Action cache (layr-cc): {} entries, hits={}, misses={}",
            cc.stored_entries, cc.hits, cc.misses
        );
    } else {
        println!(
            "Action cache (layr-cc): {} entries, hits={} ({}), misses={}",
            cc.stored_entries,
            cc.hits,
            extra.join(", "),
            cc.misses
        );
    }
    if cc.passthroughs > 0 {
        println!("Uncached (layr-cc): {} commands; top reasons:", cc.passthroughs);
        let mut reasons: Vec<_> = cc.passthrough_reasons.iter().collect();
        reasons.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        for (reason, count) in reasons.into_iter().take(10) {
            println!("  {count:>8}  {reason}");
        }
    }
    if rc.stored_entries > 0 || rc.hits > 0 || rc.misses > 0 {
        let mut rc_extra = Vec::new();
        if rc.remote_hits > 0 {
            rc_extra.push(format!("remote={}", rc.remote_hits));
        }
        if rc.remote_errors > 0 {
            rc_extra.push(format!("remote_errors={}", rc.remote_errors));
        }
        if rc_extra.is_empty() {
            println!(
                "Action cache (layr-rustc): {} entries, hits={}, misses={}",
                rc.stored_entries, rc.hits, rc.misses
            );
        } else {
            println!(
                "Action cache (layr-rustc): {} entries, hits={} ({}), misses={}",
                rc.stored_entries,
                rc.hits,
                rc_extra.join(", "),
                rc.misses
            );
        }
    }
    Ok(())
}

pub fn cmd_cache_sweep(ctx: &CliCtx, name: Option<String>, dry_run: bool, grace_secs: u64) -> Result<()> {
    let repo = ctx.open_repo()?;
    let runs = repo.sweep_orphan_run_state(std::time::Duration::from_secs(grace_secs), dry_run)?;
    let mut swept = Vec::new();
    // Line cache sweeps have no dry run, so `--dry-run` only lists run state.
    if !dry_run {
        let line_name = ctx.active_line();
        let line = repo
            .get_line(&line_name)?
            .ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        let rcfg = repo.load_effective_config(Some(Path::new(&line.path)))?;
        for (cname, decl) in &rcfg.caches {
            if name.as_ref().is_some_and(|filter| filter != cname) {
                continue;
            }
            let rep = CacheManager::sweep_line_cache_path(&repo, &line_name, cname, &decl.path, &decl.adapter)?;
            swept.push((cname.clone(), rep));
        }
    }
    if ctx.json {
        let caches: Vec<_> = swept.iter().map(|(cname, rep)| serde_json::json!({
            "cache": cname, "removed_files": rep.removed_files, "freed_bytes": rep.freed_bytes,
        })).collect();
        return ctx.emit_json(&serde_json::json!({ "run_state": runs, "caches": caches }));
    }
    print_run_state_sweep(&runs);
    for (cname, rep) in swept {
        println!(
            "Swept '{cname}': removed {} files, freed {:.2} MiB",
            rep.removed_files,
            rep.freed_bytes as f64 / (1024.0 * 1024.0)
        );
    }
    Ok(())
}

pub(crate) fn print_run_state_sweep(rep: &layr_core::RunStateSweep) {
    let verb = if rep.dry_run { "would remove" } else { "removed" };
    for r in &rep.removed {
        println!("run state {verb}: {} ({:.2} MiB)", r.path, r.bytes as f64 / (1024.0 * 1024.0));
    }
    for s in &rep.skipped {
        println!("run state skipped: {} ({})", s.path, s.reason);
    }
    if !rep.removed.is_empty() {
        println!("Run state: {verb} {} dirs, {:.2} MiB", rep.removed.len(), rep.freed_bytes as f64 / (1024.0 * 1024.0));
    }
}

pub fn cmd_cache_clean(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line_name = ctx.active_line();
    let rep = CacheManager::clean_line_caches(&repo, &line_name)?;
    println!(
        "Cleaned line '{line_name}' caches: removed {} dirs, freed {:.2} MiB",
        rep.removed_dirs,
        rep.freed_bytes as f64 / (1024.0 * 1024.0)
    );
    Ok(())
}

pub fn cmd_cache_gc(ctx: &CliCtx, max_gb: u64) -> Result<()> {
    let repo = ctx.open_repo()?;
    let rep = CacheManager::evict_lru(&repo, 3usize, max_gb * 1024 * 1024 * 1024)?;
    if ctx.json {
        return ctx.emit_json(&rep);
    }
    for p in &rep.in_use_skipped {
        println!("in use, skipped: {p}");
    }
    println!(
        "Cache GC: evicted {} entries, removed {} unpacked trees, freed {:.2} MiB",
        rep.evicted_cache_entries,
        rep.cleaned_unpacked_dirs,
        rep.freed_bytes as f64 / (1024.0 * 1024.0)
    );
    Ok(())
}

pub fn cmd_cache_cc(ctx: &CliCtx, args: Vec<String>) -> Result<i32> {
    let project = ctx.require_project()?;
    if let Some(code) = crate::cc_daemon::try_exec_via_cc_daemon(&ctx.home, &project, &args) {
        return Ok(code);
    }
    let repo = ctx.open_repo()?;
    let remote = layr_net::PeerActionCache::from_repo(&repo).ok().flatten();
    Ok(ActionCache::exec_compiler_with_remote(
        &repo.pool,
        &repo.db,
        &args,
        remote
            .as_ref()
            .map(|r| r as &dyn layr_cache::ActionCacheRemote),
    ))
}

pub fn cmd_cache_retest(
    ctx: &CliCtx,
    test_name: String,
    inputs: Vec<PathBuf>,
    command: Vec<String>,
) -> Result<i32> {
    let repo = ctx.open_repo()?;
    let line_name = ctx.active_line();
    let line = repo
        .get_line(&line_name)?
        .ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
    let root = PathBuf::from(&line.path);
    let input_paths = if inputs.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        inputs
    };
    let hash = TestCache::hash_inputs(&root, &input_paths)?;
    let lookup = TestCache::check_by_hash(&repo.pool, &repo.db, &test_name, &hash)?;
    if lookup.is_cached_pass() {
        println!("[retest] CACHED_PASS {test_name} (hash {})", short_oid(&hash));
        return Ok(0);
    }
    if command.is_empty() {
        bail!("retest miss for '{test_name}' and no command provided after `--`");
    }
    let started = std::time::Instant::now();
    let out = Command::new(&command[0])
        .args(&command[1..])
        .current_dir(&root)
        .output()?;
    let code = out.status.code().unwrap_or(1);
    let duration_ms = started.elapsed().as_millis() as u64;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if !stdout.is_empty() {
        print!("{stdout}");
    }
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }
    let status = if code == 0 {
        layr_cache::TestStatus::Pass
    } else {
        layr_cache::TestStatus::Fail
    };
    TestCache::record_with_hash(
        &repo.pool,
        &repo.db,
        &test_name,
        &hash,
        status,
        code,
        duration_ms,
        stdout,
        stderr,
    )?;
    Ok(code)
}
