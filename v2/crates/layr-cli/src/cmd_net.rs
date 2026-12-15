pub mod lifecycle;

use crate::context::CliCtx;
use crate::host_vfs::{
    bind_host_control_server, health_at, load_host_state, save_host_state, HostStateFile,
    VfsHostState,
};
use anyhow::{anyhow, bail, Result};
use layr_cache::CacheManager;
use layr_core::{CacheSyncPolicy, GlobalConfig, RemotePolicyConfig, Repo, SyncMode};
use layr_net::{
    caps_for_role, find_peer_in_home, grant_caps, has_layer_cap_for_project, lazy_clone_project,
    list_peers, open_home_peers_db, pair_with_peer, resolve_remote_policy, revoke_caps,
    revoke_peer, rotate_private_layer_key, sync_pull, sync_pull_git_layers, sync_push_git_layers,
    sync_push_git_layers_with_expect, sync_push_tags, sync_push_with_options, PeerPairState,
    PeerServer, RemoteTransport,
};
use layr_run::build_remote_run_handler;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

pub fn cmd_peer_id(ctx: &CliCtx) -> Result<()> {
    let cfg = GlobalConfig::load_or_init(&ctx.home)?;
    if ctx.json {
        // Public fields only — never expose private signing/box secret keys over CLI JSON.
        ctx.emit_json(&serde_json::json!({
            "id": cfg.peer.id,
            "name": cfg.peer.name,
            "email": cfg.peer.email,
            "sign_public_b64": cfg.peer.sign_public_b64,
            "box_public_b64": cfg.peer.box_public_b64,
        }))?;
    } else {
        println!("Peer ID:   {}", cfg.peer.id);
        println!("Name:      {}", cfg.peer.name);
        println!("Pub sign:  {}", cfg.peer.sign_public_b64);
        println!("Pub box:   {}", cfg.peer.box_public_b64);
        println!("Home:      {}", ctx.home.display());
    }
    Ok(())
}

#[derive(clap::Args, Clone, Debug)]
pub struct PeerServeFlags {
    /// Enable one-time pairing code (`peer` role)
    #[arg(long = "pair")]
    pub enable_pair: bool,
    #[arg(long = "layer", value_name = "LAYERS", value_delimiter = ',')]
    pub pair_layers: Vec<String>,
    #[arg(long = "ttl", value_name = "TTL", default_value_t = 600)]
    pub pair_ttl: u64,
    #[arg(long)]
    pub pair_project: Option<String>,
    #[arg(long, default_value_t = 0)]
    pub keep_cache_entries: usize,
    #[arg(long, default_value_t = 0)]
    pub gc_interval_secs: u64,
    #[arg(long, default_value_t = 600)]
    pub gc_grace_secs: u64,
    #[arg(long)]
    pub prewarm_pool: bool,
}

#[derive(clap::Args, Clone, Debug)]
pub struct PeerServeOptions {
    #[arg(long, default_value = "0.0.0.0:7420")]
    pub listen: String,
    #[arg(skip)]
    pub pair_caps: Option<Vec<String>>,
    #[command(flatten)]
    pub flags: PeerServeFlags,
}

impl PeerServeOptions {
    pub fn for_pairing(
        listen: String,
        pair_caps: Option<Vec<String>>,
        pair_layers: Vec<String>,
        pair_ttl: u64,
        pair_project: Option<String>,
    ) -> Self {
        Self {
            listen,
            pair_caps,
            flags: PeerServeFlags {
                enable_pair: true,
                pair_layers,
                pair_ttl,
                pair_project,
                keep_cache_entries: 0,
                gc_interval_secs: 0,
                gc_grace_secs: 600,
                prewarm_pool: false,
            },
        }
    }
}

fn prewarm_memory_budget_bytes() -> Option<u64> {
    if let Ok(raw) = std::env::var("LAYR_PREWARM_MAX_MIB") {
        if let Ok(mib) = raw.trim().parse::<u64>() {
            return Some(mib.saturating_mul(1024 * 1024));
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(raw) = fs::read_to_string("/sys/fs/cgroup/memory.max") {
            let trimmed = raw.trim();
            if let Ok(limit) = trimmed.parse::<u64>() {
                // Cap page-cache prewarm at 80% of cgroup memory limit to leave ample headroom
                // for the Rust process, SQLite, and active HTTP/2 buffers.
                return Some(limit.saturating_mul(4) / 5);
            }
        }
    }
    None
}

fn prewarm_object_pool_page_cache(home: &Path, stop: &AtomicBool) {
    let started = Instant::now();
    let max_bytes = prewarm_memory_budget_bytes();
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for sub in ["objects/blobs", "objects/git"] {
        let root = home.join(sub);
        if !root.is_dir() {
            continue;
        }
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let p = entry.path();
                let Ok(meta) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if meta.is_dir() {
                    stack.push(p);
                } else if meta.is_file() {
                    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    files.push((mtime, meta.len(), p));
                }
            }
        }
    }
    // Prewarm newest objects first so if the pool exceeds the cgroup RAM cap, the hottest
    // recent cache entries land in page cache first.
    files.sort_by(|a, b| b.0.cmp(&a.0));

    let mut warmed_files = 0usize;
    let mut warmed_bytes = 0u64;
    let mut capped = false;
    let mut buf = vec![0u8; 256 * 1024];

    for (_mtime, len, path) in files {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if let Some(limit) = max_bytes {
            if warmed_bytes.saturating_add(len) > limit {
                capped = true;
                break;
            }
        }
        let Ok(mut f) = fs::File::open(&path) else {
            continue;
        };
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_WILLNEED);
            }
        }
        let mut file_bytes = 0u64;
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => file_bytes += n as u64,
                Err(_) => break,
            }
        }
        warmed_files += 1;
        warmed_bytes += file_bytes;
    }

    if capped {
        println!(
            "Prewarmed pool page cache: {} files ({:.2} MiB, capped at {:.2} MiB) in {:.2}s",
            warmed_files,
            warmed_bytes as f64 / (1024.0 * 1024.0),
            max_bytes.unwrap_or(0) as f64 / (1024.0 * 1024.0),
            started.elapsed().as_secs_f64()
        );
    } else {
        println!(
            "Prewarmed pool page cache: {} files ({:.2} MiB) in {:.2}s",
            warmed_files,
            warmed_bytes as f64 / (1024.0 * 1024.0),
            started.elapsed().as_secs_f64()
        );
    }
}

