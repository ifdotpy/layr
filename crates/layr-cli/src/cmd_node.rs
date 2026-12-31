//! CLI handlers for `layr node ...` (Phase 1 EKS NodeDaemon CoW mounts, 32-byte job handoff,
//! `PGDATA` block-CoW forks) and `layr cache save --erofs` / `save-ext4`.

use crate::cmd_cache_vol::{attach_volume, check_by_name_mount, mount_workspace_context, wait_peer_healthy};
use crate::cmd_surface::{ForkOptions, ImageSpecArgs, NodeServeArgs};
use crate::context::{CliCtx, mib};
use anyhow::Result;
use layr_cache::{CacheEntryRecord, CacheManager, PlatformKey};
use layr_core::db::{CACHE_FORMAT_EROFS, CACHE_FORMAT_EXT4};
use layr_core::{Repo, now_unix, short_oid};
use layr_node::client::{DEFAULT_CACHE_NAME, DEFAULT_NODE_SOCKET};
use layr_node::{
    DEFAULT_CACHE_CHUNK_SIZE, DEFAULT_IMAGE_CHUNK_SIZE, DebugFreezeReport, DebugFreezeSpec, ErofsBuildReport, FreezeRequest,
    ImageComposeSpec, MemoRunReport, MemoRunSpec, MountRequest, SnapshotterConfig, build_erofs_tree_to_pool,
    build_raw_ext4_tree_to_pool, compose_and_publish_image, debug_freeze, debug_restore, node_freeze, node_health, node_mount,
    node_unmount, run_memoized, run_node_daemon, run_snapshotter_server,
};
use layr_objects::ObjectPool;
use layr_run::{LEASE_TICKET_ENV, LeaseMode, MachineLease};
use serde_json::json;
use std::path::{Path, PathBuf};
use tokio::runtime::Runtime;

pub fn cmd_node_serve(ctx: &CliCtx, args: NodeServeArgs) -> Result<()> {
    Runtime::new()?.block_on(run_node_daemon(args.into_daemon_config(ctx.home.clone())?))
}

pub fn cmd_node_mount(ctx: &CliCtx, socket: PathBuf, pod_id: String, opts: ForkOptions) -> Result<()> {
    if let Some(ref peer_url) = opts.remote
        && opts.peer_wait_secs > 0
    {
        let _ = wait_peer_healthy(&ctx.home, peer_url, opts.peer_wait_secs);
    }
    let project = ctx.project_for_workspace(opts.workspace.as_deref())?;
    let (canon_ws, ancestors, head_oid) = mount_workspace_context(opts.workspace.as_deref())?;
    if opts.tree_id.is_none() {
        check_by_name_mount(None, &node_health(&socket)?)?;
    }
    let cache_name = opts.cache_name.unwrap_or_else(|| DEFAULT_CACHE_NAME.into());
    let target_path = opts.target_path.unwrap_or_else(|| "target".into());
    let req = MountRequest {
        project,
        pod_id,
        tree_id: opts.tree_id,
        cache_name: Some(cache_name.clone()),
        ancestors,
        from_state: opts.from_state,
        extra_lower_trees: opts.extra_lower,
        remote_url: opts.remote,
        s3_url: opts.s3,
        mode: opts.mode.unwrap_or_else(|| "erofs-overlay".into()),
        ..Default::default()
    };
    let dst = canon_ws.as_ref().map(|ws| ws.join(&target_path));
    let rep = node_mount(&socket, &req)?;
    attach_volume(
        &socket,
        &rep,
        canon_ws.as_deref(),
        head_oid.as_deref(),
        &target_path,
        dst.as_deref(),
        opts.skip_git_mtime_sync,
    )?;

    ctx.emit_or(&rep, || {
        println!(
            "Mounted '{cache_name}' at {} (tree={}, bytes={}, shared_ro_hit={}, meta_chunks={}, mount_ms={})",
            rep.merged_path,
            short_oid(&rep.tree_id),
            rep.total_bytes,
            rep.shared_ro_hit,
            rep.metadata_chunks_fetched,
            rep.mount_ms,
        );
    })
}

pub fn cmd_node_unmount(ctx: &CliCtx, socket: PathBuf, pod_id: String) -> Result<()> {
    node_unmount(&socket, &pod_id)?;
    ctx.emit_or(&json!({ "ok": true, "pod_id": pod_id }), || println!("Unmounted pod '{pod_id}'"))
}

