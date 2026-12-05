use crate::context::CliCtx;
use crate::host_vfs::{
    bind_host_control_server, host_health, load_host_state, save_host_state, HostStateFile,
    VfsHostState,
};
use anyhow::{anyhow, bail, Result};
use layr_cache::CacheManager;
use layr_core::{CacheSyncPolicy, GlobalConfig, RemotePolicyConfig, Repo};
use layr_net::{
    grant_caps, lazy_clone_project, list_peers, open_home_peers_db, pair_with_peer, sync_pull,
    sync_pull_git_layers, sync_push, sync_push_git_layers, sync_push_layers, sync_push_tags,
    sync_push_with_expect, PeerPairState, PeerServer,
};
use layr_run::build_remote_run_handler;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub fn cmd_peer_id(ctx: &CliCtx) -> Result<()> {
    let cfg = GlobalConfig::load_or_init(&ctx.home)?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&cfg.peer)?);
    } else {
        println!("Peer ID:   {}", cfg.peer.id);
        println!("Name:      {}", cfg.peer.name);
        println!("Pub sign:  {}", cfg.peer.sign_public_b64);
        println!("Pub box:   {}", cfg.peer.box_public_b64);
        println!("Home:      {}", ctx.home.display());
    }
    Ok(())
}

pub fn cmd_peer_serve(
    ctx: &CliCtx,
    listen: String,
    enable_pair: bool,
    pair_layers: Vec<String>,
    pair_ttl: u64,
    pair_project: Option<String>,
) -> Result<()> {
    let cfg = GlobalConfig::load_or_init(&ctx.home)?;
    let pair_state = if enable_pair {
        let proj = pair_project.or_else(|| ctx.project.clone());
        let ps = Arc::new(PeerPairState::generate(pair_ttl, pair_layers.clone(), proj));
        Some(ps)
    } else {
        None
    };

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let handler = build_remote_run_handler(ctx.home.clone());
        let server = PeerServer::bind(&ctx.home, &listen, pair_state.clone(), Some(handler)).await?;
        let addr = server.local_addr();
        println!("Layr v2 PeerServer listening on http://{addr}");
        println!("  peer: {} ({})", cfg.peer.name, cfg.peer.id);
        if let Some(ref ps) = pair_state {
            println!("  pair code: {} (valid {}s)", ps.code(), pair_ttl);
            let layer_flags: String = pair_layers
                .iter()
                .map(|l| format!(" --layer {l}"))
                .collect();
            println!(
                "  join cmd:  layr peer join http://{addr} {}{}",
                ps.code(),
                layer_flags
            );
        }
        // Write host status file so `layr2 host status` / `stop` can inspect it
        let _ = save_host_state(
            &ctx.home,
            &HostStateFile {
                pid: std::process::id(),
                listen_addr: addr.to_string(),
                control_addr: String::new(),
                vfs_backend: "peer-only".to_string(),
                uring_available: layr_vfs_fuse::fuse_uring_available(),
                started_at: layr_core::now_unix(),
            },
        );
        tokio::signal::ctrl_c().await?;
        let _ = fs::remove_file(ctx.home.join("host.json"));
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
    let db = open_home_peers_db(&ctx.home)?;
    let peers = list_peers(&db)?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&peers)?);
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

pub fn cmd_remote_add(
    ctx: &CliCtx,
    name: String,
    url: String,
    priority: u32,
    layers: Vec<String>,
    caches: String,
    local: bool,
) -> Result<()> {
    let policy = match caches.as_str() {
        "never" => CacheSyncPolicy::Never,
        "auto" => CacheSyncPolicy::Auto,
        _ => CacheSyncPolicy::OnDemand,
    };
    let final_layers = if layers.is_empty() {
        if url.starts_with("git://")
            || url.ends_with(".git")
            || url.starts_with("git@")
            || url.starts_with("https://github.com/")
        {
            vec!["main".to_string()]
        } else {
            vec!["main".to_string(), "private".to_string()]
        }
    } else {
        layers
    };
    let remote_cfg = RemotePolicyConfig {
        url: url.clone(),
        priority,
        layers: final_layers,
        caches: policy,
        peer_id: None,
        auth_token: None,
    };
    if local {
        let repo = ctx.open_repo()?;
        let mut rcfg = repo.load_repo_config()?;
        rcfg.remotes.insert(name.clone(), remote_cfg);
        repo.save_repo_config(&rcfg)?;
        println!(
            "Added project-local remote '{name}' -> {url} (priority={priority}) in project '{}'",
            repo.project
        );
        return Ok(());
    }
    let mut cfg = GlobalConfig::load_or_init(&ctx.home)?;
    cfg.remotes.insert(name.clone(), remote_cfg);
    cfg.save(&ctx.home)?;
    println!("Added remote '{name}' -> {url} (priority={priority})");
    Ok(())
}