pub fn prune_home_cache_entries(home: &Path, keep_entries: usize) -> Result<usize> {
    if keep_entries == 0 {
        return Ok(0);
    }
    let mut pruned = 0usize;
    for proj in Repo::list_projects(home)? {
        let db_path = home.join("projects").join(&proj).join("meta.sqlite");
        if !db_path.is_file() {
            continue;
        }
        let conn = rusqlite::Connection::open(&db_path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let deleted = conn.execute(
            "DELETE FROM cache_entries
             WHERE rowid IN (
                 SELECT rowid FROM (
                     SELECT rowid,
                            ROW_NUMBER() OVER (
                                PARTITION BY cache_name, os, arch, toolchain
                                ORDER BY created_at DESC, last_used_at DESC, rowid DESC
                            ) AS rn
                     FROM cache_entries
                 )
                 WHERE rn > ?1
             )",
            rusqlite::params![keep_entries as i64],
        )?;
        pruned += deleted;
    }
    Ok(pruned)
}

async fn wait_for_shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => { res?; }
            _ = term.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
        Ok(())
    }
}

pub fn cmd_peer_serve(ctx: &CliCtx, opts: PeerServeOptions) -> Result<()> {
    let cfg = GlobalConfig::load_or_init(&ctx.home)?;
    let flags = opts.flags;
    let _owner = (!flags.enable_pair).then(|| lifecycle::Lease::claim(&ctx.home, None)).transpose()?;
    let pair_state = if flags.enable_pair {
        let proj = flags.pair_project.or_else(|| ctx.project.clone());
        let ps = match opts.pair_caps.clone() {
            Some(caps) => Arc::new(PeerPairState::generate_with_caps(
                flags.pair_ttl,
                caps,
                flags.pair_layers.clone(),
                proj,
            )),
            None => Arc::new(PeerPairState::generate(
                flags.pair_ttl,
                flags.pair_layers.clone(),
                proj,
            )),
        };
        Some(ps)
    } else {
        None
    };

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let handler = build_remote_run_handler(ctx.home.clone());
        let server =
            PeerServer::bind(&ctx.home, &opts.listen, pair_state.clone(), Some(handler)).await?;
        let owns_host_files = !flags.enable_pair;
        let cc_uds = if owns_host_files {
            crate::cc_daemon::spawn_cc_uds_server(ctx.home.clone()).ok()
        } else {
            None
        };
        let addr = server.local_addr();
        println!("Layr v2 PeerServer listening on http://{addr}");
        println!("  peer: {} ({})", cfg.peer.name, cfg.peer.id);
        if let Some((ref sock, _)) = cc_uds {
            println!("  cc:   {}", sock.display());
        }
        if flags.gc_interval_secs > 0 {
            println!(
                "  gc:   every {}s (keep_cache_entries={}, grace={}s)",
                flags.gc_interval_secs, flags.keep_cache_entries, flags.gc_grace_secs
            );
        }
        if flags.prewarm_pool {
            println!("  pool: background OS page-cache prewarm enabled");
        }
        if let Some(ref ps) = pair_state {
            println!("  pair code: {} (valid {}s)", ps.code(), flags.pair_ttl);
            if let Some(ref caps) = opts.pair_caps {
                println!("  caps:      {caps:?}");
            }
            let layer_flags: String = flags
                .pair_layers
                .iter()
                .map(|l| format!(" --layer {l}"))
                .collect();
            println!(
                "  join cmd:  layr trust join http://{addr} {}{}",
                ps.code(),
                layer_flags
            );
        }
        // Write host status file so `layr2 host status` / `stop` can inspect it
        // (skip during ephemeral `trust invite` / `trust pair` so a live daemon's host.json is preserved).
        if owns_host_files {
            save_host_state(
                &ctx.home,
                &HostStateFile {
                    predecessor: None,
                    version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                    autoupdate_interval_secs: None,
                    recovery_errors: Default::default(),
                    pid: std::process::id(),
                    listen_addr: addr.to_string(),
                    control_addr: String::new(),
                    vfs_backend: "peer-only".to_string(),
                    uring_available: layr_vfs_fuse::fuse_uring_available(),
                    started_at: layr_core::now_unix(),
                },
            )?;
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(tokio::sync::Notify::new());

        if flags.prewarm_pool {
            let home = ctx.home.clone();
            let stop = stop_flag.clone();
            tokio::task::spawn_blocking(move || prewarm_object_pool_page_cache(&home, &stop));
        }

        let gc_task = if flags.gc_interval_secs > 0 {
            let home = ctx.home.clone();
            let keep = flags.keep_cache_entries;
            let interval = Duration::from_secs(flags.gc_interval_secs);
            let grace = Duration::from_secs(flags.gc_grace_secs);
            let notify = stop_notify.clone();
            Some(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(interval) => {}
                        _ = notify.notified() => break,
                    }
                    let h = home.clone();
                    let res = tokio::task::spawn_blocking(move || -> Result<_> {
                        let pruned = prune_home_cache_entries(&h, keep)?;
                        let rep = Repo::gc_all_projects(&h, grace)?;
                        Ok((pruned, rep))
                    })
                    .await;
                    match res {
                        Ok(Ok((pruned, rep))) => {
                            println!(
                                "Background GC: pruned {} cache entries, scanned {} objects, deleted {}, freed {:.2} MiB (kept {:.2} MiB)",
                                pruned,
                                rep.scanned_objects,
                                rep.deleted_objects,
                                rep.freed_bytes as f64 / (1024.0 * 1024.0),
                                rep.kept_bytes as f64 / (1024.0 * 1024.0)
                            );
                        }
                        Ok(Err(e)) => eprintln!("Background GC error: {e:#}"),
                        Err(e) => eprintln!("Background GC task panicked: {e}"),
                    }
                }
            }))
        } else {
            None
        };

        wait_for_shutdown_signal().await?;
        stop_flag.store(true, Ordering::Relaxed);
        stop_notify.notify_waiters();
        if let Some(task) = gc_task {
            let _ = task.await;
        }
        if owns_host_files {
            lifecycle::clear_owned_state(&ctx.home);
        }
        if let Some((_, cc_shutdown)) = cc_uds {
            let _ = cc_shutdown.send(());
        }
        server.shutdown();
        Ok::<_, anyhow::Error>(())
    })
}

pub fn cmd_peer_join(
    ctx: &CliCtx,
    addr: String,
    code: String,
    layers: Vec<String>,
) -> Result<()> {
    let outcome = pair_with_peer(&ctx.home, ctx.project.as_deref(), &addr, &code, layers)?;
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({
                "remote_name": outcome.remote_name,
                "remote_url": outcome.remote_policy.url,
                "peer_id": outcome.server_peer.peer_id,
                "peer_name": outcome.server_peer.name,
                "unlocked_layers": outcome.unlocked_layers,
            })
        );
    } else {
        println!(
            "Paired with '{}' ({}) as remote '{}' ({})",
            outcome.server_peer.name,
            outcome.server_peer.peer_id,
            outcome.remote_name,
            outcome.remote_policy.url
        );
        if !outcome.unlocked_layers.is_empty() {
            println!("  unlocked layers: {}", outcome.unlocked_layers.join(", "));
        }
    }
    Ok(())
}

