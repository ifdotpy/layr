use crate::context::CliCtx;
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
        let _ = repo.refresh_line_git("main");
        if ctx.json {
            println!(
                "{}",
                serde_json::json!({
                    "project": project_name,
                    "path": main_line.path,
                    "imported_oid": oid.to_hex(),
                })
            );
        } else {
            println!("Initialized Layr v2 project '{project_name}' from Git ({})", short_oid(&oid.to_hex()));
            println!("  main line: {}", main_line.path);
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
    let st = repo.status(&line)?;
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
) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    if queue {
        let oid = repo
            .resolve_single_rev(Some(&line), "main", &rev)?
            .ok_or_else(|| anyhow!("cannot resolve '{rev}'"))?;
        let ttl = title.unwrap_or_else(|| format!("Merge {} into {target_ref}", short_oid(&oid)));
        let ch = layr_collab::open_change(&repo, &oid, &target_ref, &ttl, "")?;
        let ch = layr_collab::queue_change(&repo, &ch.id)?;
        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&ch)?);
        } else {
            println!("Queued change {} ({}) -> {}", ch.id, short_oid(&ch.head_oid), ch.target_ref);
        }
        return Ok(());
    }
    let res = repo.merge(&line, &rev)?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&res)?);
        return Ok(());
    }
    if res.has_conflicts {
        println!(
            "Merged into {} with conflicts in: {}",
            short_oid(&res.commit_oid),
            res.conflicted_paths.join(", ")
        );
    } else {
        println!("Merged cleanly -> {}", short_oid(&res.commit_oid));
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
) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = repo.line_new(&name, from.as_deref(), attach_path.as_deref())?;
    // Materialize warm caches declared in layr.toml automatically!
    let rcfg = RepoConfig::load(Path::new(&line.path)).unwrap_or_default();
    if let Some(head_oid) = line.layer_heads.get("main") {
        for (_cname, decl) in &rcfg.caches {
            let _ = layr_cache::CacheManager::materialize_into_line(&repo, &name, decl, head_oid);
        }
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
    repo.line_delete(&name, force)?;
    println!("Deleted line '{name}'");
    Ok(())
}

pub fn cmd_line_fork(ctx: &CliCtx, dst: String, from_line: Option<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let src = from_line.unwrap_or_else(|| ctx.active_line());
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
    let layers = repo.list_layers()?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&layers)?);
        return Ok(());
    }
    for l in layers {
        println!(
            "{:<14} {:<10} paths={:?} peers={}",
            l.name,
            l.visibility.as_str(),
            l.paths,
            l.wrapped_keys.len()
        );
    }
    Ok(())
}

pub fn cmd_layer_create(ctx: &CliCtx, name: String, paths: Vec<String>) -> Result<()> {
    let repo = ctx.open_repo()?;
    let l = repo.create_private_layer(&name, paths)?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&l)?);
    } else {
        println!("Created encrypted layer '{}' (paths={:?})", l.name, l.paths);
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
pub fn cmd_fsmonitor(ctx: &CliCtx, _version: u32, _token: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let line = ctx.active_line();
    let st = repo.status(&line)?;
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut out = io::stdout().lock();
    write!(out, "{now_ns}\0")?;
    for items in st.changes_by_layer.values() {
        for e in items {
            write!(out, "{}\0", e.path)?;
        }
    }
    out.flush()?;
    Ok(())
}
