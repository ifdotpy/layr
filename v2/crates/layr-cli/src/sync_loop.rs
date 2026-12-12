//! Event-driven Continuous Sync Coordinator for `layr daemon --role local` (v2.6.0).
//!
//! Hooks directly into `FuseHub`'s shared `OverlapRegistry` via `set_dirty_listener(...)`
//! so every `LayrFS` dirty write increments `dirty_events_seen` and wakes the sync loop
//! in `O(1)` with ZERO `FSEvents` or `inotify` watchers, debounced by 2.5s and backed by
//! a configurable periodic sweep (`LAYR_SYNC_INTERVAL_SECS`, default 15s).
//!
//! Each cycle runs inside `tokio::task::spawn_blocking` so HTTP/2 peer traffic and live
//! VFS operations are never blocked, and holds ZERO long-lived SQLite write locks.

use anyhow::Result;
use layr_core::{now_unix, CommitOptions, FileChangeKind, Repo, SyncMode};
use layr_net::{effective_remotes, sync_pull, sync_push, RemoteTransport};
use layr_vfs_core::OverlapRegistry;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

const DEFAULT_SYNC_INTERVAL_SECS: u64 = 15;
const DIRTY_DEBOUNCE_MS: u64 = 2500;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SyncStatusSnapshot {
    pub enabled: bool,
    pub mode: String,
    pub last_sync_at: Option<i64>,
    pub last_error: Option<String>,
    pub cycles: u64,
    pub synced_projects: Vec<String>,
    pub dirty_events_seen: u64,
}

pub struct SyncCoordinator {
    home: PathBuf,
    status: Arc<Mutex<SyncStatusSnapshot>>,
    notify: Arc<Notify>,
    dirty_events: Arc<AtomicU64>,
}

impl SyncCoordinator {
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            status: Arc::new(Mutex::new(SyncStatusSnapshot {
                enabled: false,
                mode: "idle".to_string(),
                last_sync_at: None,
                last_error: None,
                cycles: 0,
                synced_projects: Vec::new(),
                dirty_events_seen: 0,
            })),
            notify: Arc::new(Notify::new()),
            dirty_events: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Attach an `O(1)` lock-free dirty-event callback to the shared `OverlapRegistry`.
    /// Every LayrFS dirty mutation increments `dirty_events_seen` and wakes the sync loop
    /// without any OS `FSEvents`/`inotify` watcher.
    pub fn attach_overlap_registry(&self, registry: &Arc<OverlapRegistry>) {
        let dirty = self.dirty_events.clone();
        let notify = self.notify.clone();
        registry.set_dirty_listener(Some(Arc::new(move |_line, _path, _seq| {
            dirty.fetch_add(1, Ordering::Relaxed);
            notify.notify_one();
        })));
    }

    /// Return the latest status snapshot for `/_host/health` and `layr daemon status`.
    pub fn snapshot(&self) -> SyncStatusSnapshot {
        let mut snap = self
            .status
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        snap.dirty_events_seen = self.dirty_events.load(Ordering::Relaxed);
        snap
    }

    /// Spawn the background Tokio sync task.
    ///
    /// Runs an initial cycle on startup to discover continuous peer remotes immediately,
    /// then waits on either a VFS dirty notification (debounced 2.5s) or the periodic
    /// interval (`LAYR_SYNC_INTERVAL_SECS`, default 15s).
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        let interval_secs = std::env::var("LAYR_SYNC_INTERVAL_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_SYNC_INTERVAL_SECS);
        let interval = Duration::from_secs(interval_secs);
        let debounce = Duration::from_millis(DIRTY_DEBOUNCE_MS);

        tokio::spawn(async move {
            // Initial scan so `/_host/health` reflects configured continuous projects immediately.
            let initial = self.clone();
            let _ = tokio::task::spawn_blocking(move || initial.run_cycle_blocking()).await;

            loop {
                let woken_by_dirty = tokio::select! {
                    _ = self.notify.notified() => true,
                    _ = tokio::time::sleep(interval) => false,
                };
                if woken_by_dirty {
                    // Coalesce bursty VFS writes over a 2.5s debounce window.
                    tokio::time::sleep(debounce).await;
                }
                let coord = self.clone();
                let _ = tokio::task::spawn_blocking(move || coord.run_cycle_blocking()).await;
            }
        })
    }