pub fn cmd_peer_list(ctx: &CliCtx) -> Result<()> {
    let peers = if ctx.home.join("peers.sqlite").is_file() {
        list_peers(&open_home_peers_db(&ctx.home)?)?
    } else {
        Vec::new()
    };
    if ctx.json {
        ctx.emit_json(&peers)?;
        return Ok(());
    }
    if peers.is_empty() {
        println!("(no paired peers yet — use `layr peer serve --pair` + `layr peer join`)");
        return Ok(());
    }
    for p in peers {
        println!(
            "{:<18} {:<24} caps={:?}",
            p.name, p.peer_id, p.caps
        );
    }
    Ok(())
}

pub fn cmd_peer_grant(ctx: &CliCtx, peer_id: String, caps: Vec<String>) -> Result<()> {
    let db = open_home_peers_db(&ctx.home)?;
    grant_caps(&db, &peer_id, &caps)?;
    println!("Granted caps {:?} to peer '{peer_id}'", caps);
    Ok(())
}

pub fn cmd_trust_invite(
    ctx: &CliCtx,
    role: String,
    listen: String,
    layers: Vec<String>,
    ttl: u64,
    pair_project: Option<String>,
) -> Result<()> {
    let caps = caps_for_role(&role)?;
    println!("Creating one-time '{role}' invite (caps={caps:?}, layers={layers:?})");
    cmd_peer_serve(
        ctx,
        PeerServeOptions::for_pairing(listen, Some(caps), layers, ttl, pair_project),
    )
}

pub fn cmd_trust_revoke(
    ctx: &CliCtx,
    peer_id: String,
    caps: Vec<String>,
    all: bool,
    rotate_layers: Vec<String>,
) -> Result<()> {
    let db = open_home_peers_db(&ctx.home)?;
    if all || caps.is_empty() {
        let removed = revoke_peer(&db, &peer_id)?;
        if removed {
            println!("Revoked peer '{peer_id}' completely");
        } else {
            println!("Peer '{peer_id}' was not registered");
        }
    } else {
        let remaining = revoke_caps(&db, &peer_id, &caps)?;
        println!(
            "Revoked caps {:?} from peer '{peer_id}' (remaining={:?})",
            caps, remaining
        );
    }

    let emit_rot = |rep: &layr_net::LayerKeyRotationReport, proj: Option<&str>| -> Result<()> {
        if ctx.json { return ctx.emit_json(rep); }
        let scope = proj.map(|p| format!(" in '{p}'")).unwrap_or_default();
        println!("Rotated E2EE key for layer '{}'{scope}: {} -> {} (authorized_peers={}, revoked_peers={:?}, history={})",
            rep.layer, rep.old_key_id, rep.new_key_id, rep.authorized_peers.len(), rep.revoked_peers, rep.history_path.display());
        Ok(())
    };
    let full_revoke = all || caps.is_empty();
    let revokes_all_layers = full_revoke || caps.iter().any(|c| matches!(c.trim(), "admin" | "layer:*"));
    let explicit_layer_caps: std::collections::BTreeSet<&str> = caps.iter().filter_map(|c| c.trim().strip_prefix("layer:")).filter(|l| !l.is_empty() && *l != "*").collect();
    let mut rotated: std::collections::BTreeSet<(String, String)> = std::collections::BTreeSet::new();
    for proj in Repo::list_projects(&ctx.home)? {
        let Ok(repo) = Repo::open(&ctx.home, &proj) else { continue; };
        let peer_after = find_peer_in_home(&ctx.home, Some(&proj), &peer_id)?;
        let keys = repo.layer_keys().unwrap_or_default();
        for l in repo.list_layers()? {
            if !l.visibility.is_encrypted() || !keys.contains_key(&l.name) { continue; }
            let scoped = format!("{proj}/{}", l.name);
            let affected = revokes_all_layers || explicit_layer_caps.contains(l.name.as_str()) || explicit_layer_caps.contains(scoped.as_str());
            if affected && l.wrapped_keys.iter().any(|w| w.peer_id == peer_id)
                && peer_after.as_ref().is_none_or(|p| !has_layer_cap_for_project(p, &proj, &l.name))
            {
                let rep = rotate_private_layer_key(&repo, &l.name)?;
                rotated.insert((proj.clone(), l.name.clone()));
                emit_rot(&rep, Some(&proj))?;
            }
        }
    }
    if !rotate_layers.is_empty() {
        let repo = ctx.open_repo()?;
        for lname in rotate_layers.into_iter().collect::<std::collections::BTreeSet<_>>() {
            if !rotated.contains(&(repo.project.clone(), lname.clone())) {
                emit_rot(&rotate_private_layer_key(&repo, &lname)?, None)?;
            }
        }
    }
    Ok(())
}

pub fn cmd_layer_rotate(ctx: &CliCtx, layer: String) -> Result<()> {
    let repo = ctx.open_repo()?;
    let rep = rotate_private_layer_key(&repo, &layer)?;
    if ctx.json { return ctx.emit_json(&rep); }
    println!(
        "Rotated E2EE key for layer '{}': {} -> {} (authorized_peers={}, history={})",
        rep.layer, rep.old_key_id, rep.new_key_id, rep.authorized_peers.len(), rep.history_path.display()
    );
    if !rep.revoked_peers.is_empty() {
        eprintln!("note: excluded peer(s) lacking 'layer:{}' capability: {:?} (restore with `layr layer grant {} <peer>`)", rep.layer, rep.revoked_peers, rep.layer);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_remote_add(
    ctx: &CliCtx,
    name: String,
    url: String,
    priority: u32,
    layers: Vec<String>,
    caches: String,
    sync: String,
    local: bool,
) -> Result<()> {
    let policy = match caches.as_str() {
        "never" => CacheSyncPolicy::Never,
        "auto" => CacheSyncPolicy::Auto,
        _ => CacheSyncPolicy::OnDemand,
    };
    let sync_mode = match sync.trim().to_ascii_lowercase().as_str() {
        "manual" => SyncMode::Manual,
        "continuous" => SyncMode::Continuous,
        other => bail!("invalid --sync mode '{other}' (expected 'manual' or 'continuous')"),
    };
    let sync_str = match sync_mode {
        SyncMode::Manual => "manual",
        SyncMode::Continuous => "continuous",
    };
    let final_layers = if layers.is_empty() {
        if matches!(RemoteTransport::parse(&url), Ok(RemoteTransport::Git { .. })) {
            vec![layr_core::MAIN_LAYER.to_string()]
        } else {
            vec!["*".to_string()]
        }
    } else {
        layers
    };
    let remote_cfg = RemotePolicyConfig {
        url: url.clone(), priority, layers: final_layers, caches: policy, peer_id: None, auth_token: None, sync: sync_mode,
    };
    if local {
        let repo = ctx.open_repo()?;
        let mut rcfg = repo.load_project_local_config()?;
        rcfg.remotes.insert(name.clone(), remote_cfg);
        repo.save_repo_config(&rcfg)?;
        repo.sync_all_line_git_remotes()?;
        if ctx.json {
            return ctx.emit_json(&serde_json::json!({ "name": name, "url": url, "priority": priority, "sync": sync_str, "scope": "project", "project": repo.project }));
        }
        println!("Added project-local remote '{name}' -> {url} (priority={priority}, sync={sync_str}) in project '{}'", repo.project);
        return Ok(());
    }
    let mut cfg = GlobalConfig::load_or_init(&ctx.home)?;
    cfg.remotes.insert(name.clone(), remote_cfg);
    cfg.save(&ctx.home)?;
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({ "name": name, "url": url, "priority": priority, "sync": sync_str, "scope": "global" }));
    }
    println!("Added remote '{name}' -> {url} (priority={priority}, sync={sync_str})");
    Ok(())
}

