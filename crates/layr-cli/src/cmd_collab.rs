use crate::{
    cmd_surface::UnifiedRunOptions,
    cmd_vcs::{check_batch_failures, print_archive_plan, print_union_merged, run_archive_policy},
    context::{CliCtx, GIB, mib, open_lock_file, preview},
    host_vfs::{MountLineRequest, host_health, host_try_fsmonitor, host_try_mount_line, host_try_unmount_line},
};
use anyhow::{Result, anyhow, bail};
use layr_cache::{adapters, store::RestoreBatch, *};
use layr_collab::*;
use layr_core::{
    FileChangeKind, LineRecord, MAIN_LAYER, ProtectDecl, Repo, RepoConfig, RunStateSweep,
    git::{LocalGitSubcmd, local_git_cmd},
    normalize_repo_path, short_oid,
};
use layr_objects::fsutil::lossy;
use layr_run::*;
use serde_json::{from_str, json, to_value};
use std::{
    cell::OnceCell,
    collections::{BTreeMap, HashMap, HashSet},
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

struct FuseHost;

impl RunHost for FuseHost {
    fn mount(&self, repo: &Repo, line: &LineRecord, warm: &mut FuseWarmCaches) -> Result<()> {
        if !host_try_mount_line(
            &repo.home,
            &MountLineRequest {
                project: repo.project.clone(),
                line_name: line.name.clone(),
                mount_point: line.path.clone(),
                state_dir: repo.project_dir.join("vfs-state").join(&line.name).to_string_lossy().into_owned(),
                baseline_mtime: warm.baseline_mtime,
                managed_links: std::mem::take(&mut warm.managed_links),
                layer_heads: line.layer_heads.clone(),
                use_uring: true,
                write_policy: Default::default(),
            },
        )? {
            bail!("layr host unavailable; refusing to execute run in unmounted FUSE workspace");
        }
        Ok(())
    }

    fn changes(&self, repo: &Repo, id: &str, token: &str) -> Option<(String, Vec<String>)> {
        host_try_fsmonitor(&repo.home, &repo.project, id, token).map(|fm| (fm.token, fm.paths))
    }

    fn unmount(&self, repo: &Repo, id: &str) -> bool {
        host_try_unmount_line(&repo.home, &repo.project, id).unwrap_or(false)
    }
}

pub(crate) fn run_host(repo: &Repo) -> Option<&'static dyn RunHost> {
    host_health(&repo.home).filter(|h| h.vfs_backend.starts_with("linux-fuse3")).map(|_| &FuseHost as &dyn RunHost)
}

pub(crate) fn run_spec(ctx: &CliCtx, opts: UnifiedRunOptions) -> Result<RunSpec> {
    Ok(RunSpec {
        work: opts.work,
        rev: opts.rev.unwrap_or_else(|| "@".into()),
        line_context: Some(ctx.active_line()),
        command: opts.command,
        check_name: opts.check,
        on_peer: opts.on_peer,
        save_caches: opts.save_caches,
        keep_workspace: opts.keep,
        sandbox: SandboxPolicy {
            enabled: opts.sandbox,
            no_private: opts.no_private,
            no_network: opts.no_net,
            ..Default::default()
        },
        lease: resolve_lease_mode(opts.exclusive, opts.slots, opts.no_lease)?,
        ..Default::default()
    })
}

