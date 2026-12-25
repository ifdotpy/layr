//! Event-driven Continuous Sync Coordinator for `layr daemon --role local` (v2.6.0).
//!
//! Hooks directly into `FuseHub`'s shared `OverlapRegistry` via `set_dirty_listener(...)`
//! so every `LayrFS` dirty write increments `dirty_events_seen` and wakes the sync loop
//! in `O(1)` with ZERO `FSEvents` or `inotify` watchers, debounced by 2.5s and backed by
//! a configurable periodic sweep (`LAYR_SYNC_INTERVAL_SECS`, default 15s).
//!
//! Each cycle runs inside `tokio::task::spawn_blocking` so HTTP/2 peer traffic and live
//! VFS operations are never blocked, and holds ZERO long-lived SQLite write locks.
//!
//! Incremental exchange: per project and remote, the coordinator keeps the peer's `/meta`
//! ETag and the digest of the last successful push. A pull sends the ETag, and a 304 skips
//! the download and the apply. A push is skipped while the local push snapshot has the
//! same digest. Every `FULL_EXCHANGE_SECS` one pair does a full exchange again. Peers that
//! send no ETag get a full pull every cycle, as before.

use anyhow::Result;
use layr_core::{now_unix, CommitOptions, FileChangeKind, Repo, SyncMode};
use layr_net::{effective_remotes, push_snapshot_digest, sync_pull_if_changed, sync_push_with_options, PullOutcome, RemoteTransport};
use layr_vfs_core::OverlapRegistry;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const DEFAULT_SYNC_INTERVAL_SECS: u64 = 15;
const DIRTY_DEBOUNCE_MS: u64 = 2500;
/// A pair that skipped its exchange does a full one again after this time. It repairs a
/// peer that lost data while its `/meta` reply stayed the same.
const FULL_EXCHANGE_SECS: u64 = 600;
/// Set to `1` to print one line per cycle with the exchange counts on stderr.
const SYNC_DEBUG_ENV: &str = "LAYR_SYNC_DEBUG";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SyncStatusSnapshot {
    pub enabled: bool,
    pub mode: String,
    pub last_sync_at: Option<i64>,
    pub last_error: Option<String>,
    pub cycles: u64,
    pub synced_projects: Vec<String>,
    pub dirty_events_seen: u64,
    /// Exchange counts of the last cycle, per project and continuous remote.
    #[serde(default)]
    pub last_cycle: CycleCounts,
    /// The same counts, summed over all cycles since the daemon started.
    #[serde(default)]
    pub totals: CycleCounts,
}

/// What one cycle did per (project, continuous remote) pair.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CycleCounts {
    /// Pairs in the cycle.
    pub pairs: u64,
    /// Pairs that skipped both the pull (304) and the push (same digest).
    pub unchanged: u64,
    /// Pairs that downloaded and applied the peer's metadata.
    pub pulled: u64,
    /// Pairs that pushed.
    pub pushed: u64,
    /// Pairs that failed.
    pub failed: u64,
}

impl CycleCounts {
    fn add(&mut self, other: &CycleCounts) {
        self.pairs += other.pairs;
        self.unchanged += other.unchanged;
        self.pulled += other.pulled;
        self.pushed += other.pushed;
        self.failed += other.failed;
    }
}

/// Incremental state of one (project, remote) pair. It lives only in memory, so a daemon
/// restart starts with one full exchange per pair.
#[derive(Default)]
struct PairState {
    url: String,
    meta_etag: Option<String>,
    push_digest: Option<String>,
    last_full: Option<Instant>,
}

/// What [`sync_project_with_continuous_remote`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Exchange {
    pulled: bool,
    pushed: bool,
}