pub fn cmd_remote_list(ctx: &CliCtx) -> Result<()> {
    let cfg = GlobalConfig::load_or_init(&ctx.home)?;
    let mut merged: std::collections::BTreeMap<String, (RemotePolicyConfig, &'static str)> =
        cfg.remotes.into_iter().map(|(k, v)| (k, (v, "global"))).collect();
    if let Ok(repo) = ctx.open_repo() && let Ok(rcfg) = repo.load_project_local_config() {
        for (k, v) in rcfg.remotes { merged.insert(k, (v, "project")); }
    }
    if ctx.json {
        let map: std::collections::BTreeMap<String, RemotePolicyConfig> = merged.into_iter().map(|(k, (v, _))| (k, v)).collect();
        return ctx.emit_json(&map);
    }
    if merged.is_empty() { println!("(no remotes configured)"); return Ok(()); }
    let mut items: Vec<_> = merged.iter().collect();
    items.sort_by_key(|(_, (r, _))| r.priority);
    for (name, (r, scope)) in items {
        let sync_str = match r.sync { SyncMode::Manual => "manual", SyncMode::Continuous => "continuous" };
        println!("{:<16} [{:<7}] prio={:<3} sync={:<10} layers={:?} caches={:?}  {}", name, scope, r.priority, sync_str, r.layers, r.caches, r.url);
    }
    Ok(())
}

pub fn cmd_remote_remove(ctx: &CliCtx, name: String, local: bool) -> Result<()> {
    if local {
        let repo = ctx.open_repo()?;
        let mut rcfg = repo.load_project_local_config()?;
        if rcfg.remotes.remove(&name).is_none() { bail!("project-local remote '{name}' not found"); }
        repo.save_repo_config(&rcfg)?;
        repo.sync_all_line_git_remotes()?;
        if ctx.json { return ctx.emit_json(&serde_json::json!({ "removed": name, "scope": "project" })); }
        println!("Removed project-local remote '{name}'");
        return Ok(());
    }
    let mut cfg = GlobalConfig::load_or_init(&ctx.home)?;
    if cfg.remotes.remove(&name).is_none() { bail!("remote '{name}' not found"); }
    cfg.save(&ctx.home)?;
    if ctx.json { return ctx.emit_json(&serde_json::json!({ "removed": name, "scope": "global" })); }
    println!("Removed remote '{name}'");
    Ok(())
}

fn pick_remote(ctx: &CliCtx, repo: Option<&Repo>, remote_opt: Option<String>) -> Result<String> {
    if let Some(r) = remote_opt { return Ok(r); }
    let mut merged = GlobalConfig::load_or_init(&ctx.home)?.remotes;
    if let Some(r) = repo && let Ok(rcfg) = r.load_project_local_config() {
        for (k, v) in rcfg.remotes { merged.insert(k, v); }
    }
    if merged.contains_key("origin") { return Ok("origin".into()); }
    let mut items: Vec<_> = merged.iter().collect();
    items.sort_by_key(|(_, r)| r.priority);
    items.first().map(|(k, _)| (*k).clone()).ok_or_else(|| anyhow!("no remotes configured; pass a remote name or run `layr remote add`"))
}

/// `layr push <git-remote> --branch <name>`: publish the current line's `main` layer head to
/// `refs/heads/<name>`. `main` on the remote never moves here. Without `force` the remote
/// branch must be absent or an ancestor of the line head.
pub fn cmd_push_branch(ctx: &CliCtx, remote: Option<String>, branch: &str, force: bool) -> Result<()> {
    let branch = branch.trim().trim_start_matches("refs/heads/");
    if branch.is_empty() {
        bail!("--branch needs a branch name");
    }
    if branch == "main" || branch == "master" {
        bail!("--branch {branch} refused: publish the default branch with `layr land` and `layr push`");
    }
    let check = std::process::Command::new("git")
        .args(["check-ref-format", "--branch", branch])
        .output()?;
    if !check.status.success() {
        bail!("'{branch}' is not a valid Git branch name");
    }
    let repo = ctx.open_repo()?;
    let rname = pick_remote(ctx, Some(&repo), remote)?;
    let (_cfg, policy) = resolve_remote_policy(&repo, &rname)?;
    let url = match RemoteTransport::parse(&policy.url)? {
        RemoteTransport::Git { url } => url,
        _ => bail!("--branch works only with Git remotes; '{rname}' is not a Git remote"),
    };
    let line_name = ctx.active_line();
    let line = repo
        .get_line(&line_name)?
        .ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
    let head_hex = line
        .layer_heads
        .get("main")
        .ok_or_else(|| anyhow!("line '{line_name}' has no commits on layer 'main'"))?;
    let head = layr_objects::GitOid::from_hex(head_hex)?;
    let remote_ref = format!("refs/heads/{branch}");
    let current = repo.sync_git_branch(&rname, branch, |lock| {
        use layr_core::git::{push_tracked, PushMode};
        let current = layr_core::git_ls_remote_oid(&repo.pool, &url, &remote_ref)?;
        let mode = if force { PushMode::Replace(current.as_ref()) } else { PushMode::FastForward(None) };
        let push = push_tracked(&repo.pool, &url, &head, &remote_ref, mode, lock);
        if force { push?; } else {
            push.map_err(|e| anyhow!("{e}\nThe remote branch has other commits. Pass --force to replace it."))?;
        }
        Ok((head, current))
    })?;
    let replaced = current.filter(|c| *c != head).map(|c| c.to_hex());
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({
            "remote": rname, "line": line_name, "ref": remote_ref, "oid": head.to_hex(), "replaced": replaced,
        }));
    }
    println!("Pushed line '{line_name}' to '{rname}': {remote_ref} -> {}", head.to_hex());
    Ok(())
}

