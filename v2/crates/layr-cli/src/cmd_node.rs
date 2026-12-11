//! CLI handlers for `layr node ...` (Phase 1 EKS NodeDaemon CoW mounts, 32-byte job handoff,
//! `PGDATA` block-CoW forks) and `layr cache save --erofs` / `save-ext4`.

use crate::context::CliCtx;
use anyhow::{anyhow, bail, Context, Result};
use layr_cache::{sync_workspace_source_mtimes_from_git, PlatformKey};
use layr_core::{now_unix, short_oid, Repo};
use layr_node::{
    build_erofs_tree_to_pool, build_raw_ext4_tree_to_pool, compose_and_publish_image,
    debug_freeze, debug_restore, node_freeze, node_health, node_mount, node_unmount,
    run_memoized, run_node_daemon, run_snapshotter_server, BlockBackendMode, DebugFreezeSpec,
    FreezeRequest, ImageComposeSpec, MemoRunSpec, MountRequest, NodeDaemonConfig,
    SnapshotterConfig, DEFAULT_CACHE_CHUNK_SIZE, DEFAULT_IMAGE_CHUNK_SIZE,
};
use layr_objects::ObjectPool;
use rusqlite::params;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[allow(clippy::too_many_arguments)]
pub fn cmd_node_serve(
    ctx: &CliCtx,
    socket: PathBuf,
    data_root: PathBuf,
    mount_root: PathBuf,
    peer_url: Option<String>,
    s3_prefix: Option<String>,
    mem_cache_mb: usize,
    default_uid: u16,
    default_gid: u16,
    metrics_listen: Option<String>,
    block_backend: String,
) -> Result<()> {
    let backend: BlockBackendMode = block_backend.parse()?;
    let cfg = NodeDaemonConfig {
        socket_path: socket,
        data_root,
        mount_root,
        layr_home: ctx.home.clone(),
        peer_url,
        s3_prefix,
        mem_cache_mb,
        default_uid,
        default_gid,
        metrics_listen,
        block_backend: backend,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_node_daemon(cfg))
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_node_mount(
    ctx: &CliCtx,
    socket: PathBuf,
    workspace: Option<PathBuf>,
    cache_name: String,
    target_path: String,
    pod_id: String,
    remote: Option<String>,
    s3: Option<String>,
    tree_id: Option<String>,
    from_state: Option<String>,
    extra_lower: Vec<String>,
    mode: String,
    skip_git_mtime_sync: bool,
) -> Result<()> {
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
        owner_uid: None,
        owner_gid: None,
    };
    let rep = node_mount(&socket, &req)?;

    // Link `<workspace>/<target_path>` -> `rep.merged_path` if workspace was provided.
    if let Some(ref ws) = canon_ws {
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

        // Sync Git source mtimes against the EROFS superblock's uniform `baseline_mtime` (~100 ms)
        // so Cargo gets 100% incremental hits without touching a single file inside the RO EROFS!
        if !skip_git_mtime_sync && rep.baseline_mtime > 0 {
            if let (Some(head), Some(warm_commit)) = (&head_oid, &rep.commit_oid) {
                let _ = sync_workspace_source_mtimes_from_git(
                    ws,
                    warm_commit,
                    head,
                    rep.baseline_mtime,
                );
            }
        }
    }

    if ctx.json {
        println!("{}", serde_json::to_string(&rep)?);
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
    if ctx.json {
        println!("{}", serde_json::json!({ "ok": true, "pod_id": pod_id }));
    } else {
        println!("Unmounted pod '{pod_id}'");
    }
    Ok(())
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
    if ctx.json {
        println!("{}", serde_json::to_string(&rep)?);
    } else {
        println!(
            "Froze state {} ({} files, {} bytes, pushed_chunks={}, freeze_ms={})",
            rep.state_id, rep.files, rep.bytes, rep.chunks_pushed, rep.freeze_ms
        );
    }
    Ok(())
}

pub fn cmd_node_status(ctx: &CliCtx, socket: PathBuf) -> Result<()> {
    let rep = node_health(&socket)?;
    if ctx.json {
        println!("{}", serde_json::to_string(&rep)?);
    } else {
        println!(
            "Layr NodeDaemon v{} ({}): ro_trees={} pod_mounts={} mem_hits={} nvme_hits={} remote_fetches={} fetched_mb={:.1} nvme_pool_mb={:.1}",
            rep.version,
            rep.status,
            rep.active_ro_trees,
            rep.active_pod_mounts,
            rep.mem_hits,
            rep.nvme_hits,
            rep.remote_fetches,
            rep.bytes_fetched as f64 / (1024.0 * 1024.0),
            rep.nvme_pool_bytes as f64 / (1024.0 * 1024.0),
        );
    }
    Ok(())
}

/// Compile `dir` into an EROFS v1 chunked CAS tree and register it in `cache_entries`
/// under `cache_name` (e.g. `target-erofs`).
pub fn save_erofs_cache_entry(
    repo: &Repo,
    commit_oid: &str,
    cache_name: &str,
    dir: &Path,
    adapter: &str,
    origin_root: Option<String>,
    chunk_size_kb: Option<usize>,
) -> Result<()> {
    let baseline = now_unix().saturating_sub(2).max(1);
    let chunk_size = chunk_size_kb
        .map(|k| k * 1024)
        .unwrap_or(DEFAULT_CACHE_CHUNK_SIZE);
    let rep = build_erofs_tree_to_pool(
        dir,
        baseline,
        1001,
        1001,
        chunk_size,
        origin_root,
        &repo.pool,
    )?;
    let plat = PlatformKey::for_adapter(adapter);
    let now = now_unix();
    repo.db.write(|tx| {
        tx.execute(
            "INSERT INTO cache_entries(
                commit_oid, cache_name, os, arch, toolchain, tree_id,
                baseline_mtime, bytes, created_at, last_used_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(commit_oid, cache_name, os, arch, toolchain) DO UPDATE SET
                tree_id = excluded.tree_id,
                baseline_mtime = excluded.baseline_mtime,
                bytes = excluded.bytes,
                last_used_at = excluded.last_used_at",
            params![
                commit_oid,
                cache_name,
                plat.os,
                plat.arch,
                plat.toolchain,
                rep.tree_id.to_hex(),
                baseline,
                rep.manifest.total_bytes as i64,
                now,
                now,
            ],
        )?;
        Ok(())
    })?;
    println!(
        "Saved EROFS cache '{cache_name}' for {} ({} bytes, {} chunks, {} meta_chunks, tree {})",
        short_oid(commit_oid),
        rep.manifest.total_bytes,
        rep.chunk_count,
        rep.manifest.metadata_chunks,
        short_oid(&rep.tree_id.to_hex()),
    );
    Ok(())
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
    repo.db.write(|tx| {
        tx.execute(
            "INSERT INTO cache_entries(
                commit_oid, cache_name, os, arch, toolchain, tree_id,
                baseline_mtime, bytes, created_at, last_used_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(commit_oid, cache_name, os, arch, toolchain) DO UPDATE SET
                tree_id = excluded.tree_id,
                baseline_mtime = excluded.baseline_mtime,
                bytes = excluded.bytes,
                last_used_at = excluded.last_used_at",
            params![
                commit_oid,
                cache_name,
                plat.os,
                plat.arch,
                plat.toolchain,
                rep.tree_id.to_hex(),
                baseline,
                rep.manifest.total_bytes as i64,
                now,
                now,
            ],
        )?;
        Ok(())
    })?;
    println!(
        "Saved ext4 CoW image '{cache_name}' for {} ({} bytes, {} chunks, tree {})",
        short_oid(&commit_oid),
        rep.manifest.total_bytes,
        rep.chunk_count,
        short_oid(&rep.tree_id.to_hex()),
    );
    Ok(())
}

// =============================================================================
// Phase 2: `layr image compose` & `layr snapshotter serve`
// =============================================================================

#[allow(clippy::too_many_arguments)]
pub fn cmd_image_compose(
    ctx: &CliCtx,
    layers: Vec<PathBuf>,
    arch: String,
    os: String,
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    env: Vec<String>,
    workdir: String,
    user: String,
    remote: Option<String>,
    s3: Option<String>,
    push_oci: Option<String>,
    oci_token: Option<String>,
) -> Result<()> {
    let project = ctx.project.clone().unwrap_or_else(|| "images".to_string());
    let pool = ObjectPool::open(ctx.home.join("objects"))?;
    let spec = ImageComposeSpec {
        layers,
        project,
        arch,
        os,
        entrypoint,
        cmd,
        env,
        workdir,
        user,
        peer_url: remote,
        s3_url: s3,
        oci_ref: push_oci,
        oci_auth_token: oci_token,
    };
    let rep = compose_and_publish_image(&ctx.home, &pool, &spec)?;
    if ctx.json {
        println!("{}", serde_json::to_string(&rep)?);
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

#[allow(clippy::too_many_arguments)]
pub fn cmd_memo_run(
    ctx: &CliCtx,
    name: String,
    workspace: PathBuf,
    env_keys: Vec<String>,
    exclude: Vec<String>,
    extra_inputs: Vec<String>,
    remote: Option<String>,
    cache_failures: bool,
    no_cache: bool,
    extra_env: Vec<(String, String)>,
    command: Vec<String>,
) -> Result<i32> {
    let project = ctx
        .project
        .clone()
        .or_else(|| {
            workspace
                .file_name()
                .and_then(|s| s.to_str())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "default".to_string());
    let mut excludes = exclude;
    if !excludes.iter().any(|e| e == ".git") {
        excludes.push(".git".to_string());
    }
    let rep = run_memoized(
        &ctx.home,
        &MemoRunSpec {
            project,
            name,
            workspace,
            command,
            env_keys,
            exclude_prefixes: excludes,
            remote_url: remote,
            cache_failures,
            no_cache,
            extra_inputs,
            extra_env,
        },
    )?;

    if ctx.json {
        println!("{}", serde_json::to_string(&rep)?);
    } else {
        if !rep.stdout.is_empty() {
            print!("{}", rep.stdout);
        }
        if !rep.stderr.is_empty() {
            eprint!("{}", rep.stderr);
        }
        if rep.hit {
            eprintln!(
                "layr memo: HIT ({} ms vs {} ms original | verified {} reads, {} ENOENT, {} dirs | Ed25519 attestation: PASS by {} | backend={})",
                rep.elapsed_ms,
                rep.original_duration_ms,
                rep.read_file_count,
                rep.negative_path_count,
                rep.dir_count,
                short_oid(&rep.signer_peer_id),
                rep.trace_backend,
            );
        } else {
            eprintln!(
                "layr memo: MISS ({} | ran in {} ms, exit={} | recorded {} reads, {} ENOENT, {} dirs | signed attestation {} | backend={})",
                rep.miss_reason.as_deref().unwrap_or("cold"),
                rep.original_duration_ms,
                rep.exit_code,
                rep.read_file_count,
                rep.negative_path_count,
                rep.dir_count,
                short_oid(&rep.attestation_id),
                rep.trace_backend,
            );
        }
    }
    Ok(rep.exit_code)
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_debug_freeze(
    ctx: &CliCtx,
    socket: PathBuf,
    pod_id: Option<String>,
    dir: Option<PathBuf>,
    workspace: Option<PathBuf>,
    command: Option<String>,
    exit_code: Option<i32>,
    notes: Option<String>,
    remote: Option<String>,
) -> Result<()> {
    let project = ctx.project.clone().unwrap_or_else(|| "default".to_string());
    let pool = ObjectPool::open(ctx.home.join("objects"))?;
    let rep = debug_freeze(
        &ctx.home,
        &pool,
        &DebugFreezeSpec {
            project,
            pod_id,
            node_socket: Some(socket),
            capture_dir: dir,
            workspace,
            command,
            exit_code,
            notes,
            remote_url: remote,
        },
    )?;
    if ctx.json {
        println!("{}", serde_json::to_string(&rep)?);
    } else {
        println!(
            "Frozen crash snapshot state_id={} ({} files, {} bytes, {} ms)",
            rep.state_id, rep.file_count, rep.total_bytes, rep.elapsed_ms
        );
    }
    Ok(())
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
    if ctx.json {
        println!("{}", serde_json::to_string(&rep)?);
    } else {
        println!(
            "Restored crash snapshot {} -> {} (Ed25519: PASS, {} files, mounted={:?}, {} ms)",
            short_oid(&rep.state_id),
            rep.out_dir,
            rep.extracted_files,
            rep.mounted_path,
            rep.elapsed_ms,
        );
    }
    Ok(())
}