pub struct SyncCoordinator {
    home: PathBuf,
    status: Arc<Mutex<SyncStatusSnapshot>>,
    notify: Arc<Notify>,
    dirty_events: Arc<AtomicU64>,
    pairs: Mutex<HashMap<(String, String), PairState>>,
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
                last_cycle: CycleCounts::default(),
                totals: CycleCounts::default(),
            })),
            notify: Arc::new(Notify::new()),
            dirty_events: Arc::new(AtomicU64::new(0)),
            pairs: Mutex::new(HashMap::new()),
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
        let mut counts = CycleCounts::default();
        let mut pairs = self.pairs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut seen: Vec<(String, String)> = Vec::new();

        for proj in projects {
            let Ok(repo) = Repo::open(&self.home, &proj) else {
                continue;
            };
            let (_cfg, remotes) = effective_remotes(&repo);
            let continuous_peer_remotes: Vec<(String, String)> = remotes
                .into_iter()
                .filter(|(_, policy)| {
                    policy.sync == SyncMode::Continuous
                        && matches!(
                            RemoteTransport::parse(&policy.url),
                            Ok(RemoteTransport::Peer { .. })
                        )
                })
                .map(|(name, policy)| (name, policy.url))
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
            for (rname, url) in &continuous_peer_remotes {
                let key = (proj.clone(), rname.clone());
                let state = pairs.entry(key.clone()).or_default();
                if state.url != *url {
                    *state = PairState { url: url.clone(), ..PairState::default() };
                }
                seen.push(key);
                counts.pairs += 1;
                match sync_project_with_continuous_remote(&repo, rname, state) {
                    Ok(ex) => {
                        counts.pulled += u64::from(ex.pulled);
                        counts.pushed += u64::from(ex.pushed);
                        counts.unchanged += u64::from(!ex.pulled && !ex.pushed);
                    }
                    Err(e) => {
                        counts.failed += 1;
                        last_error = Some(format!("{proj}/{rname}: {e}"));
                    }
                }
            }
        }
        // Forget pairs whose project or remote is gone.
        pairs.retain(|key, _| seen.contains(key));
        drop(pairs);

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
        guard.totals.add(&counts);
        guard.last_cycle = counts;
        if std::env::var(SYNC_DEBUG_ENV).is_ok_and(|v| v == "1") {
            let c = &guard.last_cycle;
            eprintln!(
                "layr sync: cycle {}: {} pairs, {} unchanged, {} pulled, {} pushed, {} failed",
                guard.cycles, c.pairs, c.unchanged, c.pulled, c.pushed, c.failed
            );
        }
        guard.clone()
    }
}

/// Commit clean, non-conflicting dirty files on `main` for any layer declaring `auto_snap = true`.
fn auto_snap_eligible_layers(repo: &Repo) -> Result<()> {
    let rcfg = repo.load_repo_config().unwrap_or_default();
    let auto_layers: Vec<String> = rcfg.layers.iter().filter(|(_, d)| d.auto_snap).map(|(n, _)| n.clone()).collect();
    if auto_layers.is_empty() { return Ok(()); }
    let Some(main_line) = repo.get_line("main")? else { return Ok(()); };
    if !Path::new(&main_line.path).is_dir() { return Ok(()); }
    let st = repo.status("main")?;
    if st.git_head_warning.is_some() { return Ok(()); }
    for layer_name in auto_layers {
        let Some(entries) = st.changes_by_layer.get(&layer_name) else { continue; };
        if entries.is_empty() || entries.iter().any(|e| e.kind == FileChangeKind::Conflicted || st.overlaps.contains_key(&e.path)) {
            continue;
        }
        let _ws_lock = repo.lock_line_workspace("main")?;
        if repo.get_line("main")?.is_none_or(|l| repo.check_line_git_head_synced(&l).is_err()) { return Ok(()); }
        repo.commit_unlocked("main", CommitOptions { message: "auto-snap: continuous sync".into(), layer: Some(layer_name), require_git_head_synced: true, ..Default::default() })?;
        drop(_ws_lock);
        repo.sync_main_mirrors();
    }
    Ok(())
}

// A drifted `main` fails the cycle; any other drifted line only holds its own ref back.
fn held_lines(repo: &Repo, checks_main: bool) -> Result<BTreeMap<String, String>> {
    let mut held = BTreeMap::new();
    for l in if checks_main { repo.list_lines()? } else { Vec::new() } {
        let name = l.name.clone();
        if let Err(e) = crate::cmd_net::check_line_record_synced(repo, l) {
            if name == layr_core::MAIN_LAYER { return Err(e); }
            held.insert(name, format!("{e:#}"));
        }
    }
    Ok(held)
}

