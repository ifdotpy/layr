pub mod lifecycle;

use crate::{
    cc_daemon::spawn_cc_uds_server,
    cmd_cache_vol::print_cache_group,
    cmd_collab,
    cmd_release::{OFFICIAL_SOURCE, SelfUpdateArgs, self_update_install},
    context::{CliCtx, GIB, gib, mib},
    host_vfs::{self, HostStateFile, VfsHostState, bind_host_control_server, health_at, load_host_state, save_host_state},
};
use anyhow::{Context, Error, Result, anyhow, bail};
use layr_cache::CacheManager;
use layr_core::{
    db::CURRENT_SCHEMA_VERSION,
    git::{LocalGitSubcmd, local_git_cmd},
    git::{PushMode, push_tracked},
    *,
};
use layr_net::*;
use layr_objects::fsutil::LstatExt;
use layr_objects::{GitOid, ObjectPool};
use layr_run::build_remote_run_handler;
use lifecycle::{Lease, clear_owned_state, exec_in_place, owner_alive, retire_when_idle, state_matches, stop as stop_daemon};
use rusqlite::params;
use serde_json::{Value, from_str, json, to_string, to_value};
#[cfg(unix)]
use std::mem;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashSet},
    env, fs, future,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    runtime::Runtime,
    select,
    sync::{Notify, oneshot},
    task::spawn_blocking,
    time::sleep,
};

pub fn cmd_peer_id(ctx: &CliCtx) -> Result<()> {
    let cfg = ctx.global_config()?;
    // Public fields only — never expose private signing/box secret keys over CLI JSON.
    ctx.emit_or(
        &json!({
            "id": cfg.peer.id, "name": cfg.peer.name, "email": cfg.peer.email,
            "sign_public_b64": cfg.peer.sign_public_b64, "box_public_b64": cfg.peer.box_public_b64,
        }),
        || {
            println!(
                "Peer ID:   {}\nName:      {}\nPub sign:  {}\nPub box:   {}\nHome:      {}",
                cfg.peer.id,
                cfg.peer.name,
                cfg.peer.sign_public_b64,
                cfg.peer.box_public_b64,
                ctx.home.display()
            );
        },
    )
}

#[derive(clap::Args, Clone, Debug, Default)]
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
    pub max_action_cache_mb: u64,
    #[arg(long, default_value_t = 0)]
    pub max_pool_gb: u64,
    /// Reject single cache entries larger than this many GiB on push (0 = unlimited)
    #[arg(long, default_value_t = 0)]
    pub max_entry_gb: u64,
    /// Per-project cache quota in GiB enforced during GC (0 = unlimited)
    #[arg(long, default_value_t = 0)]
    pub max_project_gb: u64,
    /// Trigger immediate GC when pool reaches this percent of `--max-pool-gb` (0 = off)
    #[arg(long, default_value_t = 85)]
    pub gc_watermark_percent: u8,
    #[arg(long, default_value_t = 0)]
    pub gc_interval_secs: u64,
    #[arg(long, default_value_t = 600)]
    pub gc_grace_secs: u64,
    #[arg(long)]
    pub prewarm_pool: bool,
}

impl PeerServeFlags {
    pub fn to_store_policy(&self) -> StorePolicy {
        StorePolicy {
            keep_cache_entries: self.keep_cache_entries,
            max_action_cache_bytes: self.max_action_cache_mb.saturating_mul(1024 * 1024),
            max_pool_bytes: self.max_pool_gb.saturating_mul(GIB),
            max_entry_bytes: self.max_entry_gb.saturating_mul(GIB),
            max_project_bytes: self.max_project_gb.saturating_mul(GIB),
            gc_interval_secs: self.gc_interval_secs,
            gc_grace_secs: self.gc_grace_secs,
            gc_watermark_percent: self.gc_watermark_percent,
        }
    }
}

#[derive(clap::Args, Debug, Clone)]
pub struct PairArgs {
    #[arg(long, default_value = "0.0.0.0:7420")]
    pub listen: String,
    #[arg(long = "layer", value_delimiter = ',')]
    pub layers: Vec<String>,
    #[arg(long, default_value_t = 600)]
    pub ttl: u64,
    #[arg(long)]
    pub pair_project: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PeerServeOptions {
    pub listen: String,
    pub pair_caps: Option<Vec<String>>,
    pub flags: PeerServeFlags,
}

impl PeerServeOptions {
    pub fn for_pairing(pair: PairArgs, pair_caps: Option<Vec<String>>) -> Self {
        Self {
            listen: pair.listen,
            pair_caps,
            flags: PeerServeFlags {
                enable_pair: true,
                pair_layers: pair.layers,
                pair_ttl: pair.ttl,
                pair_project: pair.pair_project,
                gc_watermark_percent: 85,
                gc_grace_secs: 600,
                ..Default::default()
            },
        }
    }
}

fn prewarm_memory_budget_bytes() -> Option<u64> {
    if let Ok(raw) = env::var("LAYR_PREWARM_MAX_MIB")
        && let Ok(mib) = raw.trim().parse::<u64>()
    {
        return Some(mib.saturating_mul(1024 * 1024));
    }
    #[cfg(target_os = "linux")]
    if let Ok(raw) = fs::read_to_string("/sys/fs/cgroup/memory.max")
        && let Ok(limit) = raw.trim().parse::<u64>()
    {
        // Cap page-cache prewarm at 80% of cgroup memory limit for Rust/SQLite/HTTP/2 headroom.
        return Some(limit.saturating_mul(4) / 5);
    }
    None
}

fn prewarm_object_pool_page_cache(home: &Path, stop: &AtomicBool) {
    let started = Instant::now();
    let max_bytes = prewarm_memory_budget_bytes();
    let mut files = vec![];
    for sub in ["objects/packs", "objects/blobs", "objects/git", "objects/git-sha256"] {
        let root = home.join(sub);
        if !root.is_dir() {
            continue;
        }
        let is_packs = sub == "objects/packs";
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for entry in rd.flatten() {
                let p = entry.path();
                let Ok(meta) = fs::symlink_metadata(&p) else { continue };
                if meta.is_dir() {
                    stack.push(p);
                } else if meta.is_file() && (!is_packs || p.extension().is_some_and(|e| e == "pack")) {
                    files.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len(), p));
                }
            }
        }
    }
    files.sort_by_key(|a| Reverse(a.0));
    let (mut warmed_files, mut warmed_bytes, mut capped) = (0usize, 0u64, false);
    let mut buf = vec![0u8; 256 * 1024];
    for (_, len, path) in files {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if max_bytes.is_some_and(|limit| warmed_bytes.saturating_add(len) > limit) {
            capped = true;
            break;
        }
        let Ok(mut f) = fs::File::open(&path) else { continue };
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_WILLNEED);
            }
        }
        while let Ok(n) = f.read(&mut buf) {
            if n == 0 {
                break;
            }
            warmed_bytes += n as u64;
        }
        warmed_files += 1;
    }
    let cap_note = if capped { format!(", capped at {:.2} MiB", mib(max_bytes.unwrap_or(0))) } else { String::new() };
    println!(
        "Prewarmed pool page cache: {warmed_files} files ({:.2} MiB{cap_note}) in {:.2}s",
        mib(warmed_bytes),
        started.elapsed().as_secs_f64()
    );
}