pub fn cmd_remote_list(ctx: &CliCtx) -> Result<()> {
    let cfg = GlobalConfig::load_or_init(&ctx.home)?;
    let mut merged: std::collections::BTreeMap<String, (RemotePolicyConfig, &'static str)> =
        cfg.remotes
            .into_iter()
            .map(|(k, v)| (k, (v, "global")))
            .collect();
    if let Ok(repo) = ctx.open_repo() {
        if let Ok(rcfg) = repo.load_repo_config() {
            for (k, v) in rcfg.remotes {
                merged.insert(k, (v, "project"));
            }
        }
    }
    if ctx.json {
        let map: std::collections::BTreeMap<String, RemotePolicyConfig> =
            merged.into_iter().map(|(k, (v, _))| (k, v)).collect();
        println!("{}", serde_json::to_string_pretty(&map)?);
        return Ok(());
    }
    if merged.is_empty() {
        println!("(no remotes configured)");
        return Ok(());
    }
    let mut items: Vec<_> = merged.iter().collect();
    items.sort_by_key(|(_, (r, _))| r.priority);
    for (name, (r, scope)) in items {
        println!(
            "{:<16} [{:<7}] prio={:<3} layers={:?} caches={:?}  {}",
            name, scope, r.priority, r.layers, r.caches, r.url
        );
    }
    Ok(())
}

pub fn cmd_remote_remove(ctx: &CliCtx, name: String, local: bool) -> Result<()> {
    if local {
        let repo = ctx.open_repo()?;
        let mut rcfg = repo.load_repo_config()?;
        if rcfg.remotes.remove(&name).is_none() {
            bail!("project-local remote '{name}' not found");
        }
        repo.save_repo_config(&rcfg)?;
        println!("Removed project-local remote '{name}'");
        return Ok(());
    }
    let mut cfg = GlobalConfig::load_or_init(&ctx.home)?;
    if cfg.remotes.remove(&name).is_none() {
        bail!("remote '{name}' not found");
    }
    cfg.save(&ctx.home)?;
    println!("Removed remote '{name}'");
    Ok(())
}

fn pick_remote(ctx: &CliCtx, repo: Option<&Repo>, remote_opt: Option<String>) -> Result<String> {
    if let Some(r) = remote_opt {
        return Ok(r);
    }
    let mut merged = GlobalConfig::load_or_init(&ctx.home)?.remotes;
    if let Some(r) = repo {
        if let Ok(rcfg) = r.load_repo_config() {
            for (k, v) in rcfg.remotes {
                merged.insert(k, v);
            }
        }
    }
    if merged.contains_key("origin") {
        return Ok("origin".into());
    }
    let mut items: Vec<_> = merged.iter().collect();
    items.sort_by_key(|(_, r)| r.priority);
    items
        .first()
        .map(|(k, _)| (*k).clone())
        .ok_or_else(|| anyhow!("no remotes configured; pass a remote name or run `layr remote add`"))
}

pub fn cmd_push(
    ctx: &CliCtx,
    remote: Option<String>,
    layers: Vec<String>,
    include_caches: bool,
    tags_only: bool,
    all_remotes: bool,
    expect: Option<String>,
) -> Result<()> {
    if tags_only && expect.is_some() {
        bail!("--expect cannot be combined with --tags");
    }
    let repo = ctx.open_repo()?;
    let git_layers = repo.sync_declared_layers_from_config(None)?;
    let git_layer_names: std::collections::HashSet<String> = git_layers
        .iter()
        .filter(|l| l.remote_url.is_some())
        .map(|l| l.name.clone())
        .collect();

    // Direct push of explicit git-backed upper layers (`layr push --layer internal`) when no
    // base remote was requested.
    if !tags_only
        && !all_remotes
        && remote.is_none()
        && !layers.is_empty()
        && layers.iter().all(|l| git_layer_names.contains(l))
    {
        let gl_rep = sync_push_git_layers(&repo, Some(&layers), "main")?;
        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&gl_rep)?);
        } else {
            for (lname, oid) in &gl_rep.synced {
                println!("Pushed git layer '{lname}' -> {}", layr_core::short_oid(oid));
            }
            for lname in &gl_rep.skipped_empty {
                println!("Skipped git layer '{lname}' (no local commits)");
            }
        }
        return Ok(());
    }

    let target_remotes: Vec<String> = if all_remotes {
        let mut names_set: std::collections::BTreeSet<String> = GlobalConfig::load_or_init(&ctx.home)?
            .remotes
            .into_keys()
            .collect();
        if let Ok(rcfg) = repo.load_repo_config() {
            for k in rcfg.remotes.into_keys() {
                names_set.insert(k);
            }
        }
        let names: Vec<String> = names_set.into_iter().collect();
        if names.is_empty() {
            bail!("no remotes configured; run `layr remote add`");
        }
        names
    } else {
        vec![pick_remote(ctx, Some(&repo), remote)?]
    };

    let cache_opt = if include_caches { Some(true) } else { None };
    let mut reports = Vec::with_capacity(target_remotes.len());
    for rname in &target_remotes {
        let mut report = if tags_only {
            sync_push_tags(&repo, rname)?
        } else if let Some(ref exp) = expect {
            let layer_slice = if layers.is_empty() { None } else { Some(layers.as_slice()) };
            sync_push_with_expect(&repo, rname, layer_slice, cache_opt, Some(exp.as_str()))?
        } else if layers.is_empty() {
            sync_push(&repo, rname, cache_opt)?
        } else {
            sync_push_layers(&repo, rname, Some(&layers), cache_opt)?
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
            println!("{}", serde_json::to_string_pretty(&reports[0])?);
        } else {
            println!("{}", serde_json::to_string_pretty(&reports)?);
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
        println!("{}", serde_json::to_string_pretty(&report)?);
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

pub fn cmd_pull(ctx: &CliCtx, remote: Option<String>, include_caches: bool) -> Result<()> {
    let repo = ctx.open_repo()?;
    let rname = pick_remote(ctx, Some(&repo), remote)?;
    let cache_opt = if include_caches { Some(true) } else { None };
    let mut report = sync_pull(&repo, &rname, cache_opt)?;
    // Update active line working copy if main ref advanced cleanly (strict FF + clean working tree!)
    let line_name = ctx.active_line();
    if let Some(mut line) = repo.get_line(&line_name)? {
        if let Some(main_ref) = repo.get_ref("main", "refs/heads/main")? {
            let cur_head = line.layer_heads.get("main").cloned();
            let can_ff = match cur_head.as_deref() {
                None => true,
                Some(h) if h != main_ref.target_oid => repo.is_ancestor(h, &main_ref.target_oid)?,
                _ => false,
            };
            if can_ff {
                let st = repo.status(&line_name)?;
                let is_clean = st.changes_by_layer.values().all(|v| v.is_empty());
                if is_clean {
                    let old_heads = line.layer_heads.clone();
                    line.layer_heads.insert("main".into(), main_ref.target_oid.clone());
                    repo.sync_line_workspace_from_trees(&line, &old_heads)?;
                    repo.db.write(|tx| {
                        tx.execute(
                            "UPDATE lines SET layer_heads_json = ?1, dirty_paths_json = '[]' WHERE name = ?2",
                            rusqlite::params![serde_json::to_string(&line.layer_heads)?, line_name],
                        )?;
                        Ok(())
                    })?;
                    repo.refresh_line_git(&line_name)?;
                } else if !ctx.json {
                    eprintln!(
                        "Note: line '{line_name}' has uncommitted changes; fetched refs updated without advancing working copy."
                    );
                }
            }
        }
    }
    // Gracefully pull any authorized `visibility = "git"` stacked access layers declared in layr.toml (ADR-0009).
    let gl_rep = sync_pull_git_layers(&repo, &line_name, None, "main", true)?;
    report.synced_git_layers = gl_rep.synced.iter().map(|(l, _)| l.clone()).collect();
    report.skipped_unauthorized_layers = gl_rep.skipped_unauthorized;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "Pulled from '{rname}': {} blobs, {} git objects, {} commits, {} refs",
            report.transferred_blobs,
            report.transferred_git,
            report.synced_commits,
            report.synced_refs
        );
        if !report.synced_git_layers.is_empty() {
            println!("  git layers mounted: {}", report.synced_git_layers.join(", "));
        }
        for (lname, _reason) in &report.skipped_unauthorized_layers {
            println!(
                "  skipped unauthorized git layer '{lname}' (access denied / unreachable — mounted authorized layers only)"
            );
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
    let is_url = source.contains("://")
        || source.ends_with(".git")
        || source.starts_with('/')
        || source.starts_with("./")
        || source.starts_with("../")
        || source.starts_with("git@");
    let (rname, url_opt) = if is_url {
        (remote_name, Some(source.as_str()))
    } else {
        (source.clone(), None)
    };

    if lazy {
        let rep = lazy_clone_project(&ctx.home, &project, &rname, url_opt, priority)?;
        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&rep)?);
        } else {
            println!(
                "Lazy-cloned '{}' from '{}' ({}): {} commits, {} refs, {} layers, 0 blobs downloaded (read-through ready!)",
                rep.project,
                rep.remote,
                rep.transport,
                rep.commits_synced,
                rep.refs_synced,
                rep.layers_synced
            );
        }
        return Ok(());
    }

    let repo = Repo::open(&ctx.home, &project).or_else(|_| Repo::init(&ctx.home, &project))?;
    if let Some(url) = url_opt {
        // Save the cloned project's remote in project-local layr.toml (ADR-0009) so multiple
        // cloned projects in one LAYR_HOME never overwrite each other's `origin`!
        let mut rcfg = repo.load_repo_config().unwrap_or_default();
        let default_layers = if url.starts_with("git://")
            || url.ends_with(".git")
            || url.starts_with('/')
            || url.starts_with("./")
            || url.starts_with("git@")
            || url.starts_with("https://github.com/")
        {
            vec!["main".to_string()]
        } else {
            vec!["main".to_string(), "private".to_string()]
        };
        rcfg.remotes.insert(
            rname.clone(),
            RemotePolicyConfig {
                url: url.to_string(),
                priority,
                caches: CacheSyncPolicy::OnDemand,
                layers: default_layers,
                peer_id: None,
                auth_token: None,
            },
        );
        repo.save_repo_config(&rcfg)?;
    }
    let mut rep = sync_pull(&repo, &rname, None)?;
    if let Some(main_ref) = repo.get_ref("main", "refs/heads/main")? {
        if let Some(mut line) = repo.get_line("main")? {
            line.layer_heads.insert("main".into(), main_ref.target_oid.clone());
            repo.db.write(|tx| {
                tx.execute(
                    "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'main'",
                    rusqlite::params![serde_json::to_string(&line.layer_heads)?],
                )?;
                Ok(())
            })?;
            repo.materialize_line_layers(&line)?;
            repo.refresh_line_git("main")?;
        }
    }
    // Automatically discover & fetch any authorized `visibility = "git"` stacked access layers
    // declared in the cloned repo's `layr.toml`, gracefully skipping unauthorized layers (ADR-0009).
    let gl_rep = sync_pull_git_layers(&repo, "main", None, "main", true)?;
    rep.synced_git_layers = gl_rep.synced.iter().map(|(l, _)| l.clone()).collect();
    rep.skipped_unauthorized_layers = gl_rep.skipped_unauthorized;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        println!(
            "Cloned '{}' from '{}': {} blobs, {} git objects, {} commits, {} refs",
            project,
            rname,
            rep.transferred_blobs,
            rep.transferred_git,
            rep.synced_commits,
            rep.synced_refs
        );
        if !rep.synced_git_layers.is_empty() {
            println!("  git layers mounted: {}", rep.synced_git_layers.join(", "));
        }
        for (lname, _reason) in &rep.skipped_unauthorized_layers {
            println!(
                "  skipped unauthorized git layer '{lname}' (access denied / unreachable — mounted authorized layers only)"
            );
        }
    }
    Ok(())
}