/// Perform bidirectional continuous sync for one project + one `peer://` remote:
/// - Pulls new commits/layers first (treating remote 404 "project not found" as empty remote),
///   never rewinding ahead local refs and fast-forwarding ONLY clean local lines.
///   With a known ETag, a 304 reply skips the download and the apply.
/// - Pushes committed refs/objects for the remote's allowed layers to the continuous peer
///   remote, unless the push snapshot has the digest of the last successful push.
/// - When `FULL_EXCHANGE_SECS` have passed since the last full exchange, both steps run
///   without the ETag and the digest.
fn sync_project_with_continuous_remote(repo: &Repo, remote_name: &str, state: &mut PairState) -> Result<Exchange> {
    let checks_main = layr_net::resolve_remote_policy(repo, remote_name).ok().is_some_and(|(_, p)| {
        let a = layr_net::compute_allowed_layers(&p, None);
        a.contains("*") || a.contains(layr_core::MAIN_LAYER)
    });
    held_lines(repo, checks_main)?;
    let full = state.last_full.is_none_or(|t| t.elapsed() >= Duration::from_secs(FULL_EXCHANGE_SECS));
    let mut ex = Exchange::default();
    let mut remote_missing_project = false;
    let etag = if full { None } else { state.meta_etag.clone() };
    match sync_pull_if_changed(repo, remote_name, None, etag.as_deref()) {
        Ok(outcome) => {
            if let PullOutcome::Pulled { etag, .. } = outcome {
                ex.pulled = true;
                state.meta_etag = etag;
            }
            // Also after a 304: a line that was dirty in the last cycle may be clean now.
            let _ = fast_forward_clean_lines(repo);
        }
        Err(e) => {
            state.meta_etag = None;
            let msg = format!("{e:#}");
            if is_project_not_found_error(&msg) {
                remote_missing_project = true;
                ex.pulled = true;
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
        // Lines drift or recover during the pull: decide after it, and digest exactly what is pushed.
        let held_why = held_lines(repo, checks_main)?;
        let held: BTreeSet<String> = held_why.keys().cloned().collect();
        // A digest error only costs the skip: push as before.
        let digest = push_snapshot_digest(repo, remote_name, &held).ok();
        let same = !full && digest.is_some() && digest == state.push_digest;
        if !same {
            for (line, why) in &held_why { eprintln!("layr sync: not pushing line '{line}' to '{remote_name}': {why}"); }
            state.push_digest = None;
            sync_push_with_options(repo, remote_name, None, None, None, None, &held)?;
            state.push_digest = digest;
            ex.pushed = true;
        }
    }
    if full {
        state.last_full = Some(Instant::now());
    }

    Ok(ex)
}

fn is_project_not_found_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("404") && lower.contains("not found")
}

/// Fast-forward ONLY clean local lines whose tracked refs advanced cleanly.
/// Never overwrites dirty local edits on any line.
fn fast_forward_clean_lines(repo: &Repo) -> Result<()> {
    let (lines, layers, unlocked) = (repo.list_lines()?, repo.list_layers()?, repo.layer_keys().unwrap_or_default());
    for line in lines {
        let (line_path, is_lazy) = (Path::new(&line.path), line.mount_kind == "lazy");
        if line.pending_workspace_op && repo.repair_pending_workspace(&line.name).is_err() { continue; }
        let mut new_heads = line.layer_heads.clone();
        let mut try_ff = |layer: &str, ref_name: &str, check_readable: bool| -> Result<()> {
            let Some(r) = repo.get_ref(layer, ref_name)? else { return Ok(()); };
            let can_ff = match line.layer_heads.get(layer).map(String::as_str) {
                None => true,
                Some(h) if h != r.target_oid => repo.is_ancestor(h, &r.target_oid).unwrap_or(false),
                _ => false,
            };
            if can_ff && (!check_readable || repo.is_layer_head_readable(layer, &r.target_oid)) {
                new_heads.insert(layer.to_owned(), r.target_oid);
            }
            Ok(())
        };
        if line.name == "main" || line.attached_ref.as_deref() == Some("refs/heads/main") {
            try_ff("main", "refs/heads/main", false)?;
        }
        for layer in &layers {
            if layer.name != "main" && (!layer.visibility.is_encrypted() || unlocked.contains_key(&layer.name)) {
                try_ff(&layer.name, &format!("refs/layers/{}/heads/main", layer.name), true)?;
            }
        }
        if new_heads != line.layer_heads {
            let _ws_lock = repo.lock_line_workspace(&line.name)?;
            if !is_lazy && repo.repair_pending_workspace_unlocked(&line.name).is_err() { continue; }
            let Some(mut cur) = repo.get_line(&line.name)? else { continue; };
            if cur.layer_heads != line.layer_heads || cur.mount_kind != line.mount_kind { continue; }
            // Skip lines with uncommitted edits or drifted native Git HEAD (never overwrite local work!).
            if repo.check_line_git_head_synced(&cur).is_err()
                || (!is_lazy && line_path.is_dir() && !repo.workspace_changes_unlocked(&cur).is_ok_and(|c| c.values().all(Vec::is_empty)))
            {
                continue;
            }
            let old_heads = std::mem::replace(&mut cur.layer_heads, new_heads);
            repo.advance_clean_line_unlocked(&cur, &old_heads, !is_lazy && line_path.is_dir())?;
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
    fn fast_forward_retries_git_without_another_remote_move() -> Result<()> {
        retry_fast_forward(false)
    }

    #[test]
    fn continuous_sync_recovers_main_after_transient_lock() -> Result<()> {
        retry_fast_forward(true)
    }

    fn retry_fast_forward(check_held: bool) -> Result<()> {
        let home = tmp_home("ff-index");
        let repo = Repo::init(&home, "demo")?;
        let main = repo.project_dir.join("lines/main");
        fs::write(main.join("file"), "base")?;
        repo.commit("main", CommitOptions { message: "base".into(), ..Default::default() })?;
        let sibling = repo.line_new("other", None, None)?;
        fs::write(Path::new(&sibling.path).join("file"), "next")?;
        let tip = repo.commit("other", CommitOptions { message: "next".into(), ..Default::default() })?[0].oid.clone();
        repo.set_ref("main", "refs/heads/main", &tip, false)?;
        let lock = layr_core::resolve_line_git_dir(&main)?.join("index.lock");
        fs::write(&lock, "busy")?;
        assert!(fast_forward_clean_lines(&repo).is_err());
        assert!(repo.has_pending_workspace_op("main")?);
        if check_held { assert!(held_lines(&repo, true).is_err()); }
        fs::remove_file(lock)?;
        fs::write(main.join("file"), "later")?;
        if check_held {
            assert!(held_lines(&repo, true)?.is_empty());
            assert!(!repo.has_pending_workspace_op("main")?);
        }
        fast_forward_clean_lines(&repo)?;
        assert!(!repo.has_pending_workspace_op("main")?);
        repo.check_line_git_head_synced(&repo.get_line("main")?.unwrap())?;
        assert_eq!(fs::read_to_string(main.join("file"))?, "later");
        fs::remove_dir_all(home)?;
        Ok(())
    }

    #[test]
    fn incremental_cycles_skip_unchanged_pairs() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (home_a, home_b) = (tmp_home("inc-a"), tmp_home("inc-b"));
        let cfg_a = GlobalConfig::load_or_init(&home_a).unwrap();
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let server_b = rt.block_on(async { PeerServer::bind(&home_b, "127.0.0.1:0", None, None).await.unwrap() });
        register_peer_in_home(&home_b, None, &PeerRecord {
            peer_id: cfg_a.peer.id.clone(), name: cfg_a.peer.name.clone(),
            pub_sign: cfg_a.peer.sign_public_b64.clone(), pub_box: cfg_a.peer.box_public_b64.clone(),
            caps: vec!["read".into(), "write".into(), "layer:main".into()], added_at: now_unix(),
        }).unwrap();

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        let main_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        let commit = |repo: &Repo, dir: &Path, file: &str, msg: &str| {
            fs::write(dir.join(file), msg).unwrap();
            repo.commit("main", CommitOptions { message: msg.into(), ..Default::default() }).unwrap();
        };
        let mut rcfg = repo_a.load_repo_config().unwrap();
        rcfg.remotes.insert("peer-b".into(), RemotePolicyConfig {
            url: server_b.peer_url(), priority: 10, caches: CacheSyncPolicy::OnDemand, layers: vec!["main".into()],
            peer_id: Some(cfg_b.peer.id.clone()), auth_token: None, sync: SyncMode::Continuous,
        });
        repo_a.save_repo_config(&rcfg).unwrap();
        commit(&repo_a, &main_a, "README.md", "initial");

        let coord = SyncCoordinator::new(home_a.clone());
        let cycle = || {
            let snap = coord.run_cycle_blocking();
            assert!(snap.last_error.is_none(), "{:?}", snap.last_error);
            let c = snap.last_cycle;
            (c.pairs, c.unchanged, c.pulled, c.pushed, c.failed)
        };
        // 1: B has no project yet (404), so A bootstraps it with a push.
        assert_eq!(cycle(), (1, 0, 1, 1, 0));
        // 2: B's meta changed by that push, so A pulls once. Its own snapshot is the same: no push.
        assert_eq!(cycle(), (1, 0, 1, 0, 0));
        // 3 and 4: nothing changed on either side.
        assert_eq!(cycle(), (1, 1, 0, 0, 0));
        assert_eq!(cycle(), (1, 1, 0, 0, 0));

        // A local commit: B still answers 304, and A pushes.
        commit(&repo_a, &main_a, "a.txt", "from A");
        assert_eq!(cycle(), (1, 0, 0, 1, 0));
        let repo_b = Repo::open(&home_b, "demo").unwrap();
        let head_a = repo_a.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid;
        assert_eq!(repo_b.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid, head_a);
        assert_eq!(cycle(), (1, 0, 1, 0, 0));
        assert_eq!(cycle(), (1, 1, 0, 0, 0));

        // A commit on B: A pulls it and fast-forwards its clean main line.
        let mut line_b = repo_b.get_line("main").unwrap().unwrap();
        line_b.layer_heads.insert("main".into(), head_a.clone());
        repo_b.materialize_line_layers(&line_b).unwrap();
        repo_b.db.write(|tx| {
            tx.execute("UPDATE lines SET layer_heads_json = ?1 WHERE name = 'main'",
                rusqlite::params![serde_json::to_string(&line_b.layer_heads)?])?;
            Ok(())
        }).unwrap();
        repo_b.refresh_line_git("main").unwrap();
        commit(&repo_b, Path::new(&line_b.path), "b.txt", "from B");
        let (_, _, pulled, _, _) = cycle();
        assert_eq!(pulled, 1);
        assert_eq!(fs::read_to_string(main_a.join("b.txt")).unwrap(), "from B");
        // It settles again within two cycles.
        cycle();
        cycle();
        assert_eq!(cycle(), (1, 1, 0, 0, 0));

        // After FULL_EXCHANGE_SECS the pair runs a full exchange without ETag or digest.
        for state in coord.pairs.lock().unwrap().values_mut() {
            state.last_full = Instant::now().checked_sub(Duration::from_secs(FULL_EXCHANGE_SECS + 1));
        }
        assert_eq!(cycle(), (1, 0, 1, 1, 0));
        assert_eq!(cycle(), (1, 1, 0, 0, 0));
        let totals = coord.snapshot().totals;
        assert_eq!((totals.pairs, totals.failed), (13, 0));

        server_b.shutdown();
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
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
        repo_b.refresh_line_git("main").unwrap();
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

    #[test]
    fn unchanged_pull_skips_sibling_main_mirror_rewrite() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (home_a, home_b) = (tmp_home("mirror-a"), tmp_home("mirror-b"));
        let cfg_a = GlobalConfig::load_or_init(&home_a).unwrap();
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let server_b = rt.block_on(async { PeerServer::bind(&home_b, "127.0.0.1:0", None, None).await.unwrap() });
        register_peer_in_home(&home_b, None, &PeerRecord {
            peer_id: cfg_a.peer.id.clone(), name: cfg_a.peer.name.clone(),
            pub_sign: cfg_a.peer.sign_public_b64.clone(), pub_box: cfg_a.peer.box_public_b64.clone(),
            caps: vec!["read".into(), "write".into(), "layer:main".into()], added_at: now_unix(),
        }).unwrap();

        let repo_a = Repo::init(&home_a, "demo").unwrap();
        let main_a = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        // A sentinel unique to one sibling only exists in legacy projects.
        fs::remove_file(main_a.join(".git")).unwrap();
        fs::remove_dir_all(repo_a.common_git()).unwrap();
        repo_a.refresh_line_git("main").unwrap();
        fs::write(main_a.join("README.md"), "v1\n").unwrap();
        repo_a.commit("main", CommitOptions { message: "v1".into(), ..Default::default() }).unwrap();
        let mut rcfg = repo_a.load_repo_config().unwrap();
        rcfg.remotes.insert("peer-b".into(), RemotePolicyConfig {
            url: server_b.peer_url(), priority: 10, caches: CacheSyncPolicy::OnDemand, layers: vec!["main".into()],
            peer_id: Some(cfg_b.peer.id.clone()), auth_token: None, sync: SyncMode::Continuous,
        });
        repo_a.save_repo_config(&rcfg).unwrap();
        layr_net::sync_push(&repo_a, "peer-b", None).unwrap();

        // Fork a sibling line on peer A whose `.git/refs/heads/main` carries a sentinel value.
        let (feat, _) = repo_a.create_native_line("feat", Some("main"), None, false, None, |_| Ok(())).unwrap();
        let mirror_ref = PathBuf::from(&feat.path).join(".git/refs/heads/main");
        let sentinel = "0000000000000000000000000000000000000000\n";
        fs::write(&mirror_ref, sentinel).unwrap();

        // Full pull without ETag when `refs/heads/main` is unchanged must NOT rewrite sibling mirrors.
        let outcome = sync_pull_if_changed(&repo_a, "peer-b", None, None).unwrap();
        assert!(matches!(outcome, PullOutcome::Pulled { .. }));
        assert_eq!(
            fs::read_to_string(&mirror_ref).unwrap(),
            sentinel,
            "unchanged pull should not touch sibling .git mirrors"
        );

        server_b.shutdown();
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
    }

    fn continuous_peer(repo: &Repo, home: &Path, rt: &tokio::runtime::Runtime, label: &str) -> (PeerServer, PathBuf) {
        let home_b = tmp_home(label);
        let cfg_a = GlobalConfig::load_or_init(home).unwrap();
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let server_b = rt.block_on(async { PeerServer::bind(&home_b, "127.0.0.1:0", None, None).await.unwrap() });
        register_peer_in_home(&home_b, None, &PeerRecord {
            peer_id: cfg_a.peer.id.clone(), name: cfg_a.peer.name.clone(),
            pub_sign: cfg_a.peer.sign_public_b64.clone(), pub_box: cfg_a.peer.box_public_b64.clone(),
            caps: vec!["read".into(), "write".into(), "layer:main".into()], added_at: now_unix(),
        }).unwrap();
        let mut rcfg = repo.load_project_local_config().unwrap();
        rcfg.remotes.insert("peer-b".into(), RemotePolicyConfig {
            url: server_b.peer_url(), priority: 10, caches: CacheSyncPolicy::OnDemand, layers: vec!["main".into()],
            peer_id: Some(cfg_b.peer.id.clone()), auth_token: None, sync: SyncMode::Continuous,
        });
        repo.save_repo_config(&rcfg).unwrap();
        (server_b, home_b)
    }

    #[test]
    fn continuous_sync_holds_back_only_a_drifted_sibling_line() {
        let home = tmp_home("drifted-sibling");
        let repo = Repo::init(&home, "demo").unwrap();
        let main = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main.join("a.txt"), "v1\n").unwrap();
        let c1 = repo.commit("main", CommitOptions { message: "v1".into(), ..Default::default() }).unwrap()[0].oid.clone();
        let (sib, _) = repo.create_native_line("sib", Some("main"), None, false, None, |_| Ok(())).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (server_b, home_b) = continuous_peer(&repo, &home, &rt, "drifted-sibling-peer-b");
        let coord = SyncCoordinator::new(home.clone());
        let remote_ref = |name: &str| Repo::open(&home_b, "demo").unwrap().get_ref("main", name).unwrap().map(|r| r.target_oid);

        assert_eq!(coord.run_cycle_blocking().last_cycle.failed, 0);
        assert_eq!(remote_ref("refs/heads/sib").as_deref(), Some(c1.as_str()));

        // The sibling moves in Layr, then drifts in Git: its remote ref keeps the last pushed value.
        fs::write(PathBuf::from(&sib.path).join("b.txt"), "sib\n").unwrap();
        let c2 = repo.commit("sib", CommitOptions { message: "sib".into(), ..Default::default() }).unwrap()[0].oid.clone();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(&sib.path)
                .args(["-c", "user.name=T", "-c", "user.email=t@e"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["commit", "--allow-empty", "-m", "native on sib"]);
        assert!(repo.check_line_git_head_synced(&repo.get_line("sib").unwrap().unwrap()).is_err());
        let snap = coord.run_cycle_blocking();
        assert_eq!(snap.last_cycle.failed, 0, "a drifted sibling must not fail the cycle: {:?}", snap.last_error);
        assert_eq!(remote_ref("refs/heads/main").as_deref(), Some(c1.as_str()));
        assert_eq!(remote_ref("refs/heads/sib").as_deref(), Some(c1.as_str()), "a held line keeps its remote ref, never moved or deleted");

        // Once the drift clears, the next incremental cycle pushes the ref: the digest covered the held set.
        git(&["reset", "--soft", &c2]);
        let snap = coord.run_cycle_blocking();
        assert_eq!((snap.last_cycle.failed, snap.last_cycle.pushed), (0, 1), "{:?}", snap.last_error);
        assert_eq!(remote_ref("refs/heads/sib").as_deref(), Some(c2.as_str()));

        server_b.shutdown();
        let _ = fs::remove_dir_all(&home_b);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn continuous_sync_refuses_a_remote_scoped_to_another_project() {
        let home = tmp_home("scope-mismatch");
        let repo = Repo::init(&home, "demo").unwrap();
        let main = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main.join("a.txt"), "v1\n").unwrap();
        repo.commit("main", CommitOptions { message: "v1".into(), ..Default::default() }).unwrap();
        let mut rcfg = repo.load_project_local_config().unwrap();
        rcfg.remotes.insert("cloud".into(), RemotePolicyConfig {
            url: "http://127.0.0.1:1/v2/p/other".into(), priority: 10, caches: CacheSyncPolicy::OnDemand, layers: vec!["main".into()],
            peer_id: None, auth_token: None, sync: SyncMode::Continuous,
        });
        repo.save_repo_config(&rcfg).unwrap();
        let snap = SyncCoordinator::new(home.clone()).run_cycle_blocking();
        assert_eq!((snap.last_cycle.failed, snap.last_cycle.pushed), (1, 0));
        assert!(snap.last_error.as_deref().is_some_and(|e| e.contains("serves Layr Cloud project 'other'") && e.contains("this project is 'demo'")),
            "last_error={:?}", snap.last_error);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn continuous_sync_skips_auto_snap_and_fast_forward_on_drifted_native_git_head() {
        let home = tmp_home("native-head-skip");
        let repo = Repo::init(&home, "demo").unwrap();
        let main = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main.join("layr.toml"), "[layers.notes]\npaths = [\"notes/**\"]\nvisibility = \"private\"\nauto_snap = true\n").unwrap();
        fs::write(main.join("a.txt"), "v1\n").unwrap();
        let c1 = repo.commit("main", CommitOptions { message: "v1".into(), ..Default::default() }).unwrap()[0].oid.clone();
        repo.sync_declared_layers_from_config(Some(&main)).unwrap();
        fs::create_dir_all(main.join("notes")).unwrap();
        fs::write(main.join("notes/n.txt"), "dirty private\n").unwrap();

        // Create an empty native `git commit` on `main` (clean working tree vs Layr main head)
        // AND advance `refs/heads/main` in SQLite via a sibling commit to simulate a pulled ref.
        let (sib, _) = repo.create_native_line("sib", Some("main"), None, false, None, |_| Ok(())).unwrap();
        fs::write(PathBuf::from(&sib.path).join("b.txt"), "from-remote\n").unwrap();
        let c2 = repo.commit("sib", CommitOptions { message: "remote".into(), ..Default::default() }).unwrap()[0].oid.clone();
        repo.set_ref("main", "refs/heads/main", &c2, false).unwrap();

        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(&main)
                .args(["-c", "user.name=T", "-c", "user.email=t@e"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["commit", "--allow-empty", "-m", "native empty"]);
        let native_head = git(&["rev-parse", "HEAD"]);
        assert_ne!(native_head, c1);

        auto_snap_eligible_layers(&repo).unwrap();
        assert_eq!(git(&["rev-parse", "HEAD"]), native_head, "auto-snap must preserve drifted native HEAD");
        assert!(!repo.get_line("main").unwrap().unwrap().layer_heads.contains_key("notes"), "auto-snap must skip drifted main");

        // Remove the dirty private file so the workspace is completely clean, proving fast-forward
        // is blocked specifically by the drifted native Git HEAD guard (not dirty files).
        fs::remove_file(main.join("notes/n.txt")).unwrap();
        assert!(repo.workspace_changes("main").unwrap().values().all(Vec::is_empty));
        fast_forward_clean_lines(&repo).unwrap();

        assert_eq!(git(&["rev-parse", "HEAD"]), native_head, "fast-forward must preserve drifted native HEAD");
        assert_eq!(repo.get_line("main").unwrap().unwrap().layer_heads.get("main").map(String::as_str), Some(c1.as_str()));

        // A full SyncCoordinator cycle against a continuous peer must fail closed with the drift
        // diagnostic in `last_error` instead of pushing stale refs or reporting success.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let home_b = tmp_home("native-head-peer-b");
        let cfg_a = GlobalConfig::load_or_init(&home).unwrap();
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let server_b = rt.block_on(async { PeerServer::bind(&home_b, "127.0.0.1:0", None, None).await.unwrap() });
        register_peer_in_home(&home_b, None, &PeerRecord {
            peer_id: cfg_a.peer.id.clone(), name: cfg_a.peer.name.clone(),
            pub_sign: cfg_a.peer.sign_public_b64.clone(), pub_box: cfg_a.peer.box_public_b64.clone(),
            caps: vec!["read".into(), "write".into(), "layer:main".into()], added_at: now_unix(),
        }).unwrap();
        let mut rcfg = repo.load_project_local_config().unwrap();
        rcfg.remotes.insert("peer-b".into(), RemotePolicyConfig {
            url: server_b.peer_url(), priority: 10, caches: CacheSyncPolicy::OnDemand, layers: vec!["main".into()],
            peer_id: Some(cfg_b.peer.id.clone()), auth_token: None, sync: SyncMode::Continuous,
        });
        repo.save_repo_config(&rcfg).unwrap();
        let coord = SyncCoordinator::new(home.clone());
        let snap = coord.run_cycle_blocking();
        assert_eq!(snap.last_cycle.pushed, 0, "drifted cycle must not push stale refs");
        assert_eq!(snap.last_cycle.failed, 1, "drifted cycle must fail closed");
        assert!(snap.last_error.as_deref().is_some_and(|e| e.contains("native Git HEAD")), "last_error={:?}", snap.last_error);

        server_b.shutdown();
        let _ = fs::remove_dir_all(&home_b);
        let _ = fs::remove_dir_all(&home);
    }
}
