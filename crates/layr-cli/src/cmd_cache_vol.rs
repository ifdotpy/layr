//! Unified first-class cache volume CLI (`layr cache mount|publish|unmount|status`).
//!
//! Replaces multi-step CI glue (`new` + `snap` + `remote add` + `push` + `fork --pod-id` +
//! `node unmount` + lockfile markers + size guards) with a single tool-agnostic volume lifecycle.

use crate::cmd_node::{image_baseline, record_image_entry};
use crate::context::{CliCtx, GIB, gib, mib};
use anyhow::{Context, Result, bail};
use clap::Args;
use layr_cache::{CacheEntryRecord, CacheManager, PlatformKey};
use layr_core::db::{CACHE_FORMAT_EROFS, CACHE_FORMAT_EXT4};
use layr_core::{CacheSyncPolicy, RemotePolicyConfig, Repo, SyncMode, now_unix, short_oid};
use layr_net::{PushOptions, resolve_peer_client_url, sync_push_with_options};
use layr_node::{
    DEFAULT_CACHE_CHUNK_SIZE, DEFAULT_IMAGE_CHUNK_SIZE, DEFAULT_NODE_SOCKET, LeaseQueryRequest, MountRequest, NodeHealthResponse,
    build_erofs_tree_to_pool, build_raw_ext4_tree_to_pool, node_health, node_lease_info, node_leases, node_mount, node_unmount,
};
use layr_objects::ObjectId;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

#[derive(Args, Debug, Clone)]
pub struct CacheMountArgs {
    /// Cache volume name (e.g. `target-erofs`, `deps-erofs`, `pgdata-ext4`)
    pub name: String,
    /// Destination path to symlink/attach to the mounted volume
    #[arg(long)]
    pub into: Option<PathBuf>,
    /// Unique lease identifier for this mount
    #[arg(long)]
    pub pod_id: String,
    /// Peer URL (`peer://...` or `http://...`)
    #[arg(long, alias = "remote")]
    pub peer: Option<String>,
    /// Optional S3 fallback URL (`s3://...`)
    #[arg(long)]
    pub s3: Option<String>,
    /// Node daemon Unix socket path
    #[arg(long, default_value = DEFAULT_NODE_SOCKET)]
    pub socket: PathBuf,
    /// Optional workspace directory for Git ancestor lookup and mtime sync
    #[arg(long)]
    pub workspace: Option<PathBuf>,
    /// Optional file whose BLAKE3 content hash is used as the preferred lookup key
    #[arg(long)]
    pub key_file: Option<PathBuf>,
    /// Require an exact `--key-file` match instead of falling back to the newest image
    #[arg(long)]
    pub exact_key: bool,
    /// Optional compatibility/toolchain key filter
    #[arg(long)]
    pub toolchain: Option<String>,
    /// Mount mode: `erofs-overlay` (default), `erofs-ro`, or `cow-block`
    #[arg(long, default_value = "erofs-overlay")]
    pub mode: String,
    /// Optional explicit tree ID (bypasses metadata lookup)
    #[arg(long)]
    pub tree_id: Option<String>,
    /// Optional frozen state ID prepended as highest-priority lower layer
    #[arg(long = "from-state")]
    pub from_state: Option<String>,
    /// Optional extra lower EROFS tree IDs
    #[arg(long = "extra-lower")]
    pub extra_lower: Vec<String>,
    /// Skip workspace source mtime synchronization
    #[arg(long)]
    pub skip_git_mtime_sync: bool,
    /// Seconds to wait for peer `/v2/health` readiness before mounting (0 = do not wait)
    #[arg(long, default_value_t = 0)]
    pub peer_wait_secs: u64,
    /// Exit 0 with `hit=false` when daemon/peer is unreachable or the cache misses
    #[arg(long)]
    pub if_available: bool,
}

