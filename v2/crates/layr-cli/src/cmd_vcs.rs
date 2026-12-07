use crate::context::CliCtx;
use crate::host_vfs::{
    host_health, host_try_checkpoint, host_try_fork, host_try_fsmonitor, host_try_mount_line,
    host_try_overlaps, host_try_rollback, host_try_switch_base, host_try_unmount_line,
    ForkLineRequest, MountLineRequest,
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

pub fn cmd_status(ctx: &CliCtx) -> Result<()> {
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
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&st)?);
        return Ok(());
    }
    println!("Project: {}  Line: {}", repo.project, st.line);
    if !st.layer_heads.is_empty() {
        let heads: Vec<String> = st
            .layer_heads
            .iter()
            .map(|(l, oid)| format!("{l}@{}", short_oid(oid)))
            .collect();
        println!("Heads:   {}", heads.join("  "));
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
    Ok(())
}

pub fn cmd_diff(ctx: &CliCtx, rev1: Option<String>, rev2: Option<String>, layer: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    if let (Some(r1), Some(r2)) = (rev1, rev2) {
        let lname = layer.as_deref().unwrap_or("main");
        let o1 = repo
            .resolve_single_rev(Some(&line), lname, &r1)?
            .ok_or_else(|| anyhow!("cannot resolve '{r1}'"))?;
        let o2 = repo
            .resolve_single_rev(Some(&line), lname, &r2)?
            .ok_or_else(|| anyhow!("cannot resolve '{r2}'"))?;
        let c1 = repo.get_commit(&o1)?.ok_or_else(|| anyhow!("commit {o1} not found"))?;
        let c2 = repo.get_commit(&o2)?.ok_or_else(|| anyhow!("commit {o2} not found"))?;
        let f1 = repo.read_commit_files(&c1)?;
        let f2 = repo.read_commit_files(&c2)?;
        let mut all_paths = std::collections::BTreeSet::new();
        for k in f1.keys().chain(f2.keys()) {
            all_paths.insert(k.clone());
        }
        let mut out = String::new();
        for p in all_paths {
            let a = f1.get(&p).map(|f| f.bytes.as_slice()).unwrap_or(&[]);
            let b = f2.get(&p).map(|f| f.bytes.as_slice()).unwrap_or(&[]);
            if a != b {
                out.push_str(&unified_diff(&p, a, b));
            }
        }
        print!("{out}");
        return Ok(());
    }
    let d = repo.diff(&line, layer.as_deref())?;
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
    let commits = repo.commit(
        &line,
        CommitOptions {
            message,
            layer,
            allow_mixed,
            amend,
            paths,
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
        println!("{}", serde_json::to_string_pretty(&commits)?);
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

pub fn cmd_log(ctx: &CliCtx, revset: Option<String>, layer: String, limit: usize) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let commits = repo.log(Some(&line), &layer, revset.as_deref(), limit)?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&commits)?);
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

pub fn cmd_show(ctx: &CliCtx, rev: String, layer: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let oid = repo
        .resolve_single_rev(Some(&line), &layer, &rev)?
        .ok_or_else(|| anyhow!("cannot resolve '{rev}'"))?;
    let c = repo.get_commit(&oid)?.ok_or_else(|| anyhow!("commit {oid} not found"))?;
    let files = repo.read_commit_files(&c).unwrap_or_default();
    let atts = layr_collab::list_attachments(&repo, Some("commit"), Some(&c.oid), None).unwrap_or_default();
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({
                "commit": c,
                "files": files.keys().collect::<Vec<_>>(),
                "attachments": atts,
            })
        );
        return Ok(());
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
    println!("Files ({}):", files.len());
    for k in files.keys() {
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

pub fn cmd_blame(ctx: &CliCtx, path: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let rows = repo.blame(&line, &path)?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    for (oid, author, lineno, text) in rows {
        println!("{} ({:<12} {:>4}) {}", short_oid(&oid), author, lineno, text);
    }
    Ok(())
}

pub fn cmd_merge(
    ctx: &CliCtx,
    rev: String,
    queue: bool,
    target_ref: String,
    title: Option<String>,
    expect: Option<String>,
) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    if queue {
        let oid = repo
            .resolve_single_rev(Some(&line), "main", &rev)?
            .ok_or_else(|| anyhow!("cannot resolve '{rev}'"))?;
        let ttl = title.unwrap_or_else(|| format!("Merge {} into {target_ref}", short_oid(&oid)));
        let ch = layr_collab::open_change_with_expect(
            &repo,
            &oid,
            &target_ref,
            expect.as_deref(),
            &ttl,
            "",
        )?;
        let ch = layr_collab::queue_change(&repo, &ch.id)?;
        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&ch)?);
        } else {
            println!("Queued change {} ({}) -> {}", ch.id, short_oid(&ch.head_oid), ch.target_ref);
        }
        return Ok(());
    }
    let prep = repo.prepare_merge_candidate_with_expect(&line, &rev, expect.as_deref())?;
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
        println!("{}", serde_json::to_string_pretty(&res)?);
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
        println!("{}", serde_json::to_string_pretty(&res)?);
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
    println!("Saved stash {r}");
    Ok(())
}