pub fn cmd_push(
    ctx: &CliCtx, remote: Option<String>, layers: Vec<String>, include_caches: bool,
    tags_only: bool, all_remotes: bool, expect: Option<String>, keep_cache_entries: Option<usize>,
) -> Result<()> {
    if tags_only && expect.is_some() { bail!("--expect cannot be combined with --tags"); }
    let repo = ctx.open_repo()?;
    let git_layers = repo.sync_declared_layers_from_config(None)?;
    let git_layer_names: std::collections::HashSet<String> =
        git_layers.iter().filter(|l| l.remote_url.is_some()).map(|l| l.name.clone()).collect();
    if !tags_only && !all_remotes && remote.is_none() && !layers.is_empty() && layers.iter().all(|l| git_layer_names.contains(l)) {
        let gl_rep = sync_push_git_layers_with_expect(&repo, Some(&layers), layr_core::MAIN_LAYER, expect.as_deref())?;
        if ctx.json { return ctx.emit_json(&gl_rep); }
        for (lname, oid) in &gl_rep.synced { println!("Pushed git layer '{lname}' -> {}", layr_core::short_oid(oid)); }
        for lname in &gl_rep.skipped_empty { println!("Skipped git layer '{lname}' (no local commits)"); }
        return Ok(());
    }
    let target_remotes: Vec<String> = if all_remotes {
        let mut names_set: std::collections::BTreeSet<String> = GlobalConfig::load_or_init(&ctx.home)?.remotes.into_keys().collect();
        if let Ok(rcfg) = repo.load_project_local_config() { names_set.extend(rcfg.remotes.into_keys()); }
        let names: Vec<String> = names_set.into_iter().collect();
        if names.is_empty() { bail!("no remotes configured; run `layr remote add`"); }
        names
    } else {
        vec![pick_remote(ctx, Some(&repo), remote)?]
    };

    let cache_opt = if include_caches { Some(true) } else { None };
    let mut reports = Vec::with_capacity(target_remotes.len());
    for rname in &target_remotes {
        let mut report = if tags_only {
            sync_push_tags(&repo, rname)?
        } else {
            let layer_slice = if layers.is_empty() { None } else { Some(layers.as_slice()) };
            sync_push_with_options(
                &repo,
                rname,
                layer_slice,
                cache_opt,
                expect.as_deref(),
                keep_cache_entries,
            )?
        };
        if !tags_only && layers.is_empty() && !git_layer_names.is_empty() {
            let gl_rep = sync_push_git_layers(&repo, None, "main")?;
            report.synced_git_layers = gl_rep.synced.iter().map(|(l, _)| l.clone()).collect();
        }
        if !ctx.json {
            println!(
                "Pushed to '{rname}': {} blobs, {} git objects, {} commits, {} refs",
                report.transferred_blobs,
                report.transferred_git,
                report.synced_commits,
                report.synced_refs
            );
            for (ref_name, oid) in &report.pushed_ref_oids {
                println!("  {ref_name} -> {oid}");
            }
            if !report.synced_git_layers.is_empty() {
                println!("  git layers pushed: {}", report.synced_git_layers.join(", "));
            }
        }
        reports.push(report);
    }
    if ctx.json {
        if reports.len() == 1 {
            ctx.emit_json(&reports[0])?;
        } else {
            ctx.emit_json(&reports)?;
        }
    }
    Ok(())
}

pub fn cmd_fetch(ctx: &CliCtx, remote: Option<String>, include_caches: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    let rname = pick_remote(ctx, Some(&repo), remote)?;
    let cache_opt = if include_caches { Some(true) } else { None };
    let report = sync_pull(&repo, &rname, cache_opt)?;
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        println!(
            "Fetched from '{rname}': {} blobs, {} git objects, {} commits, {} refs",
            report.transferred_blobs,
            report.transferred_git,
            report.synced_commits,
            report.synced_refs
        );
    }
    Ok(())
}

fn collect_ff_layer_updates(repo: &Repo, line: &layr_core::LineRecord, require_ff: bool, quiet: bool) -> Result<Vec<(String, String)>> {
    let mut updates = Vec::new();
    let keys = repo.layer_keys().unwrap_or_default();
    let mut check = |lname: String, ref_name: String, encrypted: bool| -> Result<()> {
        if let Some(r) = repo.get_ref(&lname, &ref_name)? {
            let ok = if !require_ff { true } else {
                match line.layer_heads.get(&lname).map(String::as_str) {
                    None => true,
                    Some(h) if h != r.target_oid => repo.is_ancestor(h, &r.target_oid)?,
                    _ => false,
                }
            };
            if ok {
                if encrypted && !repo.is_layer_head_readable(&lname, &r.target_oid) {
                    if !quiet { eprintln!("Note: skipping unreadable pre-rotation head for encrypted layer '{lname}' (will attach after next commit under active key)."); }
                    return Ok(());
                }
                updates.push((lname, r.target_oid));
            }
        }
        Ok(())
    };
    check(layr_core::MAIN_LAYER.into(), "refs/heads/main".into(), false)?;
    for layer in repo.list_layers()? {
        if layer.name == layr_core::MAIN_LAYER || (layer.visibility.is_encrypted() && !keys.contains_key(&layer.name)) { continue; }
        let rname = format!("refs/layers/{}/heads/main", layer.name);
        check(layer.name, rname, layer.visibility.is_encrypted())?;
    }
    Ok(updates)
}

pub fn cmd_pull(ctx: &CliCtx, remote: Option<String>, include_caches: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    let rname = pick_remote(ctx, Some(&repo), remote)?;
    let mut report = sync_pull(&repo, &rname, include_caches.then_some(true))?;
    // Update active line working copy if main or unlocked private layer refs advanced cleanly (strict FF + clean tree!)
    let line_name = ctx.active_line();
    if let Some(mut line) = repo.get_line(&line_name)? {
        let updates = collect_ff_layer_updates(&repo, &line, true, ctx.json)?;
        if line.mount_kind == "lazy" {
            for (lname, oid) in updates { line.layer_heads.insert(lname, oid); }
            line.layer_heads.retain(|l, o| repo.is_layer_head_readable(l, o));
            repo.sync_line_workspace_from_trees(&line, &std::collections::BTreeMap::new())?;
            repo.db.write(|tx| {
                tx.execute("UPDATE lines SET layer_heads_json = ?1, mount_kind = 'native', dirty_paths_json = '[]' WHERE name = ?2",
                    rusqlite::params![serde_json::to_string(&line.layer_heads)?, line_name])?;
                Ok(())
            })?;
            repo.refresh_line_git(&line_name)?;
        } else if !updates.is_empty() {
            if repo.workspace_changes(&line_name)?.values().all(Vec::is_empty) {
                let old_heads = line.layer_heads.clone();
                for (lname, oid) in updates { line.layer_heads.insert(lname, oid); }
                repo.sync_line_workspace_from_trees(&line, &old_heads)?;
                repo.db.write(|tx| {
                    tx.execute("UPDATE lines SET layer_heads_json = ?1, dirty_paths_json = '[]' WHERE name = ?2",
                        rusqlite::params![serde_json::to_string(&line.layer_heads)?, line_name])?;
                    Ok(())
                })?;
                repo.refresh_line_git(&line_name)?;
            } else if !ctx.json {
                eprintln!("Note: line '{line_name}' has uncommitted changes; fetched refs updated without advancing working copy.");
            }
        }
    }
    // Gracefully pull any authorized `visibility = "git"` stacked access layers declared in layr.toml (ADR-0009).
    let gl_rep = sync_pull_git_layers(&repo, &line_name, None, layr_core::MAIN_LAYER, true)?;
    report.synced_git_layers = gl_rep.synced.iter().map(|(l, _)| l.clone()).collect();
    report.skipped_unauthorized_layers = gl_rep.skipped_unauthorized;
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        println!("Pulled from '{rname}': {} blobs, {} git objects, {} commits, {} refs",
            report.transferred_blobs, report.transferred_git, report.synced_commits, report.synced_refs);
        if !report.synced_git_layers.is_empty() { println!("  git layers mounted: {}", report.synced_git_layers.join(", ")); }
        for (lname, _) in &report.skipped_unauthorized_layers {
            println!("  skipped unauthorized git layer '{lname}' (access denied / unreachable — mounted authorized layers only)");
        }
    }
    Ok(())
}