async fn wait_for_shutdown_signal(home: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let _ = home;
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        select! {
            res = tokio::signal::ctrl_c() => { res?; }
            _ = term.recv() => {}
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let stop_file = lifecycle::stop_signal_path(home, std::process::id());
        let poll = async {
            loop {
                if fs::symlink_metadata(&stop_file).is_ok() {
                    let _ = fs::remove_file(&stop_file);
                    break;
                }
                sleep(Duration::from_millis(40)).await;
            }
        };
        select! {
            res = tokio::signal::ctrl_c() => { res?; }
            () = poll => {}
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = home;
        tokio::signal::ctrl_c().await?;
        Ok(())
    }
}

async fn shutdown_cc_server(cc: Option<(PathBuf, oneshot::Sender<()>)>) {
    if let Some((sock, tx)) = cc {
        let _ = tx.send(());
        let deadline = Instant::now() + Duration::from_millis(500);
        while sock.exists() && Instant::now() < deadline {
            sleep(Duration::from_millis(10)).await;
        }
    }
}

pub fn cmd_peer_serve(ctx: &CliCtx, opts: PeerServeOptions) -> Result<()> {
    let cfg = ctx.global_config()?;
    let flags = opts.flags;
    let policy = flags.to_store_policy();
    let _owner = (!flags.enable_pair).then(|| Lease::claim(&ctx.home, None)).transpose()?;
    #[cfg(windows)]
    if flags.enable_pair {
        let _ = fs::remove_file(lifecycle::stop_signal_path(&ctx.home, std::process::id()));
    }
    let pair_state = flags.enable_pair.then(|| {
        let proj = flags.pair_project.or_else(|| ctx.project.clone());
        Arc::new(match opts.pair_caps.clone() {
            Some(caps) => PeerPairState::generate_with_caps(flags.pair_ttl, caps, flags.pair_layers.clone(), proj),
            None => PeerPairState::generate(flags.pair_ttl, flags.pair_layers.clone(), proj),
        })
    });

    let rt = Runtime::new()?;
    rt.block_on(async {
        let handler = build_remote_run_handler(ctx.home.clone());
        let server = PeerServer::bind_with_policy(&ctx.home, &opts.listen, pair_state.clone(), Some(handler), policy.clone()).await?;
        let owns_host_files = !flags.enable_pair;
        let cc_uds = owns_host_files.then(|| spawn_cc_uds_server(ctx.home.clone()).ok()).flatten();
        let addr = server.local_addr();
        let layer_flags: String = flags.pair_layers.iter().map(|l| format!(" --layer {l}")).collect();
        let pair_code = pair_state.as_ref().map(|ps| ps.code().to_string());
        let join_cmd = pair_code.as_deref().map(|c| format!("layr trust join http://{addr} {c}{layer_flags}"));
        if owns_host_files {
            save_host_state(&ctx.home, &HostStateFile::for_this_process(addr.to_string(), String::new(), "peer-only".into()))?;
        }
        ctx.emit_or(&json!({
            "listen_addr": addr.to_string(), "peer_name": cfg.peer.name, "peer_id": cfg.peer.id,
            "pair_code": pair_code, "join_cmd": join_cmd,
        }), || {
            println!("Layr v2 PeerServer listening on http://{addr}\n  peer: {} ({})", cfg.peer.name, cfg.peer.id);
            if let Some((ref sock, _)) = cc_uds { println!("  cc:   {}", sock.display()); }
            if flags.gc_interval_secs > 0 { println!("  gc:   every {}s (keep_cache_entries={}, grace={}s)", flags.gc_interval_secs, flags.keep_cache_entries, flags.gc_grace_secs); }
            if flags.prewarm_pool { println!("  pool: background OS page-cache prewarm enabled"); }
            if let (Some(c), Some(jc)) = (&pair_code, &join_cmd) {
                println!("  pair code: {c} (valid {}s)", flags.pair_ttl);
                if let Some(ref caps) = opts.pair_caps { println!("  caps:      {caps:?}"); }
                println!("  join cmd:  {jc}");
            }
        })?;

        let (stop_flag, stop_notify) = (Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
        if flags.prewarm_pool {
            let (home, stop) = (ctx.home.clone(), stop_flag.clone());
            spawn_blocking(move || prewarm_object_pool_page_cache(&home, &stop));
        }

        let gc_task = (flags.gc_interval_secs > 0 || policy.max_pool_bytes > 0).then(|| {
            let (home, notify, gc_coord, pstate, pool) = (
                ctx.home.clone(), stop_notify.clone(), server.gc_coordinator(), server.policy_state(), server.object_pool(),
            );
            let has_timer = flags.gc_interval_secs > 0;
            let timer_interval = Duration::from_secs(if has_timer { flags.gc_interval_secs } else { u64::MAX / 2 });
            tokio::spawn(async move {
                loop {
                    select! {
                        _ = sleep(timer_interval), if has_timer => {},
                        _ = pstate.watermark_notify.notified() => {},
                        _ = notify.notified() => break,
                    }
                    let gc_t0 = Instant::now();
                    match pstate.policy.run_gc_cycle_with_pool(home.clone(), Some(&pool), &gc_coord).await {
                        Ok(rep) => {
                            pool.reload_packs();
                            pstate.record_gc(&rep);
                            eprintln!(
                                "Background GC: pruned {} entries (corrupt {}), scanned {} objects, deleted {}, freed {:.2} MiB (kept {:.2} MiB) in {:.2}s",
                                rep.pruned_entries, rep.corrupt_pruned, rep.scanned_objects,
                                rep.deleted_objects, mib(rep.freed_bytes), mib(rep.kept_bytes),
                                gc_t0.elapsed().as_secs_f64(),
                            );
                        }
                        Err(e) => eprintln!("Background GC error: {e:#}"),
                    }
                }
            })
        });

        wait_for_shutdown_signal(&ctx.home).await?;
        stop_flag.store(true, Ordering::Relaxed);
        stop_notify.notify_waiters();
        if let Some(task) = gc_task { let _ = task.await; }
        if owns_host_files { clear_owned_state(&ctx.home); }
        shutdown_cc_server(cc_uds).await;
        server.shutdown();
        Ok::<_, Error>(())
    })
}

pub fn cmd_peer_admin_status(ctx: &CliCtx, peer_url: String) -> Result<()> {
    let rep = resolve_peer_client_url(&ctx.home, &peer_url)?.admin_status_blocking()?;
    ctx.emit_or(&rep, || {
        println!("Peer pool: {} blobs ({:.1} MiB), {} projects", rep.pool_blobs, mib(rep.pool_bytes), rep.projects.len());
        for p in &rep.projects {
            println!("  {}: {:.1} MiB ({} cache groups)", p.project, mib(p.total_cache_bytes), p.caches.len());
            for c in &p.caches {
                print_cache_group("    ", &c.cache_name, &c.format, &c.toolchain, c.entries, c.bytes);
            }
        }
        if let Some(ref gc) = rep.last_gc {
            println!(
                "Last GC: pruned {} entries, freed {:.1} MiB (kept {:.1} MiB)",
                gc.pruned_entries,
                mib(gc.freed_bytes),
                mib(gc.kept_bytes)
            );
        }
    })
}

pub fn cmd_peer_admin_gc(ctx: &CliCtx, peer_url: String) -> Result<()> {
    let rep = resolve_peer_client_url(&ctx.home, &peer_url)?.admin_gc_blocking()?;
    ctx.emit_or(&rep, || {
        println!(
            "Peer GC complete: pruned {} entries (corrupt {}), scanned {} objects, deleted {}, freed {:.1} MiB (kept {:.1} MiB)",
            rep.pruned_entries,
            rep.corrupt_pruned,
            rep.scanned_objects,
            rep.deleted_objects,
            mib(rep.freed_bytes),
            mib(rep.kept_bytes),
        );
    })
}

pub fn cmd_peer_admin_prune(
    ctx: &CliCtx,
    peer_url: String,
    project: String,
    cache_name: Option<String>,
    run_gc: bool,
    delete_project: bool,
) -> Result<()> {
    let rep = resolve_peer_client_url(&ctx.home, &peer_url)?.admin_prune_blocking(&AdminPruneRequest {
        project,
        cache_name,
        run_gc,
        delete_project,
    })?;
    ctx.emit_or(&rep, || {
        if rep.project_deleted {
            println!("Deleted project '{}' ({} cache entries)", rep.project, rep.pruned_entries);
        } else {
            println!("Pruned {} cache entries from '{}'", rep.pruned_entries, rep.project);
        }
        if let Some(ref gc) = rep.gc {
            println!("GC freed {:.1} MiB (kept {:.1} MiB)", mib(gc.freed_bytes), mib(gc.kept_bytes));
        }
    })
}

pub fn cmd_peer_join(ctx: &CliCtx, addr: String, code: String, layers: Vec<String>) -> Result<()> {
    let outcome = pair_with_peer(&ctx.home, ctx.project.as_deref(), &addr, &code, layers)?;
    ctx.emit_or(
        &json!({
            "remote_name": outcome.remote_name, "remote_url": outcome.remote_policy.url,
            "peer_id": outcome.server_peer.peer_id, "peer_name": outcome.server_peer.name,
            "unlocked_layers": outcome.unlocked_layers,
        }),
        || {
            println!(
                "Paired with '{}' ({}) as remote '{}' ({})",
                outcome.server_peer.name, outcome.server_peer.peer_id, outcome.remote_name, outcome.remote_policy.url
            );
            if !outcome.unlocked_layers.is_empty() {
                println!("  unlocked layers: {}", outcome.unlocked_layers.join(", "));
            }
        },
    )
}

pub fn cmd_peer_list(ctx: &CliCtx) -> Result<()> {
    let peers = if ctx.home.join("peers.sqlite").is_file() { list_peers(&open_home_peers_db(&ctx.home)?)? } else { vec![] };
    ctx.emit_or(&peers, || {
        if peers.is_empty() {
            println!("(no paired peers yet — run `layr trust pair` here and `layr trust join` on the other machine)");
            return;
        }
        for p in &peers {
            println!("{:<18} {:<24} caps={:?}", p.name, p.peer_id, p.caps);
        }
    })
}

pub fn cmd_peer_grant(ctx: &CliCtx, peer_id: String, caps: Vec<String>) -> Result<()> {
    grant_caps(&open_home_peers_db(&ctx.home)?, &peer_id, &caps)?;
    ctx.emit_or(&json!({ "peer_id": peer_id, "caps": caps }), || println!("Granted caps {caps:?} to peer '{peer_id}'"))
}

pub fn cmd_trust_invite(ctx: &CliCtx, role: String, pair: PairArgs) -> Result<()> {
    let caps = caps_for_role(&role)?;
    if !ctx.json {
        println!("Creating one-time '{role}' invite (caps={caps:?}, layers={:?})", pair.layers);
    }
    cmd_peer_serve(ctx, PeerServeOptions::for_pairing(pair, Some(caps)))
}

pub fn cmd_trust_revoke(ctx: &CliCtx, peer_id: String, caps: Vec<String>, all: bool, rotate_layers: Vec<String>) -> Result<()> {
    let db = open_home_peers_db(&ctx.home)?;
    let full_revoke = all || caps.is_empty();
    let (revoked_peer, remaining_caps) =
        if full_revoke { (revoke_peer(&db, &peer_id)?, None) } else { (false, Some(revoke_caps(&db, &peer_id, &caps)?)) };
    let revokes_all_layers = full_revoke || caps.iter().any(|c| matches!(c.trim(), "admin" | "layer:*"));
    let explicit_layer_caps: BTreeSet<_> =
        caps.iter().filter_map(|c| c.trim().strip_prefix("layer:")).filter(|l| !l.is_empty() && *l != "*").collect();
    let (mut rotated, mut rotations) = (BTreeSet::new(), vec![]);
    let is_local = ctx.global_config().is_ok_and(|c| c.peer.id == peer_id);
    let peer_after = if full_revoke { None } else { get_peer(&db, &peer_id)? };
    for proj in if is_local { vec![] } else { Repo::list_projects(&ctx.home)? } {
        let Ok(repo) = Repo::open(&ctx.home, &proj) else {
            continue;
        };
        let keys = repo.layer_keys().unwrap_or_default();
        for l in repo.list_layers()? {
            if !l.visibility.is_encrypted() || !keys.contains_key(&l.name) {
                continue;
            }
            let scoped = format!("{proj}/{}", l.name);
            let affected = revokes_all_layers
                || explicit_layer_caps.contains(l.name.as_str())
                || explicit_layer_caps.contains(scoped.as_str());
            if affected
                && l.wrapped_keys.iter().any(|w| w.peer_id == peer_id)
                && peer_after.as_ref().is_none_or(|p| !has_layer_cap_for_project(p, &proj, &l.name))
            {
                rotated.insert((proj.clone(), l.name.clone()));
                rotations.push((Some(proj.clone()), rotate_private_layer_key(&repo, &l.name)?));
            }
        }
    }
    if !rotate_layers.is_empty() {
        let repo = ctx.open_repo()?;
        for lname in rotate_layers.into_iter().collect::<BTreeSet<_>>() {
            if !rotated.contains(&(repo.project.clone(), lname.clone())) {
                rotations.push((None, rotate_private_layer_key(&repo, &lname)?));
            }
        }
    }
    let reports: Vec<_> = rotations.iter().map(|(_, r)| r).collect();
    ctx.emit_or(
        &json!({ "peer_id": peer_id, "revoked": revoked_peer, "remaining_caps": remaining_caps, "rotations": reports }),
        || {
            if full_revoke {
                if revoked_peer {
                    println!("Revoked peer '{peer_id}' completely");
                } else {
                    println!("Peer '{peer_id}' was not registered");
                }
            } else if let Some(ref rem) = remaining_caps {
                println!("Revoked caps {caps:?} from peer '{peer_id}' (remaining={rem:?})");
            }
            for (proj, rep) in &rotations {
                let scope = proj.as_deref().map_or_default(|p| format!(" in '{p}'"));
                println!(
                    "Rotated E2EE key for layer '{}'{scope}: {} -> {} (authorized_peers={}, revoked_peers={:?}, history={})",
                    rep.layer,
                    rep.old_key_id,
                    rep.new_key_id,
                    rep.authorized_peers.len(),
                    rep.revoked_peers,
                    rep.history_path.display()
                );
            }
        },
    )
}

pub fn cmd_layer_rotate(ctx: &CliCtx, layer: String) -> Result<()> {
    let rep = rotate_private_layer_key(&ctx.open_repo()?, &layer)?;
    ctx.emit_or(&rep, || {
        println!(
            "Rotated E2EE key for layer '{}': {} -> {} (authorized_peers={}, history={})",
            rep.layer,
            rep.old_key_id,
            rep.new_key_id,
            rep.authorized_peers.len(),
            rep.history_path.display()
        );
        if !rep.revoked_peers.is_empty() {
            eprintln!(
                "note: excluded peer(s) lacking 'layer:{}' capability: {:?} (restore with `layr layer grant {} <peer>`)",
                rep.layer, rep.revoked_peers, rep.layer
            );
        }
    })
}

#[derive(clap::Args, Debug, Clone)]
pub struct RemoteAddArgs {
    pub name: String,
    pub url: String,
    #[arg(long, default_value_t = 50)]
    pub priority: u32,
    #[arg(long = "layer", value_delimiter = ',')]
    pub layers: Vec<String>,
    #[arg(long, default_value = "auto")]
    pub caches: String,
    /// Sync cadence: `manual` (default) or `continuous` (background event-driven daemon sync)
    #[arg(long, default_value = "manual")]
    pub sync: String,
    #[arg(long)]
    pub local: bool,
}

fn edit_remotes(
    ctx: &CliCtx,
    local: bool,
    edit: impl FnOnce(&mut BTreeMap<String, RemotePolicyConfig>) -> Result<()>,
) -> Result<(&'static str, Option<String>)> {
    if local {
        let repo = ctx.open_repo()?;
        let mut rcfg = repo.load_project_local_config()?;
        edit(&mut rcfg.remotes)?;
        repo.save_repo_config(&rcfg)?;
        repo.sync_all_line_git_remotes()?;
        Ok(("project", Some(repo.project)))
    } else {
        let mut cfg = ctx.global_config()?;
        edit(&mut cfg.remotes)?;
        cfg.save(&ctx.home)?;
        Ok(("global", None))
    }
}

pub fn cmd_remote_add(ctx: &CliCtx, args: RemoteAddArgs) -> Result<()> {
    let RemoteAddArgs { name, url, priority, layers, caches, sync, local } = args;
    let policy = match caches.trim().to_ascii_lowercase().as_str() {
        "never" | "off" => CacheSyncPolicy::Never,
        "auto" => CacheSyncPolicy::Auto,
        "on-demand" | "ondemand" => CacheSyncPolicy::OnDemand,
        other => bail!("invalid --caches policy '{other}' (expected 'on-demand', 'auto', 'never', or 'off')"),
    };
    let (sync_mode, sync_str) = match sync.trim().to_ascii_lowercase().as_str() {
        "manual" => (SyncMode::Manual, "manual"),
        "continuous" => (SyncMode::Continuous, "continuous"),
        other => bail!("invalid --sync mode '{other}' (expected 'manual' or 'continuous')"),
    };
    let transport = RemoteTransport::parse(&url)?;
    let final_layers = if layers.is_empty() { vec![if transport.is_git() { MAIN_LAYER } else { "*" }.into()] } else { layers };
    let mut remote_cfg = RemotePolicyConfig {
        url: url.clone(),
        priority,
        layers: final_layers,
        caches: policy,
        sync: sync_mode,
        ..Default::default()
    };
    let (scope, project) = edit_remotes(ctx, local, |remotes| {
        if let Some(prev) = remotes.get(&name).filter(|p| RemoteTransport::parse(&p.url).is_ok_and(|t| t == transport)) {
            remote_cfg.peer_id = prev.peer_id.clone();
            remote_cfg.auth_token = prev.auth_token.clone();
        }
        remotes.insert(name.clone(), remote_cfg);
        Ok(())
    })?;
    let mut payload = json!({ "name": name, "url": url, "priority": priority, "sync": sync_str, "scope": scope });
    if let Some(ref p) = project {
        payload["project"] = p.clone().into();
    }
    let in_proj = project.as_deref().map_or(String::new(), |p| format!(" in project '{p}'"));
    let prefix = if project.is_some() { "project-local " } else { "" };
    ctx.emit_or(&payload, || println!("Added {prefix}remote '{name}' -> {url} (priority={priority}, sync={sync_str}){in_proj}"))
}

pub fn cmd_remote_list(ctx: &CliCtx) -> Result<()> {
    let mut merged: BTreeMap<_, _> = ctx.global_config()?.remotes.into_iter().map(|(k, v)| (k, (v, "global"))).collect();
    if let Ok(repo) = ctx.open_repo()
        && let Ok(rcfg) = repo.load_project_local_config()
    {
        merged.extend(rcfg.remotes.into_iter().map(|(k, v)| (k, (v, "project"))));
    }
    let json_map: BTreeMap<_, _> = merged.iter().map(|(k, (v, _))| (k, v)).collect();
    ctx.emit_or(&json_map, || {
        if merged.is_empty() {
            println!("(no remotes configured)");
            return;
        }
        let mut items: Vec<_> = merged.iter().collect();
        items.sort_by_key(|(_, (r, _))| r.priority);
        for (name, (r, scope)) in items {
            let sync = if r.sync == SyncMode::Continuous { "continuous" } else { "manual" };
            println!(
                "{:<16} [{:<7}] prio={:<3} sync={:<10} layers={:?} caches={:?}  {}",
                name, scope, r.priority, sync, r.layers, r.caches, r.url
            );
        }
    })
}

pub fn cmd_remote_remove(ctx: &CliCtx, name: String, local: bool) -> Result<()> {
    let prefix = if local { "project-local " } else { "" };
    let (scope, _) = edit_remotes(ctx, local, |remotes| {
        if remotes.remove(&name).is_none() {
            if !local
                && ctx
                    .open_repo()
                    .ok()
                    .and_then(|r| r.load_project_local_config().ok())
                    .is_some_and(|rc| rc.remotes.contains_key(&name))
            {
                bail!("remote '{name}' is defined in project-local config, not global config; pass --local");
            }
            bail!("{prefix}remote '{name}' not found");
        }
        Ok(())
    })?;
    ctx.emit_or(&json!({ "removed": name, "scope": scope }), || println!("Removed {prefix}remote '{name}'"))
}

fn pick_remote(repo: &Repo, remote_opt: Option<String>) -> Result<String> {
    if let Some(r) = remote_opt {
        return Ok(r);
    }
    let (_, merged) = effective_remotes(repo);
    if merged.contains_key("origin") {
        return Ok("origin".into());
    }
    merged
        .into_iter()
        .min_by_key(|(_, r)| r.priority)
        .map(|(k, _)| k)
        .context("no remotes configured; pass a remote name or run `layr trust remote add`")
}

pub(crate) fn check_line_record_synced(repo: &Repo, line: LineRecord) -> Result<Option<LineRecord>> {
    if line.pending_workspace_op {
        repo.repair_pending_workspace(&line.name)?;
    } else if let Err(e) = repo.check_line_git_head_synced(&line) {
        if !repo.repair_pending_workspace(&line.name).map_err(|r| anyhow!("{e:#} (repair failed: {r:#})"))? {
            return Err(e);
        }
    } else {
        return Ok(Some(line));
    }
    let Some(reloaded) = repo.get_line(&line.name)? else {
        return Ok(None);
    };
    repo.check_line_git_head_synced(&reloaded)?;
    Ok(Some(reloaded))
}

fn check_line_head_synced(repo: &Repo, line_name: &str) -> Result<Option<LineRecord>> {
    let Some(line) = repo.get_line(line_name)? else {
        return Ok(None);
    };
    check_line_record_synced(repo, line)
}

/// `layr push <git-remote> --branch <name>`: publish the current line's `main` layer head to
/// `refs/heads/<name>`. `main` on the remote never moves here. Without `force` the remote
/// branch must be absent or an ancestor of the line head.
pub fn cmd_push_branch(ctx: &CliCtx, remote: Option<String>, branch: &str, force: bool) -> Result<()> {
    let branch = branch.trim().trim_start_matches("refs/heads/");
    if branch.is_empty() {
        bail!("--branch needs a branch name");
    }
    if matches!(branch, "main" | "master") {
        bail!("--branch {branch} refused: publish the default branch with `layr land` and `layr push`");
    }
    if !local_git_cmd(None, LocalGitSubcmd::CheckRefFormat).args(["--branch", branch]).output()?.status.success() {
        bail!("'{branch}' is not a valid Git branch name");
    }
    let (repo, line_name) = ctx.open_repo_line()?;
    let rname = pick_remote(&repo, remote)?;
    let (_cfg, policy) = resolve_remote_policy(&repo, &rname)?;
    let RemoteTransport::Git { url } = RemoteTransport::parse(&policy.url)? else {
        bail!("--branch works only with Git remotes; '{rname}' is not a Git remote");
    };
    let line = check_line_head_synced(&repo, &line_name)?.ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
    let head = GitOid::from_hex(
        line.layer_heads.get(MAIN_LAYER).ok_or_else(|| anyhow!("line '{line_name}' has no commits on layer 'main'"))?,
    )?;
    let remote_ref = format!("refs/heads/{branch}");
    let current = repo.sync_git_branch(&rname, branch, |lock| {
        let current = git_ls_remote_oid(&repo.pool, &url, &remote_ref)?;
        let mode = if force { PushMode::Replace(current.as_ref()) } else { PushMode::FastForward(None) };
        let push = push_tracked(&repo.pool, &url, &head, &remote_ref, mode, lock);
        if force {
            push?;
        } else {
            push.map_err(|e| anyhow!("{e}\nThe remote branch has other commits. Pass --force to replace it."))?;
        }
        Ok((head, current))
    })?;
    let replaced = current.filter(|c| *c != head).map(|c| c.to_hex());
    ctx.emit_or(
        &json!({ "remote": rname, "line": line_name, "ref": remote_ref, "oid": head.to_hex(), "replaced": replaced }),
        || println!("Pushed line '{line_name}' to '{rname}': {remote_ref} -> {}", head.to_hex()),
    )
}

pub fn cmd_push(
    ctx: &CliCtx,
    remote: Option<String>,
    layers: Vec<String>,
    include_caches: bool,
    tags_only: bool,
    all_remotes: bool,
    expect: Option<String>,
    keep_cache_entries: Option<usize>,
) -> Result<()> {
    if tags_only && expect.is_some() {
        bail!("--expect cannot be combined with --tags");
    }
    let repo = ctx.open_repo()?;
    ctx.check_rev_in_active_line(&repo, expect.as_deref())?;
    let git_layers = repo.sync_declared_layers_from_config(None)?;
    let git_layer_names: HashSet<_> = git_layers.iter().filter(|l| l.remote_url.is_some()).map(|l| l.name.clone()).collect();
    if !tags_only && !all_remotes && remote.is_none() && !layers.is_empty() && layers.iter().all(|l| git_layer_names.contains(l))
    {
        let gl_rep = sync_push_git_layers_with_expect(&repo, Some(&layers), MAIN_LAYER, expect.as_deref())?;
        return ctx.emit_or(&gl_rep, || {
            for (lname, oid) in &gl_rep.synced {
                println!("Pushed git layer '{lname}' -> {}", short_oid(oid));
            }
            for lname in &gl_rep.skipped_empty {
                println!("Skipped git layer '{lname}' (no local commits)");
            }
        });
    }
    let target_remotes = if all_remotes {
        let names: Vec<_> = effective_remotes(&repo).1.into_keys().collect();
        if names.is_empty() {
            bail!("no remotes configured; run `layr trust remote add`");
        }
        names
    } else {
        vec![pick_remote(&repo, remote)?]
    };

    let (mut checked, mut held) = (BTreeSet::new(), BTreeSet::new());
    // A drifted line other than `main` and the active line only holds its own ref back.
    let active = ctx.active_line();
    let main_layer = [MAIN_LAYER.to_string()];
    let mut warn_active = false;
    for rname in &target_remotes {
        let (_, policy) = resolve_remote_policy(&repo, rname)?;
        if matches!(RemoteTransport::parse(&policy.url)?, RemoteTransport::Git { .. }) {
            if !tags_only && (layers.is_empty() || layers.iter().any(|l| l == MAIN_LAYER)) {
                if checked.insert(MAIN_LAYER.into()) {
                    check_line_head_synced(&repo, MAIN_LAYER)?;
                }
                warn_active = true;
            }
        } else {
            let req = if tags_only { Some(main_layer.as_slice()) } else { (!layers.is_empty()).then_some(layers.as_slice()) };
            let allowed = compute_allowed_layers(&policy, req);
            if allowed.contains("*") || allowed.contains(MAIN_LAYER) {
                for line in repo.list_lines()? {
                    if !checked.insert(line.name.clone()) {
                        continue;
                    }
                    let (name, strict) = (line.name.clone(), line.name == MAIN_LAYER || line.name == active);
                    match check_line_record_synced(&repo, line) {
                        Err(e) if !strict => {
                            eprintln!("warning: not pushing line '{name}': {e:#}");
                            held.insert(name);
                        }
                        other => {
                            other?;
                        }
                    }
                }
            }
        }
    }
    if warn_active
        && !checked.contains(&active)
        && let Err(e) = check_line_head_synced(&repo, &active)
    {
        eprintln!("warning: {e:#}");
    }

    let cache_opt = include_caches.then_some(true);
    let mut reports = Vec::with_capacity(target_remotes.len());
    for rname in &target_remotes {
        let mut report = if tags_only {
            sync_push_tags(&repo, rname, &held)?
        } else {
            sync_push_with_options(
                &repo,
                rname,
                PushOptions {
                    explicit_layers: (!layers.is_empty()).then_some(layers.as_slice()),
                    include_caches: cache_opt,
                    expected_target_oid: expect.as_deref(),
                    keep_cache_entries,
                    held_lines: Some(&held),
                    ..Default::default()
                },
            )?
        };
        if !tags_only && layers.is_empty() && !git_layer_names.is_empty() {
            let gl_rep = sync_push_git_layers_with_expect(&repo, None, MAIN_LAYER, None)?;
            report.synced_git_layers = gl_rep.synced.iter().map(|(l, _)| l.clone()).collect();
        }
        if !ctx.json {
            println!("Pushed to '{rname}': {}", sync_counts(&report));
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
        ctx.emit_one_or_many(&reports)?;
    }
    Ok(())
}

pub fn cmd_fetch(ctx: &CliCtx, remote: Option<String>, include_caches: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    let rname = pick_remote(&repo, remote)?;
    let report = sync_fetch(&repo, &rname, include_caches.then_some(true))?;
    ctx.emit_or(&report, || println!("Fetched from '{rname}': {}", sync_counts(&report)))
}

fn sync_counts(r: &SyncReport) -> String {
    if r.transport == "git" {
        format!("{} git objects, {} commits, {} refs", r.transferred_git, r.synced_commits, r.synced_refs)
    } else {
        format!(
            "{} blobs, {} git objects, {} commits, {} refs",
            r.transferred_blobs, r.transferred_git, r.synced_commits, r.synced_refs
        )
    }
}

pub(crate) fn collect_ff_layer_updates(
    repo: &Repo,
    line: &LineRecord,
    require_ff: bool,
    quiet: bool,
) -> Result<Vec<(String, String)>> {
    let mut updates = vec![];
    let keys = repo.layer_keys().unwrap_or_default();
    let mut check = |lname: String, ref_name: String, encrypted: bool| -> Result<()> {
        if let Some(r) = repo.get_ref(&lname, &ref_name)? {
            let ok = if !require_ff {
                true
            } else {
                match line.layer_heads.get(&lname).map(String::as_str) {
                    None => true,
                    Some(h) if h != r.target_oid => repo.is_ancestor(h, &r.target_oid)?,
                    _ => false,
                }
            };
            if ok {
                if encrypted && !repo.is_layer_head_readable(&lname, &r.target_oid) {
                    if !quiet {
                        eprintln!(
                            "Note: skipping unreadable pre-rotation head for encrypted layer '{lname}' (will attach after next commit under active key)."
                        );
                    }
                    return Ok(());
                }
                updates.push((lname, r.target_oid));
            }
        }
        Ok(())
    };
    check(MAIN_LAYER.into(), "refs/heads/main".into(), false)?;
    for layer in repo.list_layers()? {
        if layer.name == MAIN_LAYER || (layer.visibility.is_encrypted() && !keys.contains_key(&layer.name)) {
            continue;
        }
        let rname = format!("refs/layers/{}/heads/main", layer.name);
        check(layer.name, rname, layer.visibility.is_encrypted())?;
    }
    Ok(updates)
}

pub fn cmd_pull(ctx: &CliCtx, remote: Option<String>, include_caches: bool) -> Result<()> {
    let (repo, line_name) = ctx.open_repo_line()?;
    let rname = pick_remote(&repo, remote)?;
    check_line_head_synced(&repo, &line_name)?;
    if line_name != MAIN_LAYER {
        check_line_head_synced(&repo, MAIN_LAYER)?;
    }
    let mut report = sync_pull(&repo, &rname, include_caches.then_some(true))?;
    // Update active line working copy if main or unlocked private layer refs advanced cleanly (strict FF + clean tree!)
    let _ws_lock = repo.lock_line_workspace(&line_name)?;
    if let Some(mut line) = repo.get_line(&line_name)? {
        let updates = collect_ff_layer_updates(&repo, &line, true, ctx.json)?;
        let is_lazy = line.mount_kind == "lazy";
        if is_lazy || !updates.is_empty() {
            if !is_lazy {
                repo.repair_pending_workspace_unlocked(&line_name)?;
            }
            repo.check_line_git_head_synced(&line)?;
            let can_advance = is_lazy || repo.workspace_changes_unlocked(&line)?.values().all(Vec::is_empty);
            if can_advance {
                let old_heads = if is_lazy { BTreeMap::new() } else { line.layer_heads.clone() };
                let old_main = old_heads.get(MAIN_LAYER).map(String::as_str);
                for (lname, oid) in updates {
                    if lname == MAIN_LAYER && old_main != Some(oid.as_str()) {
                        repo.verify_main_commit_routing_safe(old_main, &oid)?;
                    }
                    line.layer_heads.insert(lname, oid);
                }
                if is_lazy {
                    line.layer_heads.retain(|l, o| repo.is_layer_head_readable(l, o));
                }
                repo.advance_clean_line_unlocked(&line, &old_heads, true)?;
            } else if !ctx.json {
                eprintln!(
                    "Note: line '{line_name}' has uncommitted changes; fetched refs updated without advancing working copy."
                );
            }
        }
    }
    drop(_ws_lock);
    pull_git_layers_into(&repo, &line_name, &mut report)?;
    emit_pull_git_layers_summary(ctx, &format!("Pulled from '{rname}'"), &report)
}

fn pull_git_layers_into(repo: &Repo, line_name: &str, report: &mut SyncReport) -> Result<()> {
    let gl_rep = sync_pull_git_layers(repo, line_name, None, MAIN_LAYER, true)?;
    report.synced_git_layers = gl_rep.synced.into_iter().map(|(l, _)| l).collect();
    report.skipped_unauthorized_layers = gl_rep.skipped_unauthorized;
    Ok(())
}

fn emit_pull_git_layers_summary(ctx: &CliCtx, headline: &str, report: &SyncReport) -> Result<()> {
    ctx.emit_or(report, || {
        println!("{headline}: {}", sync_counts(report));
        if !report.synced_git_layers.is_empty() {
            println!("  git layers mounted: {}", report.synced_git_layers.join(", "));
        }
        for (lname, _) in &report.skipped_unauthorized_layers {
            println!("  skipped unauthorized git layer '{lname}' (access denied / unreachable — mounted authorized layers only)");
        }
    })
}

pub fn cmd_clone(ctx: &CliCtx, source: String, project: String, lazy: bool, remote_name: String, priority: u32) -> Result<()> {
    let is_url = source.contains("://") || layr_core::git_remotes::is_git_remote_url(&source);
    let (rname, url_opt) = if is_url { (remote_name, Some(source.as_str())) } else { (source.clone(), None) };
    let parsed_transport = url_opt.map(RemoteTransport::parse).transpose()?;
    Repo::validate_project_name(&project)?;
    if lazy {
        let rep = lazy_clone_project(&ctx.home, &project, &rname, url_opt, priority)?;
        return ctx.emit_or(&rep, || {
            println!(
                "Lazy-cloned '{}' from '{}' ({}): {} commits, {} refs, {} layers, 0 blobs downloaded (read-through ready!)",
                rep.project, rep.remote, rep.transport, rep.commits_synced, rep.refs_synced, rep.layers_synced
            )
        });
    }
    let clone_guard = CloneProjectGuard::reserve(&ctx.home, &project)?;
    let mut repo = Repo::init_reserved(&ctx.home, &project, &clone_guard)?;
    if let Some(url) = url_opt {
        let mut rcfg = repo.load_project_local_config()?;
        let default_layers = vec![if parsed_transport.is_some_and(|t| t.is_git()) { MAIN_LAYER } else { "*" }.into()];
        rcfg.remotes.insert(
            rname.clone(),
            RemotePolicyConfig { url: url.to_string(), priority, layers: default_layers, ..Default::default() },
        );
        repo.save_repo_config(&rcfg)?;
    }
    let mut rep = sync_pull(&repo, &rname, None)?;
    if let Some(mut line) = repo.get_line(MAIN_LAYER)? {
        let updates = collect_ff_layer_updates(&repo, &line, false, ctx.json)?;
        if !updates.is_empty() {
            line.layer_heads.extend(updates);
            repo.db.write(|tx| {
                tx.execute(
                    "UPDATE lines SET layer_heads_json = ?1 WHERE name = ?2",
                    params![to_string(&line.layer_heads)?, MAIN_LAYER],
                )?;
                Ok(())
            })?;
            repo.materialize_line_layers(&line)?;
            repo.refresh_line_git(MAIN_LAYER)?;
        }
    }
    pull_git_layers_into(&repo, MAIN_LAYER, &mut rep)?;
    clone_guard.commit();
    CliCtx::attach_cascade(&mut repo);
    let (caches, cache_warning) = repo
        .get_line(MAIN_LAYER)?
        .filter(|l| l.layer_heads.contains_key(MAIN_LAYER))
        .map(|l| cmd_collab::warm_line_best_effort(&repo, &l))
        .unwrap_or_default();
    if ctx.json {
        let mut v = to_value(&rep)?;
        if !caches.is_empty() {
            v["caches"] = to_value(&caches)?;
        }
        if let Some(w) = cache_warning {
            v["cache_warning"] = w.into();
        }
        return ctx.emit_json(&v);
    }
    emit_pull_git_layers_summary(ctx, &format!("Cloned '{project}' from '{rname}'"), &rep)?;
    cmd_collab::print_caches(&caches);
    if let Some(w) = cache_warning {
        eprintln!("warning: cloned '{project}', but could not warm main caches: {w}");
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
    let cfg = ctx.global_config()?;
    let mut lease = Lease::claim(&ctx.home, replace_pid)?;
    let enable_autoupdate =
        autoupdate || env::var("LAYR_AUTOUPDATE").ok().is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    let autoupdate_interval_secs = autoupdate_interval_secs.max(60);
    let rt = Runtime::new()?;
    let restart_exe: Option<PathBuf> = rt.block_on(async {
        let vfs_state = Arc::new(VfsHostState::new(ctx.home.clone()));
        let (control_addr, control_shutdown) = bind_host_control_server(vfs_state.clone()).await?;
        // One signal subscription spans publication, handoff and active service.
        let shutdown = async {
            let _ = wait_for_shutdown_signal(&ctx.home).await;
        };
        tokio::pin!(shutdown);
        let mut state_file = HostStateFile {
            predecessor: lease.previous.take(),
            autoupdate_interval_secs: enable_autoupdate.then_some(autoupdate_interval_secs),
            control_token: Some(vfs_state.control_token.clone()),
            ..HostStateFile::for_this_process(listen.clone(), control_addr.to_string(), vfs_state.vfs_backend.clone())
        };
        if let Some(old) = &state_file.predecessor {
            // Publish only after the control listener is live. Existing mounts
            // stay with their owner, even if this CLI or its caller exits.
            state_file.listen_addr = old.listen_addr.clone();
            state_file.recovery_errors.clone_from(&old.recovery_errors);
            let gate = host_vfs::mount_gate(&ctx.home)?;
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match gate.try_lock() {
                    Ok(()) => break,
                    Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => sleep(Duration::from_millis(40)).await,
                    Err(e) => bail!("cannot start handoff while mounts are changing: {e}"),
                }
            }
            if !state_matches(&ctx.home, old) {
                bail!("daemon changed before handoff");
            }
            save_host_state(&ctx.home, &state_file)?;
            drop(gate);
            select! {
                result = lease.wait_for_owner() => result?,
                _ = &mut shutdown => {
                    let result = lease.begin_shutdown(&ctx.home);
                    let _ = vfs_state.hub.unmount_all();
                    return result.map(|()| None);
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
                    select! {
                        _ = sleep(Duration::from_secs(2)) => {}
                        _ = &mut shutdown => {
                            clear_owned_state(&ctx.home);
                            let _ = vfs_state.hub.unmount_all();
                            return Ok(None);
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        };
        let peer_addr = server.local_addr();
        let cc_uds = spawn_cc_uds_server(ctx.home.clone()).ok();
        state_file.listen_addr = peer_addr.to_string();
        state_file.predecessor = None;
        state_file.recovery_errors = host_vfs::recovery::recover(&vfs_state);
        for (key, error) in &state_file.recovery_errors {
            eprintln!("layr daemon: could not recover {key}: {error}");
        }
        let sync_task = vfs_state.sync.clone().spawn();
        save_host_state(&ctx.home, &state_file)?;
        lease.activated();

        let (autoupdate_task, mut autoupdate_rx) = if enable_autoupdate {
            let (home_c, hub_c) = (ctx.home.clone(), vfs_state.hub.clone());
            let (tx, rx) = oneshot::channel::<PathBuf>();
            let task = tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(autoupdate_interval_secs));
                loop {
                    ticker.tick().await;
                    let h = home_c.clone();
                    let res = spawn_blocking(move || {
                        let bg_ctx = CliCtx { home: h, cwd: PathBuf::from("."), ..Default::default() };
                        self_update_install(
                            &bg_ctx,
                            SelfUpdateArgs { source: OFFICIAL_SOURCE.into(), quiet: true, ..Default::default() },
                        )
                    })
                    .await;
                    match res {
                        Ok(Ok(Some(exe))) => {
                            if !hub_c.list_mounted().is_empty() {
                                eprintln!("[layr host] update installed; waiting for active mounts to close before restarting");
                            }
                            while !hub_c.list_mounted().is_empty() {
                                sleep(Duration::from_secs(5)).await;
                            }
                            eprintln!("[layr host] restarting daemon into updated binary {}", exe.display());
                            let _ = tx.send(exe);
                            break;
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(e)) => eprintln!("[layr host] autoupdate check skipped: {e}"),
                        Err(e) => eprintln!("[layr host] autoupdate task failed: {e}"),
                    }
                }
            });
            (Some(task), Some(rx))
        } else {
            (None, None)
        };

        ctx.emit_or(&state_file, || {
            println!(
                "Layr v2 Host started (zero SQLite write locks)\n  peer:    {} ({}) on http://{peer_addr}\n  control: http://{control_addr}",
                cfg.peer.name, cfg.peer.id
            );
            if let Some((ref sock, _)) = cc_uds {
                println!("  cc:      {}", sock.display());
            }
            println!("  vfs:     {} (uring={})", vfs_state.vfs_backend, state_file.uring_available);
            if enable_autoupdate {
                println!("  update:  enabled (every {autoupdate_interval_secs}s from {OFFICIAL_SOURCE})");
            }
        })?;

        enum HostStop {
            Shutdown,
            Retire(#[allow(dead_code)] fs::File),
            Restart(PathBuf),
        }
        let stop = select! {
            _ = &mut shutdown => HostStop::Shutdown,
            gate = retire_when_idle(&vfs_state, &lease) => HostStop::Retire(gate),
            exe = async {
                if let Some(rx) = &mut autoupdate_rx && let Ok(exe) = rx.await {
                    exe
                } else {
                    future::pending().await
                }
            } => HostStop::Restart(exe),
        };

        if let Some(t) = autoupdate_task {
            t.abort();
        }
        sync_task.abort();
        vfs_state.hub.overlap_registry().set_dirty_listener(None);
        let result = if !matches!(stop, HostStop::Retire(_)) { lease.begin_shutdown(&ctx.home) } else { Ok(()) };
        shutdown_cc_server(cc_uds).await;
        let _ = control_shutdown.send(());
        let _ = vfs_state.hub.unmount_all();
        server.shutdown();
        result?;
        Ok::<Option<PathBuf>, Error>(match stop {
            HostStop::Restart(exe) => Some(exe),
            _ => None,
        })
    })?;
    drop(rt);
    drop(lease);
    if let Some(exe) = restart_exe {
        exec_in_place(&exe)?;
    }
    Ok(())
}

pub fn cmd_host_status(ctx: &CliCtx) -> Result<()> {
    let Some(st) = load_host_state(&ctx.home) else {
        return ctx.emit_or(&json!({ "running": false, "state": null, "live": null, "draining": null, "recovery": {} }), || {
            println!("layr-host: not running (CLI operates daemonless directly on SQLite WAL)")
        });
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
    let recovery = host_vfs::recovery::status(&ctx.home, &st, mounted, complete);
    let running = live.is_some() || (st.vfs_backend == "peer-only" && owner_alive(&ctx.home, &st));
    fn ver(v: Option<&str>) -> &str {
        v.unwrap_or("unknown")
    }
    ctx.emit_or(&json!({ "running": running, "state": st, "live": live, "draining": draining, "recovery": recovery }), || {
        if let Some(h) = &live {
            let sync_suffix = h.sync.as_ref().filter(|s| s.enabled).map_or_default(|s| {
                let err_part = s.last_error.as_deref().map(|e| format!(", err={e}")).unwrap_or_default();
                let c = &s.last_cycle;
                format!(
                    " sync={}(cycles={}, projects={:?}, dirty={}, last cycle: {} pairs, {} unchanged, {} pulled, {} pushed, {} failed{err_part})",
                    s.mode, s.cycles, s.synced_projects, s.dirty_events_seen, c.pairs, c.unchanged, c.pulled, c.pushed, c.failed
                )
            });
            println!(
                "layr-host: RUNNING pid={} version={} peer=http://{} control=http://{} vfs={} uring={} mounted={:?}{sync_suffix}",
                h.pid, ver(h.version.as_deref()), st.listen_addr, st.control_addr, h.vfs_backend, h.uring_available, h.mounted_lines
            );
        } else if running {
            println!(
                "layr-host: RUNNING pid={} version={} peer=http://{} vfs={}",
                st.pid, ver(st.version.as_deref()), st.listen_addr, st.vfs_backend
            );
        } else {
            println!(
                "layr-host: NOT RUNNING (stale pid={} version={} peer=http://{} control={})",
                st.pid,
                ver(st.version.as_deref()),
                st.listen_addr,
                if st.control_addr.is_empty() { "(none)" } else { &st.control_addr }
            );
        }
        if let Some(old) = &draining {
            println!("  draining pid={} version={} mounted={:?}", old.pid, ver(old.version.as_deref()), old.mounted_lines);
        }
        for (key, state) in &recovery {
            use host_vfs::recovery::Recovery::*;
            let error = &st.recovery_errors[*key];
            match state {
                Historical => {}
                RestartRisk => println!("  {key} is mounted but may not recover on restart: missing or invalid mount state"),
                Unmounted => println!("  {key} is not mounted. Startup error: {error}"),
                Unknown => println!("  {key} recovery status unknown. Startup error: {error}"),
                Startup => println!("  startup error for {key}: {error}"),
            }
        }
    })
}

pub fn cmd_host_stop(ctx: &CliCtx) -> Result<()> {
    let Some(st) = load_host_state(&ctx.home) else {
        return ctx.emit_or(&json!({ "stopped": false, "running": false }), || println!("layr-host: not running"));
    };
    stop_daemon(&ctx.home, &st)?;
    ctx.emit_or(&json!({ "stopped": true, "pid": st.pid }), || println!("Stopped layr-host (pid {})", st.pid))
}

fn pool_object_stats(home: &Path) -> ((u64, u64), (u64, u64)) {
    let obj_root = home.join("objects");
    let (g1_c, g1_b) = ObjectPool::subdir_stats_readonly(&obj_root, "git");
    let (g2_c, g2_b) = ObjectPool::subdir_stats_readonly(&obj_root, "git-sha256");
    (ObjectPool::subdir_stats_readonly(&obj_root, "blobs"), (g1_c + g2_c, g1_b + g2_b))
}

pub fn cmd_ref_native(ctx: &CliCtx, line_name: Option<String>) -> Result<()> {
    let project = ctx.require_project()?;
    let target = line_name.or_else(|| ctx.explicit_line.clone());
    let refs = Repo::list_native_only_refs_readonly(&ctx.home, &project, target.as_deref())?;
    ctx.emit_or(&refs, || {
        if refs.is_empty() {
            println!("No native-only Git refs found.");
            return;
        }
        for r in &refs {
            let line_col = if r.archived { format!("{} (archived)", r.line) } else { r.line.clone() };
            let peeled =
                if r.oid != r.peeled_oid { format!(" -> {} {}", r.peeled_kind, short_oid(&r.peeled_oid)) } else { String::new() };
            println!("{:<22} {:<32} {:<6} {}{}  ({})", line_col, r.name, r.kind, short_oid(&r.oid), peeled, r.reason);
        }
    })
}

pub fn cmd_ref_import(ctx: &CliCtx, refs: Vec<String>, immutable: bool, dry_run: bool) -> Result<()> {
    let line = ctx.active_line();
    let report = if dry_run {
        Repo::preview_native_ref_import_readonly(&ctx.home, &ctx.require_project()?, &line, &refs)?
    } else {
        ctx.open_repo()?.import_native_refs(&line, &refs, immutable, false)?
    };
    let publishes_tags_on_git_push = !report.imported_tags.is_empty();
    let payload = json!({
        "line": report.line, "dry_run": report.dry_run, "imported_refs": report.imported_refs,
        "imported_git_objects": report.imported_git_objects, "indexed_commits": report.indexed_commits,
        "imported_tags": report.imported_tags, "publishes_tags_on_git_push": publishes_tags_on_git_push,
    });
    ctx.emit_or(&payload, || {
        if report.imported_refs.is_empty() { println!("No native-only Git refs to import in line '{}'.", report.line); return; }
        let verb = if report.dry_run { "Would import" } else { "Imported" };
        for r in &report.imported_refs {
            let peeled = if r.oid != r.peeled_oid { format!(" ({} -> {} {})", r.kind, r.peeled_kind, short_oid(&r.peeled_oid)) } else { format!(" ({})", r.kind) };
            println!("{verb} {} -> {}{peeled}", r.name, short_oid(&r.oid));
        }
        if !report.dry_run {
            println!("Imported {} ref(s), {} git object(s), {} commit(s) from line '{}'.",
                report.imported_refs.len(), report.imported_git_objects, report.indexed_commits, report.line);
        }
        if publishes_tags_on_git_push {
            let rm = if immutable {
                String::new()
            } else {
                let extra = if report.imported_tags.len() > 1 { " (repeat for any other unwanted tag)" } else { "" };
                format!(", or `layr git ref delete {}` to remove{extra}", shell_quote_arg(&report.imported_tags[0]))
            };
            println!("Note: `layr push <git-remote>` without `--branch` publishes every recorded tag under refs/tags/* (use `--branch` to push only a branch{rm}).");
        }
    })
}

#[cfg(unix)]
fn home_disk_space(home: &Path) -> Option<(u64, u64)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let target = home.ancestors().find(|p| p.exists())?;
    let c = CString::new(target.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let fr = st.f_frsize as u64;
    Some(((st.f_bavail as u64).saturating_mul(fr), (st.f_blocks as u64).saturating_mul(fr)))
}

#[cfg(not(unix))]
fn home_disk_space(_home: &Path) -> Option<(u64, u64)> {
    None
}

pub fn cmd_doctor(ctx: &CliCtx) -> Result<()> {
    let cfg = ctx.global_config()?;
    let proj_root = ctx.home.join("projects");
    let mut project_set: BTreeSet<_> = Repo::list_projects(&ctx.home)?.into_iter().collect();
    if let Ok(rd) = fs::read_dir(&proj_root) {
        for e in rd.flatten() {
            let p = e.path();
            if ["meta.sqlite", "common.git", "common.git.migrating"].iter().any(|f| p.join(f).lstat_exists()) {
                project_set.insert(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    let projects: Vec<_> = project_set.into_iter().collect();
    let (mut stores, mut warnings) = (BTreeMap::new(), vec![]);
    for project in &projects {
        let store = Repo::git_layout(&ctx.home, project).to_owned();
        if store != "shared common.git" {
            warnings.push(format!("project '{project}': {store}"));
        }
        stores.insert(project, store);
        let pdir = proj_root.join(project);
        let db_path = pdir.join("meta.sqlite");
        if let Some(ver) = ProjectDb::open_probe_schema_version(&db_path) {
            if ver < CURRENT_SCHEMA_VERSION {
                warnings.push(format!("project '{project}': legacy SQLite schema v{ver} (< v{CURRENT_SCHEMA_VERSION}); open once with layr v2.23.0 before upgrading"));
            } else if ver > CURRENT_SCHEMA_VERSION {
                warnings.push(format!("project '{project}': newer SQLite schema v{ver} (> v{CURRENT_SCHEMA_VERSION}); upgrade layr before running sweep/GC"));
            }
        } else if db_path.lstat_exists() {
            warnings.push(format!(
                "project '{project}': unreadable meta.sqlite ({}) — blocks pool GC and overlap checks",
                db_path.display()
            ));
        }
        if let Ok(raw) = fs::read_to_string(pdir.join("action_cache_stats.json"))
            && let Ok(val) = from_str::<Value>(&raw)
            && let Some(err) = val["last_remote_error"].as_str().filter(|s| !s.is_empty())
        {
            let count = val["remote_errors"].as_u64().unwrap_or(0);
            warnings.push(format!(
                "project '{project}': remote action cache errors={count} (last: {err}); clear with `layr cache stats --reset`"
            ));
        }
    }
    let disk = home_disk_space(&ctx.home);
    if let Some((free, total)) = disk {
        let low_abs = total >= 10 * GIB && free < 5 * GIB;
        let low_pct = total > 0 && free.saturating_mul(20) < total && free < 20 * GIB;
        if low_abs || low_pct {
            warnings.push(format!(
                "low disk space on {}: {:.2} GiB free of {:.2} GiB",
                ctx.home.display(),
                gib(free),
                gib(total)
            ));
        }
    }
    let ((blob_count, blob_bytes), (git_count, git_bytes)) = pool_object_stats(&ctx.home);
    let git_ver = local_git_cmd(None, LocalGitSubcmd::Version)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "missing".into());
    let vfs_info = if cfg!(target_os = "macos") {
        "macOS FSKit (single-volume ProjectVfs via liblayr_vfs_fskit.a + native host caches)"
    } else if cfg!(target_os = "linux") {
        match (
            Path::new("/dev/fuse").exists(),
            layr_vfs_fuse::fuse_direct_io_mmap_available(),
            layr_vfs_fuse::fuse_uring_available(),
        ) {
            (true, true, true) => "Linux FUSE3 (/dev/fuse present, direct-io-mmap=ok, io_uring=enabled)",
            (true, true, false) => "Linux FUSE3 (/dev/fuse present, direct-io-mmap=ok, /dev/fuse fallback)",
            (true, false, _) => {
                "Linux FUSE3 (kernel < 6.6 lacks FUSE_DIRECT_IO_ALLOW_MMAP -> native materialized workspace fallback)"
            }
            (false, _, _) => "Linux FUSE3 (/dev/fuse missing -> native materialized workspace fallback)",
        }
    } else {
        "native materialized workspace"
    };
    ctx.emit_or(&json!({
        "home": ctx.home, "peer_id": cfg.peer.id, "peer_name": cfg.peer.name,
        "projects": projects, "git_stores": stores, "remotes": cfg.remotes.len(), "git": git_ver, "vfs": vfs_info,
        "objects_blobs": blob_count, "objects_git": git_count, "objects_bytes": blob_bytes + git_bytes,
        "home_free_bytes": disk.map(|(f, _)| f), "home_total_bytes": disk.map(|(_, t)| t), "warnings": warnings,
    }), || {
        println!("Layr v2 Doctor\n  Home:       {}\n  Peer:       {} ({})\n  Git:        {git_ver}\n  VFS:        {vfs_info}\n  Projects:   {} ({:?})\n  Remotes:    {}\n  ObjectPool: {blob_count} blobs + {git_count} git objects ({:.2} MiB)",
            ctx.home.display(), cfg.peer.name, cfg.peer.id, projects.len(), projects, cfg.remotes.len(),
            mib(blob_bytes + git_bytes));
        if let Some((free, total)) = disk {
            println!("  Disk:       {:.2} GiB free / {:.2} GiB total", gib(free), gib(total));
        }
        for (project, store) in &stores { println!("  Git store:  {project}: {store}"); }
        for w in &warnings { println!("  Warning:    {w}"); }
    })
}

pub fn cmd_gc(ctx: &CliCtx, stats_only: bool, grace_secs: u64, max_cache_gb: Option<u64>) -> Result<()> {
    if stats_only {
        let ((blob_count, blob_bytes), (git_count, git_bytes)) = pool_object_stats(&ctx.home);
        let proj = ctx
            .require_project()
            .ok()
            .and_then(|p| Repo::open_project_db_readonly(&ctx.home, &p).ok().map(|(d, c)| (p, d, c)))
            .map(|(p, d, c)| Ok::<_, Error>((p, CacheManager::stats_with_conn(&d, &c)?)))
            .transpose()?;
        let val = json!({
            "blob_count": blob_count, "blob_bytes": blob_bytes, "git_count": git_count, "git_bytes": git_bytes,
            "project": proj.as_ref().map(|(p, _)| p),
            "cache_entry_count": proj.as_ref().map(|(_, s)| s.cache_entry_count),
            "cache_total_bytes": proj.as_ref().map(|(_, s)| s.total_bytes),
        });
        return ctx.emit_or(&val, || {
            println!(
                "ObjectPool: {blob_count} blobs ({:.2} MiB) + {git_count} git objects ({:.2} MiB)",
                mib(blob_bytes),
                mib(git_bytes)
            );
            if let Some((p, cst)) = &proj {
                println!("Project '{p}' caches: {} entries ({:.2} MiB)", cst.cache_entry_count, mib(cst.total_bytes));
            }
        });
    }
    let grace = Duration::from_secs(grace_secs);
    for proj in Repo::list_projects(&ctx.home)? {
        let repo = match Repo::open_for_sweep(&ctx.home, &proj, "sys gc") {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(e) => {
                eprintln!("warning: sys gc skipped project '{proj}': {e:#}");
                continue;
            }
        };
        let runs = repo.sweep_orphan_run_state(grace, false)?;
        if !ctx.json && (!runs.removed.is_empty() || !runs.skipped.is_empty()) {
            println!("Run state [{proj}]:");
            cmd_collab::print_run_state_sweep(&runs);
        }
        let print_skipped = |items: &[String]| {
            if !ctx.json {
                for p in items {
                    println!("in use, skipped [{proj}]: {p}");
                }
            }
        };
        if let Some(gb) = max_cache_gb {
            let rep = CacheManager::evict_lru(&repo, 3, gb * GIB)?;
            print_skipped(&rep.in_use_skipped);
            if !ctx.json {
                println!(
                    "Cache LRU [{proj}]: evicted {} entries, freed {:.2} MiB",
                    rep.evicted_cache_entries,
                    mib(rep.freed_bytes)
                );
            }
            CacheManager::sweep_orphan_work_slots(&repo, false)?;
            let orphan = CacheManager::clean_orphaned_cache_dirs(&repo, grace)?;
            if !ctx.json && orphan.removed_dirs > 0 {
                println!(
                    "Orphaned cache dirs [{proj}]: removed {} dirs, freed {:.2} MiB",
                    orphan.removed_dirs,
                    mib(orphan.freed_bytes)
                );
            }
        } else {
            let rep = CacheManager::gc_unreachable_with_grace(&repo, false, grace)?;
            print_skipped(&rep.in_use_skipped);
            if !ctx.json
                && (rep.evicted_cache_entries > 0
                    || rep.cleaned_unpacked_dirs > 0
                    || rep.removed_orphan_line_dirs > 0
                    || rep.removed_orphan_work_slots > 0)
            {
                println!(
                    "Reachable cache GC [{proj}]: evicted {} entries ({:.2} MiB pool-eligible), cleaned {} unpacked, {} orphan line dirs, {} work slots, freed {:.2} MiB",
                    rep.evicted_cache_entries,
                    mib(rep.evicted_cache_bytes),
                    rep.cleaned_unpacked_dirs,
                    rep.removed_orphan_line_dirs,
                    rep.removed_orphan_work_slots,
                    mib(rep.freed_bytes)
                );
            }
        }
    }
    let rep = Repo::gc_all_projects(&ctx.home, grace)?;
    ctx.emit_or(&rep, || {
        println!(
            "Cross-project GC: scanned {} objects, deleted {}, freed {:.2} MiB (kept {:.2} MiB)",
            rep.scanned_objects,
            rep.deleted_objects,
            mib(rep.freed_bytes),
            mib(rep.kept_bytes)
        );
        if rep.git_packs_removed > 0 {
            println!("Git import packs: removed {}", rep.git_packs_removed);
        }
        for k in &rep.git_packs_kept {
            println!("Git import pack kept, {}: {}", k.name, k.reason);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use layr_core::GlobalConfig;

    #[test]
    fn gc_stats_only_is_strictly_read_only_and_creates_no_pool_dirs() {
        let home =
            std::env::temp_dir().join(format!("layr-gc-stats-ro-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        let _ = std::fs::remove_dir_all(&home);
        let repo = Repo::init(&home, "demo").unwrap();
        let line_dir = repo.project_dir.join("lines/main");
        let obj_root = home.join("objects");
        drop(repo);
        std::fs::remove_dir_all(&obj_root).unwrap();
        assert!(!obj_root.exists());

        // 1. End-to-end CLI entrypoint (`run_cli`) for `sys gc --stats` and `sys doctor`
        // must not trigger project discovery / ObjectPool::open or create `<home>/objects`.
        let cli_gc =
            crate::Cli::try_parse_from(["layr", "--home", home.to_str().unwrap(), "-p", "demo", "sys", "gc", "--stats"]).unwrap();
        assert_eq!(crate::run_cli(cli_gc).unwrap(), 0);
        assert!(!obj_root.exists(), "CLI `sys gc --stats` must not create objects/ directories");

        let cli_doc = crate::Cli::try_parse_from(["layr", "--home", home.to_str().unwrap(), "sys", "doctor"]).unwrap();
        assert_eq!(crate::run_cli(cli_doc).unwrap(), 0);
        assert!(!obj_root.exists(), "CLI `sys doctor` must not create objects/ directories");

        // 2. Read-only cwd discovery via `CliCtx::resolve_at` inside a line dir, `runs/`, and
        // `.layr-project` marker all resolve 'demo' without creating `<home>/objects`.
        let ctx_cwd = CliCtx::resolve_at(Some(home.clone()), None, None, false, line_dir).unwrap();
        assert_eq!(ctx_cwd.project.as_deref(), Some("demo"));
        cmd_gc(&ctx_cwd, true, 0, None).unwrap();
        assert!(!obj_root.exists());

        let runs_dir = home.join("projects/demo/runs/run-1");
        std::fs::create_dir_all(&runs_dir).unwrap();
        let ctx_runs = CliCtx::resolve_at(Some(home.clone()), None, None, false, runs_dir).unwrap();
        assert_eq!(ctx_runs.project.as_deref(), Some("demo"));
        cmd_gc(&ctx_runs, true, 0, None).unwrap();
        assert!(!obj_root.exists());

        // 3. Unrelated SQLite DB under `<home>/projects/foreign/meta.sqlite` must NEVER be migrated.
        let foreign_dir = home.join("projects/foreign");
        std::fs::create_dir_all(&foreign_dir).unwrap();
        let foreign_db = foreign_dir.join("meta.sqlite");
        {
            let conn = rusqlite::Connection::open(&foreign_db).unwrap();
            conn.execute("CREATE TABLE custom_app(id INTEGER PRIMARY KEY)", []).unwrap();
        }
        let ctx_foreign = CliCtx {
            home: home.clone(),
            project: Some("foreign".into()),
            line: None,
            explicit_project: Some("foreign".into()),
            explicit_line: None,
            json: false,
            cwd: home.clone(),
        };
        cmd_gc(&ctx_foreign, true, 0, None).unwrap();
        {
            let conn = rusqlite::Connection::open(&foreign_db).unwrap();
            let uv: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
            assert_eq!(uv, 0, "unrelated SQLite DB must not be migrated by sys gc --stats");
            let has_layers: i64 =
                conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name='layers'", [], |r| r.get(0)).unwrap();
            assert_eq!(has_layers, 0, "unrelated SQLite DB must not have Layr tables created");
        }
        assert!(!obj_root.exists());

        // 4. Path-traversal project names must be rejected by Repo::open_project_db_readonly.
        assert!(Repo::open_project_db_readonly(&home, "../escape").is_err());

        // 5. Cache query errors on a valid Layr project DB must propagate (not return Ok with partial output).
        {
            let conn = rusqlite::Connection::open(home.join("projects/demo/meta.sqlite")).unwrap();
            conn.execute("DROP TABLE cache_entries", []).unwrap();
        }
        assert!(cmd_gc(&ctx_cwd, true, 0, None).is_err(), "corrupt/missing cache table must propagate error");

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn remote_add_parses_caches_policy_strictly() {
        let home =
            std::env::temp_dir().join(format!("layr-remote-caches-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let ctx = CliCtx::explicit(Some(home.clone()), None, None, true, home.clone()).unwrap();

        let mk = |name: &str, caches: &str| RemoteAddArgs {
            name: name.into(),
            url: "peer://127.0.0.1:7420".into(),
            priority: 50,
            layers: vec![],
            caches: caches.into(),
            sync: "manual".into(),
            local: false,
        };

        cmd_remote_add(&ctx, mk("r-off", "off")).unwrap();
        cmd_remote_add(&ctx, mk("r-never", "never")).unwrap();
        cmd_remote_add(&ctx, mk("r-auto", "auto")).unwrap();
        cmd_remote_add(&ctx, mk("r-ondemand", "on-demand")).unwrap();
        assert!(cmd_remote_add(&ctx, mk("r-bad", "bogus")).is_err());

        let cfg = GlobalConfig::load_or_init(&home).unwrap();
        assert_eq!(cfg.remotes["r-off"].caches, CacheSyncPolicy::Never);
        assert_eq!(cfg.remotes["r-never"].caches, CacheSyncPolicy::Never);
        assert_eq!(cfg.remotes["r-auto"].caches, CacheSyncPolicy::Auto);
        assert_eq!(cfg.remotes["r-ondemand"].caches, CacheSyncPolicy::OnDemand);
        assert!(!cfg.remotes.contains_key("r-bad"));

        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn pull_preserves_non_lazy_mount_kind() {
        let base =
            std::env::temp_dir().join(format!("layr-pull-mount-kind-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        let _ = std::fs::remove_dir_all(&base);
        let bare = base.join("origin.git");
        let seed = base.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            assert!(std::process::Command::new("git").current_dir(dir).args(args).status().unwrap().success());
        };
        assert!(std::process::Command::new("git").args(["init", "--bare", bare.to_str().unwrap()]).status().unwrap().success());
        git(&seed, &["init", "-b", "main"]);
        git(&seed, &["config", "user.name", "Test"]);
        git(&seed, &["config", "user.email", "test@example.com"]);
        std::fs::write(seed.join("a.txt"), "v1\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-m", "init"]);
        git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&seed, &["push", "-u", "origin", "main"]);

        let home = base.join("home");
        let ctx = CliCtx::explicit(Some(home.clone()), Some("demo".into()), Some("main".into()), true, base.clone()).unwrap();
        cmd_clone(&ctx, bare.to_string_lossy().into_owned(), "demo".into(), false, "origin".into(), 10).unwrap();

        // Simulate an online attached FUSE line (`.git` symlink -> `<project>/git/<storage_key>.git`).
        let repo = Repo::open(&home, "demo").unwrap();
        let line_before = repo.get_line("main").unwrap().unwrap();
        let ws = PathBuf::from(&line_before.path);
        let managed_git = repo.line_git_dir(&line_before);
        std::fs::remove_file(ws.join(".git")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&managed_git, ws.join(".git")).unwrap();
        repo.db
            .write(|tx| {
                tx.execute("UPDATE lines SET mount_kind = 'fuse', is_attached = 1 WHERE name = 'main'", [])?;
                Ok(())
            })
            .unwrap();
        drop(repo);

        std::fs::write(seed.join("a.txt"), "v2\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-m", "v2"]);
        git(&seed, &["push", "origin", "main"]);

        cmd_pull(&ctx, Some("origin".into()), false).unwrap();

        let repo = Repo::open(&home, "demo").unwrap();
        let line = repo.get_line("main").unwrap().unwrap();
        assert_eq!(line.mount_kind, "fuse", "pull must preserve mount_kind on non-lazy lines");
        assert_eq!(std::fs::read_to_string(Path::new(&line.path).join("a.txt")).unwrap(), "v2\n");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn lazy_clone_hydrates_on_pull_with_unborn_git_head() {
        let base = std::env::temp_dir().join(format!("layr-lazy-pull-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        let (home_a, home_b) = (base.join("a"), base.join("b"));
        let rt = tokio::runtime::Runtime::new().unwrap();
        GlobalConfig::load_or_init(&home_a).unwrap();
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let server_a = rt.block_on(async { PeerServer::bind(&home_a, "127.0.0.1:0", None, None).await.unwrap() });
        layr_net::register_peer_in_home(
            &home_a,
            None,
            &layr_core::PeerRecord {
                peer_id: cfg_b.peer.id.clone(),
                name: cfg_b.peer.name.clone(),
                pub_sign: cfg_b.peer.sign_public_b64.clone(),
                pub_box: cfg_b.peer.box_public_b64.clone(),
                caps: vec!["read".into(), "write".into(), "layer:main".into()],
                added_at: layr_core::now_unix(),
            },
        )
        .unwrap();
        let repo_a = Repo::init(&home_a, "demo").unwrap();
        let main_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        std::fs::write(main_a.join("hello.txt"), "hydrated\n").unwrap();
        let head = repo_a.commit("main", layr_core::CommitOptions { message: "init".into(), ..Default::default() }).unwrap()[0]
            .oid
            .clone();

        let ctx_b = CliCtx::explicit(Some(home_b.clone()), Some("demo".into()), Some("main".into()), true, base.clone()).unwrap();
        cmd_clone(&ctx_b, server_a.peer_url(), "demo".into(), true, "origin".into(), 10).unwrap();
        let repo_b = Repo::open(&home_b, "demo").unwrap();
        let line_lazy = repo_b.get_line("main").unwrap().unwrap();
        let lazy_dir = PathBuf::from(&line_lazy.path);
        assert_eq!(line_lazy.mount_kind, "lazy");
        assert!(!lazy_dir.join("hello.txt").exists());
        drop(repo_b);

        // Untouched lazy clone (unborn `.git/HEAD`) must allow `push` before hydration.
        cmd_push(&ctx_b, Some("origin".into()), vec![], false, false, false, None, None).unwrap();

        // A real non-empty native commit made inside a lazy clone must block `pull` and `push`,
        // and following the reported recovery commands must allow hydration without losing files.
        std::fs::write(lazy_dir.join("native.txt"), "keep\n").unwrap();
        assert!(std::process::Command::new("git").current_dir(&lazy_dir).args(["add", "native.txt"]).status().unwrap().success());
        let git_c = std::process::Command::new("git")
            .current_dir(&lazy_dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@e", "commit", "-m", "native on lazy"])
            .output()
            .unwrap();
        assert!(git_c.status.success());
        let pull_err = cmd_pull(&ctx_b, Some("origin".into()), false).unwrap_err().to_string();
        assert!(
            pull_err.contains("native Git HEAD")
                && pull_err.contains("git update-ref -d HEAD && git rm --cached -r --ignore-unmatch .")
                && !pull_err.contains("layr snap"),
            "pull_err={pull_err}"
        );
        assert!(
            cmd_push(&ctx_b, Some("origin".into()), vec![], false, false, false, None, None)
                .unwrap_err()
                .to_string()
                .contains("native Git HEAD")
        );
        assert!(
            std::process::Command::new("git")
                .current_dir(&lazy_dir)
                .args(["update-ref", "-d", "HEAD"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .current_dir(&lazy_dir)
                .args(["rm", "--cached", "-r", "--ignore-unmatch", "."])
                .status()
                .unwrap()
                .success()
        );

        cmd_pull(&ctx_b, Some("origin".into()), false).unwrap();
        let repo_b = Repo::open(&home_b, "demo").unwrap();
        let line_after = repo_b.get_line("main").unwrap().unwrap();
        assert_eq!(line_after.mount_kind, "native");
        assert_eq!(line_after.layer_heads.get("main").map(String::as_str), Some(head.as_str()));
        assert_eq!(std::fs::read_to_string(lazy_dir.join("hello.txt")).unwrap(), "hydrated\n");
        assert_eq!(std::fs::read_to_string(lazy_dir.join("native.txt")).unwrap(), "keep\n");

        server_a.shutdown();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn stats_reset_clears_counters_and_doctor_warns_without_creating_pool() {
        let home =
            std::env::temp_dir().join(format!("layr-stats-reset-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        let _ = std::fs::remove_dir_all(&home);
        let repo = Repo::init(&home, "demo").unwrap();
        let stats_path = repo.project_dir.join("action_cache_stats.json");
        std::fs::write(
            &stats_path,
            r#"{"hits":3,"misses":2,"remote_errors":42,"last_remote_error":"wsl (put): 503 readonly_db"}"#,
        )
        .unwrap();
        drop(repo);
        std::fs::remove_dir_all(home.join("objects")).unwrap();

        let cli_doc = crate::Cli::try_parse_from(["layr", "--home", home.to_str().unwrap(), "sys", "doctor"]).unwrap();
        assert_eq!(crate::run_cli(cli_doc).unwrap(), 0);
        assert!(!home.join("objects").exists(), "sys doctor with remote warning must remain read-only");

        let cli_reset =
            crate::Cli::try_parse_from(["layr", "--home", home.to_str().unwrap(), "-p", "demo", "cache", "stats", "--reset"])
                .unwrap();
        assert_eq!(crate::run_cli(cli_reset).unwrap(), 0);
        let after = layr_cache::ActionCache::stats(&Repo::open(&home, "demo").unwrap().db).unwrap();
        assert_eq!((after.hits, after.misses, after.remote_errors), (0, 0, 0));
        assert!(after.last_remote_error.is_none());

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn clone_warms_ondemand_peer_cache_via_read_through_cascade() {
        let base =
            std::env::temp_dir().join(format!("layr-clone-cascade-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        let (home_a, home_b) = (base.join("a"), base.join("b"));
        let repo_a = Repo::init(&home_a, "demo").unwrap();
        let main_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        std::fs::write(main_a.join("layr.toml"), "[caches.sdk]\npath = \".sdk\"\nadapter = \"exec\"\n").unwrap();
        std::fs::write(main_a.join("hello.txt"), "hi\n").unwrap();
        let head = repo_a.commit("main", layr_core::CommitOptions { message: "seed".into(), ..Default::default() }).unwrap()[0]
            .oid
            .clone();
        std::fs::create_dir_all(main_a.join(".sdk")).unwrap();
        std::fs::write(main_a.join(".sdk/marker.txt"), "cascade-ok\n").unwrap();
        let ctx_a = CliCtx { home: home_a.clone(), project: Some("demo".into()), cwd: main_a, ..Default::default() };
        assert_eq!(crate::cmd_collab::cmd_cache_save(&ctx_a, Some("sdk".into()), None, false, false).unwrap(), 0);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let pair_st = layr_net::PeerPairState::generate(300, vec![], Some("demo".into()));
        let code = pair_st.code().to_string();
        let server_a = rt.block_on(async {
            PeerServer::bind(home_a.clone(), "127.0.0.1:0", Some(std::sync::Arc::new(pair_st)), None).await.unwrap()
        });
        let url_a = format!("http://{}", server_a.local_addr());
        let _ = layr_net::pair_with_peer(&home_b, Some("demo"), &url_a, &code, vec![]).unwrap();
        // Configure peer remote with `caches = on-demand` (metadata synced, cache blobs streamed on demand).
        let mut cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let rname = cfg_b.remotes.keys().next().cloned().unwrap();
        cfg_b.remotes.get_mut(&rname).unwrap().caches = layr_core::CacheSyncPolicy::OnDemand;
        cfg_b.save(&home_b).unwrap();

        let ctx_b = CliCtx { home: home_b.clone(), cwd: base.clone(), ..Default::default() };
        cmd_clone(&ctx_b, rname, "demo".into(), false, "origin".into(), 10).unwrap();

        let repo_b = Repo::open(&home_b, "demo").unwrap();
        let main_b = PathBuf::from(repo_b.get_line("main").unwrap().unwrap().path);
        assert_eq!(repo_b.get_line("main").unwrap().unwrap().layer_heads.get("main").map(String::as_str), Some(head.as_str()));
        assert_eq!(
            std::fs::read_to_string(main_b.join(".sdk/marker.txt")).unwrap(),
            "cascade-ok\n",
            "cmd_clone must attach ReadThroughCascade so on-demand peer caches warm on clone"
        );
        server_a.shutdown();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn remote_add_preserves_credentials_on_same_url_and_remove_hints_local() {
        let home =
            std::env::temp_dir().join(format!("layr-remote-cred-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        let _ = std::fs::remove_dir_all(&home);
        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        let ctx = CliCtx { home: home.clone(), project: Some("demo".into()), cwd: main_dir, ..Default::default() };

        // Seed a global remote with peer_id & auth_token.
        let mut gcfg = GlobalConfig::load_or_init(&home).unwrap();
        gcfg.remotes.insert(
            "hub".into(),
            RemotePolicyConfig {
                url: "http://127.0.0.1:7420".into(),
                peer_id: Some("peer-abc".into()),
                auth_token: Some("tok-xyz".into()),
                ..Default::default()
            },
        );
        gcfg.save(&home).unwrap();

        // Updating policy on the SAME normalized URL (including trailing slash) preserves peer_id & auth_token.
        cmd_remote_add(
            &ctx,
            RemoteAddArgs {
                name: "hub".into(),
                url: "http://127.0.0.1:7420/".into(),
                priority: 10,
                caches: "auto".into(),
                layers: vec!["*".into()],
                sync: "continuous".into(),
                local: false,
            },
        )
        .unwrap();
        let g2 = GlobalConfig::load_or_init(&home).unwrap();
        assert_eq!(g2.remotes["hub"].peer_id.as_deref(), Some("peer-abc"));
        assert_eq!(g2.remotes["hub"].auth_token.as_deref(), Some("tok-xyz"));
        assert_eq!(g2.remotes["hub"].caches, CacheSyncPolicy::Auto);

        // Changing the URL clears old peer_id & auth_token (prevents credential leak to new host).
        cmd_remote_add(
            &ctx,
            RemoteAddArgs {
                name: "hub".into(),
                url: "http://127.0.0.1:9999".into(),
                priority: 10,
                caches: "on-demand".into(),
                layers: vec![],
                sync: "manual".into(),
                local: false,
            },
        )
        .unwrap();
        let g3 = GlobalConfig::load_or_init(&home).unwrap();
        assert!(g3.remotes["hub"].peer_id.is_none() && g3.remotes["hub"].auth_token.is_none());

        // B078: project-local remote preserves creds on same URL, non-local remove hints `--local`,
        // `--local` removes cleanly (including `--json`), and revoking the local peer ID does NOT
        // trigger automatic private-layer key rotation.
        let mut pcfg = repo.load_project_local_config().unwrap();
        pcfg.remotes.insert(
            "loconly".into(),
            RemotePolicyConfig {
                url: "http://127.0.0.1:8888".into(),
                peer_id: Some("loc-peer".into()),
                auth_token: Some("loc-tok".into()),
                ..Default::default()
            },
        );
        repo.save_repo_config(&pcfg).unwrap();
        cmd_remote_add(
            &ctx,
            RemoteAddArgs {
                name: "loconly".into(),
                url: "http://127.0.0.1:8888/".into(),
                priority: 50,
                caches: "auto".into(),
                layers: vec!["*".into()],
                sync: "manual".into(),
                local: true,
            },
        )
        .unwrap();
        let pcfg2 = repo.load_project_local_config().unwrap();
        assert_eq!(pcfg2.remotes["loconly"].peer_id.as_deref(), Some("loc-peer"));
        assert_eq!(pcfg2.remotes["loconly"].auth_token.as_deref(), Some("loc-tok"));
        let err = cmd_remote_remove(&ctx, "loconly".into(), false).unwrap_err();
        assert!(err.to_string().contains("--local"), "must hint --local: {err:#}");
        let json_ctx = CliCtx { json: true, ..ctx.clone() };
        cmd_remote_remove(&json_ctx, "loconly".into(), true).unwrap();
        assert!(!repo.load_project_local_config().unwrap().remotes.contains_key("loconly"));

        // Revoking the local peer ID must not auto-rotate private layers.
        repo.create_private_layer("priv", vec!["secret/**".into()]).unwrap();
        let key_before = repo.list_layers().unwrap().into_iter().find(|l| l.name == "priv").unwrap().key_id;
        cmd_trust_revoke(&ctx, g3.peer.id.clone(), vec![], true, vec![]).unwrap();
        let key_after = repo.list_layers().unwrap().into_iter().find(|l| l.name == "priv").unwrap().key_id;
        assert_eq!(key_before, key_after, "revoking local peer ID must not rotate private layers");

        let _ = std::fs::remove_dir_all(&home);
    }
}
