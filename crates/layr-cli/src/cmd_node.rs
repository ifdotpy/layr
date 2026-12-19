//! CLI handlers for `layr node ...` (Phase 1 EKS NodeDaemon CoW mounts, 32-byte job handoff,
//! `PGDATA` block-CoW forks) and `layr cache save --erofs` / `save-ext4`.

use crate::context::{mib, CliCtx};
use anyhow::{anyhow, bail, Context, Result};
use layr_cache::PlatformKey;
use layr_core::{now_unix, short_oid, Repo};
use layr_node::{
    build_erofs_tree_to_pool, build_raw_ext4_tree_to_pool, compose_and_publish_image,
    debug_freeze, debug_restore, node_freeze, node_health, node_mount, node_unmount,
    run_memoized, run_node_daemon, run_snapshotter_server, DebugFreezeSpec,
    FreezeRequest, ImageComposeSpec, MemoRunSpec, MountRequest,
    SnapshotterConfig, DEFAULT_CACHE_CHUNK_SIZE, DEFAULT_IMAGE_CHUNK_SIZE,
};
use layr_objects::ObjectPool;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(clap::Args, Debug, Clone)]
pub struct NodeMountArgs {
    #[arg(long, default_value = layr_node::client::DEFAULT_NODE_SOCKET)]
    pub socket: PathBuf,
    #[arg(long)]
    pub workspace: Option<PathBuf>,
    #[arg(long, default_value = layr_node::client::DEFAULT_CACHE_NAME)]
    pub cache_name: String,
    #[arg(long, default_value = "target")]
    pub target_path: String,
    #[arg(long)]
    pub pod_id: String,
    #[arg(long)]
    pub remote: Option<String>,
    #[arg(long)]
    pub s3: Option<String>,
    #[arg(long)]
    pub tree_id: Option<String>,
    #[arg(long = "from-state")]
    pub from_state: Option<String>,
    #[arg(long = "extra-lower")]
    pub extra_lower: Vec<String>,
    #[arg(long, default_value = "erofs-overlay")]
    pub mode: String,
    #[arg(long)]
    pub skip_git_mtime_sync: bool,
}

pub fn cmd_node_serve(ctx: &CliCtx, args: crate::cmd_surface::NodeServeArgs) -> Result<()> {
    let cfg = args.into_daemon_config(ctx.home.clone())?;
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(run_node_daemon(cfg))
}

pub fn cmd_node_mount(ctx: &CliCtx, args: NodeMountArgs) -> Result<()> {
    let NodeMountArgs {
        socket, workspace, cache_name, target_path, pod_id, remote, s3, tree_id, from_state, extra_lower, mode, skip_git_mtime_sync,
    } = args;
    let project = ctx
        .project
        .clone()
        .or_else(|| {
            workspace
                .as_ref()
                .and_then(|w| w.file_name())
                .and_then(|s| s.to_str())
                .map(ToOwned::to_owned)
        })
        .ok_or_else(|| anyhow!("pass -p <project> or --workspace <dir>"))?;

    let mut ancestors: Vec<String> = Vec::new();
    let mut head_oid: Option<String> = None;
    let canon_ws = match workspace {
        Some(ref w) if w.is_dir() => {
            let c = fs::canonicalize(w)?;
            if let Ok(out) = Command::new("git")
                .arg("-C")
                .arg(&c)
                .args(["rev-list", "--max-count=512", "HEAD"])
                .output()
            {
                if out.status.success() {
                    ancestors = String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                    head_oid = ancestors.first().cloned();
                }
            }
            Some(c)
        }
        _ => None,
    };

    if tree_id.is_none() && !node_health(&socket)?.raw_images_by_name {
        bail!("image_mount_requires_new_daemon: upgrade layr-node or pass --tree-id for by-name image mounts");
    }
    let req = MountRequest {
        project,
        pod_id,
        tree_id,
        cache_name: Some(cache_name.clone()),
        ancestors,
        from_state,
        extra_lower_trees: extra_lower,
        remote_url: remote,
        s3_url: s3,
        mode,
        ..MountRequest::default()
    };
    let rep = node_mount(&socket, &req)?;

    // Link `<workspace>/<target_path>` -> `rep.merged_path` if workspace was provided.
    if let Some(ref ws) = canon_ws {
        // A failed timestamp check must not replace the current build.
        if !skip_git_mtime_sync && rep.baseline_mtime > 0
            && let (Some(head), Some(warm)) = (&head_oid, &rep.commit_oid)
        {
            let check = layr_cache::sync_workspace_source_mtimes_from_git(
                ws, &target_path, None, warm, head, rep.baseline_mtime, None, |unbumpable, bumped_links| {
                    layr_cache::verify_unbumpable_dir(
                        Path::new(&rep.merged_path), ws, &target_path, None, rep.baseline_mtime, None, unbumpable, bumped_links,
                    ).map(|_| ())
                },
            );
            if let Err(e) = check {
                node_unmount(&socket, &req.pod_id)?;
                return Err(e);
            }
        }
        let link_path = ws.join(&target_path);
        if let Some(parent) = link_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Ok(meta) = fs::symlink_metadata(&link_path) {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(&link_path)?;
            } else {
                fs::remove_file(&link_path)?;
            }
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&rep.merged_path, &link_path)?;
    }

    if ctx.json {
        ctx.emit_json(&rep)?;
    } else {
        println!(
            "Mounted '{cache_name}' at {} (tree={}, bytes={}, shared_ro_hit={}, meta_chunks={}, mount_ms={})",
            rep.merged_path,
            short_oid(&rep.tree_id),
            rep.total_bytes,
            rep.shared_ro_hit,
            rep.metadata_chunks_fetched,
            rep.mount_ms,
        );
    }
    Ok(())
}

