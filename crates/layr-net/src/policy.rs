//! Unified peer storage policy (`StorePolicy`), watermark/quota GC, and authenticated admin API
//! (`GET /v2/admin/status`, `POST /v2/admin/gc`, `POST /v2/admin/prune`).

use crate::{
    gc_coord::GcCoordinator,
    protocol::{CacheEntryRecord, PeerClient},
    util::{project_db_path, run_blocking},
};
use anyhow::{Context, Result, anyhow, bail};
use http::{Method, StatusCode};
use layr_core::{ProjectDb, Repo};
use layr_objects::{ObjectPool, cost::net_op::peer, fsutil::unpoison};
use serde::{Deserialize, Serialize};
use serde_json::{from_slice, json, to_vec};
use std::result::Result as StdResult;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StorePolicy {
    #[serde(default)]
    pub keep_cache_entries: usize,
    #[serde(default)]
    pub max_action_cache_bytes: u64,
    #[serde(default)]
    pub max_pool_bytes: u64,
    /// Reject single cache entries larger than this limit on `POST /v2/projects/{p}/push` (0 = unlimited).
    #[serde(default)]
    pub max_entry_bytes: u64,
    /// Per-project cache quota enforced during GC so one repo cannot evict others (0 = unlimited).
    #[serde(default)]
    pub max_project_bytes: u64,
    #[serde(default)]
    pub gc_interval_secs: u64,
    #[serde(default = "default_gc_grace_secs")]
    pub gc_grace_secs: u64,
    /// Trigger an immediate GC cycle when pool usage reaches this percentage of `max_pool_bytes` (0 = off).
    #[serde(default = "default_gc_watermark_percent")]
    pub gc_watermark_percent: u8,
}

fn default_gc_grace_secs() -> u64 {
    600
}
fn default_gc_watermark_percent() -> u8 {
    85
}