pub fn cmd_node_freeze(ctx: &CliCtx, socket: PathBuf, pod_id: String, remote: Option<String>, push: bool) -> Result<()> {
    let rep = node_freeze(
        &socket,
        &FreezeRequest { project: ctx.project_or(None, "default"), pod_id, remote_url: remote, push_to_peer: push },
    )?;
    ctx.emit_or(&rep, || {
        println!(
            "Froze state {} ({} files, {} bytes, pushed_chunks={}, freeze_ms={})",
            rep.state_id, rep.files, rep.bytes, rep.chunks_pushed, rep.freeze_ms
        )
    })
}

pub fn cmd_node_status(ctx: &CliCtx, socket: PathBuf) -> Result<()> {
    let rep = node_health(&socket)?;
    ctx.emit_or(&rep, || {
        println!(
            "Layr NodeDaemon v{} ({}): ro_trees={} pod_mounts={} mem_hits={} nvme_hits={} remote_fetches={} rpcs={} fetched_mb={:.1} nvme_pool_mb={:.1}",
            rep.version, rep.status, rep.active_ro_trees, rep.active_pod_mounts, rep.mem_hits, rep.nvme_hits,
            rep.remote_fetches, rep.remote_rpcs, mib(rep.bytes_fetched), mib(rep.nvme_pool_bytes),
        );
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_and_record_image(
    repo: &Repo,
    commit_oid: &str,
    cache_name: &str,
    src: &Path,
    plat: PlatformKey,
    format: &str,
    origin_root: Option<String>,
    chunk_size_kb: Option<usize>,
) -> Result<(ErofsBuildReport, CacheEntryRecord)> {
    let baseline = now_unix().saturating_sub(2).max(1);
    let rep = if format == CACHE_FORMAT_EXT4 {
        build_raw_ext4_tree_to_pool(src, baseline, DEFAULT_IMAGE_CHUNK_SIZE, &repo.pool)?
    } else {
        let chunk_size = chunk_size_kb.map_or(DEFAULT_CACHE_CHUNK_SIZE, |k| k * 1024);
        build_erofs_tree_to_pool(src, baseline, 1001, 1001, chunk_size, origin_root, &repo.pool)?
    };
    let now = now_unix();
    let entry = CacheEntryRecord {
        commit_oid: commit_oid.to_string(),
        cache_name: cache_name.to_string(),
        os: plat.os,
        arch: plat.arch,
        toolchain: plat.toolchain,
        format: format.to_string(),
        tree_id: rep.tree_id,
        baseline_mtime: baseline,
        bytes: rep.manifest.total_bytes,
        created_at: now,
        last_used_at: now,
    };
    CacheManager::record_entry(repo, &entry)?;
    Ok((rep, entry))
}

/// Compile `dir` into an EROFS v1 chunked CAS tree and register it in `cache_entries`
/// under `cache_name` (e.g. `target-erofs`).
pub fn save_erofs_cache_entry(
    repo: &Repo,
    commit_oid: &str,
    cache_name: &str,
    dir: &Path,
    plat: PlatformKey,
    origin_root: Option<String>,
    chunk_size_kb: Option<usize>,
    quiet: bool,
) -> Result<CacheEntryRecord> {
    let (rep, entry) =
        build_and_record_image(repo, commit_oid, cache_name, dir, plat, CACHE_FORMAT_EROFS, origin_root, chunk_size_kb)?;
    if !quiet {
        println!(
            "Saved EROFS cache '{cache_name}' for {} ({} bytes, {} chunks, {} meta_chunks, tree {})",
            short_oid(commit_oid),
            rep.manifest.total_bytes,
            rep.chunk_count,
            rep.manifest.metadata_chunks,
            short_oid(&rep.tree_id.to_hex()),
        );
    }
    Ok(entry)
}

/// Chunk a raw ext4 image file (e.g. warm `PGDATA` snapshot) into 64 KiB BLAKE3 CAS chunks
/// and register it in `cache_entries` under `cache_name` (e.g. `pgdata-ext4`).
pub fn cmd_cache_save_ext4(ctx: &CliCtx, cache_name: String, image_path: PathBuf, workspace: PathBuf) -> Result<()> {
    let (repo, commit_oid) = crate::cmd_collab::open_external_workspace(ctx, &workspace)?;
    let (rep, _) = build_and_record_image(
        &repo,
        &commit_oid,
        &cache_name,
        &image_path,
        PlatformKey::for_adapter("noop"),
        CACHE_FORMAT_EXT4,
        None,
        None,
    )?;
    ctx.emit_or(&json!({ "cache": cache_name, "commit": commit_oid, "bytes": rep.manifest.total_bytes, "chunks": rep.chunk_count, "tree": rep.tree_id.to_hex() }), || {
        println!("Saved ext4 CoW image '{cache_name}' for {} ({} bytes, {} chunks, tree {})", short_oid(&commit_oid), rep.manifest.total_bytes, rep.chunk_count, short_oid(&rep.tree_id.to_hex()));
    })
}

pub fn cmd_image_compose(ctx: &CliCtx, layers: Vec<PathBuf>, img: ImageSpecArgs) -> Result<()> {
    let pool = ObjectPool::open(ctx.home.join("objects"))?;
    let spec = ImageComposeSpec {
        layers,
        project: ctx.project_or(None, "images"),
        arch: img.oci.arch,
        os: img.oci.os,
        entrypoint: img.oci.entrypoint,
        cmd: img.oci.cmd,
        env: img.oci.env,
        workdir: img.oci.workdir,
        user: img.oci.user,
        peer_url: img.remote,
        s3_url: img.s3,
        oci_ref: img.push_oci,
        oci_auth_token: img.oci.oci_token,
    };
    let rep = compose_and_publish_image(&ctx.home, &pool, &spec)?;
    ctx.emit_or(&rep, || {
        println!(
            "Composed EROFS image tree={} ({} files, {} bytes, {} chunks, {} pushed) in {} ms (push {} ms)",
            rep.tree_id, rep.file_count, rep.total_bytes, rep.chunk_count, rep.chunks_pushed, rep.compose_ms, rep.push_ms
        );
        if let (Some(r), Some(d)) = (&rep.oci_ref, &rep.oci_manifest_digest) {
            println!("Published 2 KiB OCI v1.1 manifest: {r} ({d})");
        }
    })
}

pub fn cmd_snapshotter_serve(
    socket: PathBuf,
    root_dir: PathBuf,
    node_socket: PathBuf,
    default_peer: Option<String>,
) -> Result<()> {
    Runtime::new()?.block_on(run_snapshotter_server(SnapshotterConfig {
        socket_path: socket,
        root_dir,
        node_socket,
        default_peer,
    }))
}

// =============================================================================
// Phase 3: `layr memo run` & `layr debug freeze|restore`
// =============================================================================

#[derive(clap::Args, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MemoOptions {
    #[arg(long, default_value = ".", hide_short_help = true, help_heading = "Advanced")]
    pub workspace: PathBuf,
    #[arg(long = "env-key", hide_short_help = true, help_heading = "Advanced")]
    pub env_keys: Vec<String>,
    #[arg(long = "exclude", hide_short_help = true, help_heading = "Advanced")]
    pub exclude: Vec<String>,
    #[arg(long = "input", hide_short_help = true, help_heading = "Advanced")]
    pub extra_inputs: Vec<String>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub cache_failures: bool,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub no_cache: bool,
}

impl MemoOptions {
    pub fn execute(
        mut self,
        ctx: &CliCtx,
        name: String,
        command: Vec<String>,
        remote_url: Option<String>,
        mode: LeaseMode,
    ) -> Result<MemoRunReport> {
        let project = ctx.project_or(Some(&self.workspace), "default");
        if !self.exclude.iter().any(|e| e == ".git") {
            self.exclude.push(".git".into());
        }
        let lease = MachineLease::acquire(&ctx.home, mode)?;
        let extra_env = lease.ticket_id().map(|t| (LEASE_TICKET_ENV.into(), t.to_string())).into_iter().collect();
        run_memoized(
            &ctx.home,
            &MemoRunSpec {
                project,
                name,
                command,
                remote_url,
                extra_env,
                workspace: self.workspace,
                env_keys: self.env_keys,
                exclude_prefixes: self.exclude,
                cache_failures: self.cache_failures,
                no_cache: self.no_cache,
                extra_inputs: self.extra_inputs,
            },
        )
    }
}

pub(crate) fn print_memo_report(rep: &MemoRunReport) {
    if !rep.stdout.is_empty() {
        print!("{}", rep.stdout);
    }
    if !rep.stderr.is_empty() {
        eprint!("{}", rep.stderr);
    }
    let trace = format!("{} reads, {} ENOENT, {} dirs", rep.read_file_count, rep.negative_path_count, rep.dir_count);
    let (duration, backend) = (rep.original_duration_ms, &rep.trace_backend);
    if rep.hit {
        eprintln!(
            "layr memo: HIT ({} ms vs {duration} ms original | verified {trace} | Ed25519 attestation: PASS by {} | backend={backend})",
            rep.elapsed_ms,
            short_oid(&rep.signer_peer_id)
        );
    } else {
        let reason = rep.miss_reason.as_deref().unwrap_or("cold");
        eprintln!(
            "layr memo: MISS ({reason} | ran in {duration} ms, exit={} | recorded {trace} | signed attestation {} | backend={backend})",
            rep.exit_code,
            short_oid(&rep.attestation_id)
        );
    }
}

pub fn cmd_memo_run(
    ctx: &CliCtx,
    name: String,
    options: MemoOptions,
    remote: Option<String>,
    mode: LeaseMode,
    command: Vec<String>,
) -> Result<i32> {
    let rep = options.execute(ctx, name, command, remote, mode)?;
    ctx.emit_or(&rep, || print_memo_report(&rep))?;
    Ok(rep.exit_code)
}

#[derive(clap::Args, Debug, Clone)]
pub struct DebugFreezeArgs {
    #[arg(long, default_value = DEFAULT_NODE_SOCKET)]
    pub socket: PathBuf,
    #[arg(long)]
    pub pod_id: Option<String>,
    #[arg(long)]
    pub dir: Option<PathBuf>,
    #[arg(long)]
    pub workspace: Option<PathBuf>,
    #[arg(long)]
    pub command: Option<String>,
    #[arg(long)]
    pub exit_code: Option<i32>,
    #[arg(long)]
    pub notes: Option<String>,
    #[arg(long)]
    pub remote: Option<String>,
}

pub(crate) fn exec_debug_freeze(ctx: &CliCtx, args: DebugFreezeArgs) -> Result<DebugFreezeReport> {
    let pool = ObjectPool::open(ctx.home.join("objects"))?;
    let spec = DebugFreezeSpec {
        project: ctx.project_or(None, "default"),
        pod_id: args.pod_id,
        node_socket: Some(args.socket),
        capture_dir: args.dir,
        workspace: args.workspace,
        command: args.command,
        exit_code: args.exit_code,
        notes: args.notes,
        remote_url: args.remote,
    };
    debug_freeze(&ctx.home, &pool, &spec)
}

pub(crate) fn print_debug_freeze(rep: &DebugFreezeReport) {
    println!(
        "Frozen crash snapshot state_id={} ({} files, {} bytes, {} ms)",
        rep.state_id, rep.file_count, rep.total_bytes, rep.elapsed_ms
    );
}

pub fn cmd_debug_freeze(ctx: &CliCtx, args: DebugFreezeArgs) -> Result<()> {
    let rep = exec_debug_freeze(ctx, args)?;
    ctx.emit_or(&rep, || print_debug_freeze(&rep))
}

pub fn cmd_debug_restore(
    ctx: &CliCtx,
    state_id: String,
    out_dir: PathBuf,
    remote: Option<String>,
    socket: PathBuf,
    mount: bool,
) -> Result<()> {
    let pool = ObjectPool::open(ctx.home.join("objects"))?;
    let rep = debug_restore(
        &ctx.home,
        &pool,
        &ctx.project_or(None, "default"),
        &state_id,
        &out_dir,
        remote.as_deref(),
        Some(&socket),
        mount,
    )?;
    ctx.emit_or(&rep, || {
        println!(
            "Restored crash snapshot {} -> {} (Ed25519: PASS, {} files, mounted={:?}, {} ms)",
            short_oid(&rep.state_id),
            rep.out_dir,
            rep.extracted_files,
            rep.mounted_path,
            rep.elapsed_ms,
        );
    })
}