pub fn cmd_node_unmount(ctx: &CliCtx, socket: PathBuf, pod_id: String) -> Result<()> {
    node_unmount(&socket, &pod_id)?;
    ctx.emit_or(&serde_json::json!({ "ok": true, "pod_id": pod_id }), || {
        println!("Unmounted pod '{pod_id}'");
    })
}

pub fn cmd_node_freeze(
    ctx: &CliCtx,
    socket: PathBuf,
    pod_id: String,
    remote: Option<String>,
    push: bool,
) -> Result<()> {
    let project = ctx
        .project
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let rep = node_freeze(
        &socket,
        &FreezeRequest {
            project,
            pod_id,
            remote_url: remote,
            push_to_peer: push,
        },
    )?;
    ctx.emit_or(&rep, || {
        println!(
            "Froze state {} ({} files, {} bytes, pushed_chunks={}, freeze_ms={})",
            rep.state_id, rep.files, rep.bytes, rep.chunks_pushed, rep.freeze_ms
        );
    })
}

pub fn cmd_node_status(ctx: &CliCtx, socket: PathBuf) -> Result<()> {
    let rep = node_health(&socket)?;
    ctx.emit_or(&rep, || {
        println!(
            "Layr NodeDaemon v{} ({}): ro_trees={} pod_mounts={} mem_hits={} nvme_hits={} remote_fetches={} fetched_mb={:.1} nvme_pool_mb={:.1}",
            rep.version,
            rep.status,
            rep.active_ro_trees,
            rep.active_pod_mounts,
            rep.mem_hits,
            rep.nvme_hits,
            rep.remote_fetches,
            mib(rep.bytes_fetched),
            mib(rep.nvme_pool_bytes),
        );
    })
}

/// Compile `dir` into an EROFS v1 chunked CAS tree and register it in `cache_entries`
/// under `cache_name` (e.g. `target-erofs`).
pub fn save_erofs_cache_entry(
    repo: &Repo, commit_oid: &str, cache_name: &str, dir: &Path, plat: PlatformKey,
    origin_root: Option<String>, chunk_size_kb: Option<usize>, quiet: bool,
) -> Result<layr_cache::CacheEntryRecord> {
    let baseline = now_unix().saturating_sub(2).max(1);
    let chunk_size = chunk_size_kb.map(|k| k * 1024).unwrap_or(DEFAULT_CACHE_CHUNK_SIZE);
    let rep = build_erofs_tree_to_pool(dir, baseline, 1001, 1001, chunk_size, origin_root, &repo.pool)?;
    let now = now_unix();
    let entry = layr_cache::CacheEntryRecord {
        commit_oid: commit_oid.to_string(), cache_name: cache_name.to_string(),
        os: plat.os, arch: plat.arch, toolchain: plat.toolchain,
        format: layr_core::db::CACHE_FORMAT_EROFS.to_string(),
        tree_id: rep.tree_id,
        baseline_mtime: baseline, bytes: rep.manifest.total_bytes, created_at: now, last_used_at: now,
    };
    layr_cache::CacheManager::record_entry(repo, &entry)?;
    if !quiet {
        println!(
            "Saved EROFS cache '{cache_name}' for {} ({} bytes, {} chunks, {} meta_chunks, tree {})",
            short_oid(commit_oid), rep.manifest.total_bytes, rep.chunk_count, rep.manifest.metadata_chunks, short_oid(&rep.tree_id.to_hex()),
        );
    }
    Ok(entry)
}