impl Default for StorePolicy {
    fn default() -> Self {
        Self {
            keep_cache_entries: 0,
            max_action_cache_bytes: 0,
            max_pool_bytes: 0,
            max_entry_bytes: 0,
            max_project_bytes: 0,
            gc_interval_secs: 0,
            gc_grace_secs: default_gc_grace_secs(),
            gc_watermark_percent: default_gc_watermark_percent(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdminCacheGroup {
    pub cache_name: String,
    pub format: String,
    pub toolchain: String,
    pub entries: usize,
    pub bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdminProjectSummary {
    pub project: String,
    pub total_cache_bytes: u64,
    pub caches: Vec<AdminCacheGroup>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdminGcResponse {
    pub pruned_entries: usize,
    pub corrupt_pruned: usize,
    pub scanned_objects: u64,
    pub deleted_objects: u64,
    pub freed_bytes: u64,
    pub kept_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdminStatusResponse {
    pub pool_blobs: u64,
    pub pool_bytes: u64,
    pub policy: StorePolicy,
    pub projects: Vec<AdminProjectSummary>,
    #[serde(default)]
    pub last_gc: Option<AdminGcResponse>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdminPruneRequest {
    pub project: String,
    #[serde(default)]
    pub cache_name: Option<String>,
    #[serde(default)]
    pub run_gc: bool,
    #[serde(default)]
    pub delete_project: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdminPruneResponse {
    pub project: String,
    pub pruned_entries: usize,
    #[serde(default)]
    pub project_deleted: bool,
    #[serde(default)]
    pub gc: Option<AdminGcResponse>,
}

/// Shared runtime handle holding the peer's `StorePolicy`, watermark trigger, and last GC summary.
pub struct StorePolicyState {
    pub policy: StorePolicy,
    pub watermark_notify: Arc<Notify>,
    last_gc: Mutex<Option<AdminGcResponse>>,
}

impl StorePolicyState {
    pub fn new(policy: StorePolicy) -> Self {
        Self { policy, watermark_notify: Arc::new(Notify::new()), last_gc: Mutex::new(None) }
    }

    pub fn last_gc(&self) -> Option<AdminGcResponse> {
        unpoison(self.last_gc.lock()).clone()
    }

    pub fn record_gc(&self, rep: &AdminGcResponse) {
        *unpoison(self.last_gc.lock()) = Some(rep.clone());
    }

    pub fn maybe_signal_watermark(&self, pool_bytes: u64) {
        if self.policy.exceeds_watermark(pool_bytes) {
            self.watermark_notify.notify_one();
        }
    }
}

impl StorePolicy {
    pub fn validate_push_entries(&self, entries: &[CacheEntryRecord]) -> StdResult<(), String> {
        if self.max_entry_bytes == 0 {
            return Ok(());
        }
        for ce in entries {
            if ce.bytes > self.max_entry_bytes {
                return Err(format!(
                    "cache entry '{}' ({:.1} MiB) exceeds peer max_entry_bytes ({:.1} MiB)",
                    ce.cache_name,
                    ce.bytes as f64 / (1024.0 * 1024.0),
                    self.max_entry_bytes as f64 / (1024.0 * 1024.0),
                ));
            }
        }
        Ok(())
    }

    pub fn exceeds_watermark(&self, pool_bytes: u64) -> bool {
        let threshold = self.max_pool_bytes.saturating_mul(self.gc_watermark_percent as u64) / 100;
        self.max_pool_bytes > 0 && self.gc_watermark_percent > 0 && pool_bytes >= threshold
    }

    pub fn collect_status(
        &self,
        home: &Path,
        pool: &ObjectPool,
        last_gc: Option<AdminGcResponse>,
    ) -> Result<AdminStatusResponse> {
        let (pool_blobs, pool_bytes) = pool.disk_stats().unwrap_or((0, 0));
        let mut projects = vec![];
        for (project, db_path) in home_project_dbs(home)? {
            let Ok(conn) = ProjectDb::open_layr_probe(&db_path) else {
                continue;
            };
            let cache_bytes: i64 =
                conn.query_row("SELECT COALESCE(SUM(bytes), 0) FROM cache_entries", [], |r| r.get(0)).unwrap_or(0);
            let action_bytes: i64 =
                conn.query_row("SELECT COALESCE(SUM(bytes), 0) FROM action_cache", [], |r| r.get(0)).unwrap_or(0);
            let total_cache_bytes = cache_bytes.max(0) as u64 + action_bytes.max(0) as u64;
            let caches = ProjectDb::cache_entries_summary_conn(&conn)
                .unwrap_or_default()
                .into_iter()
                .map(|(cache_name, format, toolchain, entries, bytes)| AdminCacheGroup {
                    cache_name,
                    format,
                    toolchain,
                    entries,
                    bytes,
                })
                .collect();
            projects.push(AdminProjectSummary { project, total_cache_bytes, caches });
        }
        Ok(AdminStatusResponse { pool_blobs, pool_bytes, policy: self.clone(), projects, last_gc })
    }

    /// Execute one full policy-enforced GC cycle without stalling concurrent peer handlers.
    pub async fn run_gc_cycle_with_pool(
        &self,
        home: PathBuf,
        pool: Option<&ObjectPool>,
        gc_coord: &GcCoordinator,
    ) -> Result<AdminGcResponse> {
        let _serial = gc_coord.lock_gc_serial().await;
        let (policy, grace) = (self.clone(), Duration::from_secs(self.gc_grace_secs));
        let pin_ttl = grace.max(Duration::from_secs(1800));
        let (h_meta, p_meta) = (home.clone(), policy.clone());
        let mut pruned_entries = run_blocking("GC metadata prune", move || {
            let mut n = prune_home_cache_entries(&h_meta, p_meta.keep_cache_entries)?;
            if p_meta.max_action_cache_bytes > 0 {
                n += prune_home_action_cache(&h_meta, p_meta.max_action_cache_bytes)?;
            }
            if p_meta.max_project_bytes > 0 {
                n += prune_over_project_quota(&h_meta, p_meta.max_project_bytes)?;
            }
            Ok(n)
        })
        .await?;
        let mut rep = gc_coord.run_nonblocking_sweep_with_pool(&home, pool, grace, pin_ttl).await?;
        let mut corrupt_pruned = 0usize;
        if rep.scanned_objects == 0 {
            let ((_, pb, _), h) = (gc_coord.snapshot_pins(pin_ttl), home.clone());
            corrupt_pruned = run_blocking("GC corrupt prune", move || Repo::prune_corrupt_cache_entries(&h, grace, &pb)).await?;
            if corrupt_pruned > 0 {
                pruned_entries += corrupt_pruned;
                rep = gc_coord.run_nonblocking_sweep_with_pool(&home, pool, grace, pin_ttl).await?;
            }
        }
        if policy.max_pool_bytes > 0 && rep.kept_bytes > policy.max_pool_bytes {
            let h = home.clone();
            let mut freed_meta = run_blocking("GC action prune", move || prune_home_action_cache(&h, 0)).await?;
            while rep.kept_bytes > policy.max_pool_bytes {
                if freed_meta == 0 {
                    let h = home.clone();
                    if !run_blocking("GC oldest prune", move || prune_oldest_home_cache_entry_keeping_one(&h)).await? {
                        break;
                    }
                }
                pruned_entries += freed_meta.max(1);
                freed_meta = 0;
                rep = gc_coord.run_nonblocking_sweep_with_pool(&home, pool, grace, pin_ttl).await?;
            }
        }
        Ok(AdminGcResponse {
            pruned_entries,
            corrupt_pruned,
            scanned_objects: rep.scanned_objects,
            deleted_objects: rep.deleted_objects,
            freed_bytes: rep.freed_bytes,
            kept_bytes: rep.kept_bytes,
        })
    }
}

fn check_project_name(project: &str) -> Result<()> {
    Repo::validate_open_project_name(project)
}

pub fn delete_project_dir(home: &Path, project: &str) -> Result<usize> {
    check_project_name(project)?;
    let proj_dir = home.join("projects").join(project);
    if !proj_dir.is_dir() {
        bail!("project '{project}' not found");
    }
    let db_path = project_db_path(home, project);
    let pruned = if db_path.is_file() {
        open_for_sweep(&db_path, "project delete").ok().flatten().and_then(|db| db.prune_cache_entries(None).ok()).unwrap_or(0)
    } else {
        0
    };
    std::fs::remove_dir_all(&proj_dir)?;
    Ok(pruned)
}

pub fn prune_project_caches(home: &Path, project: &str, cache_name: Option<&str>) -> Result<usize> {
    check_project_name(project)?;
    let db_path = project_db_path(home, project);
    if !db_path.is_file() {
        bail!("project '{project}' not found");
    }
    let map_newer = |e: anyhow::Error| {
        if ProjectDb::is_newer_schema_err(&e) {
            anyhow!("{} was written by a newer Layr; upgrade Layr before running cache prune", db_path.display())
        } else {
            e
        }
    };
    let db = ProjectDb::open_existing_project(&db_path, Some(""), |v| match v {
        None => anyhow!(
            "cannot read project '{project}' database {}: check permissions and locks, then run `layr --project {project} status` to recover the WAL",
            db_path.display()
        ),
        Some(_) => anyhow!("invalid project '{project}' database {}", db_path.display()),
    })
    .map_err(map_newer)?;
    db.prune_cache_entries(cache_name).map_err(map_newer)
}

/// Every project of `home` that has a metadata database.
fn home_project_dbs(home: &Path) -> Result<Vec<(String, PathBuf)>> {
    let with_path = |project: String| {
        let path = project_db_path(home, &project);
        (project, path)
    };
    Ok(Repo::list_projects(home)?.into_iter().map(with_path).filter(|(_, path)| path.is_file()).collect())
}

/// Opens a project database for a home-wide pruner, or `None` when the project must be skipped
/// (legacy or written by a newer Layr, validated strictly read-only so newer WALs are never
/// checkpointed).
fn open_for_sweep(db_path: &Path, what: &str) -> Result<Option<ProjectDb>> {
    match ProjectDb::open_existing_project(db_path, Some(what), |v| {
        anyhow!("cannot read project database {} ({v:?})", db_path.display())
    }) {
        Ok(db) => Ok(Some(db)),
        Err(e) if ProjectDb::is_legacy_schema_err(&e) => {
            eprintln!("warning: {what} skipped {}: {e:#}", db_path.display());
            Ok(None)
        }
        Err(e) if ProjectDb::is_newer_schema_err(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Run `prune` on every sweepable project database and return the total number of pruned rows.
fn prune_each_project(home: &Path, what: &str, prune: impl Fn(&ProjectDb) -> Result<usize>) -> Result<usize> {
    let mut pruned = 0usize;
    for (_, db_path) in home_project_dbs(home)? {
        if let Some(db) = open_for_sweep(&db_path, what)? {
            match prune(&db) {
                Ok(n) => pruned += n,
                Err(e) if ProjectDb::is_newer_schema_err(&e) || ProjectDb::is_legacy_schema_err(&e) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(pruned)
}

pub fn prune_home_cache_entries(home: &Path, keep_entries: usize) -> Result<usize> {
    if keep_entries == 0 {
        return Ok(0);
    }
    prune_each_project(home, "cache entry prune", |db| db.prune_cache_entries_keep(keep_entries))
}

fn prune_home_action_cache(home: &Path, max_bytes_per_project: u64) -> Result<usize> {
    prune_each_project(home, "action cache prune", |db| db.prune_action_cache_to_bytes(max_bytes_per_project))
}

fn prune_over_project_quota(home: &Path, max_project_bytes: u64) -> Result<usize> {
    prune_each_project(home, "project quota prune", |db| {
        let mut pruned = 0usize;
        while db.total_cache_bytes()? > max_project_bytes && db.prune_oldest_cache_entry_keeping_one()? {
            pruned += 1;
        }
        Ok(pruned)
    })
}

fn prune_oldest_home_cache_entry_keeping_one(home: &Path) -> Result<bool> {
    let mut projects_by_size: Vec<(u64, PathBuf)> = vec![];
    for (_, db_path) in home_project_dbs(home)? {
        if let Ok(Some(db)) = open_for_sweep(&db_path, "pool size prune") {
            projects_by_size.push((db.total_cache_bytes().unwrap_or(0), db_path));
        }
    }
    // Evict from the largest project first so one bloated repo bears eviction pressure first.
    projects_by_size.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
    for (_, db_path) in projects_by_size {
        if let Some(db) = open_for_sweep(&db_path, "pool size prune")? {
            match db.prune_oldest_cache_entry_keeping_one() {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(e) if ProjectDb::is_newer_schema_err(&e) || ProjectDb::is_legacy_schema_err(&e) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(false)
}

impl PeerClient {
    pub async fn admin_status(&self) -> Result<AdminStatusResponse> {
        self.send_signed(peer::ADMIN_STATUS, Method::GET, "/v2/admin/status", vec![], None)
            .await?
            .ensure_ok("GET /v2/admin/status")
            .await?
            .json()
            .await
            .context("decode AdminStatusResponse")
    }
    pub async fn admin_gc(&self) -> Result<AdminGcResponse> {
        self.post_signed_json(peer::ADMIN_GC, "/v2/admin/gc", &json!({}), "decode AdminGcResponse").await
    }
    pub async fn admin_prune(&self, req: &AdminPruneRequest) -> Result<AdminPruneResponse> {
        self.post_signed_json(peer::ADMIN_PRUNE, "/v2/admin/prune", req, "decode AdminPruneResponse").await
    }
    pub fn admin_status_blocking(&self) -> Result<AdminStatusResponse> {
        let me = self.clone();
        crate::protocol::block_on_net(async move { me.admin_status().await })
    }
    pub fn admin_gc_blocking(&self) -> Result<AdminGcResponse> {
        let me = self.clone();
        crate::protocol::block_on_net(async move { me.admin_gc().await })
    }
    pub fn admin_prune_blocking(&self, req: &AdminPruneRequest) -> Result<AdminPruneResponse> {
        let (me, req) = (self.clone(), req.clone());
        crate::protocol::block_on_net(async move { me.admin_prune(&req).await })
    }
}

type AdminError = (StatusCode, String);

fn admin_internal(err: anyhow::Error) -> AdminError {
    (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}"))
}

fn admin_json<T: Serialize>(v: &T) -> StdResult<Vec<u8>, AdminError> {
    to_vec(v).map_err(|e| admin_internal(e.into()))
}

async fn run_admin_gc(
    home: &Path,
    pool: &ObjectPool,
    gc: &Arc<GcCoordinator>,
    policy_state: &Arc<StorePolicyState>,
) -> StdResult<AdminGcResponse, AdminError> {
    let rep = policy_state.policy.run_gc_cycle_with_pool(home.to_path_buf(), Some(pool), gc).await.map_err(admin_internal)?;
    pool.reload_packs();
    policy_state.record_gc(&rep);
    Ok(rep)
}

/// Dispatch authenticated `/v2/admin/{status|gc|prune}` requests on `PeerServer`.
pub(crate) async fn handle_admin_endpoint(
    method: &Method,
    subpath: &str,
    body: &[u8],
    home: &Path,
    pool: &ObjectPool,
    gc: &Arc<GcCoordinator>,
    policy_state: &Arc<StorePolicyState>,
    peer_caps: &[String],
) -> StdResult<Vec<u8>, AdminError> {
    match (method, subpath) {
        (&Method::GET, "status") => {
            let (h, p, ps) = (home.to_path_buf(), pool.clone(), policy_state.clone());
            admin_json(
                &run_blocking("admin status", move || ps.policy.collect_status(&h, &p, ps.last_gc()))
                    .await
                    .map_err(admin_internal)?,
            )
        }
        (&Method::POST, "gc") => admin_json(&run_admin_gc(home, pool, gc, policy_state).await?),
        (&Method::POST, "prune") => {
            let req: AdminPruneRequest =
                from_slice(body).map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid AdminPruneRequest JSON: {e}")))?;
            if req.delete_project && !peer_caps.iter().any(|c| c == "admin") {
                return Err((StatusCode::FORBIDDEN, "delete_project requires 'admin' capability".into()));
            }
            let (h, proj, cname, del_proj) =
                (home.to_path_buf(), req.project.clone(), req.cache_name.clone(), req.delete_project);
            let pruned_entries = tokio::task::spawn_blocking(move || {
                if del_proj { delete_project_dir(&h, &proj) } else { prune_project_caches(&h, &proj, cname.as_deref()) }
            })
            .await
            .map_err(|e| admin_internal(anyhow!("admin prune panicked: {e}")))?
            .map_err(|e| {
                let msg = format!("{e:#}");
                (if msg.contains("not found") { StatusCode::NOT_FOUND } else { StatusCode::BAD_REQUEST }, msg)
            })?;
            let gc_rep = if req.run_gc { Some(run_admin_gc(home, pool, gc, policy_state).await?) } else { None };
            admin_json(&AdminPruneResponse {
                project: req.project,
                pruned_entries,
                project_deleted: req.delete_project,
                gc: gc_rep,
            })
        }
        _ => Err((http::StatusCode::NOT_FOUND, format!("unknown admin endpoint: {method} /v2/admin/{subpath}"))),
    }
}

pub fn resolve_peer_client_url(home: &Path, raw: &str) -> Result<PeerClient> {
    let cfg = layr_core::GlobalConfig::load_or_init(home)?;
    let http_url = if let Some(rest) = raw.strip_prefix("peer://").or_else(|| raw.strip_prefix("layr://")) {
        format!("http://{rest}")
    } else if raw.starts_with("http://") || raw.starts_with("https://") {
        raw.to_string()
    } else {
        bail!("expected peer://, layr://, or http(s):// URL, got '{raw}'");
    };
    PeerClient::new(http_url, cfg.peer)
}

#[cfg(test)]
mod legacy_skip_tests {
    use super::prune_home_cache_entries;
    use layr_core::{ProjectDb, Repo};

    #[test]
    fn legacy_v22_project_between_healthy_ones_is_skipped_by_prune_and_revoke() {
        let dir = std::env::temp_dir().join(format!("layr-net-legacy-skip-{}", rand::random::<u64>()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = Repo::init(&dir, "a-healthy").unwrap();
        let b = Repo::init(&dir, "b-legacy-v22").unwrap();
        let c = Repo::init(&dir, "c-healthy").unwrap();
        let peer_id = "peer-deadbeef-legacy-skip";
        let home_peers = ProjectDb::open(dir.join("peers.sqlite")).unwrap();
        home_peers
            .write(|tx| {
                tx.execute(
                    "INSERT INTO peers(peer_id, name, pub_sign, pub_box, caps_json, added_at)
                 VALUES (?1, 'p', '00', '00', '[\"read\",\"write\"]', 1)",
                    [peer_id],
                )?;
                Ok(())
            })
            .unwrap();
        for repo in [&a, &c] {
            repo.db.write(|tx| {
                tx.execute(
                    "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at, format)
                     VALUES ('c1','build','linux','x86_64','tc','aa',1,100,1,1,'tree'),
                            ('c2','build','linux','x86_64','tc','bb',2,100,2,2,'tree')",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO peers(peer_id, name, pub_sign, pub_box, caps_json, added_at)
                     VALUES (?1, 'p', '00', '00', '[\"read\",\"write\"]', 1)",
                    [peer_id],
                )?;
                Ok(())
            }).unwrap();
        }
        // Downgrade middle project b to legacy v22 cleanly.
        let b_db = b.db.path().to_path_buf();
        b.db.write(|tx| Ok(tx.pragma_update(None, "user_version", 22)?)).unwrap();
        drop(b);
        let b_bytes_before = std::fs::read(&b_db).unwrap();

        let pruned = prune_home_cache_entries(&dir, 1).unwrap();
        assert_eq!(pruned, 2, "must prune 1 entry from BOTH a-healthy and c-healthy");

        assert!(crate::peer::revoke_peer(&home_peers, peer_id).unwrap());
        for repo in [&a, &c] {
            let rem_caches: i64 =
                repo.db.read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM cache_entries", [], |r| r.get(0))?)).unwrap();
            let rem_peers: i64 = repo
                .db
                .read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM peers WHERE peer_id = ?1", [peer_id], |r| r.get(0))?))
                .unwrap();
            assert_eq!(rem_caches, 1, "healthy project {} must be pruned", repo.project);
            assert_eq!(rem_peers, 0, "healthy project {} must have peer revoked", repo.project);
        }
        assert_eq!(std::fs::read(&b_db).unwrap(), b_bytes_before, "legacy v22 DB must remain untouched");
        assert!(ProjectDb::open_existing(&b_db).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn newer_v24_project_wal_is_preserved_by_peer_prune() {
        use rusqlite::{Connection, config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE};
        let dir = std::env::temp_dir().join(format!("layr-net-v24-wal-{}", rand::random::<u64>()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = Repo::init(&dir, "a-healthy").unwrap();
        let v24 = Repo::init(&dir, "b-newer-v24").unwrap();
        a.db.write(|tx| {
            tx.execute(
                "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at, format)
                 VALUES ('c1','build','linux','x86_64','tc','aa',1,100,1,1,'tree'),
                        ('c2','build','linux','x86_64','tc','bb',2,100,2,2,'tree')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let v24_db = v24.db.path().to_path_buf();
        drop(v24);
        {
            let c = Connection::open(&v24_db).unwrap();
            c.execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA user_version = 24;").unwrap();
            let _ = c.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
        }
        let mut wal_os = v24_db.as_os_str().to_os_string();
        wal_os.push("-wal");
        let wal_path = std::path::PathBuf::from(wal_os);
        let wal_before = std::fs::read(&wal_path).unwrap();
        assert!(!wal_before.is_empty());

        let pruned = prune_home_cache_entries(&dir, 1).unwrap();
        assert_eq!(pruned, 1, "healthy sibling must still be pruned");
        assert_eq!(std::fs::read(&wal_path).unwrap(), wal_before, "v24 WAL must not be checkpointed or removed");
        assert!(super::prune_project_caches(&dir, "b-newer-v24", None).is_err());
        assert_eq!(std::fs::read(&wal_path).unwrap(), wal_before, "single-project prune must also keep v24 WAL intact");

        // Admin `collect_status` stays strictly read-only on v24 projects with a live WAL.
        let pool = layr_objects::ObjectPool::open(dir.join("pool")).unwrap();
        let status = super::StorePolicy::default().collect_status(&dir, &pool, None).unwrap();
        assert!(status.projects.iter().any(|p| p.project == "b-newer-v24"), "v24 project must be visible in status");
        assert_eq!(std::fs::read(&wal_path).unwrap(), wal_before, "collect_status must not checkpoint v24 WAL");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