#[derive(Args, Debug, Clone)]
pub struct CachePublishArgs {
    /// Cache volume name (e.g. `target-erofs`, `deps-erofs`, `pgdata-ext4`)
    pub name: String,
    /// Directory (for `erofs`) or image file (for `ext4`) to publish
    #[arg(long)]
    pub from: PathBuf,
    /// Image format: `erofs` (default) or `ext4`
    #[arg(long, default_value = "erofs")]
    pub format: String,
    /// Optional peer URL (`peer://...` or `http://...`) to push to atomically with retries
    #[arg(long, alias = "remote")]
    pub peer: Option<String>,
    /// Optional workspace directory (used for Git HEAD commit OID and origin root)
    #[arg(long)]
    pub workspace: Option<PathBuf>,
    /// Optional key file whose BLAKE3 digest serves as the commit key (skips if unchanged)
    #[arg(long)]
    pub key_file: Option<PathBuf>,
    /// Optional compatibility/toolchain key (defaults to `noop`)
    #[arg(long)]
    pub toolchain: Option<String>,
    /// Maximum source size in GiB allowed before refusing publication (0 = unlimited)
    #[arg(long, default_value_t = 0)]
    pub max_size_gb: u64,
    /// Push retry attempts when `--peer` is set
    #[arg(long, default_value_t = 5)]
    pub retries: u32,
    /// Seconds to wait for peer `/v2/health` readiness before pushing
    #[arg(long, default_value_t = 90)]
    pub peer_wait_secs: u64,
    /// Node daemon Unix socket path for verifying active overlay mount leases
    #[arg(long, default_value = DEFAULT_NODE_SOCKET)]
    pub socket: PathBuf,
}

fn hash_file_blake3(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("read key file {}", path.display()))?;
    Ok(ObjectId::hash_bytes(&bytes).to_hex())
}

pub(crate) fn has_node_lease(socket: &Path, dir: &Path) -> bool {
    socket.exists()
        && node_lease_info(socket, &LeaseQueryRequest { pod_id: None, path: Some(dir.display().to_string()) })
            .ok()
            .flatten()
            .is_some()
}

pub(crate) fn check_by_name_mount(tree_id: Option<&str>, health: &NodeHealthResponse) -> Result<()> {
    if tree_id.is_none() && !health.raw_images_by_name {
        bail!("image_mount_requires_new_daemon: upgrade layr-node or pass --tree-id for by-name image mounts");
    }
    Ok(())
}

fn dir_or_file_size(path: &Path) -> Result<u64> {
    let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if meta.is_file() {
        return Ok(meta.len());
    }
    let (mut total, mut stack) = (0u64, vec![path.to_path_buf()]);
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = entry.path();
            let Ok(m) = fs::symlink_metadata(&p) else { continue };
            if m.is_dir() {
                stack.push(p);
            } else if m.is_file() {
                total = total.saturating_add(m.len());
            }
        }
    }
    Ok(total)
}

fn peer_is_healthy(home: &Path, peer_url: &str) -> bool {
    let Ok(client) = resolve_peer_client_url(home, peer_url) else { return false };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return false };
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(3), client.health()).await.ok().and_then(Result::ok).is_some() })
}

pub(crate) fn wait_peer_healthy(home: &Path, peer_url: &str, timeout_secs: u64) -> Result<()> {
    if timeout_secs == 0 {
        return Ok(());
    }
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while !peer_is_healthy(home, peer_url) {
        if Instant::now() >= deadline {
            bail!("peer {peer_url} did not become healthy within {timeout_secs}s");
        }
        sleep(Duration::from_secs(2));
    }
    Ok(())
}

pub(crate) fn git_ancestors(workspace: &Path) -> (Vec<String>, Option<String>) {
    let Ok(out) = layr_core::git::local_git_cmd(Some(workspace), layr_core::git::LocalGitSubcmd::RevList)
        .args(["--max-count=512", "HEAD"])
        .output()
    else {
        return Default::default();
    };
    if !out.status.success() {
        return Default::default();
    }
    let ancestors: Vec<_> =
        String::from_utf8_lossy(&out.stdout).lines().map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned).collect();
    let head = ancestors.first().cloned();
    (ancestors, head)
}