pub fn execute_run(
    ctx: &CliCtx,
    repo: &Repo,
    opts: UnifiedRunOptions,
    job: Option<Arc<Job>>,
) -> Result<(RunResult, Option<String>)> {
    let host = run_host(repo);
    let freeze_on_fail = opts.freeze_on_fail;
    let remote = opts.remote.clone();
    let state_id = OnceCell::new();
    let freeze = |root: &Path, spec: &RunSpec, code, managed: &BTreeMap<PathBuf, (PathBuf, i64)>| {
        let capture = layr_node::DebugFreezeSpec {
            project: repo.project.clone(),
            pod_id: None,
            node_socket: None,
            capture_dir: Some(root.into()),
            workspace: Some(root.into()),
            command: Some(spec.command.join(" ")),
            exit_code: Some(code),
            notes: Some("Captured failed run before cleanup".into()),
            remote_url: remote.clone(),
        };
        match layr_node::debug::debug_freeze_with_managed(&repo.home, &repo.pool, &capture, managed) {
            Ok(rep) => {
                let _ = state_id.set(rep.state_id);
            }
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

pub fn print_run(repo: &Repo, res: &RunResult, state_id: Option<&str>) {
    let (label, run_meta) = res.run.as_ref().map_or(("commit", String::new()), |i| {
        let ws = if i.freshness == "unknown" { String::new() } else { format!(" workspace={}", i.freshness) };
        let skipped = if i.cache_save_skipped { " cache_publication=skipped" } else { "" };
        let lbl = if i.kind == "work" { "work_base" } else { "commit" };
        (lbl, format!("{ws}{skipped} id={}", i.id))
    });
    if res.skipped_unchanged {
        eprintln!(
            "[layr run] {label}={} exit=0 SKIPPED_UNCHANGED (reused from {}){run_meta}",
            short_oid(&res.commit_oid),
            short_oid(res.reused_from_commit.as_deref().unwrap_or("")),
        );
    } else {
        if let Some(id) = state_id {
            eprintln!("[layr run] frozen state_id={id}");
        }
        if !res.stdout.is_empty() {
            print!("{}", res.stdout);
        }
        if !res.stderr.is_empty() {
            eprint!("{}", res.stderr);
        }
        let backend = if run_host(repo).is_some() && res.runner_peer == repo.global_cfg.peer.id { "/fuse3" } else { "" };
        let slots = if res.work_slots_saved > 0 { format!(" work_slots_saved={}", res.work_slots_saved) } else { String::new() };
        eprintln!(
            "[layr run{backend}] {label}={} peer={} exit={} duration={}ms caches_saved={}{slots}{run_meta}",
            short_oid(&res.commit_oid),
            res.runner_peer,
            res.exit_code,
            res.duration_ms,
            res.saved_caches.len(),
        );
    }
    if let Some(ref att) = res.check_attachment_id {
        eprintln!("[layr run] signed check attachment: {att}");
    }
    if !res.skipped_unchanged
        && let Some(ref ws) = res.workspace_path
    {
        eprintln!("[layr run] workspace kept at: {ws}");
    }
}

pub fn execute_bisect(
    ctx: &CliCtx,
    good: &str,
    bad: &str,
    on_peer: Option<String>,
    command: Vec<String>,
) -> Result<BisectResult> {
    let repo = ctx.open_repo()?;
    if command.is_empty() {
        bail!("bisect requires a test command after `--`");
    }
    let line = ctx.active_line();
    repo.check_rev_git_head_synced(Some(&line), good)?;
    repo.check_rev_git_head_synced(Some(&line), bad)?;
    let resolve = |rev: &str| repo.resolve_exact_rev(Some(&line), MAIN_LAYER, rev);
    bisect_with_host(&repo, &resolve(good)?, &resolve(bad)?, command, on_peer, run_host(&repo))
}

pub fn execute_bisect_range(ctx: &CliCtx, range: &str, on_peer: Option<String>, command: Vec<String>) -> Result<BisectResult> {
    let (good, bad) = range.split_once("..").ok_or_else(|| anyhow!("--bisect expects `<good>..<bad>`, got '{range}'"))?;
    execute_bisect(ctx, good, bad, on_peer, command)
}

pub fn print_bisect(ctx: &CliCtx, res: &BisectResult) -> Result<()> {
    ctx.emit_or(res, || {
        println!("First bad commit: {} (found in {} steps)", res.first_bad_oid, res.steps);
        for (oid, code) in &res.tested {
            println!("  {} -> exit {code}", short_oid(oid));
        }
    })
}

pub fn cmd_change_open(
    ctx: &CliCtx,
    rev: String,
    target_ref: String,
    title: String,
    body: String,
    expect: Option<String>,
) -> Result<()> {
    let (repo, line) = ctx.open_repo_line()?;
    ctx.check_rev_in_active_line(&repo, expect.as_deref())?;
    let oid = repo.resolve_exact_rev(Some(&line), MAIN_LAYER, &rev)?;
    let ch = open_change_with_expect(&repo, &oid, &target_ref, expect.as_deref(), &title, &body)?;
    ctx.emit_or(&ch, || println!("Opened change {} ({}) -> {}: {}", ch.id, short_oid(&ch.head_oid), ch.target_ref, ch.title))
}

pub fn cmd_change_list(ctx: &CliCtx, status: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let filter = status.as_deref().map(ChangeStatus::parse_strict).transpose()?;
    let list = list_changes(&repo, filter)?;
    ctx.emit_or(&list, || {
        for c in &list {
            println!("{}  [{:<6}]  {} -> {}  {}", c.id, c.status.as_str(), short_oid(&c.head_oid), c.target_ref, c.title);
        }
    })
}

pub fn cmd_change_show(ctx: &CliCtx, id: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let ch = get_change(&repo, &id)?.ok_or_else(|| anyhow!("change '{id}' not found"))?;
    let atts = list_attachments(&repo, Some("change"), Some(&ch.id), None)?;
    ctx.emit_or(&json!({ "change": ch, "attachments": atts }), || {
        println!(
            "Change:  {}\nStatus:  {}\nHead:    {}\nTarget:  {}\nAuthor:  {}\nTitle:   {}",
            ch.id,
            ch.status.as_str(),
            ch.head_oid,
            ch.target_ref,
            ch.author_peer,
            ch.title,
        );
        if !ch.description.is_empty() {
            println!("\n{}", ch.description);
        }
        print_attachments(&atts);
    })
}

pub(crate) fn print_attachments(atts: &[AttachmentRecord]) {
    if atts.is_empty() {
        return;
    }
    println!("\nAttachments ({}):", atts.len());
    for a in atts {
        println!("  [{}] {} by {} -> {}", a.kind.as_str(), a.id, a.author_peer, a.payload);
    }
}

pub fn cmd_change_close(ctx: &CliCtx, id: String) -> Result<()> {
    set_change_status(&ctx.open_repo()?, &id, ChangeStatus::Closed, None)?;
    ctx.emit_or(&json!({ "id": id, "status": "closed" }), || println!("Closed change {id}"))
}

pub fn cmd_queue_add(ctx: &CliCtx, change_id: String, expect: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    ctx.check_rev_in_active_line(&repo, expect.as_deref())?;
    let ch = queue_change_with_expect(&repo, &change_id, expect.as_deref())?;
    ctx.emit_or(&ch, || println!("Queued change {} -> {}", ch.id, ch.target_ref))
}

pub(crate) fn run_queue_drain(
    ctx: &CliCtx,
    speculative: bool,
    max_parallel: usize,
    peers: Vec<String>,
) -> Result<Vec<QueueDrainOutcome>> {
    let repo = ctx.open_repo()?;
    if speculative {
        drain_merge_queue_speculative(&repo, SpeculativeQueueOptions { max_parallel, peers })
    } else {
        drain_merge_queue(&repo)
    }
}

pub fn cmd_queue_run(ctx: &CliCtx, speculative: bool, max_parallel: usize, peers: Vec<String>) -> Result<()> {
    let outcomes = run_queue_drain(ctx, speculative, max_parallel, peers)?;
    ctx.emit_or(&outcomes, || {
        if outcomes.is_empty() {
            println!("Merge queue empty.");
            return;
        }
        for o in &outcomes {
            let status = if o.merged { "MERGED" } else { "BLOCKED" };
            let oid = o.result_oid.as_deref().map(short_oid).unwrap_or_else(|| "-".into());
            println!("{}  [{status}]  oid={oid}  warm_caches={}  {}", o.change_id, o.warm_caches_attached, o.reason);
            if o.merged {
                print_union_merged(&o.union_merged);
            }
        }
    })
}

pub fn cmd_review(ctx: &CliCtx, change_id: String, verdict: String, body: String) -> Result<()> {
    let att = add_review(&ctx.open_repo()?, &change_id, &verdict, &body)?;
    ctx.emit_or(&json!({ "attachment_id": att.id, "change_id": change_id, "verdict": verdict }), || {
        println!("Recorded signed review {} (verdict={verdict}) on {change_id}", att.id);
    })
}

pub fn cmd_comment(ctx: &CliCtx, target_id: String, body: String) -> Result<()> {
    let att = add_comment(&ctx.open_repo()?, &target_id, &body)?;
    ctx.emit_or(&json!({ "attachment_id": att.id, "target_id": att.target_id }), || {
        println!("Recorded signed comment {} on {}", att.id, att.target_id);
    })
}

pub fn cmd_release(ctx: &CliCtx, tag: String, rev: Option<String>, files: Vec<PathBuf>) -> Result<()> {
    let (repo, line) = ctx.open_repo_line()?;
    let tag_ref = if tag.starts_with("refs/tags/") { tag } else { format!("refs/tags/{tag}") };
    if let Some(r) = rev {
        let oid = repo.resolve_exact_rev(Some(&line), MAIN_LAYER, &r)?;
        repo.set_ref(MAIN_LAYER, &tag_ref, &oid, true)?;
    }
    let refs_paths: Vec<_> = files.iter().map(PathBuf::as_path).collect();
    let att = attach_release_files(&repo, &tag_ref, &refs_paths)?;
    ctx.emit_or(&json!({ "attachment_id": att.id, "tag_ref": tag_ref, "blobs": att.blobs.len() }), || {
        println!("Published signed release attachment {} for {tag_ref} ({} blobs)", att.id, att.blobs.len());
    })
}

pub fn cmd_screenshot(ctx: &CliCtx, target_id: String, file: PathBuf, caption: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let (target_kind, resolved_id) = if let Some(ch) = get_change(&repo, &target_id)? {
        ("change", ch.id)
    } else if target_id.starts_with("refs/") && repo.get_ref(MAIN_LAYER, &target_id)?.is_some() {
        ("ref", target_id)
    } else if let Some(oid) = repo.resolve_single_rev(Some(&ctx.active_line()), MAIN_LAYER, &target_id)? {
        ("commit", oid)
    } else {
        bail!("target '{target_id}' is not a known change, ref, or commit");
    };
    let att = attach_screenshot(&repo, target_kind, &resolved_id, &file, &caption)?;
    ctx.emit_or(&json!({ "attachment_id": att.id, "target_kind": target_kind, "target_id": resolved_id }), || {
        println!("Attached signed screenshot {} to {target_kind}:{resolved_id}", att.id);
    })
}

pub fn cmd_protect(ctx: &CliCtx, ref_name: Option<String>, checks: Vec<String>, require_review: bool, clear: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    if let Some(rn) = ref_name {
        let full = if rn.starts_with("refs/") { rn } else { format!("refs/heads/{rn}") };
        let emit_one = |checks: &[String], rev: bool, msg: String| {
            ctx.emit_or(&json!({ "ref_name": full, "checks": checks, "require_review": rev }), || println!("{msg}"))
        };
        if checks.is_empty() && !require_review && !clear {
            let (cur_checks, cur_rev) = repo.get_protection(&full)?.map_or_default(|p| (p.checks, p.require_approval));
            let msg = format!("{full:<28} checks={cur_checks:?}  require_review={cur_rev}");
            return emit_one(&cur_checks, cur_rev, msg);
        }
        let (next_checks, next_review) = if clear { (vec![], false) } else { (checks, require_review) };
        let mut rcfg = repo.load_project_local_config()?;
        let short_branch = full.strip_prefix("refs/heads/").unwrap_or(&full).to_string();
        if clear {
            repo.unprotect_ref(&full)?;
            rcfg.protect.remove(&short_branch);
        } else {
            repo.protect_ref(&full, next_checks.clone(), next_review)?;
            rcfg.protect.insert(short_branch, ProtectDecl { checks: next_checks.clone(), require_approval: next_review });
        }
        repo.save_repo_config(&rcfg)?;
        let msg = format!("Protected {full} (checks={next_checks:?}, require_review={next_review})");
        return emit_one(&next_checks, next_review, msg);
    }
    let rows: Vec<(String, String, bool)> =
        repo.db.query_vec("SELECT ref_name, checks_json, require_approval FROM protections ORDER BY ref_name", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    let items: Vec<_> = rows
        .iter()
        .map(|(r, c, rev)| json!({ "ref_name": r, "checks": from_str::<Vec<String>>(c).unwrap_or_default(), "require_review": rev }))
        .collect();
    ctx.emit_or(&items, || {
        for (r, c, rev) in &rows {
            println!("{r:<28} checks={c}  require_review={rev}");
        }
    })
}

/// A build restored for HEAD may backdate its inputs. Check the source
/// once, before publishing any of the requested directories.
pub(crate) fn check_cache_source(
    repo: &Repo,
    root: &Path,
    scope: Option<&str>,
    cfg: &RepoConfig,
    name: Option<&str>,
) -> Result<()> {
    if !cfg.caches.iter().any(|(key, decl)| {
        name.is_none_or(|n| n == key) && adapter_is_mtime_based(&decl.adapter) && root.join(&decl.path).is_dir()
    }) {
        return Ok(());
    }
    if let Some(line) = scope {
        let in_cache = |p: &str| {
            cfg.caches.values().any(|d| {
                let dp = d.path.trim_end_matches('/');
                !dp.is_empty() && p.strip_prefix(dp).is_some_and(|r| r.is_empty() || r.starts_with('/'))
            })
        };
        let dirty: Vec<_> = repo
            .workspace_changes(line)?
            .into_values()
            .flatten()
            .filter(|c| !(c.kind == FileChangeKind::Added && in_cache(&c.path)))
            .map(|c| format!("{:?}", c.path))
            .collect();
        if !dirty.is_empty() {
            bail!(
                "cannot save a build for HEAD with unsaved changes ({}); run `layr snap -m \"<message>\"`, then rebuild and save",
                preview(&dirty, 3)
            );
        }
    } else {
        // A saved build is addressed by the checkout's HEAD, even when
        // another project below it has a cache with the same name.
        let prefix = local_git_cmd(Some(root), LocalGitSubcmd::RevParse).arg("--show-prefix").output()?;
        if !prefix.status.success() || !matches!(prefix.stdout.as_slice(), b"\n" | b"\r\n") {
            bail!("pass the Git root to --workspace and declare the build path relative to it");
        }
        let status = local_git_cmd(Some(root), LocalGitSubcmd::Status)
            .args(["--porcelain", "--untracked-files=normal", "--"])
            .args(cfg.caches.values().map(|d| format!(":(exclude,literal){}", d.path)))
            .output()?;
        if !status.status.success() {
            bail!("cannot verify Git workspace: {}", lossy(&status.stderr));
        }
        if !status.stdout.is_empty() {
            bail!("cannot save a build for HEAD with uncommitted changes; commit, then rebuild and save");
        }
    }
    Ok(())
}

/// The project of a Git checkout outside Layr, created on first use, and the checkout's HEAD.
pub(crate) fn open_external_workspace(ctx: &CliCtx, root: &Path) -> Result<(Repo, String)> {
    let project = ctx.project_for_workspace(Some(root))?;
    let rev = local_git_cmd(Some(root), LocalGitSubcmd::RevParse)
        .arg("HEAD")
        .output()
        .map_err(|e| anyhow!("git rev-parse HEAD in {}: {e}", root.display()))?;
    if !rev.status.success() {
        bail!("git rev-parse HEAD failed in {}: {}", root.display(), lossy(&rev.stderr).trim());
    }
    let repo = Repo::open(&ctx.home, &project).or_else(|_| Repo::init(&ctx.home, &project))?;
    Ok((repo, lossy(&rev.stdout).trim().to_string()))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) {
            return (ma.dev(), ma.ino()) == (mb.dev(), mb.ino());
        }
    }
    fs::canonicalize(a).ok() == fs::canonicalize(b).ok()
}

/// Resolve `--workspace <ws>` to `(repo, root, head, registered_line_scope)`.
/// Exact registered Layr line roots (including inferred non-default homes) use managed line state;
/// nested independent Git repos and unregistered checkouts stay on the external Git path.
pub(crate) fn resolve_workspace_target(ctx: &CliCtx, ws: &Path) -> Result<(Repo, PathBuf, String, Option<String>)> {
    let resolved = ctx.resolve_cwd_path(ws);
    let root = fs::canonicalize(&resolved).map_err(|e| anyhow!("canonicalize workspace {}: {e}", ws.display()))?;
    let detected = if ctx.explicit_project.is_none()
        && ctx.explicit_line.is_none()
        && same_dir(&ctx.cwd, &root)
        && let (Some(p), Some(l)) = (&ctx.project, &ctx.line)
    {
        Some((ctx.home.clone(), p.clone(), Some(l.clone())))
    } else if let Some((p, l)) = crate::context::detect_from_cwd(&ctx.home, &root) {
        Some((ctx.home.clone(), p, l))
    } else if ctx.allow_home_infer {
        crate::context::infer_home_from_cwd(&ctx.home, &root, None)?
    } else {
        None
    };
    if let Some((home, proj, Some(line_name))) = detected
        && home.join("projects").join(&proj).join("meta.sqlite").exists()
    {
        let repo = CliCtx::open_repo_with_cascade(&home, &proj)?;
        if let Some(line) = repo.get_line(&line_name)? {
            if same_dir(Path::new(&line.path), &root) {
                if let Some(exp) = ctx.explicit_project.as_deref().filter(|&e| e != proj) {
                    bail!("--workspace '{}' belongs to project '{proj}', not '{exp}'", root.display());
                }
                if let Some(exp_l) = ctx.explicit_line.as_deref().filter(|&e| e != line_name) {
                    bail!("--workspace '{}' belongs to line '{line_name}', not '{exp_l}'", root.display());
                }
                repo.check_line_git_head_synced(&line)?;
                let head =
                    line.layer_heads.get("main").cloned().ok_or_else(|| anyhow!("line '{line_name}' has no main commit yet"))?;
                return Ok((repo, PathBuf::from(&line.path), head, Some(line_name)));
            }
            if !root.join(".git").exists() {
                bail!("pass the line root ({}) to --workspace, not a subdirectory", line.path);
            }
        }
    }
    let (repo, head) = open_external_workspace(ctx, &root)?;
    Ok((repo, root, head, None))
}

pub fn cmd_cache_save(
    ctx: &CliCtx,
    name: Option<String>,
    workspace: Option<PathBuf>,
    erofs: bool,
    erofs_only: bool,
) -> Result<i32> {
    let has_ws_arg = workspace.is_some();
    let (repo, root, head, scope, external) = if let Some(ws) = workspace {
        let (repo, root, head, scope) = resolve_workspace_target(ctx, &ws)?;
        let external = scope.is_none();
        (repo, root, head, scope, external)
    } else {
        let (repo, line_name, line) = ctx.open_line()?;
        repo.check_line_git_head_synced(&line)?;
        let head = line.layer_heads.get("main").cloned().ok_or_else(|| anyhow!("line '{line_name}' has no main commit yet"))?;
        (repo, PathBuf::from(&line.path), head, Some(line_name), false)
    };

    let mut rcfg = repo.load_effective_config(Some(&root))?;
    if rcfg.caches.is_empty() && has_ws_arg {
        let decl = adapters::workspace_cache(name.as_deref());
        rcfg.caches.insert(decl.path.clone(), decl);
    }
    if let Some(n) = &name
        && !rcfg.caches.contains_key(n)
    {
        bail!("no cache named '{n}' declared in layr.toml");
    }

    check_cache_source(&repo, &root, scope.as_deref(), &rcfg, name.as_deref())?;
    let (mut results, mut skipped, mut missing, mut checks) = (vec![], vec![], vec![], InstallChecks::default());
    let mut any_saved_unlimited = false;
    for (cname, decl) in rcfg.caches.iter().filter(|(c, _)| name.as_ref().is_none_or(|n| n == *c)) {
        let dir = CacheManager::declared_dir(&repo, &root, scope.as_deref(), cname, decl)?;
        if layr_cache::nothing_to_save(&decl.adapter, &dir)? {
            missing.push((cname.as_str(), decl.path.as_str()));
            continue;
        }
        let platform = PlatformKey::for_workspace(&decl.adapter, &root);
        let (entry, skip, can_image) = if erofs_only {
            let daemon_lease_ok = external
                && env::var("LAYR_NODE_SOCKET")
                    .ok()
                    .map(PathBuf::from)
                    .is_some_and(|s| crate::cmd_cache_vol::has_node_lease(&s, &dir));
            let ok = daemon_lease_ok
                || (external && CacheManager::is_node_overlay_mount(&dir))
                || CacheManager::can_publish_clean_image(
                    &repo,
                    &root,
                    &dir,
                    !external,
                    &head,
                    cname,
                    decl,
                    &platform,
                    &mut checks,
                )?;
            let sk = (!ok).then(|| SkippedSave {
                cache_name: cname.clone(),
                requested_commit: head.clone(),
                reason: SkipReason::Image,
                origin_commit: CacheOriginMeta::load(&dir).ok().flatten().as_ref().and_then(|m| m.commit()).map(str::to_owned),
                detail: Some("image publication requires a clean build without pending input obligations".into()),
            });
            (None, sk, ok)
        } else {
            match CacheManager::save_declared(&repo, &root, &dir, !external, &head, cname, decl, &platform, &mut checks)? {
                SaveOutcome::Published(entry) => {
                    let clean = entry.toolchain == platform.raw().toolchain;
                    (Some(entry), None, clean)
                }
                SaveOutcome::Skipped(skip) => (None, Some(skip), false),
            }
        };
        if let Some(skip) = skip {
            if !ctx.json {
                let d = skip.detail.as_deref().map_or_default(|s| format!(" ({s})"));
                println!("Skipped cache '{cname}': {}{d}", skip.reason);
            }
            skipped.push(skip);
            continue;
        }
        let want_erofs = erofs || erofs_only;
        let (want_image, refused) = (want_erofs && can_image, want_erofs && !can_image);
        if let Some(e) = &entry
            && !ctx.json
        {
            println!(
                "Saved cache '{cname}' for {} ({} bytes, tree {})",
                short_oid(&head),
                e.bytes,
                short_oid(&e.tree_id.to_hex())
            );
        }
        if refused && !ctx.json {
            println!("Skipped image '{cname}-erofs': {}", SkipReason::Image);
        }
        let image = want_image
            .then(|| {
                crate::cmd_node::save_erofs_cache_entry(
                    &repo,
                    &head,
                    &format!("{cname}-erofs"),
                    &dir,
                    platform,
                    external.then(|| root.to_string_lossy().into_owned()),
                    None,
                    ctx.json,
                )
            })
            .transpose()?;
        // Evict only after every part of this save succeeded; cleanup errors never fail a committed save.
        if entry.is_some() && decl.history.is_none() && decl.limit_gb.is_none() {
            any_saved_unlimited = true;
        }
        let eviction = entry.as_ref().and_then(|e| match CacheManager::evict_after_save(&repo, e, decl.history, decl.limit_gb) {
            Ok(ev) => Some(ev),
            Err(err) => {
                if !ctx.json {
                    eprintln!("warning: post-save eviction failed: {err:#}");
                }
                None
            }
        });
        if let Some(ev) = &eviction
            && !ctx.json
        {
            print_save_eviction(ev);
        }
        let src = entry.as_ref().or(image.as_ref());
        results.push(json!({
            "cache": cname, "commit": head, "bytes": src.map(|e| e.bytes), "tree": src.map(|e| e.tree_id.to_hex()),
            "image": image, "image_skipped": refused.then_some(SkipReason::Image), "eviction": eviction,
        }));
    }
    if any_saved_unlimited && !external {
        let _ = CacheManager::gc_unreachable(&repo, false);
    }
    let missing_json: Vec<_> = missing.iter().map(|(c, p)| json!({ "cache": c, "path": p })).collect();
    ctx.emit_or(&json!({ "saved": results, "skipped": skipped, "missing": missing_json }), || {
        if rcfg.caches.is_empty() {
            println!("No [caches.*] entries declared in layr.toml (.layrattributes `regenerable` only excludes paths from snapshots).\nAdd e.g.:\n  [caches.cargo]\n  path = \"target\"\n  adapter = \"cargo\"");
        } else if !missing.is_empty() {
            let names: Vec<_> = missing.iter().map(|(c, p)| format!("{c} ({p})")).collect();
            println!(
                "Declared cache directories do not exist on disk or are empty in '{}': {}.",
                root.display(),
                names.join(", ")
            );
        }
    })?;
    Ok(if results.is_empty() { 1 } else { 0 })
}

fn print_in_use_skipped(skipped: &[String]) {
    for p in skipped {
        println!("in use, skipped: {p}");
    }
}

fn print_save_eviction(ev: &SaveEviction) {
    for e in &ev.evicted {
        println!(
            "evicted: {} {} ({} {}, {:.2} MiB): {}",
            e.cache_name,
            short_oid(&e.commit_oid),
            e.os,
            e.arch,
            mib(e.bytes),
            e.reason
        );
    }
    print_in_use_skipped(&ev.in_use_skipped);
}

#[derive(clap::Args, Debug, Clone)]
pub struct FetchWarmArgs {
    pub name: Option<String>,
    #[arg(long)]
    pub remote: String,
    #[arg(long, default_value = ".")]
    pub workspace: PathBuf,
    #[arg(long)]
    pub cache_path: Option<String>,
    #[arg(long)]
    pub adapter: Option<String>,
    #[arg(long)]
    pub no_fallback_latest: bool,
}

pub fn cmd_cache_fetch_warm(ctx: &CliCtx, args: FetchWarmArgs) -> Result<()> {
    let FetchWarmArgs { name, remote, workspace, cache_path, adapter, no_fallback_latest } = args;
    let project = ctx.project_for_workspace(Some(&workspace))?;

    let rcfg = RepoConfig::load(&workspace).unwrap_or_default();
    let cname = name.unwrap_or_else(|| {
        (rcfg.caches.len() == 1).then(|| rcfg.caches.keys().next().cloned()).flatten().unwrap_or_else(|| "target".into())
    });
    let decl = rcfg.caches.get(&cname).cloned().unwrap_or_else(|| adapters::workspace_cache(None));
    let eff_path = match cache_path {
        Some(p) => {
            if p.contains('\\') {
                bail!("invalid cache path '{p}': backslashes are not allowed");
            }
            Repo::validate_workspace_rel_path(&workspace, &p)?;
            normalize_repo_path(p.trim_end_matches('/'))?
        }
        None => decl.path,
    };
    let eff_adapter = adapter.unwrap_or(decl.adapter);

    let cfg = ctx.global_config()?;
    let (remote_url, auth_token) = if remote.contains("://") {
        let tok = cfg
            .remotes
            .values()
            .find(|r| r.url == remote)
            .and_then(|r| r.auth_token.clone())
            .or_else(|| env::var("LAYR_AUTH_TOKEN").ok().filter(|s| !s.is_empty()));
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
        !no_fallback_latest,
    )?;
    ctx.emit_or(&rep, || {
        println!("Cache '{cname}': warm_hit={} exact={} cold_fallback={} native={} blobs={} bytes={} fetch_ms={} reloc_ms={} total_ms={}",
            rep.warm_hit, rep.exact_hit, rep.cold_fallback, rep.cache_dir.display(),
            rep.blobs_fetched, rep.bytes_written, rep.fetch_and_unpack_ms, rep.relocate_ms, rep.total_ms);
        if let Some(ref diag) = rep.diagnostic { eprintln!("warning: {diag}"); }
    })
}

pub(crate) type CacheOutcomes = BTreeMap<String, String>;

pub(crate) fn cache_outcome(rep: &MaterializeReport) -> String {
    let kind = if rep.preserved {
        "preserved".into()
    } else if rep.exact_hit {
        "exact".into()
    } else if rep.warm_hit {
        format!("ancestor {}", short_oid(rep.inherited_from.as_deref().unwrap_or_default()))
    } else {
        "cold".to_string()
    };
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
    repo: &Repo,
    line: &LineRecord,
    names: &[String],
    source: Option<&LineRecord>,
    explicit: bool,
) -> Result<CacheOutcomes> {
    warm_line_mode(repo, line, names, source, explicit, false, None, None)
}

pub(crate) fn warm_line_best_effort(repo: &Repo, line: &LineRecord) -> (CacheOutcomes, Option<String>) {
    match warm_line(repo, line, &[], None, false) {
        Ok(c) => (c, None),
        Err(e) => (Default::default(), Some(format!("{e:#}"))),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn warm_line_mode(
    repo: &Repo,
    line: &LineRecord,
    names: &[String],
    source: Option<&LineRecord>,
    explicit: bool,
    fresh_checkout: bool,
    from_hint: Option<&str>,
    lowered_out: Option<&mut HashMap<String, (layr_objects::fsutil::FileStatKey, layr_objects::fsutil::FileStatKey, u32)>>,
) -> Result<CacheOutcomes> {
    let cache_existed = !explicit && repo.project_dir.join("caches").join(&line.name).symlink_metadata().is_ok();
    let root = line.root();
    let config = repo.load_effective_config(Some(root))?;
    let mut outcomes = BTreeMap::new();
    let mut batch = if fresh_checkout && source.is_none() {
        RestoreBatch::for_snapshot(line)
    } else {
        RestoreBatch::for_workspace(source.unwrap_or(line))
    };
    batch.explicit = explicit;
    for (name, decl) in restore_order(config.caches) {
        let selected = restore_selected(names, &name, source.is_some());
        Repo::validate_workspace_rel_path(root, &decl.path)?;
        let path = root.join(&decl.path);
        let head = line.layer_heads.get(MAIN_LAYER).map(String::as_str);
        let mut cached_platform = None;
        let mut store_empty = false;
        if source.is_none()
            && fresh_checkout
            && selected
            && let Some(head) = head
        {
            let (exact, has_store_ancestor) = if CacheManager::has_any_cache_rows(repo, &name, &decl.path)? {
                let p = PlatformKey::for_workspace(&decl.adapter, root);
                let ex = CacheManager::has_exact_cache(repo, head, &name, &decl.path, &p)?;
                let anc = !ex
                    && (CacheManager::find_warm_cache(repo, head, &name, &p)?.is_some()
                        || (name != decl.path && CacheManager::find_warm_cache(repo, head, &decl.path, &p)?.is_some()));
                cached_platform = Some(p);
                (ex, anc)
            } else {
                store_empty = true;
                (false, false)
            };
            if !exact
                && let Some(mut rep) = CacheManager::adopt_from_donor_lines(
                    repo,
                    line,
                    from_hint,
                    &name,
                    &decl,
                    !has_store_ancestor,
                    has_store_ancestor,
                    &mut batch,
                )?
            {
                batch.include(&decl, &mut rep)?;
                outcomes.insert(name, cache_outcome(&rep));
                continue;
            }
            if store_empty
                && !explicit
                && adapter_evidence(&decl.adapter) == Evidence::None
                && CacheManager::prepare_cold_managed_dir(repo, &line.name, root, &name, &decl)?
            {
                outcomes.insert(name, "cold: no entry".into());
                continue;
            }
        }
        let restore = (selected && head.is_some()).then_some(|batch: &mut _| {
            CacheManager::restore_for_batch_with_platform(repo, line, &name, &decl, cached_platform.as_ref(), &[], batch)
        });
        let live = source.map(|from| (path.as_path(), Path::new(&from.path)));
        match CacheManager::adopt_or_restore(repo, &line.name, &name, &decl, live, root, &mut batch, restore)? {
            Some(mut rep) => {
                batch.include(&decl, &mut rep)?;
                outcomes.insert(name, cache_outcome(&rep));
            }
            None if selected => {
                outcomes.insert(name, "cold: no commit".into());
            }
            None if source.is_none() => match CacheManager::declared_dir(repo, root, Some(&line.name), &name, &decl) {
                Ok(dir) => batch.preserve(Some(&decl.adapter), &dir, None),
                Err(_) => batch.preserve(None, &path, None),
            },
            None => {}
        }
    }
    batch.finish(root, &mut [])?;
    if !explicit && !cache_existed {
        repo.mark_line_cache_owner(line);
    }
    if let Some(out) = lowered_out {
        out.extend(batch.lowered_stats);
    }
    repo.sync_line_cache_excludes(line);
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
    for (name, outcome) in outcomes {
        println!("Cache '{name}': {outcome}");
    }
}

pub fn cmd_cache_warm(ctx: &CliCtx, name: Option<String>) -> Result<()> {
    let (repo, _, line) = ctx.open_line()?;
    if let Some(n) = &name
        && n != "all"
    {
        let cfg = repo.load_effective_config(Some(line.root()))?;
        if !cfg.caches.contains_key(n) {
            bail!("no cache named '{n}' declared in layr.toml");
        }
    }
    let outcomes = warm_line(&repo, &line, name.as_slice(), None, true)?;
    ctx.emit_or(&outcomes, || print_caches(&outcomes))
}

pub fn cmd_cache_stats(ctx: &CliCtx, reset: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    if reset {
        ActionCache::zero_stats(&repo.db)?;
    }
    let (st, cc) = (CacheManager::stats(&repo)?, ActionCache::stats(&repo.db)?);
    ctx.emit_or(&json!({ "caches": st, "action_cache": cc }), || {
        println!(
            "Build caches: {} entries, {:.2} MiB total ({} unpacked trees)",
            st.cache_entry_count,
            mib(st.total_bytes),
            st.unpacked_dir_count
        );
        let hit_detail: Vec<_> = [("direct", cc.direct_hits), ("remote", cc.remote_hits)]
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .map(|(k, n)| format!("{k}={n}"))
            .collect();
        let hit_detail = if hit_detail.is_empty() { String::new() } else { format!(" ({})", hit_detail.join(", ")) };
        let err_part = if cc.remote_errors > 0 { format!(", remote_errors={}", cc.remote_errors) } else { String::new() };
        println!(
            "Action cache (layr-cc): {} entries ({:.2} MiB), hits={}{hit_detail}, misses={}{err_part}",
            cc.stored_entries,
            mib(cc.stored_bytes),
            cc.hits,
            cc.misses
        );
        if let Some(err) = &cc.last_remote_error {
            println!("  last remote error: {err}");
        }
        if cc.passthroughs > 0 {
            println!("Uncached (layr-cc): {} commands; top reasons:", cc.passthroughs);
            let mut reasons: Vec<_> = cc.passthrough_reasons.iter().collect();
            reasons.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
            for (reason, count) in reasons.into_iter().take(10) {
                println!("  {count:>8}  {reason}");
            }
        }
    })
}

/// Only `sys sweep` backfills activity and applies the optional archive policy.
pub fn cmd_cache_sweep(
    ctx: &CliCtx,
    name: Option<String>,
    dry_run: bool,
    grace_secs: u64,
    trash_only: bool,
    sys_sweep: bool,
) -> Result<()> {
    if let Some(n) = name
        && !ctx.json
    {
        eprintln!("warning: per-cache sweep ('{n}') is deprecated and is a no-op; sweeping orphan run state only");
    }
    if trash_only {
        if !ctx.home.is_dir() {
            return Ok(());
        }
        let locks = ctx.home.join("locks");
        let _ = fs::create_dir_all(&locks);
        let pending = locks.join("trash-sweep.pending");
        let _ = fs::write(&pending, b"1");
        let Ok(lock) = open_lock_file(&locks.join("trash-sweep.lock")) else {
            return Ok(());
        };
        let mut failed = HashSet::new();
        loop {
            if lock.try_lock().is_err() {
                return Ok(());
            }
            loop {
                if fs::remove_file(&pending).is_err_and(|e| e.kind() != ErrorKind::NotFound) {
                    return Ok(());
                }
                if Repo::sweep_all_projects_trash(&ctx.home, None, Some(&mut failed)) == 0 && !pending.exists() {
                    break;
                }
            }
            let _ = lock.unlock();
            if !pending.exists() {
                return Ok(());
            }
        }
    }
    let repo = ctx.open_repo()?;
    let runs = repo.sweep_orphan_run_state(Duration::from_secs(grace_secs), dry_run)?;
    let activity = sys_sweep.then(|| repo.backfill_write_activity(dry_run)).transpose()?;
    let archive_days = if sys_sweep { repo.load_project_local_config()?.lines.archive_after_days } else { None };
    let archive = match archive_days.filter(|d| *d > 0) {
        Some(days) => Some(run_archive_policy(ctx, &repo, days, !dry_run)?),
        None => None,
    };
    if !dry_run {
        CacheManager::sweep_orphan_work_slots(&repo, false)?;
    }
    if ctx.json {
        let mut out = json!({ "run_state": runs, "caches": [] });
        if let Some(a) = &activity {
            out["line_activity"] = to_value(a)?;
        }
        if let Some(plan) = &archive {
            out["lines"] = to_value(plan)?;
        }
        ctx.emit_json(&out)?;
    } else {
        print_run_state_sweep(&runs);
        match activity.filter(|a| !a.lines.is_empty()) {
            Some(a) if a.dry_run => {
                println!("Line activity: would scan {} line(s) with no record: {}", a.lines.len(), a.lines.join(", "))
            }
            Some(a) => {
                println!(
                    "Line activity: recorded {} of {} line(s) with no record",
                    a.recorded.len() + a.untrusted.len(),
                    a.lines.len()
                );
                if !a.untrusted.is_empty() {
                    println!("  untrusted file times, always shown as active: {}", a.untrusted.join(", "));
                }
                for (line, why) in &a.unrecorded {
                    println!("  not recorded: {line} ({why})");
                }
            }
            None => {}
        }
        if let Some(plan) = &archive {
            print_archive_plan(plan);
        }
    }
    if let Some(plan) = &archive {
        check_batch_failures("archived", &plan.failed, plan.failed.len() + plan.archived.len())?;
    }
    Ok(())
}

pub(crate) fn print_run_state_sweep(rep: &RunStateSweep) {
    let verb = if rep.dry_run { "would remove" } else { "removed" };
    for r in &rep.removed {
        println!("run state {verb}: {} ({:.2} MiB)", r.path, mib(r.bytes));
    }
    for s in &rep.skipped {
        println!("run state skipped: {} ({})", s.path, s.reason);
    }
    if !rep.removed.is_empty() {
        println!("Run state: {verb} {} dirs, {:.2} MiB", rep.removed.len(), mib(rep.freed_bytes));
    }
}

pub fn cmd_cache_clean(ctx: &CliCtx) -> Result<()> {
    let (repo, line_name) = ctx.open_repo_line()?;
    let rep = CacheManager::clean_line_caches(&repo, &line_name)?;
    ctx.emit_or(&rep, || {
        println!("Cleaned line '{line_name}' caches: removed {} dirs, freed {:.2} MiB", rep.removed_dirs, mib(rep.freed_bytes))
    })
}

pub fn cmd_cache_gc(ctx: &CliCtx, max_gb: Option<u64>, dry_run: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    if let Some(gb) = max_gb {
        if dry_run {
            bail!("--dry-run is only supported in reachability GC mode (omit --max-gb)");
        }
        let rep = CacheManager::evict_lru(&repo, 3, gb * GIB)?;
        return ctx.emit_or(&rep, || {
            print_in_use_skipped(&rep.in_use_skipped);
            println!(
                "Cache GC (lru): evicted {} entries, removed {} unpacked trees, freed {:.2} MiB",
                rep.evicted_cache_entries,
                rep.cleaned_unpacked_dirs,
                mib(rep.freed_bytes)
            );
        });
    }
    let rep = CacheManager::gc_unreachable(&repo, dry_run)?;
    ctx.emit_or(&rep, || {
        print_in_use_skipped(&rep.in_use_skipped);
        let (tag, verb) = if rep.dry_run { ("reachable, dry-run", "would remove") } else { ("reachable", "removed") };
        println!(
            "Cache GC ({tag}): {} active line(s), {} root commit(s)\n  build_caches: {} kept ({:.2} MiB), {verb} {} unreachable entries ({:.2} MiB), {} unpacked trees, {} orphan line dirs, {} orphan work slots\n  action_cache: {} entries ({:.2} MiB) kept",
            rep.active_lines, rep.root_commits, rep.kept_cache_entries, mib(rep.kept_cache_bytes),
            rep.evicted_cache_entries, mib(rep.evicted_cache_bytes), rep.cleaned_unpacked_dirs,
            rep.removed_orphan_line_dirs, rep.removed_orphan_work_slots,
            rep.action_cache_entries, mib(rep.action_cache_bytes),
        );
    })
}

pub fn cmd_cache_cc(ctx: &CliCtx, args: Vec<String>) -> Result<i32> {
    if ctx.json {
        bail!("`layr cache cc` passes through raw compiler output and does not support --json");
    }
    let project = ctx.require_project()?;
    if let Some(code) = crate::cc_daemon::try_exec_via_cc_daemon(&ctx.home, &project, &args) {
        return Ok(code);
    }
    Ok(exec_compiler(&ctx.open_repo()?, &args))
}

/// Run a compiler through the project's action cache and its configured remote.
pub(crate) fn exec_compiler(repo: &Repo, args: &[String]) -> i32 {
    let remote = layr_net::PeerActionCache::from_repo(repo).ok().flatten();
    ActionCache::exec_compiler_with_remote(&repo.pool, &repo.db, args, remote.as_ref().map(|r| r as &dyn ActionCacheRemote))
}