/// Chunk a raw ext4 image file (e.g. warm `PGDATA` snapshot) into 64 KiB BLAKE3 CAS chunks
/// and register it in `cache_entries` under `cache_name` (e.g. `pgdata-ext4`).
pub fn cmd_cache_save_ext4(
    ctx: &CliCtx,
    cache_name: String,
    image_path: PathBuf,
    workspace: PathBuf,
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
        .ok_or_else(|| anyhow!("pass -p <project>"))?;
    let repo = Repo::open(&ctx.home, &project).or_else(|_| Repo::init(&ctx.home, &project))?;
    let rev_out = Command::new("git")
        .arg("-C")
        .arg(&workspace)
        .args(["rev-parse", "HEAD"])
        .output()
        .context("git rev-parse HEAD")?;
    if !rev_out.status.success() {
        bail!("git rev-parse HEAD failed in {}", workspace.display());
    }
    let commit_oid = String::from_utf8_lossy(&rev_out.stdout).trim().to_string();
    let baseline = now_unix().saturating_sub(2).max(1);
    let rep = build_raw_ext4_tree_to_pool(&image_path, baseline, DEFAULT_IMAGE_CHUNK_SIZE, &repo.pool)?;
    let plat = PlatformKey::for_adapter("noop");
    let now = now_unix();
    layr_cache::CacheManager::record_entry(
        &repo,
        &layr_cache::CacheEntryRecord {
            commit_oid: commit_oid.clone(),
            cache_name: cache_name.clone(),
            os: plat.os,
            arch: plat.arch,
            toolchain: plat.toolchain,
            format: layr_core::db::CACHE_FORMAT_EXT4.to_string(),
            tree_id: rep.tree_id,
            baseline_mtime: baseline,
            bytes: rep.manifest.total_bytes,
            created_at: now,
            last_used_at: now,
        },
    )?;
    ctx.emit_or(&serde_json::json!({ "cache": cache_name, "commit": commit_oid, "bytes": rep.manifest.total_bytes, "chunks": rep.chunk_count, "tree": rep.tree_id.to_hex() }), || {
        println!("Saved ext4 CoW image '{cache_name}' for {} ({} bytes, {} chunks, tree {})", short_oid(&commit_oid), rep.manifest.total_bytes, rep.chunk_count, short_oid(&rep.tree_id.to_hex()));
    })
}

// =============================================================================
// Phase 2: `layr image compose` & `layr snapshotter serve`
// =============================================================================

pub fn cmd_image_compose(
    ctx: &CliCtx,
    layers: Vec<PathBuf>,
    img: crate::cmd_surface::ImageSpecArgs,
) -> Result<()> {
    let project = ctx.project.clone().unwrap_or_else(|| "images".to_string());
    let pool = ObjectPool::open(ctx.home.join("objects"))?;
    let spec = ImageComposeSpec {
        layers,
        project,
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
    if ctx.json {
        ctx.emit_json(&rep)?;
    } else {
        println!(
            "Composed EROFS image tree={} ({} files, {} bytes, {} chunks, {} pushed) in {} ms (push {} ms)",
            rep.tree_id,
            rep.file_count,
            rep.total_bytes,
            rep.chunk_count,
            rep.chunks_pushed,
            rep.compose_ms,
            rep.push_ms,
        );
        if let (Some(r), Some(d)) = (&rep.oci_ref, &rep.oci_manifest_digest) {
            println!("Published 2 KiB OCI v1.1 manifest: {r} ({d})");
        }
    }
    Ok(())
}

pub fn cmd_snapshotter_serve(
    socket: PathBuf,
    root_dir: PathBuf,
    node_socket: PathBuf,
    default_peer: Option<String>,
) -> Result<()> {
    let cfg = SnapshotterConfig {
        socket_path: socket,
        root_dir,
        node_socket,
        default_peer,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_snapshotter_server(cfg))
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
        mut self, ctx: &CliCtx, project: String, name: String, command: Vec<String>,
        remote_url: Option<String>, mode: layr_run::LeaseMode,
    ) -> Result<layr_node::MemoRunReport> {
        if !self.exclude.iter().any(|e| e == ".git") {
            self.exclude.push(".git".to_string());
        }
        let lease = layr_run::MachineLease::acquire(&ctx.home, mode)?;
        let extra_env = lease.ticket_id().map(|t| (layr_run::LEASE_TICKET_ENV.to_string(), t.to_string())).into_iter().collect();
        run_memoized(&ctx.home, &MemoRunSpec {
            project, name, command, remote_url, extra_env,
            workspace: self.workspace,
            env_keys: self.env_keys,
            exclude_prefixes: self.exclude,
            cache_failures: self.cache_failures,
            no_cache: self.no_cache,
            extra_inputs: self.extra_inputs,
        })
    }
}

