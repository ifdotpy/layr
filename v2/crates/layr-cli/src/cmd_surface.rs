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
        for cache_name in opts.mount {
            let filter = if cache_name == "all" { None } else { Some(cache_name) };
            cmd_collab::cmd_cache_warm(&line_ctx, filter)?;
        }
    }
    Ok(())
}

/// `layr close <name>` — close a local workspace or unmount a node pod mount.
pub fn cmd_close(
    ctx: &CliCtx,
    name: Option<String>,
    force: bool,
    pod_id: Option<String>,
    socket: PathBuf,
) -> Result<()> {
    if let Some(pid) = pod_id {
        return cmd_node::cmd_node_unmount(ctx, socket, pid);
    }
    let line_name = name.ok_or_else(|| anyhow!("specify a workspace name: `layr close <name>`"))?;
    cmd_vcs::cmd_line_delete(ctx, line_name, force)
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

    let effective_msg = opts.message_flag.or(opts.message);

    // 2. Ephemeral 1ms working-copy checkpoint (`--checkpoint`)
    if opts.checkpoint {
        return cmd_vcs::cmd_checkpoint_save(ctx, effective_msg);
    }

    // 3. Standard code snapshot (moves HEAD with layer routing + leak guard)
    let message = effective_msg.ok_or_else(|| {
        anyhow!("provide a snapshot message: `layr snap \"fix planner\"` (or `--artifact <name>` for a build artifact)")
    })?;
    cmd_vcs::cmd_commit(ctx, message, opts.layer, opts.amend, opts.allow_mixed, opts.paths)
}

/// `layr undo` — undo last op, view op-log (`--log`), or rollback a checkpoint (`--checkpoint`).
pub fn cmd_undo_surface(
    ctx: &CliCtx,
    show_log: bool,
    limit: usize,
    checkpoint: Option<u32>,
    list_checkpoints: bool,
) -> Result<()> {
    if list_checkpoints {
        return cmd_vcs::cmd_checkpoint_list(ctx);
    }
    if show_log {
        return cmd_vcs::cmd_op_log(ctx, limit);
    }
    if let Some(epoch) = checkpoint {
        return cmd_vcs::cmd_checkpoint_rollback(ctx, Some(epoch));
    }
    cmd_vcs::cmd_undo(ctx)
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
        let code = cmd_node::cmd_memo_run(
            ctx,
            memo_name.clone(),
            opts.workspace.clone(),
            opts.env_keys,
            opts.exclude,
            opts.extra_inputs,
            opts.remote.clone(),
            opts.cache_failures,
            opts.no_cache,
            opts.command.clone(),
        )?;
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
    target: String,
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
    let target_rev = rev.unwrap_or_else(|| "@".to_string());
    if queue {
        cmd_vcs::cmd_merge(ctx, target_rev, true, target, title, expect)?;
        if speculative || !peers.is_empty() {
            cmd_collab::cmd_queue_run(ctx, speculative, max_parallel, peers)?;
        }
        return Ok(());
    }
    cmd_vcs::cmd_merge(ctx, target_rev, false, target, title, expect)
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