pub fn cmd_clone(
    ctx: &CliCtx,
    source: String,
    project: String,
    lazy: bool,
    remote_name: String,
    priority: u32,
) -> Result<()> {
    let is_url = source.contains("://") || source.ends_with(".git") || source.starts_with('/')
        || source.starts_with("./") || source.starts_with("../") || source.starts_with("git@");
    let (rname, url_opt) = if is_url { (remote_name, Some(source.as_str())) } else { (source.clone(), None) };
    Repo::validate_project_name(&project)?;
    if lazy {
        let rep = lazy_clone_project(&ctx.home, &project, &rname, url_opt, priority)?;
        if ctx.json { return ctx.emit_json(&rep); }
        println!("Lazy-cloned '{}' from '{}' ({}): {} commits, {} refs, {} layers, 0 blobs downloaded (read-through ready!)",
            rep.project, rep.remote, rep.transport, rep.commits_synced, rep.refs_synced, rep.layers_synced);
        return Ok(());
    }
    let clone_guard = layr_core::CloneProjectGuard::reserve(&ctx.home, &project)?;
    let repo = Repo::init_reserved(&ctx.home, &project, &clone_guard)?;
    if let Some(url) = url_opt {
        let mut rcfg = repo.load_project_local_config()?;
        let default_layers = if matches!(RemoteTransport::parse(url), Ok(RemoteTransport::Git { .. })) {
            vec![layr_core::MAIN_LAYER.to_string()]
        } else {
            vec!["*".to_string()]
        };
        rcfg.remotes.insert(rname.clone(), RemotePolicyConfig {
            url: url.to_string(), priority, caches: CacheSyncPolicy::OnDemand,
            layers: default_layers, peer_id: None, auth_token: None, sync: SyncMode::Manual,
        });
        repo.save_repo_config(&rcfg)?;
    }
    let mut rep = sync_pull(&repo, &rname, None)?;
    if let Some(mut line) = repo.get_line(layr_core::MAIN_LAYER)? {
        let updates = collect_ff_layer_updates(&repo, &line, false, ctx.json)?;
        if !updates.is_empty() {
            for (lname, oid) in updates { line.layer_heads.insert(lname, oid); }
            repo.db.write(|tx| {
                tx.execute("UPDATE lines SET layer_heads_json = ?1 WHERE name = ?2",
                    rusqlite::params![serde_json::to_string(&line.layer_heads)?, layr_core::MAIN_LAYER])?;
                Ok(())
            })?;
            repo.materialize_line_layers(&line)?;
            repo.refresh_line_git(layr_core::MAIN_LAYER)?;
        }
    }
    // Automatically discover & fetch any authorized `visibility = "git"` stacked access layers
    // declared in the cloned repo's `layr.toml`, gracefully skipping unauthorized layers (ADR-0009).
    let gl_rep = sync_pull_git_layers(&repo, layr_core::MAIN_LAYER, None, layr_core::MAIN_LAYER, true)?;
    rep.synced_git_layers = gl_rep.synced.iter().map(|(l, _)| l.clone()).collect();
    rep.skipped_unauthorized_layers = gl_rep.skipped_unauthorized;
    clone_guard.commit();
    if ctx.json {
        ctx.emit_json(&rep)?;
    } else {
        println!("Cloned '{}' from '{}': {} blobs, {} git objects, {} commits, {} refs",
            project, rname, rep.transferred_blobs, rep.transferred_git, rep.synced_commits, rep.synced_refs);
        if !rep.synced_git_layers.is_empty() { println!("  git layers mounted: {}", rep.synced_git_layers.join(", ")); }
        for (lname, _) in &rep.skipped_unauthorized_layers {
            println!("  skipped unauthorized git layer '{lname}' (access denied / unreachable — mounted authorized layers only)");
        }
    }
    Ok(())
}