    /// Execute one complete continuous-sync pass synchronously (called inside `spawn_blocking`).
    pub fn run_cycle_blocking(&self) -> SyncStatusSnapshot {
        let projects = Repo::list_projects(&self.home).unwrap_or_default();
        let mut synced_projects: Vec<String> = Vec::new();
        let mut last_error: Option<String> = None;

        for proj in projects {
            let Ok(repo) = Repo::open(&self.home, &proj) else {
                continue;
            };
            let (_cfg, remotes) = effective_remotes(&repo);
            let continuous_peer_remotes: Vec<String> = remotes
                .into_iter()
                .filter(|(_, policy)| {
                    policy.sync == SyncMode::Continuous
                        && matches!(
                            RemoteTransport::parse(&policy.url),
                            Ok(RemoteTransport::Peer { .. })
                        )
                })
                .map(|(name, _)| name)
                .collect();

            if continuous_peer_remotes.is_empty() {
                continue;
            }
            synced_projects.push(proj.clone());

            // 1. Auto-snap layers marked `auto_snap = true` on `main` when clean & non-conflicting.
            if let Err(e) = auto_snap_eligible_layers(&repo) {
                last_error = Some(format!("{proj}: auto-snap failed: {e}"));
            }

            // 2 & 3. Sync with each continuous peer remote safely without overwriting dirty edits
            //        or rewinding ahead commits.
            for rname in &continuous_peer_remotes {
                if let Err(e) = sync_project_with_continuous_remote(&repo, rname) {
                    last_error = Some(format!("{proj}/{rname}: {e}"));
                }
            }
        }

        let enabled = !synced_projects.is_empty();
        let dirty_seen = self.dirty_events.load(Ordering::Relaxed);
        let now = now_unix();

        let mut guard = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.enabled = enabled;
        guard.mode = if enabled {
            "continuous".to_string()
        } else {
            "idle".to_string()
        };
        guard.synced_projects = synced_projects;
        guard.cycles = guard.cycles.saturating_add(1);
        guard.last_sync_at = Some(now);
        guard.last_error = last_error;
        guard.dirty_events_seen = dirty_seen;
        guard.clone()
    }
}

/// Commit clean, non-conflicting dirty files on `main` for any layer declaring `auto_snap = true`.
fn auto_snap_eligible_layers(repo: &Repo) -> Result<()> {
    let rcfg = repo.load_repo_config().unwrap_or_default();
    let auto_layers: Vec<String> = rcfg
        .layers
        .iter()
        .filter(|(_, decl)| decl.auto_snap)
        .map(|(name, _)| name.clone())
        .collect();
    if auto_layers.is_empty() {
        return Ok(());
    }

    let Some(main_line) = repo.get_line("main")? else {
        return Ok(());
    };
    if !Path::new(&main_line.path).is_dir() {
        return Ok(());
    }

    let st = repo.status("main")?;
    for layer_name in auto_layers {
        let Some(entries) = st.changes_by_layer.get(&layer_name) else {
            continue;
        };
        if entries.is_empty() {
            continue;
        }
        let has_conflict_or_overlap = entries.iter().any(|e| {
            e.kind == FileChangeKind::Conflicted || st.overlaps.contains_key(&e.path)
        });
        if has_conflict_or_overlap {
            continue;
        }
        repo.commit(
            "main",
            CommitOptions {
                message: "auto-snap: continuous sync".to_string(),
                layer: Some(layer_name),
                ..Default::default()
            },
        )?;
    }
    Ok(())
}

