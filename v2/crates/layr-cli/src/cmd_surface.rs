//! Unified v2.3 CLI surface handlers (`new`, `fork`, `close`, `snap`, `undo`, `run`, `review`,
//! `land`, `pull`, `push`, `trust`, `daemon`, `sys`, `git`).
//!
//! Every verb delegates directly to the existing battle-tested `cmd_vcs`, `cmd_collab`,
//! `cmd_net`, `cmd_node`, and `cmd_release` implementations so storage, security, and
//! Git/OCI compatibility remain 100% identical while eliminating legacy command sprawl.

use crate::cmd_collab;
use crate::cmd_net;
use crate::cmd_node;
use crate::cmd_release;
use crate::cmd_vcs;
use crate::context::CliCtx;
use anyhow::{anyhow, bail, Result};
use layr_node::{
    run_node_daemon, run_snapshotter_server, BlockBackendMode, NodeDaemonConfig, SnapshotterConfig,
};
use std::path::{Path, PathBuf};

fn is_remote_source(s: &str) -> bool {
    s.starts_with("peer://")
        || s.starts_with("layr://")
        || s.starts_with("s3://")
        || s.starts_with("http://")
        || s.starts_with("https://")
        || s.starts_with("git://")
        || s.starts_with("git@")
}

/// `layr new [src] [name]` — create a new project, import from local Git, or lazily clone a remote.
pub fn cmd_new(
    ctx: &CliCtx,
    src: Option<String>,
    name: Option<String>,
    from_git: Option<PathBuf>,
    full: bool,
    remote_name: String,
    priority: u32,
) -> Result<()> {
    if let Some(git_dir) = from_git {
        return cmd_vcs::cmd_init(ctx, src.or(name), Some(git_dir));
    }
    match src {
        None => cmd_vcs::cmd_init(ctx, name, None),
        Some(s) if is_remote_source(&s) => {
            let project = name
                .or_else(|| {
                    s.trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .map(|seg| seg.trim_end_matches(".git").to_string())
                        .filter(|seg| !seg.is_empty())
                })
                .ok_or_else(|| anyhow!("specify a project name: `layr new {s} <project>`"))?;
            cmd_net::cmd_clone(ctx, s, project, !full, remote_name, priority)
        }
        Some(s) => {
            let candidate = Path::new(&s);
            if candidate.join(".git").exists() || candidate.join("HEAD").is_file() {
                cmd_vcs::cmd_init(ctx, name, Some(candidate.to_path_buf()))
            } else if let Some(proj) = name {
                // `layr new <remote-alias> <project>`
                cmd_net::cmd_clone(ctx, s, proj, !full, remote_name, priority)
            } else {
                cmd_vcs::cmd_init(ctx, Some(s), None)
            }
        }
    }
}

pub struct ForkOptions {
    pub name: Option<String>,
    pub from: Option<String>,
    pub from_line: Option<String>,
    pub attach: Option<PathBuf>,
    pub mount: Vec<String>,
    pub no_private: bool,
    pub read_only: bool,
    pub allow_write: Vec<String>,
    pub deny_write: Vec<String>,
    pub list: bool,
    pub remote: Option<String>,
    pub socket: PathBuf,
    pub pod_id: Option<String>,
    pub cache_name: String,
    pub target_path: String,
    pub workspace: Option<PathBuf>,
    pub s3: Option<String>,
    pub tree_id: Option<String>,
    pub from_state: Option<String>,
    pub extra_lower: Vec<String>,
    pub mode: String,
    pub skip_git_mtime_sync: bool,
    pub mount_crash: bool,
}