pub fn cmd_host_start(
    ctx: &CliCtx,
    listen: String,
    autoupdate: bool,
    autoupdate_interval_secs: u64,
    replace_pid: Option<u32>,
) -> Result<()> {
    // Thin optional OS host (`ADR-0002`, `ADR-0005`): runs live LayrFS/FUSE hub + HTTP/2 PeerServer
    // WITHOUT ever holding SQLite write locks or owning CLI transactions!
    let cfg = GlobalConfig::load_or_init(&ctx.home)?;
    let mut lease = lifecycle::Lease::claim(&ctx.home, replace_pid)?;
    let enable_autoupdate = autoupdate
        || std::env::var("LAYR_AUTOUPDATE")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let vfs_state = Arc::new(VfsHostState::new(ctx.home.clone()));
        let (control_addr, control_shutdown) = bind_host_control_server(vfs_state.clone()).await?;
        #[cfg(unix)]
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        // One signal subscription spans publication, handoff and active service.
        // A signal received during promotion must still reach the new owner.
        let shutdown = async {
            #[cfg(unix)]
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
        };
        tokio::pin!(shutdown);
        let mut state_file = HostStateFile {
            predecessor: lease.previous.take(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            autoupdate_interval_secs: enable_autoupdate.then_some(autoupdate_interval_secs.max(60)),
            recovery_errors: Default::default(),
            pid: std::process::id(),
            listen_addr: listen.clone(),
            control_addr: control_addr.to_string(),
            vfs_backend: vfs_state.vfs_backend.clone(),
            uring_available: layr_vfs_fuse::fuse_uring_available(),
            started_at: layr_core::now_unix(),
        };
        if let Some(old) = &state_file.predecessor {
            // Publish only after the control listener is live. Existing mounts
            // stay with their owner, even if this CLI or its caller exits.
            state_file.listen_addr = old.listen_addr.clone();
            state_file.recovery_errors.clone_from(&old.recovery_errors);
            let gate = crate::host_vfs::mount_gate(&ctx.home)?;
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match gate.try_lock() {
                    Ok(()) => break,
                    Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                    Err(e) => bail!("cannot start handoff while mounts are changing: {e}"),
                }
            }
            if !load_host_state(&ctx.home).is_some_and(|s| s.pid == old.pid && s.control_addr == old.control_addr) {
                bail!("daemon changed before handoff");
            }
            save_host_state(&ctx.home, &state_file)?;
            drop(gate);
            tokio::select! {
                result = lease.wait_for_owner() => result?,
                _ = &mut shutdown => {
                    let result = lease.begin_shutdown(&ctx.home);
                    let _ = vfs_state.hub.unmount_all();
                    return result;
                }
            }
        }

        // If another service acquired the peer port during handoff, keep
        // serving mounts and retry. Never tear down the new VFS on bind error.
        let server = loop {
            let handler = build_remote_run_handler(ctx.home.clone());
            match PeerServer::bind(&ctx.home, &state_file.listen_addr, None, Some(handler)).await {
                Ok(server) => break server,
                Err(e) if state_file.predecessor.is_some() => {
                    state_file.recovery_errors.insert("peer".to_owned(), format!("{e:#}"));
                    let _ = save_host_state(&ctx.home, &state_file);
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                        _ = &mut shutdown => {
                            lifecycle::clear_owned_state(&ctx.home);
                            let _ = vfs_state.hub.unmount_all();
                            return Ok(());
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        };
        let peer_addr = server.local_addr();
        let cc_uds = crate::cc_daemon::spawn_cc_uds_server(ctx.home.clone()).ok();
        state_file.listen_addr = peer_addr.to_string();
        state_file.predecessor = None;
        state_file.recovery_errors = crate::host_vfs::recovery::recover(&vfs_state);
        for (key, error) in &state_file.recovery_errors {
            eprintln!("layr daemon: could not recover {key}: {error}");
        }
        let sync_task = vfs_state.sync.clone().spawn();
        save_host_state(&ctx.home, &state_file)?;
        lease.activated();

        let autoupdate_task = if enable_autoupdate {
            let interval_s = autoupdate_interval_secs.max(60);
            let home_c = ctx.home.clone();
            Some(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(interval_s));
                loop {
                    ticker.tick().await;
                    let h = home_c.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let bg_ctx = CliCtx {
                            home: h,
                            project: None,
                            line: None,
                            explicit_project: None,
                            explicit_line: None,
                            cwd: PathBuf::from("."),
                            json: false,
                        };
                        if let Err(e) = crate::cmd_release::cmd_self_update(
                            &bg_ctx,
                            "https://cloud.layr.ws/p/layr".into(),
                            None,
                            false,
                            false,
                            None,
                        ) {
                            eprintln!("[layr host] autoupdate check skipped: {e}");
                        }
                    })
                    .await;
                }
            }))
        } else {
            None
        };

        println!("Layr v2 Host started (zero SQLite write locks)");
        println!("  peer:    {} ({}) on http://{peer_addr}", cfg.peer.name, cfg.peer.id);
        println!("  control: http://{control_addr}");
        if let Some((ref sock, _)) = cc_uds {
            println!("  cc:      {}", sock.display());
        }
        println!(
            "  vfs:     {} (uring={})",
            vfs_state.vfs_backend, state_file.uring_available
        );
        if enable_autoupdate {
            println!("  update:  enabled (every {}s from https://cloud.layr.ws/p/layr)", autoupdate_interval_secs.max(60));
        }

        let retiring = tokio::select! {
            _ = &mut shutdown => None,
            gate = lifecycle::retire_when_idle(&vfs_state, &lease) => Some(gate),
        };

        if let Some(t) = autoupdate_task {
            t.abort();
        }
        sync_task.abort();
        vfs_state.hub.overlap_registry().set_dirty_listener(None);
        let result = if retiring.is_none() { lease.begin_shutdown(&ctx.home) } else { Ok(()) };
        if let Some((_, cc_shutdown)) = cc_uds {
            let _ = cc_shutdown.send(());
        }
        let _ = control_shutdown.send(());
        let _ = vfs_state.hub.unmount_all();
        server.shutdown();
        result
    })
}

pub fn cmd_host_status(ctx: &CliCtx) -> Result<()> {
    let Some(st) = load_host_state(&ctx.home) else {
        println!("layr-host: not running (CLI operates daemonless directly on SQLite WAL)");
        return Ok(());
    };
    let mut live = health_at(&st);
    let draining = st.predecessor.as_deref().and_then(health_at);
    if let (Some(h), Some(old)) = (&mut live, &draining) {
        h.mounted_lines.extend(old.mounted_lines.iter().cloned());
        h.mounted_lines.sort();
        h.mounted_lines.dedup();
    }
    let complete = live.is_some() && (st.predecessor.is_none() || draining.is_some());
    let mounted = live.as_ref().or(draining.as_ref()).map_or(&[][..], |h| &h.mounted_lines);
    let recovery = crate::host_vfs::recovery::status(&ctx.home, &st, mounted, complete);
    if ctx.json {
        return ctx.emit_json(&serde_json::json!({ "state": st, "live": live, "draining": draining, "recovery": recovery }));
    }
    if let Some(h) = live {
        let sync_suffix = match h.sync.as_ref() {
            Some(s) if s.enabled => {
                let err_part = s
                    .last_error
                    .as_deref()
                    .map(|e| format!(", err={e}"))
                    .unwrap_or_default();
                let c = &s.last_cycle;
                format!(
                    " sync={}(cycles={}, projects={:?}, dirty={}, last cycle: {} pairs, {} unchanged, {} pulled, {} pushed, {} failed{err_part})",
                    s.mode, s.cycles, s.synced_projects, s.dirty_events_seen, c.pairs, c.unchanged, c.pulled, c.pushed, c.failed
                )
            }
            _ => String::new(),
        };
        println!(
            "layr-host: RUNNING pid={} version={} peer=http://{} control=http://{} vfs={} uring={} mounted={:?}{sync_suffix}",
            h.pid, h.version.as_deref().unwrap_or("unknown"), st.listen_addr, st.control_addr, h.vfs_backend, h.uring_available, h.mounted_lines
        );
    } else {
        println!(
            "layr-host: pid={} version={} peer=http://{} control=http://{} (control unreachable)",
            st.pid, st.version.as_deref().unwrap_or("unknown"), st.listen_addr, st.control_addr
        );
    }
    if let Some(old) = draining {
        println!("  draining pid={} version={} mounted={:?}", old.pid, old.version.as_deref().unwrap_or("unknown"), old.mounted_lines);
    }
    for (key, state) in recovery {
        use crate::host_vfs::recovery::Recovery::*;
        let error = &st.recovery_errors[key];
        match state {
            Historical => {}
            RestartRisk => println!("  {key} is mounted but may not recover on restart: missing or invalid mount state"),
            Unmounted => println!("  {key} is not mounted. Startup error: {error}"),
            Unknown => println!("  {key} recovery status unknown. Startup error: {error}"),
            Startup => println!("  startup error for {key}: {error}"),
        }
    }
    Ok(())
}