pub fn cmd_stash_pop(ctx: &CliCtx, stash_ref: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let res = repo.stash_pop(&line, stash_ref.as_deref())?;
    println!("Applied stash -> {} (conflicts={})", short_oid(&res.commit_oid), res.has_conflicts);
    Ok(())
}

pub fn cmd_stash_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let refs = repo.list_refs(Some("main"), Some("refs/stash/"))?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&refs)?);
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
    println!(
        "Reverted {rev} -> {} (conflicts={})",
        short_oid(&res.commit_oid),
        res.has_conflicts
    );
    Ok(())
}

pub fn cmd_undo(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let op = repo.undo()?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&op)?);
    } else {
        println!("Undid op {} [{}]: {}", op.op_id, op.kind, op.summary);
    }
    Ok(())
}

pub fn cmd_op_log(ctx: &CliCtx, limit: usize) -> Result<()> {
    let repo = ctx.open_repo()?;
    let ops = repo.op_log(limit)?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&ops)?);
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

        let line = layr_core::LineRecord {
            name: name.clone(),
            path: mount_point.to_string_lossy().to_string(),
            mount_kind: "fuse".to_string(),
            layer_heads: layer_heads.clone(),
            active_epoch: 0,
            attached_ref: None,
            change_id: layr_core::new_change_id(),
            dirty_paths: Vec::new(),
            created_at: now_unix(),
        };
        repo.db.write(|tx| {
            tx.execute(
                "INSERT INTO lines(name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, created_at)
                 VALUES(?1, ?2, ?3, ?4, 0, NULL, ?5, '[]', ?6)",
                rusqlite::params![
                    line.name,
                    line.path,
                    line.mount_kind,
                    serde_json::to_string(&line.layer_heads)?,
                    line.change_id,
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
            println!("{}", serde_json::to_string_pretty(&line)?);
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
        println!("{}", serde_json::to_string_pretty(&line)?);
    } else {
        println!("Created line '{}' at {}", line.name, line.path);
    }
    Ok(())
}

pub fn cmd_line_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let lines = repo.list_lines()?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&lines)?);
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
                    created_at: now_unix(),
                };
                repo.db.write(|tx| {
                    tx.execute(
                        "INSERT INTO lines(name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, created_at)
                         VALUES(?1, ?2, 'fuse', ?3, 0, NULL, ?4, '[]', ?5)",
                        rusqlite::params![
                            forked.name,
                            forked.path,
                            serde_json::to_string(&forked.layer_heads)?,
                            forked.change_id,
                            forked.created_at,
                        ],
                    )?;
                    Ok(())
                })?;
                if ctx.json {
                    println!("{}", serde_json::to_string_pretty(&forked)?);
                } else {
                    println!("Forked live FUSE3 line '{src}' -> '{}' at {}", forked.name, forked.path);
                }
                return Ok(());
            }
        }
    }

    let forked = repo.line_fork(&src, &dst)?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&forked)?);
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
            if src.is_file() {
                if let Some(p) = dst.parent() {
                    fs::create_dir_all(p)?;
                }
                let _ = layr_objects::reflink_file(&src, &dst);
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
        println!("{}", serde_json::to_string_pretty(&meta)?);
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
    println!("Rolled back line '{line_name}' to checkpoint epoch {target}");
    Ok(())
}

pub fn cmd_checkpoint_list(ctx: &CliCtx) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line_name = ctx.active_line();
    let ckpt_root = repo.project_dir.join("checkpoints").join(&line_name);
    let list = load_cli_checkpoints(&ckpt_root);
    if list.is_empty() {
        println!("(no checkpoints for line '{line_name}')");
        return Ok(());
    }
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&list)?);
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
        if meta.is_dir() {
            fs::create_dir_all(&dp)?;
            copy_overlay_dir(&sp, &dp)?;
        } else if meta.is_file() {
            if let Some(p) = dp.parent() {
                fs::create_dir_all(p)?;
            }
            let _ = layr_objects::reflink_file(&sp, &dp);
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
    println!("Set {layer}:{name} -> {}", short_oid(&oid));
    Ok(())
}

pub fn cmd_ref_list(ctx: &CliCtx, layer: Option<String>, prefix: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let refs = repo.list_refs(layer.as_deref(), prefix.as_deref())?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&refs)?);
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
        println!("{}", serde_json::to_string_pretty(&layers)?);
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
        println!("{}", serde_json::to_string_pretty(&l)?);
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
        println!("{}", serde_json::to_string_pretty(&pin)?);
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
        println!("{}", serde_json::to_string_pretty(&pins)?);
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
            serde_json::to_string_pretty(&serde_json::json!({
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
        println!("{}", serde_json::to_string_pretty(&cfg)?);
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

pub fn cmd_config_get(ctx: &CliCtx, key: String) -> Result<()> {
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
        bail!("unsupported config key '{key}' (use check.<name>, protect.<ref>, or cache.<name>)");
    };
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "key": key, "value": value }))?
        );
    } else {
        println!("{value}");
    }
    Ok(())
}

pub fn cmd_config_set(ctx: &CliCtx, key: String, value: String) -> Result<()> {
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
            });
        entry.command = value.clone();
    } else {
        bail!("unsupported config set key '{key}' (currently supports check.<name>)");
    }
    repo.save_repo_config(&cfg)?;
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "ok": true, "key": key, "value": value }))?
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