/// `layr fork` — open an instant CoW workspace (code + layers + warm caches, or `crash:<id>`).
pub fn cmd_fork(ctx: &CliCtx, opts: ForkOptions) -> Result<()> {
    if opts.list || (opts.name.is_none() && opts.from.is_none() && opts.pod_id.is_none()) {
        return cmd_vcs::cmd_line_list(ctx);
    }

    // 1. Restore a frozen crash snapshot: `layr fork [out_dir] --from crash:<state_id>`
    if let Some(ref from_spec) = opts.from {
        if let Some(state_id) = from_spec.strip_prefix("crash:") {
            let out_dir = opts
                .name
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(format!("./crash-{}", &state_id[..state_id.len().min(10)])));
            return cmd_node::cmd_debug_restore(
                ctx,
                state_id.to_string(),
                out_dir,
                opts.remote,
                opts.socket,
                opts.mount_crash,
            );
        }
    }

    // 2. Cluster node CoW mount: `layr fork --pod-id <pod> ...`
    if let Some(pod_id) = opts.pod_id {
        return cmd_node::cmd_node_mount(
            ctx,
            opts.socket,
            opts.workspace,
            opts.cache_name,
            opts.target_path,
            pod_id,
            opts.remote,
            opts.s3,
            opts.tree_id,
            opts.from_state,
            opts.extra_lower,
            opts.mode,
            opts.skip_git_mtime_sync,
        );
    }

    let name = opts
        .name
        .ok_or_else(|| anyhow!("missing workspace name (use `layr fork <name>` or `layr fork --list`)"))?;

    // 3. Fork dirty working copy from another live line, or create fresh CoW workspace.
    if opts.from_line.is_some() && opts.from.is_none() && opts.attach.is_none() && !opts.no_private && !opts.read_only {
        cmd_vcs::cmd_line_fork(ctx, name.clone(), opts.from_line)?;
    } else {
        cmd_vcs::cmd_line_new(
            ctx,
            name.clone(),
            opts.from,
            opts.attach,
            opts.no_private,
            opts.read_only,
            opts.allow_write,
            opts.deny_write,
        )?;
    }

    // 4. Optional immediate cache warming (`--mount target,node_modules`)
    if !opts.mount.is_empty() {
        let mut line_ctx = ctx.clone();
        line_ctx.line = Some(name);
        // When parent `fork` already emitted a single JSON object on stdout, do not append a
        // second stream of human cache-warm lines to stdout.
        if !ctx.json {
            for cache_name in opts.mount {
                let filter = if cache_name == "all" { None } else { Some(cache_name) };
                cmd_collab::cmd_cache_warm(&line_ctx, filter)?;
            }
        } else {
            let repo = line_ctx.open_repo()?;
            let lname = line_ctx.active_line();
            if let Ok(Some(line)) = repo.get_line(&lname) {
                if let Some(head_oid) = line.layer_heads.get("main") {
                    let rcfg = layr_core::RepoConfig::load(std::path::Path::new(&line.path)).unwrap_or_default();
                    for cache_name in opts.mount {
                        for (cname, decl) in &rcfg.caches {
                            if cache_name == "all" || cname == &cache_name {
                                let _ = layr_cache::CacheManager::materialize_into_line(&repo, &lname, decl, head_oid);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Collect public (`main`-layer) repo-relative paths touched by a line: uncommitted main-layer
/// working-tree edits plus committed changes between `merge_base(main, line_head)` and `line_head`.
/// Private/encrypted layers are intentionally excluded so plaintext note attachments never leak
/// private filenames during peer sync.
pub(crate) fn collect_line_touched_paths(repo: &layr_core::Repo, line_name: &str) -> Vec<String> {
    let mut paths = Vec::new();
    if let Ok(st) = repo.status(line_name) {
        if let Some(items) = st.changes_by_layer.get("main") {
            for e in items {
                paths.push(e.path.clone());
            }
        }
    }
    if let Ok(Some(line)) = repo.get_line(line_name) {
        if let Some(line_head) = line.layer_heads.get("main") {
            let main_head = repo
                .get_ref("main", "refs/heads/main")
                .ok()
                .flatten()
                .map(|r| r.target_oid);
            if let Some(main_oid) = main_head {
                if main_oid != *line_head {
                    // Compare against merge-base so advancing `main` never tags unrelated commits
                    // from other lines on a stale fork.
                    let compare_base = repo
                        .merge_base(&main_oid, line_head)
                        .ok()
                        .flatten()
                        .unwrap_or(main_oid);
                    if compare_base != *line_head {
                        if let Ok(Some(diff_paths)) = repo.changed_paths_between(&compare_base, line_head) {
                            paths.extend(diff_paths);
                        }
                    }
                }
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Snapshot `main`-layer head OIDs across all lines before an undo operation.
pub(crate) fn snapshot_all_line_main_heads(repo: &layr_core::Repo) -> std::collections::BTreeMap<String, String> {
    repo.list_lines()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|l| l.layer_heads.get("main").cloned().map(|h| (l.name, h)))
        .collect()
}

/// After `repo.undo()`, compute which lines' `main` heads moved and collect their changed paths
/// + target OID so project-wide undos always attribute `--reason` to the actual undone workspace.
pub(crate) fn diff_undone_line_heads(
    repo: &layr_core::Repo,
    pre_heads: &std::collections::BTreeMap<String, String>,
) -> (Option<String>, Vec<String>) {
    let post_heads = snapshot_all_line_main_heads(repo);
    let mut paths = Vec::new();
    let mut target_oid = None;
    for (line_name, pre_oid) in pre_heads {
        if let Some(post_oid) = post_heads.get(line_name) {
            if pre_oid != post_oid {
                if target_oid.is_none() {
                    target_oid = Some(post_oid.clone());
                }
                if let Ok(Some(diff_paths)) = repo.changed_paths_between(post_oid, pre_oid) {
                    paths.extend(diff_paths);
                }
            }
        }
    }
    paths.sort();
    paths.dedup();
    (target_oid, paths)
}

/// Record a signed `rejected` note for an abandoned workspace or undone attempt so future
/// `layr why <path>` calls warn agents before repeating the same dead end.
pub(crate) fn record_rejected_note(
    repo: &layr_core::Repo,
    target_oid: Option<&str>,
    reason: &str,
    paths: &[String],
) -> Result<()> {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let (target_kind, target_id) = match target_oid {
        Some(oid) if !oid.is_empty() => ("commit", oid),
        _ => ("ref", "refs/heads/main"),
    };
    let _ = layr_collab::add_note(repo, target_kind, target_id, "rejected", trimmed, paths)?;
    Ok(())
}

/// `layr close <name>` — close a local workspace or unmount a node pod mount.
pub fn cmd_close(
    ctx: &CliCtx,
    name: Option<String>,
    force: bool,
    reason: Option<String>,
    pod_id: Option<String>,
    socket: PathBuf,
) -> Result<()> {
    if let Some(pid) = pod_id {
        return cmd_node::cmd_node_unmount(ctx, socket, pid);
    }
    let line_name = name.ok_or_else(|| anyhow!("specify a workspace name: `layr close <name>`"))?;
    let note_ctx = if let Some(ref r) = reason {
        if !r.trim().is_empty() {
            let repo = ctx.open_repo()?;
            let paths = collect_line_touched_paths(&repo, &line_name);
            let target_oid = repo
                .get_line(&line_name)?
                .and_then(|l| l.layer_heads.get("main").cloned());
            Some((target_oid, paths, r.clone()))
        } else {
            None
        }
    } else {
        None
    };
    cmd_vcs::cmd_line_delete(ctx, line_name, force)?;
    // Line deletion already succeeded; recording the secondary `--reason` note is best-effort so
    // a note failure never reports close as failed. Skip attaching an unscoped empty-paths note
    // (e.g. closing an untouched stale fork) so unrelated files on a shared base commit are never polluted.
    if let Some((target_oid, paths, r)) = note_ctx {
        if !paths.is_empty() {
            if let Ok(repo) = ctx.open_repo() {
                if let Err(e) = record_rejected_note(&repo, target_oid.as_deref(), &r, &paths) {
                    eprintln!("warning: line closed, but failed to record --reason note: {e}");
                }
            }
        }
    }
    Ok(())
}

pub struct SnapOptions {
    pub message: Option<String>,
    pub message_flag: Option<String>,
    pub layer: Option<String>,
    pub amend: bool,
    pub allow_mixed: bool,
    pub checkpoint: bool,
    pub artifact: Option<String>,
    pub format: String,
    pub sweep: bool,
    pub workspace: Option<PathBuf>,
    pub image_path: Option<PathBuf>,
    pub pod_id: Option<String>,
    pub socket: PathBuf,
    pub remote: Option<String>,
    pub s3: Option<String>,
    pub push_oci: Option<String>,
    pub oci_token: Option<String>,
    pub arch: String,
    pub os: String,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub workdir: String,
    pub user: String,
    pub notes: Option<String>,
    pub paths: Vec<String>,
}

/// `layr snap` — commit code (`HEAD`), save a 1ms checkpoint (`--checkpoint`), or snapshot an
/// immutable binary artifact (`--artifact <name|path>`) without moving `HEAD`.
pub fn cmd_snap(ctx: &CliCtx, opts: SnapOptions) -> Result<()> {
    // 1. Binary artifact / cache / image / crash snapshot (NEVER moves HEAD!)
    if let Some(artifact) = opts.artifact {
        let fmt = opts.format.to_ascii_lowercase();
        match fmt.as_str() {
            "crash" => {
                let dir = {
                    let p = PathBuf::from(&artifact);
                    if p.exists() { Some(p) } else { None }
                };
                return cmd_node::cmd_debug_freeze(
                    ctx,
                    opts.socket,
                    opts.pod_id,
                    dir,
                    opts.workspace,
                    None,
                    None,
                    opts.notes.or(opts.message).or(opts.message_flag),
                    opts.remote,
                );
            }
            "ext4" | "block-cow" => {
                let (name, img) = match opts.image_path {
                    Some(p) => (artifact, p),
                    None => {
                        let p = PathBuf::from(&artifact);
                        let n = p
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("ext4")
                            .to_string();
                        (n, p)
                    }
                };
                return cmd_node::cmd_cache_save_ext4(
                    ctx,
                    name,
                    img,
                    opts.workspace.unwrap_or_else(|| PathBuf::from(".")),
                );
            }
            "erofs" => {
                let p = PathBuf::from(&artifact);
                if opts.push_oci.is_some() || (p.exists() && opts.workspace.is_none()) {
                    return cmd_node::cmd_image_compose(
                        ctx,
                        vec![p],
                        opts.arch,
                        opts.os,
                        opts.entrypoint,
                        opts.cmd,
                        opts.env,
                        opts.workdir,
                        opts.user,
                        opts.remote,
                        opts.s3,
                        opts.push_oci,
                        opts.oci_token,
                    );
                }
                return cmd_collab::cmd_cache_save(
                    ctx,
                    Some(artifact),
                    opts.sweep,
                    opts.workspace,
                    false,
                    true,
                );
            }
            "tree" => {
                return cmd_collab::cmd_cache_save(
                    ctx,
                    Some(artifact),
                    opts.sweep,
                    opts.workspace,
                    false,
                    false,
                );
            }
            other => bail!(
                "unknown --format '{other}' (expected one of: tree, erofs, ext4, block-cow, crash)"
            ),
        }
    }

    // Fix positional arg ambiguity: when `-m <msg>` is passed alongside positional path(s)
    // (`layr snap -m "msg" src/a.rs`), clap puts the first path into `opts.message`.
    let mut paths = opts.paths;
    let effective_msg = match (opts.message_flag, opts.message) {
        (Some(m), Some(first_path)) => {
            paths.insert(0, first_path);
            Some(m)
        }
        (Some(m), None) => Some(m),
        (None, Some(m)) => Some(m),
        (None, None) => None,
    };

    // 2. Lightweight working-copy checkpoint (`--checkpoint`, or bare `layr snap` with no message)
    if opts.checkpoint
        || (effective_msg.is_none()
            && !opts.amend
            && opts.layer.is_none()
            && paths.is_empty())
    {
        return cmd_vcs::cmd_checkpoint_save(ctx, effective_msg);
    }

    // 3. Standard code snapshot (moves HEAD with layer routing + leak guard)
    let message = effective_msg.ok_or_else(|| {
        anyhow!("provide a snapshot message: `layr snap \"fix planner\"` (or omit flags for a checkpoint)")
    })?;
    cmd_vcs::cmd_commit(ctx, message, opts.layer, opts.amend, opts.allow_mixed, paths)
}

/// `layr undo` — undo last op, view op-log (`--log`), or rollback a checkpoint (`--checkpoint`).
pub fn cmd_undo_surface(
    ctx: &CliCtx,
    show_log: bool,
    limit: usize,
    checkpoint: Option<u32>,
    list_checkpoints: bool,
    reason: Option<String>,
    expected_op_id: Option<String>,
) -> Result<()> {
    if list_checkpoints {
        return cmd_vcs::cmd_checkpoint_list(ctx);
    }
    if show_log {
        return cmd_vcs::cmd_op_log(ctx, limit);
    }
    let pre_state = if let Some(ref r) = reason {
        if !r.trim().is_empty() {
            let repo = ctx.open_repo()?;
            let line_name = ctx.active_line();
            let pre_dirty = if checkpoint.is_some() {
                collect_line_touched_paths(&repo, &line_name)
            } else {
                Vec::new()
            };
            let pre_all_heads = snapshot_all_line_main_heads(&repo);
            Some((line_name, pre_all_heads, pre_dirty, r.clone()))
        } else {
            None
        }
    } else {
        None
    };

    if let Some(epoch) = checkpoint {
        cmd_vcs::cmd_checkpoint_rollback(ctx, Some(epoch))?;
    } else {
        cmd_vcs::cmd_undo(ctx, expected_op_id)?;
    }

    // Undo/rollback already succeeded; recording the `--reason` note is best-effort so a note
    // write error never causes a caller retry to undo a second operation.
    if let Some((line_name, pre_all_heads, mut paths, r)) = pre_state {
        let note_res: Result<()> = (|| {
            let repo = ctx.open_repo()?;
            let target_oid = if checkpoint.is_some() {
                let post_dirty = collect_line_touched_paths(&repo, &line_name);
                paths.extend(post_dirty);
                paths.sort();
                paths.dedup();
                repo.get_line(&line_name)?
                    .and_then(|l| l.layer_heads.get("main").cloned())
            } else {
                let (moved_target, moved_paths) = diff_undone_line_heads(&repo, &pre_all_heads);
                paths.extend(moved_paths);
                paths.sort();
                paths.dedup();
                moved_target.or_else(|| {
                    repo.get_line(&line_name)
                        .ok()
                        .flatten()
                        .and_then(|l| l.layer_heads.get("main").cloned())
                })
            };
            record_rejected_note(&repo, target_oid.as_deref(), &r, &paths)
        })();
        if let Err(e) = note_res {
            eprintln!("warning: undo succeeded, but failed to record --reason note: {e}");
        }
    }
    Ok(())
}

pub struct UnifiedRunOptions {
    pub rev: String,
    pub check: Option<String>,
    pub memo: Option<String>,
    pub bisect: Option<String>,
    pub on_peer: Option<String>,
    pub freeze_on_fail: bool,
    pub save_caches: bool,
    pub keep: bool,
    pub sandbox: bool,
    pub no_private: bool,
    pub no_net: bool,
    pub exclusive: bool,
    pub slots: Option<usize>,
    pub no_lease: bool,
    pub workspace: PathBuf,
    pub remote: Option<String>,
    pub env_keys: Vec<String>,
    pub exclude: Vec<String>,
    pub extra_inputs: Vec<String>,
    pub cache_failures: bool,
    pub no_cache: bool,
    pub socket: PathBuf,
    pub command: Vec<String>,
}

/// Build a token-compact [`layr_api::RunDigest`] from raw command output, storing the full
/// combined log in `repo.pool` under `log_ref` so agents can inspect full details on demand
/// via `layr_show(log_ref=...)` without flooding context windows.
pub(crate) fn build_run_digest(
    repo: &layr_core::Repo,
    commit_oid: Option<String>,
    exit_code: i32,
    duration_ms: u64,
    skipped: bool,
    reused_from_commit: Option<String>,
    stdout: &str,
    stderr: &str,
) -> layr_api::RunDigest {
    let mut combined = String::with_capacity(stdout.len() + stderr.len() + 2);
    combined.push_str(stdout);
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(stderr);
    }
    let log_ref = if combined.is_empty() {
        None
    } else {
        repo.pool.put_blob(combined.as_bytes()).ok().map(|id| id.to_hex())
    };
    let cap_line = |s: &str| -> String {
        if s.chars().count() <= 400 {
            s.to_string()
        } else {
            let head: String = s.chars().take(400).collect();
            format!("{head}…")
        }
    };
    let all_lines: Vec<&str> = combined.lines().collect();
    let total_lines = all_lines.len();
    let mut signal_lines = Vec::new();
    for line in &all_lines {
        let lower = line.to_ascii_lowercase();
        if lower.contains("error")
            || lower.contains("failed")
            || lower.contains("panicked")
            || lower.contains("fatal:")
            || lower.contains("assertion")
            || lower.contains("traceback")
            || lower.starts_with("warning:")
        {
            signal_lines.push(cap_line(line));
            if signal_lines.len() >= 30 {
                break;
            }
        }
    }
    let tail_start = total_lines.saturating_sub(40);
    let tail: Vec<String> = all_lines[tail_start..]
        .iter()
        .map(|s| cap_line(s))
        .collect();
    layr_api::RunDigest {
        exit_code,
        duration_ms,
        commit_oid,
        skipped,
        reused_from_commit,
        log_ref,
        total_lines,
        signal_lines,
        tail,
    }
}

/// Unified `layr run` supporting checks (`check:<name>` or `--check`), `--memo`, `--bisect`,
/// `--on <peer>`, `--sandbox`, and `--freeze-on-fail`.
pub fn cmd_run_unified(ctx: &CliCtx, mut opts: UnifiedRunOptions) -> Result<i32> {
    // Allow shorthand `layr run check:fast`
    if opts.check.is_none() {
        if let Some(cname) = opts.rev.strip_prefix("check:") {
            opts.check = Some(cname.to_string());
            opts.rev = "@".to_string();
        }
    }

    // 1. Bisect mode: `layr run --bisect good..bad -- <cmd...>`
    if let Some(range) = opts.bisect {
        let (good, bad) = range
            .split_once("..")
            .ok_or_else(|| anyhow!("--bisect expects `<good>..<bad>`, got '{range}'"))?;
        cmd_collab::cmd_bisect(
            ctx,
            good.to_string(),
            bad.to_string(),
            opts.on_peer,
            opts.command,
        )?;
        return Ok(0);
    }

    // 2. Sound VFS memoization mode: `layr run --memo <name> -- <cmd...>`
    if let Some(memo_name) = opts.memo {
        let lease_mode = layr_run::resolve_lease_mode(opts.exclusive, opts.slots, opts.no_lease)?;
        let lease = layr_run::MachineLease::acquire(&ctx.home, lease_mode)?;
        // Propagate active lease ticket directly to the memoized child command without mutating process env.
        let extra_env: Vec<(String, String)> = lease
            .ticket_id()
            .map(|tid| (layr_run::LEASE_TICKET_ENV.to_string(), tid.to_string()))
            .into_iter()
            .collect();
        let res = cmd_node::cmd_memo_run(
            ctx,
            memo_name.clone(),
            opts.workspace.clone(),
            opts.env_keys,
            opts.exclude,
            opts.extra_inputs,
            opts.remote.clone(),
            opts.cache_failures,
            opts.no_cache,
            extra_env,
            opts.command.clone(),
        );
        drop(lease);
        let code = res?;
        if code != 0 && opts.freeze_on_fail {
            let cmd_str = opts.command.join(" ");
            let _ = cmd_node::cmd_debug_freeze(
                ctx,
                opts.socket,
                None,
                Some(opts.workspace.clone()),
                Some(opts.workspace),
                Some(cmd_str),
                Some(code),
                Some(format!("auto-frozen on memo '{memo_name}' failure")),
                opts.remote,
            );
        }
        return Ok(code);
    }

    // 3. Standard ephemeral / check / remote-peer execution
    let code = cmd_collab::cmd_run(
        ctx,
        opts.rev,
        opts.check.clone(),
        opts.on_peer,
        opts.save_caches,
        opts.keep,
        opts.sandbox,
        opts.no_private,
        opts.no_net,
        opts.exclusive,
        opts.slots,
        opts.no_lease,
        opts.command.clone(),
    )?;
    if code != 0 && opts.freeze_on_fail {
        let label = opts
            .check
            .unwrap_or_else(|| opts.command.join(" "));
        let _ = cmd_node::cmd_debug_freeze(
            ctx,
            opts.socket,
            None,
            Some(opts.workspace.clone()),
            Some(opts.workspace),
            Some(label),
            Some(code),
            Some("auto-frozen via `layr run --freeze-on-fail`".into()),
            opts.remote,
        );
    }
    Ok(code)
}

/// `layr land` — land changes into a target branch (merge, `--expect` CAS, or speculative queue).
#[allow(clippy::too_many_arguments)]
pub fn cmd_land(
    ctx: &CliCtx,
    rev: Option<String>,
    target: Option<String>,
    expect: Option<String>,
    queue: bool,
    title: Option<String>,
    speculative: bool,
    max_parallel: usize,
    peers: Vec<String>,
    drain: bool,
    list_queue: bool,
) -> Result<()> {
    if list_queue {
        return cmd_collab::cmd_queue_list(ctx);
    }
    if drain || (rev.is_none() && (speculative || !peers.is_empty())) {
        return cmd_collab::cmd_queue_run(ctx, speculative, max_parallel, peers);
    }
    if queue {
        let q_target = target.unwrap_or_else(|| "refs/heads/main".to_string());
        cmd_vcs::cmd_merge(ctx, rev, true, Some(q_target), title, expect)?;
        if speculative || !peers.is_empty() {
            cmd_collab::cmd_queue_run(ctx, speculative, max_parallel, peers)?;
        }
        return Ok(());
    }
    cmd_vcs::cmd_merge(ctx, rev, false, target, title, expect)
}

/// `layr push` extended with explicit `oci://` image publishing (`layr push oci://... --from <dir>`).
#[allow(clippy::too_many_arguments)]
pub fn cmd_push_unified(
    ctx: &CliCtx,
    remote: Option<String>,
    layers: Vec<String>,
    caches: bool,
    tags: bool,
    all: bool,
    expect: Option<String>,
    branch: Option<String>,
    force: bool,
    keep_cache_entries: Option<usize>,
    from_dirs: Vec<PathBuf>,
    oci_token: Option<String>,
    arch: String,
    os: String,
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    env: Vec<String>,
    workdir: String,
    user: String,
) -> Result<()> {
    if let Some(ref target) = remote {
        if let Some(oci_ref) = target.strip_prefix("oci://") {
            if from_dirs.is_empty() {
                bail!("pass `--from <rootfs_dir_or_tar>` when pushing an OCI image: `layr push {target} --from ./rootfs`");
            }
            return cmd_node::cmd_image_compose(
                ctx,
                from_dirs,
                arch,
                os,
                entrypoint,
                cmd,
                env,
                workdir,
                user,
                None,
                None,
                Some(oci_ref.to_string()),
                oci_token,
            );
        }
    }
    if let Some(branch) = branch {
        if tags || all || caches || expect.is_some() || !layers.is_empty() {
            bail!("--branch cannot be combined with --tags, --all, --caches, --expect or --layer");
        }
        return cmd_net::cmd_push_branch(ctx, remote, &branch, force);
    }
    cmd_net::cmd_push(ctx, remote, layers, caches, tags, all, expect, keep_cache_entries)
}

pub struct DaemonStartOptions {
    pub role: String,
    pub listen: String,
    pub autoupdate: bool,
    pub autoupdate_interval_secs: u64,
    pub pair: bool,
    pub layers: Vec<String>,
    pub ttl: u64,
    pub pair_project: Option<String>,
    pub keep_cache_entries: usize,
    pub gc_interval_secs: u64,
    pub gc_grace_secs: u64,
    pub prewarm_pool: bool,
    pub socket: PathBuf,
    pub data_root: PathBuf,
    pub mount_root: PathBuf,
    pub peer: Option<String>,
    pub s3: Option<String>,
    pub mem_cache_mb: usize,
    pub uid: u16,
    pub gid: u16,
    pub metrics_listen: Option<String>,
    pub block_backend: String,
    pub snapshotter: bool,
    pub snapshotter_socket: PathBuf,
    pub snapshotter_root: PathBuf,
}

/// `layr daemon start --role local|peer|node` — one unified daemon entry point.
pub fn cmd_daemon_start(ctx: &CliCtx, opts: DaemonStartOptions) -> Result<()> {
    match opts.role.to_ascii_lowercase().as_str() {
        "local" => cmd_net::cmd_host_start(
            ctx,
            opts.listen,
            opts.autoupdate,
            opts.autoupdate_interval_secs,
        ),
        "peer" => cmd_net::cmd_peer_serve(
            ctx,
            cmd_net::PeerServeOptions {
                listen: opts.listen,
                enable_pair: opts.pair,
                pair_caps: None,
                pair_layers: opts.layers,
                pair_ttl: opts.ttl,
                pair_project: opts.pair_project,
                keep_cache_entries: opts.keep_cache_entries,
                gc_interval_secs: opts.gc_interval_secs,
                gc_grace_secs: opts.gc_grace_secs,
                prewarm_pool: opts.prewarm_pool,
            },
        ),
        "node" => {
            if !opts.snapshotter {
                return cmd_node::cmd_node_serve(
                    ctx,
                    opts.socket,
                    opts.data_root,
                    opts.mount_root,
                    opts.peer,
                    opts.s3,
                    opts.mem_cache_mb,
                    opts.uid,
                    opts.gid,
                    opts.metrics_listen,
                    opts.block_backend,
                );
            }
            let backend: BlockBackendMode = opts.block_backend.parse()?;
            let node_cfg = NodeDaemonConfig {
                socket_path: opts.socket.clone(),
                data_root: opts.data_root,
                mount_root: opts.mount_root,
                layr_home: ctx.home.clone(),
                peer_url: opts.peer.clone(),
                s3_prefix: opts.s3,
                mem_cache_mb: opts.mem_cache_mb,
                default_uid: opts.uid,
                default_gid: opts.gid,
                metrics_listen: opts.metrics_listen,
                block_backend: backend,
            };
            let snap_cfg = SnapshotterConfig {
                socket_path: opts.snapshotter_socket,
                root_dir: opts.snapshotter_root,
                node_socket: opts.socket,
                default_peer: opts.peer,
            };
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(async {
                tokio::try_join!(
                    run_node_daemon(node_cfg),
                    run_snapshotter_server(snap_cfg),
                )?;
                Ok::<_, anyhow::Error>(())
            })
        }
        other => bail!("unknown --role '{other}' (expected: local, peer, or node)"),
    }
}

/// `layr daemon status` — check local/peer host daemon and (if present) node CoW socket.
/// Pass `--role node` for strict cluster node-daemon readiness probes.
pub fn cmd_daemon_status(ctx: &CliCtx, role: Option<String>, node_socket: PathBuf) -> Result<()> {
    match role.as_deref().map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("node") => cmd_node::cmd_node_status(ctx, node_socket),
        Some("local") | Some("peer") => cmd_net::cmd_host_status(ctx),
        Some(other) => bail!("unknown --role '{other}' (expected: local, peer, or node)"),
        None => {
            cmd_net::cmd_host_status(ctx)?;
            if node_socket.exists() {
                let _ = cmd_node::cmd_node_status(ctx, node_socket);
            }
            Ok(())
        }
    }
}

/// `layr sys version` — print canonical version string.
pub fn print_version() {
    let build_id = option_env!("LAYR_BUILD_ID").unwrap_or("dev");
    println!(
        "layr version {} ({} {}-{})",
        env!("CARGO_PKG_VERSION"),
        build_id,
        std::env::consts::OS,
        std::env::consts::ARCH
    );
}

/// `layr sys update` helper delegating to `cmd_release::cmd_self_update`.
pub fn cmd_sys_update(
    ctx: &CliCtx,
    source: String,
    version: Option<String>,
    check: bool,
    force: bool,
    target: Option<PathBuf>,
) -> Result<()> {
    cmd_release::cmd_self_update(ctx, source, version, check, force, target)
}