pub fn cmd_host_stop(ctx: &CliCtx) -> Result<()> {
    let Some(st) = load_host_state(&ctx.home) else {
        println!("layr-host: not running");
        return Ok(());
    };
    lifecycle::stop(&ctx.home, &st)?;
    println!("Stopped layr-host (pid {})", st.pid);
    Ok(())
}

fn dir_file_stats(dir: &std::path::Path) -> (u64, u64) {
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(rd) = fs::read_dir(&d) {
            for e in rd.flatten() {
                let p = e.path();
                if let Ok(m) = fs::symlink_metadata(&p) {
                    if m.is_dir() {
                        stack.push(p);
                    } else if m.is_file() {
                        count += 1;
                        bytes += m.len();
                    }
                }
            }
        }
    }
    (count, bytes)
}

pub fn cmd_doctor(ctx: &CliCtx) -> Result<()> {
    let cfg = GlobalConfig::load_or_init(&ctx.home)?;
    let projects = Repo::list_projects(&ctx.home)?;
    let _pool = layr_objects::ObjectPool::open(ctx.home.join("objects"))?;
    let (blob_count, blob_bytes) = dir_file_stats(&ctx.home.join("objects/blobs"));
    let (git_count, git_bytes) = dir_file_stats(&ctx.home.join("objects/git"));
    let git_ver = std::process::Command::new("git")
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "missing".into());

    let vfs_info = if cfg!(target_os = "macos") {
        "macOS FSKit (single-volume ProjectVfs via liblayr_vfs_fskit.a + native host caches)"
    } else if cfg!(target_os = "linux") {
        let dev_fuse = PathBuf::from("/dev/fuse").exists();
        let uring_ok = layr_vfs_fuse::fuse_uring_available();
        if dev_fuse {
            if uring_ok {
                "Linux FUSE3 (/dev/fuse present, io_uring=enabled, --no-open)"
            } else {
                "Linux FUSE3 (/dev/fuse present, /dev/fuse fallback, --no-open)"
            }
        } else {
            "Linux FUSE3 (/dev/fuse missing -> native materialized workspace fallback)"
        }
    } else {
        "native materialized workspace"
    };

    if ctx.json {
        println!(
            "{}",
            serde_json::json!({
                "home": ctx.home,
                "peer_id": cfg.peer.id,
                "peer_name": cfg.peer.name,
                "projects": projects,
                "remotes": cfg.remotes.len(),
                "git": git_ver,
                "vfs": vfs_info,
                "objects_blobs": blob_count,
                "objects_git": git_count,
                "objects_bytes": blob_bytes + git_bytes,
            })
        );
        return Ok(());
    }

    println!("Layr v2 Doctor");
    println!("  Home:       {}", ctx.home.display());
    println!("  Peer:       {} ({})", cfg.peer.name, cfg.peer.id);
    println!("  Git:        {git_ver}");
    println!("  VFS:        {vfs_info}");
    println!("  Projects:   {} ({:?})", projects.len(), projects);
    println!("  Remotes:    {}", cfg.remotes.len());
    println!(
        "  ObjectPool: {} blobs + {} git objects ({:.2} MiB)",
        blob_count,
        git_count,
        (blob_bytes + git_bytes) as f64 / (1024.0 * 1024.0)
    );
    Ok(())
}

pub fn cmd_gc(ctx: &CliCtx, stats_only: bool, grace_secs: u64, max_cache_gb: Option<u64>) -> Result<()> {
    if stats_only {
        let (blob_count, blob_bytes) = dir_file_stats(&ctx.home.join("objects/blobs"));
        let (git_count, git_bytes) = dir_file_stats(&ctx.home.join("objects/git"));
        println!(
            "ObjectPool: {} blobs ({:.2} MiB) + {} git objects ({:.2} MiB)",
            blob_count,
            blob_bytes as f64 / (1024.0 * 1024.0),
            git_count,
            git_bytes as f64 / (1024.0 * 1024.0),
        );
        if let Ok(repo) = ctx.open_repo() {
            let cst = CacheManager::stats(&repo)?;
            println!(
                "Project '{}' caches: {} entries ({:.2} MiB)",
                repo.project,
                cst.cache_entry_count,
                cst.total_bytes as f64 / (1024.0 * 1024.0)
            );
        }
        return Ok(());
    }

    let grace = Duration::from_secs(grace_secs);
    for proj in Repo::list_projects(&ctx.home)? {
        if let Ok(repo) = Repo::open(&ctx.home, &proj) {
            if let Some(gb) = max_cache_gb {
                let rep = CacheManager::evict_lru(&repo, 3usize, gb * 1024 * 1024 * 1024)?;
                if !ctx.json {
                    for p in &rep.in_use_skipped {
                        println!("in use, skipped [{proj}]: {p}");
                    }
                    println!(
                        "Cache LRU [{proj}]: evicted {} entries, freed {:.2} MiB",
                        rep.evicted_cache_entries,
                        rep.freed_bytes as f64 / (1024.0 * 1024.0)
                    );
                }
            }
            let runs = repo.sweep_orphan_run_state(grace, false)?;
            if !ctx.json && (!runs.removed.is_empty() || !runs.skipped.is_empty()) {
                println!("Run state [{proj}]:");
                crate::cmd_collab::print_run_state_sweep(&runs);
            }
            let orphan = CacheManager::clean_orphaned_cache_dirs(&repo, grace)?;
            if !ctx.json && orphan.removed_dirs > 0 {
                println!(
                    "Orphaned cache dirs [{proj}]: removed {} dirs, freed {:.2} MiB",
                    orphan.removed_dirs,
                    orphan.freed_bytes as f64 / (1024.0 * 1024.0)
                );
            }
        }
    }

    let rep = Repo::gc_all_projects(&ctx.home, grace)?;
    if ctx.json {
        ctx.emit_json(&rep)?;
    } else {
        println!(
            "Cross-project GC: scanned {} objects, deleted {}, freed {:.2} MiB (kept {:.2} MiB)",
            rep.scanned_objects,
            rep.deleted_objects,
            rep.freed_bytes as f64 / (1024.0 * 1024.0),
            rep.kept_bytes as f64 / (1024.0 * 1024.0)
        );
    }
    Ok(())
}