pub(crate) fn attach_symlink(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(dst) {
        if meta.is_dir() {
            fs::remove_dir_all(dst)?;
        } else {
            fs::remove_file(dst)?;
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)?;
        Ok(())
    }
    #[cfg(not(unix))]
    bail!("symlinking {} -> {} is only supported on Unix", dst.display(), src.display())
}

pub(crate) fn sync_mounted_cache_mtimes(
    ws: &Path,
    rel_target: &str,
    head_oid: Option<&str>,
    rep: &layr_node::MountResponse,
    skip_git_mtime_sync: bool,
    socket: &Path,
    pod_id: &str,
) -> Result<()> {
    if !skip_git_mtime_sync
        && rep.baseline_mtime > 0
        && let (Some(head), Some(warm)) = (head_oid, rep.commit_oid.as_deref())
        && let Err(e) = layr_cache::sync_workspace_source_mtimes_from_git(
            ws,
            rel_target,
            None,
            warm,
            head,
            rep.baseline_mtime,
            None,
            |unbumpable, bumped_links| {
                layr_cache::verify_unbumpable_dir(
                    Path::new(&rep.merged_path),
                    ws,
                    rel_target,
                    None,
                    rep.baseline_mtime,
                    None,
                    unbumpable,
                    bumped_links,
                )
                .map(|_| ())
            },
        )
    {
        let _ = node_unmount(socket, pod_id);
        return Err(e);
    }
    Ok(())
}

pub fn cmd_cache_mount(ctx: &CliCtx, args: CacheMountArgs) -> Result<()> {
    let t0 = Instant::now();
    let emit_miss = |reason: &str| -> Result<()> {
        ctx.emit_or(
            &json!({ "hit": false, "cache": args.name, "pod_id": args.pod_id, "reason": reason, "mount_ms": t0.elapsed().as_millis() as u64 }),
            || println!("Cache miss for '{}': {reason}", args.name),
        )
    };

    if !args.socket.exists() {
        if args.if_available {
            return emit_miss("node daemon socket unavailable");
        }
        bail!("node daemon socket {} does not exist", args.socket.display());
    }
    if let Some(ref peer_url) = args.peer {
        if args.peer_wait_secs > 0 {
            let _ = wait_peer_healthy(&ctx.home, peer_url, args.peer_wait_secs);
        }
        if args.if_available && args.s3.is_none() && !peer_is_healthy(&ctx.home, peer_url) {
            return emit_miss("peer unreachable");
        }
    }

    let health = match node_health(&args.socket) {
        Ok(h) => h,
        Err(e) if args.if_available => return emit_miss(&format!("node health failed: {e:#}")),
        Err(e) => return Err(e),
    };
    check_by_name_mount(args.tree_id.as_deref(), &health)?;

    let canon_ws = args.workspace.as_ref().filter(|w| w.is_dir()).map(fs::canonicalize).transpose()?;
    let (ancestors, head_oid) = canon_ws.as_deref().map(git_ancestors).unwrap_or_default();
    let key = args.key_file.as_deref().map(hash_file_blake3).transpose()?;
    let project = ctx.project_or(canon_ws.as_deref(), &args.name);

    let req = MountRequest {
        project,
        pod_id: args.pod_id.clone(),
        tree_id: args.tree_id.clone(),
        cache_name: Some(args.name.clone()),
        ancestors,
        extra_lower_trees: args.extra_lower.clone(),
        from_state: args.from_state.clone(),
        remote_url: args.peer.clone(),
        s3_url: args.s3.clone(),
        mode: args.mode.clone(),
        toolchain: args.toolchain.clone(),
        key,
        exact_key: args.exact_key,
        ..Default::default()
    };

    let rep = match node_mount(&args.socket, &req) {
        Ok(rep) => rep,
        Err(e) if args.if_available => return emit_miss(&format!("{e:#}")),
        Err(e) => return Err(e),
    };

    if let Some(ref ws) = canon_ws {
        let rel_target = args
            .into
            .as_deref()
            .and_then(|p| p.strip_prefix(ws).ok().or(Some(p)))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| args.name.clone());
        sync_mounted_cache_mtimes(
            ws,
            &rel_target,
            head_oid.as_deref(),
            &rep,
            args.skip_git_mtime_sync,
            &args.socket,
            &req.pod_id,
        )?;
    }

    if let Some(ref into) = args.into {
        attach_symlink(Path::new(&rep.merged_path), into)?;
    }

    ctx.emit_or(
        &json!({
            "hit": true, "cache": args.name, "pod_id": rep.pod_id, "tree_id": rep.tree_id,
            "commit_oid": rep.commit_oid, "merged_path": rep.merged_path,
            "into": args.into.as_ref().map(|p| p.display().to_string()),
            "baseline_mtime": rep.baseline_mtime, "bytes": rep.total_bytes,
            "shared_ro_hit": rep.shared_ro_hit, "mount_ms": rep.mount_ms,
        }),
        || {
            println!(
                "Mounted '{}' at {} (tree={}, {:.1} MiB, ro_hit={}, {} ms)",
                args.name,
                rep.merged_path,
                short_oid(&rep.tree_id),
                mib(rep.total_bytes),
                rep.shared_ro_hit,
                rep.mount_ms,
            );
        },
    )
}