pub fn cmd_host_start(
    ctx: &CliCtx,
    listen: String,
    autoupdate: bool,
    autoupdate_interval_secs: u64,
) -> Result<()> {
    // Thin optional OS host (`ADR-0002`, `ADR-0005`): runs live LayrFS/FUSE hub + HTTP/2 PeerServer
    // WITHOUT ever holding SQLite write locks or owning CLI transactions!
    let cfg = GlobalConfig::load_or_init(&ctx.home)?;
    let enable_autoupdate = autoupdate
        || std::env::var("LAYR_AUTOUPDATE")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let vfs_state = Arc::new(VfsHostState::new(ctx.home.clone()));
        let (control_addr, control_shutdown) = bind_host_control_server(vfs_state.clone()).await?;
        let handler = build_remote_run_handler(ctx.home.clone());
        let server = PeerServer::bind(&ctx.home, &listen, None, Some(handler)).await?;
        let peer_addr = server.local_addr();

        let state_file = HostStateFile {
            pid: std::process::id(),
            listen_addr: peer_addr.to_string(),
            control_addr: control_addr.to_string(),
            vfs_backend: vfs_state.vfs_backend.clone(),
            uring_available: layr_vfs_fuse::fuse_uring_available(),
            started_at: layr_core::now_unix(),
        };
        save_host_state(&ctx.home, &state_file)?;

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
        println!(
            "  vfs:     {} (uring={})",
            vfs_state.vfs_backend, state_file.uring_available
        );
        if enable_autoupdate {
            println!("  update:  enabled (every {}s from https://cloud.layr.ws/p/layr)", autoupdate_interval_secs.max(60));
        }

        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c().await?;
        }

        if let Some(t) = autoupdate_task {
            t.abort();
        }
        let _ = fs::remove_file(ctx.home.join("host.json"));
        let _ = control_shutdown.send(());
        let _ = vfs_state.hub.unmount_all();
        server.shutdown();
        Ok::<_, anyhow::Error>(())
    })
}