pub(crate) fn exec_memo_report(
    ctx: &CliCtx, name: String, options: MemoOptions, remote: Option<String>,
    mode: layr_run::LeaseMode, command: Vec<String>,
) -> Result<layr_node::MemoRunReport> {
    let project = ctx.project.as_deref()
        .or_else(|| options.workspace.file_name()?.to_str())
        .unwrap_or("default").to_owned();
    options.execute(ctx, project, name, command, remote, mode)
}

pub fn cmd_memo_run(
    ctx: &CliCtx, name: String, options: MemoOptions, remote: Option<String>,
    mode: layr_run::LeaseMode, command: Vec<String>,
) -> Result<i32> {
    let rep = exec_memo_report(ctx, name, options, remote, mode, command)?;
    ctx.emit_or(&rep, || {
        if !rep.stdout.is_empty() { print!("{}", rep.stdout); }
        if !rep.stderr.is_empty() { eprint!("{}", rep.stderr); }
        let trace = format!("{} reads, {} ENOENT, {} dirs", rep.read_file_count, rep.negative_path_count, rep.dir_count);
        let (duration, backend) = (rep.original_duration_ms, &rep.trace_backend);
        if rep.hit {
            eprintln!("layr memo: HIT ({} ms vs {duration} ms original | verified {trace} | Ed25519 attestation: PASS by {} | backend={backend})", rep.elapsed_ms, short_oid(&rep.signer_peer_id));
        } else {
            let reason = rep.miss_reason.as_deref().unwrap_or("cold");
            eprintln!("layr memo: MISS ({reason} | ran in {duration} ms, exit={} | recorded {trace} | signed attestation {} | backend={backend})", rep.exit_code, short_oid(&rep.attestation_id));
        }
    })?;
    Ok(rep.exit_code)
}

#[derive(clap::Args, Debug, Clone)]
pub struct DebugFreezeArgs {
    #[arg(long, default_value = layr_node::client::DEFAULT_NODE_SOCKET)]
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

pub(crate) fn exec_debug_freeze(ctx: &CliCtx, args: DebugFreezeArgs) -> Result<layr_node::DebugFreezeReport> {
    let project = ctx.project.clone().unwrap_or_else(|| "default".to_string());
    let pool = ObjectPool::open(ctx.home.join("objects"))?;
    let spec = DebugFreezeSpec {
        project, pod_id: args.pod_id, node_socket: Some(args.socket), capture_dir: args.dir,
        workspace: args.workspace, command: args.command, exit_code: args.exit_code,
        notes: args.notes, remote_url: args.remote,
    };
    debug_freeze(&ctx.home, &pool, &spec)
}

pub fn cmd_debug_freeze(ctx: &CliCtx, args: DebugFreezeArgs) -> Result<()> {
    let rep = exec_debug_freeze(ctx, args)?;
    ctx.emit_or(&rep, || {
        println!("Frozen crash snapshot state_id={} ({} files, {} bytes, {} ms)", rep.state_id, rep.file_count, rep.total_bytes, rep.elapsed_ms);
    })
}

pub fn cmd_debug_restore(
    ctx: &CliCtx,
    state_id: String,
    out_dir: PathBuf,
    remote: Option<String>,
    socket: PathBuf,
    mount: bool,
) -> Result<()> {
    let project = ctx.project.clone().unwrap_or_else(|| "default".to_string());
    let pool = ObjectPool::open(ctx.home.join("objects"))?;
    let rep = debug_restore(
        &ctx.home,
        &pool,
        &project,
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