pub fn cmd_cache_publish(ctx: &CliCtx, args: CachePublishArgs) -> Result<()> {
    let t0 = Instant::now();
    let elapsed = || t0.elapsed().as_millis() as u64;
    let fmt = args.format.to_ascii_lowercase();
    if fmt != CACHE_FORMAT_EROFS && fmt != CACHE_FORMAT_EXT4 {
        bail!("unsupported cache format '{}' (expected 'erofs' or 'ext4')", args.format);
    }

    // Resolve `--from`, following active node overlay leases safely.
    let src_path = if args.from.is_symlink() {
        let target = fs::canonicalize(&args.from).with_context(|| format!("resolve symlink {}", args.from.display()))?;
        if has_node_lease(&args.socket, &target)
            || CacheManager::is_node_overlay_mount(&target)
            || target.is_dir()
            || target.is_file()
        {
            target
        } else {
            bail!("publish source {} is not a readable directory or file", args.from.display());
        }
    } else {
        args.from.clone()
    };
    if !src_path.exists() {
        bail!("publish source {} does not exist", src_path.display());
    }

    let canon_ws = args.workspace.as_ref().filter(|w| w.is_dir()).map(fs::canonicalize).transpose()?;
    let project = ctx.project_or(canon_ws.as_deref(), &args.name);
    let key_hash = args.key_file.as_deref().map(hash_file_blake3).transpose()?;
    let commit_oid = if let Some(ref k) = key_hash {
        k.clone()
    } else if let Some(ref ws) = canon_ws {
        git_ancestors(ws).1.unwrap_or_else(|| ObjectId::hash_bytes(args.name.as_bytes()).to_hex())
    } else {
        ObjectId::hash_bytes(format!("{}:{}", args.name, now_unix()).as_bytes()).to_hex()
    };

    let plat = match args.toolchain.as_deref() {
        Some(tc) if !tc.is_empty() => PlatformKey::exact(std::env::consts::OS, std::env::consts::ARCH, tc),
        _ => PlatformKey::for_adapter("noop"),
    };

    // Fast skip when `--key-file` digest already exists on remote peer or locally.
    if let Some(ref k) = key_hash {
        let has_entry = |entries: &[CacheEntryRecord]| {
            entries.iter().any(|ce| ce.cache_name == args.name && ce.commit_oid == *k && ce.os == plat.os && ce.arch == plat.arch)
        };
        let mut already_present = false;
        if let Some(ref peer_url) = args.peer
            && let Ok(client) = resolve_peer_client_url(&ctx.home, peer_url)
            && let Ok(Some(snap)) = client.get_project_meta_opt_blocking(&project, true)
        {
            already_present = has_entry(&snap.cache_entries);
        }
        if !already_present && let Ok(repo) = Repo::open(&ctx.home, &project) {
            already_present = layr_net::read_project_meta_snapshot(&repo, None, true).is_ok_and(|s| has_entry(&s.cache_entries));
        }
        if already_present {
            return ctx.emit_or(
                &json!({
                    "published": false, "skipped": true, "reason": "key_unchanged",
                    "project": project, "cache": args.name, "key": k, "elapsed_ms": elapsed(),
                }),
                || println!("Skipped publishing '{}': key {} unchanged", args.name, short_oid(k)),
            );
        }
    }

    if args.max_size_gb > 0 {
        let actual = dir_or_file_size(&src_path)?;
        if actual > args.max_size_gb.saturating_mul(GIB) {
            bail!(
                "refusing to publish '{}': source {} is {:.2} GiB (exceeds --max-size-gb {})",
                args.name,
                src_path.display(),
                gib(actual),
                args.max_size_gb,
            );
        }
    }

    let repo = Repo::open(&ctx.home, &project).or_else(|_| Repo::init(&ctx.home, &project))?;
    let baseline = image_baseline();
    let rep = if fmt == CACHE_FORMAT_EXT4 {
        build_raw_ext4_tree_to_pool(&src_path, baseline, DEFAULT_IMAGE_CHUNK_SIZE, &repo.pool)?
    } else {
        let origin_root = canon_ws.as_ref().map(|w| w.to_string_lossy().into_owned());
        build_erofs_tree_to_pool(&src_path, baseline, 1001, 1001, DEFAULT_CACHE_CHUNK_SIZE, origin_root, &repo.pool)?
    };
    let (tree_id, total_bytes, chunk_count) = (rep.tree_id, rep.manifest.total_bytes, rep.chunk_count);
    record_image_entry(&repo, &commit_oid, &args.name, plat, &fmt, baseline, &rep)?;

    let mut pushed = false;
    if let Some(ref peer_url) = args.peer {
        let mut rcfg = repo.load_repo_config()?;
        rcfg.remotes.insert(
            "peer".into(),
            RemotePolicyConfig {
                url: peer_url.clone(),
                priority: 10,
                sync: SyncMode::Manual,
                layers: vec!["main".into()],
                caches: CacheSyncPolicy::Auto,
                peer_id: None,
                auth_token: None,
            },
        );
        repo.save_repo_config(&rcfg)?;

        let max_attempts = args.retries.max(1);
        let mut last_err = None;
        for attempt in 1..=max_attempts {
            let _ = wait_peer_healthy(&ctx.home, peer_url, args.peer_wait_secs);
            match sync_push_with_options(&repo, "peer", PushOptions { include_caches: Some(true), ..Default::default() }) {
                Ok(_) => {
                    pushed = true;
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt < max_attempts {
                        sleep(Duration::from_secs((attempt as u64 * 5).min(30)));
                    }
                }
            }
        }
        if let Some(e) = last_err {
            return Err(e).with_context(|| format!("push cache '{}' to {peer_url} after {max_attempts} attempts", args.name));
        }
    }

    let elapsed_ms = elapsed();
    ctx.emit_or(
        &json!({
            "published": true, "skipped": false, "project": project, "cache": args.name,
            "format": fmt, "commit": commit_oid, "tree": tree_id.to_hex(),
            "bytes": total_bytes, "chunks": chunk_count, "pushed": pushed, "elapsed_ms": elapsed_ms,
        }),
        || {
            println!(
                "Published {} cache '{}' for {} ({:.1} MiB, {} chunks, tree={}, pushed={}, {} ms)",
                fmt,
                args.name,
                short_oid(&commit_oid),
                mib(total_bytes),
                chunk_count,
                short_oid(&tree_id.to_hex()),
                pushed,
                elapsed_ms,
            );
        },
    )
}

