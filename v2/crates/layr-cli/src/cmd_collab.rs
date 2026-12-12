use crate::context::CliCtx;
use crate::host_vfs::{
    host_health, host_try_fsmonitor, host_try_mount_line, host_try_unmount_line, MountLineRequest,
};
use anyhow::{anyhow, bail, Result};
use layr_cache::{ActionCache, CacheManager, PlatformKey, RustcActionCache, TestCache};
use layr_collab::{
    add_comment, add_review, attach, attach_release_files, attach_screenshot, get_change,
    list_attachments, list_changes, open_change_with_expect, queue_change_with_expect,
    set_change_status, AttachmentKind, ChangeStatus,
};
use layr_core::{now_unix, short_oid, RepoConfig};
use layr_run::{
    bisect, build_sandboxed_command, collect_visible_private_heads, compute_check_fingerprint,
    drain_merge_queue, drain_merge_queue_speculative, resolve_lease_mode, run_workspace,
    try_reuse_unchanged_check, MachineLease, RunSpec, SandboxPolicy, SpeculativeQueueOptions,
    LEASE_TICKET_ENV,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn cmd_run(
    ctx: &CliCtx, rev: String, check: Option<String>, on_peer: Option<String>, save_caches: bool,
    keep: bool, sandbox: bool, no_private: bool, no_net: bool, exclusive: bool, slots: Option<usize>,
    no_lease: bool, mut command: Vec<String>,
) -> Result<i32> {
    let (lease_mode, repo, line) = (resolve_lease_mode(exclusive, slots, no_lease)?, ctx.open_repo()?, ctx.active_line());
    let (mut effective_on_peer, mut declared_check, explicit_cmd_override) = (on_peer, None::<layr_core::CheckDecl>, !command.is_empty());
    let resolved_oid = repo.resolve_single_rev(Some(&line), layr_core::MAIN_LAYER, &rev)?;
    if let Some(ref check_name) = check && !explicit_cmd_override {
        let line_path = repo.get_line(&line)?.map(|l| PathBuf::from(&l.path));
        let committed = resolved_oid.as_deref().and_then(|o| repo.load_effective_config_at_commit(Some(o)).ok());
        let decl_opt = committed.as_ref().and_then(|c| c.checks.get(check_name).cloned()).or_else(|| {
            repo.load_effective_config(line_path.as_deref()).ok().and_then(|c| c.checks.get(check_name).cloned())
        });
        if let Some(decl) = decl_opt {
            if effective_on_peer.is_none() && decl.peer.is_some() { effective_on_peer = decl.peer.clone(); }
            declared_check = Some(decl);
        }
    }
    let live_fuse = effective_on_peer.is_none() && host_health(&ctx.home).map(|h| h.vfs_backend.starts_with("linux-fuse3")).unwrap_or(false);
    if live_fuse {
        let commit_oid = resolved_oid.ok_or_else(|| anyhow!("cannot resolve revision '{rev}'"))?;
        let mut save_caches_eff = save_caches;
        if let Some(ref check_name) = check && command.is_empty() {
            let decl = declared_check.as_ref().ok_or_else(|| anyhow!("check '{check_name}' not defined in layr.toml or project config"))?;
            command = vec!["sh".into(), "-c".into(), decl.command.clone()];
            if decl.save_caches { save_caches_eff = true; }
        }
        if command.is_empty() { bail!("no command provided (pass -- <cmd...> or --check <name>)"); }
        let sb_policy_preflight = SandboxPolicy { enabled: sandbox, no_private, no_network: no_net, ..Default::default() };
        let try_emit_reuse = |ph: &BTreeMap<String, String>| -> Result<bool> {
            let (Some(check_name), Some(decl)) = (&check, &declared_check) else { return Ok(false); };
            if keep || save_caches_eff { return Ok(false); }
            let Some(skipped) = try_reuse_unchanged_check(&repo, &commit_oid, check_name, decl, &command, &sb_policy_preflight, ph, &BTreeMap::new())? else { return Ok(false); };
            if ctx.json {
                ctx.emit_json(&crate::cmd_surface::build_run_digest(&repo, Some(commit_oid.clone()), 0, 0, true, skipped.reused_from_commit.clone(), "", ""))?;
            } else {
                eprintln!("[layr run/fuse3] commit={} check={} SKIPPED_UNCHANGED (reused from {})", short_oid(&commit_oid), check_name, short_oid(skipped.reused_from_commit.as_deref().unwrap_or("")));
            }
            Ok(true)
        };
        if try_emit_reuse(&collect_visible_private_heads(&repo, no_private))? { return Ok(0); }

        let lease = MachineLease::acquire(&ctx.home, lease_mode)?;
        // Snapshot readable private heads ONCE under the lease and use that exact map for both
        // post-lease reuse check, fingerprint, and FUSE mount so they can never diverge!
        let private_heads = collect_visible_private_heads(&repo, no_private);
        if try_emit_reuse(&private_heads)? { drop(lease); return Ok(0); }
        let check_fp = check.as_deref().map(|cname| {
            let inputs = declared_check.as_ref().map(|d| d.inputs.as_slice()).unwrap_or(&[]);
            compute_check_fingerprint(cname, &command, inputs, &sb_policy_preflight, &private_heads, &BTreeMap::new())
        });

        let run_id = format!("run-{}", uuid::Uuid::now_v7().simple());
        let runs_dir = repo.project_dir.join("runs");
        fs::create_dir_all(&runs_dir)?;
        let run_lock_path = runs_dir.join(format!(".{run_id}.lock"));
        let run_lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&run_lock_path)?;
        run_lock.try_lock().map_err(|e| anyhow!("acquire per-run lock {}: {e}", run_lock_path.display()))?;
        let run_mount = runs_dir.join(&run_id);
        let run_state = repo.project_dir.join("vfs-state").join(&run_id);
        let run_git = repo.project_dir.join("git").join(format!("{run_id}.git"));
        let mut owned = crate::cmd_vcs::OwnedDirsGuard::new();
        owned.create_fresh(&run_mount)?;
        owned.create_fresh(&run_state)?;
        owned.create_fresh(&run_git)?;

        let mut layer_heads = BTreeMap::new();
        layer_heads.insert(layr_core::MAIN_LAYER.to_string(), commit_oid.clone());
        layer_heads.extend(private_heads);

        // Prepare native host `.git` + warm caches as ManagedLinks inside the FUSE3 run mount!
        let mut managed_links = BTreeMap::new();
        repo.sync_workspace_git(&run_git, &run_git, layr_core::MAIN_LAYER, Some(&commit_oid))?;
        managed_links.insert(".git".to_string(), run_git.to_string_lossy().to_string());
        let warm_fuse = layr_cache::prepare_fuse_warm_caches(&repo, &run_id, &run_mount, Some(&commit_oid), now_unix())?;
        managed_links.extend(warm_fuse.managed_links);
        let cache_dirs = warm_fuse.cache_dirs;
        let baseline_mtime = warm_fuse.baseline_mtime;
        let fuse_bump_paths = warm_fuse.bump_paths;
        let fuse_fail_closed = warm_fuse.fail_closed;

        #[cfg(unix)]
        let parent_dev = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&runs_dir)?.dev()
        };
        if !host_try_mount_line(&ctx.home, &MountLineRequest {
            project: repo.project.clone(), line_name: run_id.clone(),
            mount_point: run_mount.to_string_lossy().to_string(),
            state_dir: run_state.to_string_lossy().to_string(),
            baseline_mtime, managed_links, layer_heads, use_uring: true,
            write_policy: layr_vfs_core::WritePolicy::default(),
        })? {
            let _ = fs::remove_file(&run_lock_path);
            bail!("layr host unavailable; refusing to execute run in unmounted FUSE workspace");
        }
        #[cfg(unix)]
        let mount_dev = {
            use std::os::unix::fs::MetadataExt;
            let dev = fs::metadata(&run_mount)?.dev();
            if dev == parent_dev {
                let _ = host_try_unmount_line(&ctx.home, &repo.project, &run_id);
                let _ = fs::remove_file(&run_lock_path);
                bail!("FUSE mount '{run_id}' did not attach a distinct kernel mount; refusing to execute");
            }
            dev
        };
        // Keep cleanup armed across sandbox setup & execution; only remove `run_mount` after unmount succeeds!
        struct MountedRunCleanup<'a> { home: &'a Path, project: &'a str, run_id: &'a str, mount: PathBuf, extra: Vec<PathBuf>, lock_file: PathBuf, keep: bool }
        impl Drop for MountedRunCleanup<'_> {
            fn drop(&mut self) {
                if !self.keep {
                    if host_try_unmount_line(self.home, self.project, self.run_id).unwrap_or(false) {
                        let _ = fs::remove_dir_all(&self.mount);
                    }
                    for p in &self.extra { let _ = fs::remove_dir_all(p); }
                }
                let _ = fs::remove_file(&self.lock_file);
            }
        }
        owned.disarm();
        let mut run_cleanup = MountedRunCleanup {
            home: &ctx.home, project: &repo.project, run_id: &run_id, mount: run_mount.clone(),
            extra: vec![run_state.clone(), run_git.clone(), repo.project_dir.join("caches").join(&run_id)],
            lock_file: run_lock_path.clone(),
            keep: false,
        };

        if !fuse_fail_closed && !fuse_bump_paths.is_empty() {
            let bump_ts = std::time::UNIX_EPOCH
                + std::time::Duration::from_secs(now_unix().max(baseline_mtime + 3) as u64);
            for rel in &fuse_bump_paths {
                let p = run_mount.join(rel);
                if let Ok(f) = fs::OpenOptions::new().write(true).open(&p) {
                    let _ = f.set_modified(bump_ts);
                }
            }
        }

        let started = std::time::Instant::now();
        let mut extra_rw_paths: Vec<PathBuf> = cache_dirs.iter().map(|(_, _, p)| p.clone()).collect();
        extra_rw_paths.push(run_git.clone());
        let sb_policy = SandboxPolicy {
            enabled: sandbox,
            no_private,
            no_network: no_net,
            extra_rw_paths,
            extra_ro_paths: vec![
                repo.pool.git_objects_dir(),
                repo.git_packs_dir(),
            ],
            deny_read_paths: vec![repo.project_dir.join("lines")],
        };
        let rest_args: Vec<String> = if command.len() > 1 {
            command[1..].to_vec()
        } else {
            Vec::new()
        };
        let mut cmd = build_sandboxed_command(
            &command[0],
            &rest_args,
            &run_mount,
            &repo.home,
            &sb_policy,
        )?;
        cmd.current_dir(&run_mount)
            .env("LAYR_COMMIT", &commit_oid)
            .env("LAYR_RUN_ID", &run_id);
        if let Some(tid) = lease.ticket_id() {
            cmd.env(LEASE_TICKET_ENV, tid);
        }
        let output = cmd.output()?;
        let duration_ms = started.elapsed().as_millis() as u64;
        // Verify BOTH host registry AND kernel mount identity (`st_dev`) BEFORE publishing caches or
        // signing a check attestation: catches both host shutdown and external `fusermount3 -u`!
        #[cfg(unix)]
        let mount_still_live = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&run_mount).ok().map(|m| m.dev()) == Some(mount_dev)
        };
        #[cfg(not(unix))]
        let mount_still_live = true;
        if !mount_still_live || host_try_fsmonitor(&ctx.home, &repo.project, &run_id, "0").is_none() {
            bail!("FUSE mount '{run_id}' detached during execution; refusing to cache or attest result");
        }

        let exit_code = output.status.code().unwrap_or(1);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        let mut saved_count = 0usize;
        if exit_code == 0 && save_caches_eff {
            for (cname, decl, native_dir) in &cache_dirs {
                if native_dir.is_dir() {
                    let plat = PlatformKey::for_adapter(&decl.adapter);
                    if CacheManager::save_cache(&repo, &commit_oid, cname, native_dir, &decl.adapter, &plat)
                        .is_ok()
                    {
                        saved_count += 1;
                    }
                }
            }
        }

        let mut check_att = None;
        if let Some(ref cname) = check {
            let mut payload = serde_json::json!({
                "check": cname,
                "command": command,
                "exit_code": exit_code,
                "duration_ms": duration_ms,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "vfs": "linux-fuse3",
            });
            if explicit_cmd_override { payload["explicit_override"] = serde_json::Value::Bool(true); }
            if let Some(ref fp) = check_fp {
                payload["check_fingerprint"] = serde_json::Value::String(fp.clone());
            }
            if let Ok(att) = attach(&repo, "commit", &commit_oid, AttachmentKind::Check, payload, &[]) {
                check_att = Some(att.id);
            }
        }

        if keep {
            run_cleanup.keep = true;
            let _ = fs::write(runs_dir.join(format!(".{run_id}.keep")), b"1");
        }
        drop(run_cleanup);
        drop(run_lock);
        let _ = fs::remove_file(&run_lock_path);

        drop(lease);

        if ctx.json {
            let digest = crate::cmd_surface::build_run_digest(
                &repo,
                Some(commit_oid.clone()),
                exit_code,
                duration_ms,
                false,
                None,
                &stdout,
                &stderr,
            );
            ctx.emit_json(&digest)?;
        } else {
            if !stdout.is_empty() {
                print!("{stdout}");
            }
            if !stderr.is_empty() {
                eprint!("{stderr}");
            }
            eprintln!(
                "[layr run/fuse3] commit={} exit={} duration={}ms caches_saved={}",
                short_oid(&commit_oid),
                exit_code,
                duration_ms,
                saved_count
            );
            if let Some(ref att) = check_att {
                eprintln!("[layr run/fuse3] signed check attachment: {att}");
            }
        }
        return Ok(exit_code);
    }

    let res = run_workspace(
        &repo,
        RunSpec {
            rev,
            line_context: Some(line),
            trusted_config_ref: None,
            command,
            check_name: check,
            on_peer: effective_on_peer,
            save_caches,
            keep_workspace: keep,
            env: Default::default(),
            sandbox: SandboxPolicy {
                enabled: sandbox,
                no_private,
                no_network: no_net,
                ..Default::default()
            },
            lease: lease_mode,
        },
    )?;
    if ctx.json {
        let digest = crate::cmd_surface::build_run_digest(
            &repo,
            Some(res.commit_oid.clone()),
            res.exit_code,
            res.duration_ms,
            res.skipped_unchanged,
            res.reused_from_commit.clone(),
            &res.stdout,
            &res.stderr,
        );
        ctx.emit_json(&digest)?;
    } else if res.skipped_unchanged {
        eprintln!(
            "[layr run] commit={} exit=0 SKIPPED_UNCHANGED (reused from {})",
            short_oid(&res.commit_oid),
            short_oid(res.reused_from_commit.as_deref().unwrap_or("")),
        );
        if let Some(ref att) = res.check_attachment_id {
            eprintln!("[layr run] signed check attachment: {att}");
        }
    } else {
        if !res.stdout.is_empty() {
            print!("{}", res.stdout);
        }
        if !res.stderr.is_empty() {
            eprint!("{}", res.stderr);
        }
        eprintln!(
            "[layr run] commit={} peer={} exit={} duration={}ms caches_saved={}",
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
    Ok(res.exit_code)
}

pub fn cmd_bisect(
    ctx: &CliCtx,
    good: String,
    bad: String,
    on_peer: Option<String>,
    command: Vec<String>,
) -> Result<()> {
    let repo = ctx.open_repo()?;
    if command.is_empty() {
        bail!("bisect requires a test command after `--`");
    }
    let res = bisect(&repo, &good, &bad, command, on_peer)?;
    if ctx.json {
        ctx.emit_json(&res)?;
    } else {
        println!(
            "First bad commit: {} (found in {} steps)",
            res.first_bad_oid, res.steps
        );
        for (oid, code) in &res.tested {
            println!("  {} -> exit {code}", short_oid(oid));
        }
    }
    Ok(())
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

pub fn cmd_cache_save(
    ctx: &CliCtx,
    name: Option<String>,
    sweep: bool,
    workspace: Option<PathBuf>,
    erofs: bool,
    erofs_only: bool,
) -> Result<()> {
    let (repo, root, head, explicit_origin) = if let Some(ws) = workspace {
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
        (repo, root.clone(), head, Some(root))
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
        (repo, PathBuf::from(&line.path), head, None)
    };

    let mut rcfg = RepoConfig::load(&root).unwrap_or_default();
    if rcfg.caches.is_empty() && explicit_origin.is_some() {
        let cname = name.clone().unwrap_or_else(|| "target".to_string());
        rcfg.caches.insert(
            cname.clone(),
            layr_core::CacheDecl {
                path: cname,
                adapter: "cargo".to_string(),
                history: 3,
                limit_gb: 20,
            },
        );
    }

    let mut saved = 0usize;
    for (cname, decl) in &rcfg.caches {
        if let Some(ref filter) = name {
            if filter != cname {
                continue;
            }
        }
        let dir = root.join(&decl.path);
        if dir.exists() {
            if sweep {
                let srep = layr_cache::adapter_for_name(&decl.adapter).sweep(&dir)?;
                println!(
                    "Swept '{cname}': removed {} files, freed {:.2} MiB",
                    srep.removed_files,
                    srep.freed_bytes as f64 / (1024.0 * 1024.0)
                );
            }
            if !erofs_only {
                let plat = PlatformKey::for_adapter(&decl.adapter);
                let entry = CacheManager::save_cache_with_origin(
                    &repo,
                    &head,
                    cname,
                    &dir,
                    &decl.adapter,
                    &plat,
                    explicit_origin.as_deref(),
                )?;
                println!(
                    "Saved cache '{cname}' for {} ({} bytes, tree {})",
                    short_oid(&head),
                    entry.bytes,
                    short_oid(&entry.tree_id.to_hex())
                );
            }
            if erofs || erofs_only {
                let erofs_name = format!("{cname}-erofs");
                crate::cmd_node::save_erofs_cache_entry(
                    &repo,
                    &head,
                    &erofs_name,
                    &dir,
                    &decl.adapter,
                    explicit_origin
                        .as_ref()
                        .map(|p| p.to_string_lossy().to_string()),
                    None,
                )?;
            }
            saved += 1;
        }
    }
    if saved == 0 {
        println!("No matching cache directories found in layr.toml / workspace '{}'.", root.display());
    }
    Ok(())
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
    let decl = rcfg.caches.get(&cname);
    let eff_path = cache_path
        .or_else(|| decl.map(|d| d.path.clone()))
        .unwrap_or_else(|| "target".to_string());
    let eff_adapter = adapter
        .or_else(|| decl.map(|d| d.adapter.clone()))
        .unwrap_or_else(|| "cargo".to_string());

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

pub fn cmd_cache_warm(ctx: &CliCtx, name: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line_name = ctx.active_line();
    let line = repo
        .get_line(&line_name)?
        .ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
    let head = line
        .layer_heads
        .get("main")
        .ok_or_else(|| anyhow!("line '{line_name}' has no main commit yet"))?;
    let rcfg = RepoConfig::load(Path::new(&line.path)).unwrap_or_default();
    for (cname, decl) in &rcfg.caches {
        if let Some(ref filter) = name {
            if filter != cname {
                continue;
            }
        }
        let rep = CacheManager::materialize_into_line(&repo, &line_name, decl, head)?;
        println!(
            "Cache '{cname}': warm_hit={} exact={} cold_fallback={} native={}",
            rep.warm_hit,
            rep.exact_hit,
            rep.cold_fallback,
            rep.native_dir.display()
        );
    }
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

pub fn cmd_cache_sweep(ctx: &CliCtx, name: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line_name = ctx.active_line();
    let line = repo
        .get_line(&line_name)?
        .ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
    let rcfg = RepoConfig::load(Path::new(&line.path)).unwrap_or_default();
    for (cname, decl) in &rcfg.caches {
        if let Some(ref filter) = name {
            if filter != cname {
                continue;
            }
        }
        let rep = CacheManager::sweep_line_cache_path(
            &repo,
            &line_name,
            cname,
            &decl.path,
            &decl.adapter,
        )?;
        println!(
            "Swept '{cname}': removed {} files, freed {:.2} MiB",
            rep.removed_files,
            rep.freed_bytes as f64 / (1024.0 * 1024.0)
        );
    }
    Ok(())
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