/// Perform bidirectional continuous sync for one project + one `peer://` remote:
/// - Pulls new commits/layers first (treating remote 404 "project not found" as empty remote),
///   never rewinding ahead local refs and fast-forwarding ONLY clean local lines.
/// - Pushes committed refs/objects for the remote's allowed layers to the continuous peer remote.
fn sync_project_with_continuous_remote(repo: &Repo, remote_name: &str) -> Result<()> {
    let mut remote_missing_project = false;
    match sync_pull(repo, remote_name, None) {
        Ok(_) => {
            let _ = fast_forward_clean_lines(repo);
        }
        Err(e) => {
            let msg = format!("{e:#}");
            if is_project_not_found_error(&msg) {
                remote_missing_project = true;
            } else {
                // Offline / unreachable / auth failure — record gracefully and skip push.
                return Err(e);
            }
        }
    }

    // Push committed refs/objects for the remote's allowed layers.
    // (When `remote_missing_project` is true, this bootstraps the project on the peer.)
    let has_local_refs = !repo.list_refs(None, None).unwrap_or_default().is_empty();
    if has_local_refs || !remote_missing_project {
        sync_push(repo, remote_name, None)?;
    }

    Ok(())
}

fn is_project_not_found_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("404") && lower.contains("not found")
}

/// Fast-forward ONLY clean local lines whose tracked refs advanced cleanly.
/// Never overwrites dirty local edits on any line.
fn fast_forward_clean_lines(repo: &Repo) -> Result<()> {
    let lines = repo.list_lines()?;
    let layers = repo.list_layers()?;
    let unlocked = repo.layer_keys().unwrap_or_default();

    for mut line in lines {
        let line_path = Path::new(&line.path);
        let is_lazy = line.mount_kind == "lazy";

        // Skip lines with uncommitted edits (never overwrite dirty local work!).
        if !is_lazy && line_path.is_dir() {
            let Ok(st) = repo.status(&line.name) else {
                continue;
            };
            let is_clean = st.changes_by_layer.values().all(|v| v.is_empty());
            if !is_clean {
                continue;
            }
        }

        let old_heads = line.layer_heads.clone();
        let mut changed = false;

        // 1. Check `main` head fast-forward for `main` line (or lines tracking `refs/heads/main`).
        if line.name == "main" || line.attached_ref.as_deref() == Some("refs/heads/main") {
            if let Some(main_ref) = repo.get_ref("main", "refs/heads/main")? {
                let cur_head = line.layer_heads.get("main").map(String::as_str);
                let can_ff = match cur_head {
                    None => true,
                    Some(h) if h != main_ref.target_oid => {
                        repo.is_ancestor(h, &main_ref.target_oid).unwrap_or(false)
                    }
                    _ => false,
                };
                if can_ff {
                    line.layer_heads
                        .insert("main".to_string(), main_ref.target_oid);
                    changed = true;
                }
            }
        }

        // 2. Check upper layers (private, asset, git) fast-forward.
        for layer in &layers {
            if layer.name == "main" {
                continue;
            }
            if layer.visibility.is_encrypted() && !unlocked.contains_key(&layer.name) {
                continue;
            }
            let ref_name = format!("refs/layers/{}/heads/main", layer.name);
            if let Some(layer_ref) = repo.get_ref(&layer.name, &ref_name)? {
                let cur_head = line.layer_heads.get(&layer.name).map(String::as_str);
                let can_ff = match cur_head {
                    None => true,
                    Some(h) if h != layer_ref.target_oid => {
                        repo.is_ancestor(h, &layer_ref.target_oid).unwrap_or(false)
                    }
                    _ => false,
                };
                if can_ff && repo.is_layer_head_readable(&layer.name, &layer_ref.target_oid) {
                    line.layer_heads
                        .insert(layer.name.clone(), layer_ref.target_oid);
                    changed = true;
                }
            }
        }

        if changed {
            if !is_lazy && line_path.is_dir() {
                repo.sync_line_workspace_from_trees(&line, &old_heads)?;
            }
            repo.db.write(|tx| {
                tx.execute(
                    "UPDATE lines SET layer_heads_json = ?1, dirty_paths_json = '[]' WHERE name = ?2",
                    rusqlite::params![serde_json::to_string(&line.layer_heads)?, line.name],
                )?;
                Ok(())
            })?;
            if !is_lazy && line_path.is_dir() {
                let _ = repo.refresh_line_git(&line.name);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use layr_core::{CacheSyncPolicy, GlobalConfig, PeerRecord, RemotePolicyConfig};
    use layr_net::{register_peer_in_home, PeerServer};
    use std::fs;

    fn tmp_home(label: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "layr-sync-loop-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn sync_coordinator_auto_snaps_pushes_pulls_and_protects_dirty_lines() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let home_a = tmp_home("a");
        let home_b = tmp_home("b");

        let cfg_a = GlobalConfig::load_or_init(&home_a).unwrap();
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();

        // Start a live PeerServer on peer B.
        let server_b = rt.block_on(async {
            PeerServer::bind(&home_b, "127.0.0.1:0", None, None)
                .await
                .unwrap()
        });
        let peer_b_url = server_b.peer_url();

        // Register peer A on peer B with full layer access.
        let peer_a_rec = PeerRecord {
            peer_id: cfg_a.peer.id.clone(),
            name: cfg_a.peer.name.clone(),
            pub_sign: cfg_a.peer.sign_public_b64.clone(),
            pub_box: cfg_a.peer.box_public_b64.clone(),
            caps: vec![
                "read".into(),
                "write".into(),
                "layer:main".into(),
                "layer:assets".into(),
            ],
            added_at: now_unix(),
        };
        register_peer_in_home(&home_b, None, &peer_a_rec).unwrap();

        // Create project on peer A with an `asset` layer having `auto_snap = true` and a
        // continuous peer remote pointing to peer B.
        let repo_a = Repo::init(&home_a, "demo").unwrap();
        let main_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        fs::write(main_a.join("README.md"), "# Demo\n").unwrap();
        repo_a
            .commit(
                "main",
                CommitOptions {
                    message: "initial".into(),
                    ..Default::default()
                },
            )
            .unwrap();

        repo_a
            .create_asset_layer("assets", vec!["assets/**".into()], Some(10))
            .unwrap();
        // Grant asset layer key to peer B so peer B can also decrypt it.
        let b_box = layr_net::decode_box_public(&cfg_b.peer.box_public_b64).unwrap();
        repo_a
            .grant_layer_to_peer("assets", &cfg_b.peer.id, &b_box)
            .unwrap();

        let mut rcfg_a = repo_a.load_repo_config().unwrap();
        rcfg_a.layers.get_mut("assets").unwrap().auto_snap = true;
        rcfg_a.remotes.insert(
            "peer-b".into(),
            RemotePolicyConfig {
                url: peer_b_url.clone(),
                priority: 10,
                caches: CacheSyncPolicy::OnDemand,
                layers: vec!["main".into(), "assets".into()],
                peer_id: Some(cfg_b.peer.id.clone()),
                auth_token: None,
                sync: SyncMode::Continuous,
            },
        );
        repo_a.save_repo_config(&rcfg_a).unwrap();
        // Commit `layr.toml` so `main` starts clean before dirty/clean fast-forward assertions.
        repo_a
            .commit(
                "main",
                CommitOptions {
                    message: "configure continuous sync & auto-snap asset layer".into(),
                    layer: Some("main".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        // Write a dirty file into the auto-snap asset layer.
        fs::create_dir_all(main_a.join("assets")).unwrap();
        fs::write(main_a.join("assets/hero.bin"), b"HERO-V1").unwrap();

        // Attach OverlapRegistry listener and verify O(1) dirty counter increment.
        let reg = Arc::new(OverlapRegistry::new());
        let coord_a = SyncCoordinator::new(home_a.clone());
        coord_a.attach_overlap_registry(&reg);
        reg.mark_dirty("demo/main", "assets/hero.bin");
        assert_eq!(coord_a.snapshot().dirty_events_seen, 1);

        // Run one sync cycle on peer A:
        // 1. Auto-snaps `assets/hero.bin` into `assets` layer.
        // 2. Pushes `main` and `assets` to peer B.
        let snap1 = coord_a.run_cycle_blocking();
        assert!(snap1.enabled, "continuous remote should enable sync");
        assert_eq!(snap1.mode, "continuous");
        assert_eq!(snap1.cycles, 1);
        assert_eq!(snap1.synced_projects, vec!["demo".to_string()]);
        assert!(snap1.last_error.is_none(), "unexpected error: {:?}", snap1.last_error);
        assert!(snap1.last_sync_at.is_some());

        // Verify auto-snap cleared dirty files in `assets` on peer A.
        let st_a = repo_a.status("main").unwrap();
        assert!(
            st_a.changes_by_layer.get("assets").is_none(),
            "assets layer should be clean after auto-snap"
        );

        // Verify peer B received both `main` and encrypted `assets` refs!
        let repo_b = Repo::open(&home_b, "demo").unwrap();
        assert!(repo_b.get_ref("main", "refs/heads/main").unwrap().is_some());
        let asset_ref_b = repo_b
            .get_ref("assets", "refs/layers/assets/heads/main")
            .unwrap();
        assert!(asset_ref_b.is_some(), "peer B should receive auto-snapped asset layer ref");

        // Now advance `main` on peer B, then verify peer A fast-forwards when clean
        // AND preserves dirty edits when dirty!
        let main_b_line = repo_b.get_line("main").unwrap().unwrap();
        let main_b_oid = repo_b.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid;
        let mut updated_b_line = main_b_line.clone();
        updated_b_line.layer_heads.insert("main".into(), main_b_oid);
        repo_b.materialize_line_layers(&updated_b_line).unwrap();
        repo_b
            .db
            .write(|tx| {
                tx.execute(
                    "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'main'",
                    rusqlite::params![serde_json::to_string(&updated_b_line.layer_heads)?],
                )?;
                Ok(())
            })
            .unwrap();
        let main_b_dir = PathBuf::from(&updated_b_line.path);
        fs::write(main_b_dir.join("FROM_B.txt"), "hello from peer B\n").unwrap();
        repo_b
            .commit(
                "main",
                CommitOptions {
                    message: "from peer B".into(),
                    ..Default::default()
                },
            )
            .unwrap();

        // First make `main` on peer A dirty -> sync cycle must NOT overwrite peer A's dirty file!
        fs::write(main_a.join("README.md"), "# Local dirty edit\n").unwrap();
        let snap2 = coord_a.run_cycle_blocking();
        assert!(snap2.last_error.is_none(), "unexpected error: {:?}", snap2.last_error);
        assert_eq!(
            fs::read_to_string(main_a.join("README.md")).unwrap(),
            "# Local dirty edit\n"
        );
        assert!(
            !main_a.join("FROM_B.txt").exists(),
            "dirty line must not be overwritten during continuous sync pull"
        );

        // Now restore `README.md` so peer A's `main` is clean -> next sync cycle fast-forwards!
        fs::write(main_a.join("README.md"), "# Demo\n").unwrap();
        let snap3 = coord_a.run_cycle_blocking();
        assert!(snap3.last_error.is_none(), "unexpected error: {:?}", snap3.last_error);
        assert_eq!(
            fs::read_to_string(main_a.join("FROM_B.txt")).unwrap(),
            "hello from peer B\n"
        );

        // Finally shut down peer B and verify offline error is captured gracefully without panicking.
        server_b.shutdown();
        let snap4 = coord_a.run_cycle_blocking();
        assert_eq!(snap4.cycles, 4);
        assert!(snap4.last_error.is_some(), "offline remote should record last_error");

        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
    }
}