pub fn cmd_cache_status(ctx: &CliCtx, peer: Option<String>, socket: PathBuf) -> Result<()> {
    let has_sock = socket.exists();
    let node_health_val = has_sock.then(|| node_health(&socket).ok()).flatten();
    let leases = has_sock.then(|| node_leases(&socket).ok()).flatten().unwrap_or_default();
    let peer_status = peer.as_deref().map(|url| resolve_peer_client_url(&ctx.home, url)?.admin_status_blocking()).transpose()?;
    let local_groups = ctx.open_repo().ok().and_then(|r| r.db.cache_entries_summary().ok()).unwrap_or_default();
    let local_entries: usize = local_groups.iter().map(|g| g.3).sum();
    ctx.emit_or(
        &json!({
            "local_entries": local_entries,
            "node_health": node_health_val,
            "active_leases": leases,
            "peer": peer_status,
        }),
        || {
            println!("Local cache entries: {local_entries}");
            if let Some(ref nh) = node_health_val {
                println!(
                    "Node daemon v{} ({}): ro_trees={} ro_leases={} pod_mounts={} nvme_pool={:.1} MiB",
                    nh.version,
                    nh.status,
                    nh.active_ro_trees,
                    nh.active_ro_leases,
                    nh.active_pod_mounts,
                    mib(nh.nvme_pool_bytes),
                );
            }
            for l in &leases {
                println!(
                    "  lease {}: {}/{} ({}) -> {}",
                    l.pod_id,
                    l.project,
                    l.cache_name.as_deref().unwrap_or("-"),
                    l.mode,
                    l.merged_path
                );
            }
            if let Some(ref ps) = peer_status {
                println!("Peer pool: {} blobs ({:.1} MiB), {} projects", ps.pool_blobs, mib(ps.pool_bytes), ps.projects.len());
                for p in &ps.projects {
                    println!("  project {}: {:.1} MiB ({} cache groups)", p.project, mib(p.total_cache_bytes), p.caches.len());
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_publish_key_file_skip_and_size_guard_and_if_available_miss() {
        let root = std::env::temp_dir().join(format!("layr-vol-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let src = root.join("store");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("pkg.bin"), vec![42u8; 4096]).unwrap();
        let lock = root.join("deps.lock");
        fs::write(&lock, "v1-lockfile-contents").unwrap();

        let ctx = CliCtx {
            home: home.clone(),
            project: Some("vol-demo".into()),
            line: None,
            explicit_project: Some("vol-demo".into()),
            explicit_line: None,
            cwd: root.clone(),
            json: false,
        };

        // 1. First publish creates an EROFS entry keyed by deps.lock digest.
        cmd_cache_publish(
            &ctx,
            CachePublishArgs {
                name: "deps-erofs".into(),
                from: src.clone(),
                format: "erofs".into(),
                peer: None,
                workspace: None,
                key_file: Some(lock.clone()),
                toolchain: None,
                max_size_gb: 1,
                retries: 1,
                peer_wait_secs: 0,
                socket: root.join("no-daemon.sock"),
            },
        )
        .unwrap();

        let repo = Repo::open(&home, "vol-demo").unwrap();
        let summary = repo.db.cache_entries_summary().unwrap();
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].0, "deps-erofs");
        assert_eq!(summary[0].1, "erofs");

        // 2. Second publish with identical key_file skips cleanly (still 1 entry).
        cmd_cache_publish(
            &ctx,
            CachePublishArgs {
                name: "deps-erofs".into(),
                from: src.clone(),
                format: "erofs".into(),
                peer: None,
                workspace: None,
                key_file: Some(lock.clone()),
                toolchain: None,
                max_size_gb: 1,
                retries: 1,
                peer_wait_secs: 0,
                socket: root.join("no-daemon.sock"),
            },
        )
        .unwrap();
        assert_eq!(repo.db.cache_entries_summary().unwrap()[0].3, 1);

        // 3. `mount --if-available` returns Ok(()) cleanly when daemon socket is absent.
        cmd_cache_mount(
            &ctx,
            CacheMountArgs {
                name: "deps-erofs".into(),
                into: Some(root.join("mounted")),
                pod_id: "p1".into(),
                peer: None,
                s3: None,
                socket: root.join("no-daemon.sock"),
                workspace: None,
                key_file: Some(lock),
                exact_key: false,
                toolchain: None,
                mode: "erofs-overlay".into(),
                tree_id: None,
                from_state: None,
                extra_lower: Vec::new(),
                skip_git_mtime_sync: true,
                peer_wait_secs: 0,
                if_available: true,
            },
        )
        .unwrap();
        let _ = fs::remove_dir_all(&root);
    }
}