pub fn cmd_host_status(ctx: &CliCtx) -> Result<()> {
    let Some(st) = load_host_state(&ctx.home) else {
        println!("layr-host: not running (CLI operates daemonless directly on SQLite WAL)");
        return Ok(());
    };
    let live = host_health(&ctx.home);
    if ctx.json {
        println!("{}", serde_json::json!({ "state": st, "live": live }));
        return Ok(());
    }
    if let Some(h) = live {
        println!(
            "layr-host: RUNNING pid={} peer=http://{} control=http://{} vfs={} uring={} mounted={:?}",
            h.pid, st.listen_addr, st.control_addr, h.vfs_backend, h.uring_available, h.mounted_lines
        );
    } else {
        println!(
            "layr-host: pid={} peer=http://{} control=http://{} (control unreachable)",
            st.pid, st.listen_addr, st.control_addr
        );
    }
    Ok(())
}

pub fn cmd_host_stop(ctx: &CliCtx) -> Result<()> {
    let p = ctx.home.join("host.json");
    let Some(st) = load_host_state(&ctx.home) else {
        println!("layr-host: not running");
        return Ok(());
    };
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &st.pid.to_string()])
            .status();
    }
    let _ = fs::remove_file(&p);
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

    if let Some(gb) = max_cache_gb {
        for proj in Repo::list_projects(&ctx.home)? {
            if let Ok(repo) = Repo::open(&ctx.home, &proj) {
                let rep = CacheManager::evict_lru(&repo, 3usize, gb * 1024 * 1024 * 1024)?;
                println!(
                    "Cache LRU [{proj}]: evicted {} entries, freed {:.2} MiB",
                    rep.evicted_cache_entries,
                    rep.freed_bytes as f64 / (1024.0 * 1024.0)
                );
            }
        }
    }

    let rep = Repo::gc_all_projects(&ctx.home, Duration::from_secs(grace_secs))?;
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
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
