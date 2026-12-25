//! Unified peer storage policy (`StorePolicy`), watermark/quota GC, and authenticated admin API
//! (`GET /v2/admin/status`, `POST /v2/admin/gc`, `POST /v2/admin/prune`).

use crate::gc_coord::GcCoordinator;
use crate::protocol::{CacheEntryRecord, PeerClient};
use anyhow::{anyhow, Context, Result};
use layr_core::{ProjectDb, Repo};
use layr_objects::ObjectPool;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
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

fn default_gc_grace_secs() -> u64 { 600 }
fn default_gc_watermark_percent() -> u8 { 85 }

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
        Self {
            policy,
            watermark_notify: Arc::new(Notify::new()),
            last_gc: Mutex::new(None),
        }
    }

    pub fn last_gc(&self) -> Option<AdminGcResponse> {
        self.last_gc.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn record_gc(&self, rep: &AdminGcResponse) {
        *self.last_gc.lock().unwrap_or_else(|e| e.into_inner()) = Some(rep.clone());
    }

    pub fn maybe_signal_watermark(&self, pool_bytes: u64) {
        if self.policy.exceeds_watermark(pool_bytes) {
            self.watermark_notify.notify_one();
        }
    }
}

impl StorePolicy {
    pub fn validate_push_entries(&self, entries: &[CacheEntryRecord]) -> std::result::Result<(), String> {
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
        if self.max_pool_bytes == 0 || self.gc_watermark_percent == 0 {
            return false;
        }
        let threshold = self.max_pool_bytes.saturating_mul(self.gc_watermark_percent as u64) / 100;
        pool_bytes >= threshold
    }

    pub fn collect_status(&self, home: &Path, pool: &ObjectPool, last_gc: Option<AdminGcResponse>) -> Result<AdminStatusResponse> {
        let (pool_blobs, pool_bytes) = pool.disk_stats().unwrap_or((0, 0));
        let mut projects = Vec::new();
        for proj in Repo::list_projects(home)? {
            let db_path = home.join("projects").join(&proj).join("meta.sqlite");
            if !db_path.is_file() { continue; }
            let Ok(db) = ProjectDb::open_existing(&db_path) else { continue; };
            let total_cache_bytes = db.total_cache_bytes().unwrap_or(0);
            let caches = db
                .cache_entries_summary()
                .unwrap_or_default()
                .into_iter()
                .map(|(cache_name, format, toolchain, entries, bytes)| AdminCacheGroup {
                    cache_name, format, toolchain, entries, bytes,
                })
                .collect();
            projects.push(AdminProjectSummary { project: proj, total_cache_bytes, caches });
        }
        Ok(AdminStatusResponse { pool_blobs, pool_bytes, policy: self.clone(), projects, last_gc })
    }

    /// Execute one full policy-enforced GC cycle without stalling concurrent peer handlers.
    pub async fn run_gc_cycle(&self, home: PathBuf, gc_coord: &GcCoordinator) -> Result<AdminGcResponse> {
        self.run_gc_cycle_with_pool(home, None, gc_coord).await
    }

    pub async fn run_gc_cycle_with_pool(&self, home: PathBuf, pool: Option<&ObjectPool>, gc_coord: &GcCoordinator) -> Result<AdminGcResponse> {
        let _serial = gc_coord.lock_gc_serial().await;
        let (policy, grace) = (self.clone(), Duration::from_secs(self.gc_grace_secs));
        let pin_ttl = grace.max(Duration::from_secs(1800));
        let (h_meta, p_meta) = (home.clone(), policy.clone());
        let mut pruned_entries = tokio::task::spawn_blocking(move || -> Result<usize> {
            let mut n = prune_home_cache_entries(&h_meta, p_meta.keep_cache_entries)?;
            if p_meta.max_action_cache_bytes > 0 { n += prune_home_action_cache(&h_meta, p_meta.max_action_cache_bytes)?; }
            if p_meta.max_project_bytes > 0 { n += prune_over_project_quota(&h_meta, p_meta.max_project_bytes)?; }
            Ok(n)
        }).await.map_err(|e| anyhow!("GC metadata prune panicked: {e}"))??;
        let mut rep = gc_coord.run_nonblocking_sweep_with_pool(&home, pool, grace, pin_ttl).await?;
        let mut corrupt_pruned = 0usize;
        if rep.scanned_objects == 0 {
            let ((_, pb, _), h) = (gc_coord.snapshot_pins(pin_ttl), home.clone());
            corrupt_pruned = tokio::task::spawn_blocking(move || Repo::prune_corrupt_cache_entries(&h, grace, &pb))
                .await.map_err(|e| anyhow!("GC corrupt prune panicked: {e}"))??;
            if corrupt_pruned > 0 {
                pruned_entries += corrupt_pruned;
                rep = gc_coord.run_nonblocking_sweep_with_pool(&home, pool, grace, pin_ttl).await?;
            }
        }
        if policy.max_pool_bytes > 0 && rep.kept_bytes > policy.max_pool_bytes {
            let h = home.clone();
            let mut freed_meta = tokio::task::spawn_blocking(move || prune_home_action_cache(&h, 0))
                .await.map_err(|e| anyhow!("GC action prune panicked: {e}"))??;
            while rep.kept_bytes > policy.max_pool_bytes {
                if freed_meta == 0 {
                    let h = home.clone();
                    if !tokio::task::spawn_blocking(move || prune_oldest_home_cache_entry_keeping_one(&h))
                        .await.map_err(|e| anyhow!("GC oldest prune panicked: {e}"))?? { break; }
                }
                pruned_entries += freed_meta.max(1);
                freed_meta = 0;
                rep = gc_coord.run_nonblocking_sweep_with_pool(&home, pool, grace, pin_ttl).await?;
            }
        }
        Ok(AdminGcResponse {
            pruned_entries, corrupt_pruned, scanned_objects: rep.scanned_objects,
            deleted_objects: rep.deleted_objects, freed_bytes: rep.freed_bytes, kept_bytes: rep.kept_bytes,
        })
    }
}

pub fn delete_project_dir(home: &Path, project: &str) -> Result<usize> {
    if project.is_empty() || project.contains("..") || project.contains('/') || project.contains('\\') {
        anyhow::bail!("invalid project name '{project}'");
    }
    let proj_dir = home.join("projects").join(project);
    if !proj_dir.is_dir() {
        anyhow::bail!("project '{project}' not found");
    }
    let pruned = proj_dir.join("meta.sqlite").is_file()
        .then(|| ProjectDb::open_existing(&proj_dir.join("meta.sqlite")).ok().and_then(|db| db.prune_cache_entries(None).ok()).unwrap_or(0))
        .unwrap_or(0);
    std::fs::remove_dir_all(&proj_dir)?;
    Ok(pruned)
}

pub fn prune_project_caches(home: &Path, project: &str, cache_name: Option<&str>) -> Result<usize> {
    if project.is_empty() || project.contains("..") || project.contains('/') || project.contains('\\') {
        anyhow::bail!("invalid project name '{project}'");
    }
    let db_path = home.join("projects").join(project).join("meta.sqlite");
    if !db_path.is_file() {
        anyhow::bail!("project '{project}' not found");
    }
    let db = ProjectDb::open_existing(&db_path)?;
    db.ensure_schema_not_newer("cache prune")?;
    db.prune_cache_entries(cache_name)
}

/// Opens a project database for a home-wide pruner, or `None` when the project must be skipped
/// (written by a newer Layr, whose rows this binary may not understand).
fn open_for_sweep(db_path: &Path, what: &str) -> Result<Option<ProjectDb>> {
    let db = ProjectDb::open_existing(db_path)?;
    Ok((!db.skip_for_sweep(what)).then_some(db))
}

pub fn prune_home_cache_entries(home: &Path, keep_entries: usize) -> Result<usize> {
    if keep_entries == 0 { return Ok(0); }
    let mut pruned = 0usize;
    for proj in Repo::list_projects(home)? {
        let db_path = home.join("projects").join(&proj).join("meta.sqlite");
        if db_path.is_file() && let Some(db) = open_for_sweep(&db_path, "cache entry prune")? {
            pruned += db.prune_cache_entries_keep(keep_entries)?;
        }
    }
    Ok(pruned)
}

fn prune_home_action_cache(home: &Path, max_bytes_per_project: u64) -> Result<usize> {
    let mut pruned = 0usize;
    for proj in Repo::list_projects(home)? {
        let db_path = home.join("projects").join(&proj).join("meta.sqlite");
        if db_path.is_file() && let Some(db) = open_for_sweep(&db_path, "action cache prune")? {
            pruned += db.prune_action_cache_to_bytes(max_bytes_per_project)?;
        }
    }
    Ok(pruned)
}

fn prune_over_project_quota(home: &Path, max_project_bytes: u64) -> Result<usize> {
    let mut pruned = 0usize;
    for proj in Repo::list_projects(home)? {
        let db_path = home.join("projects").join(&proj).join("meta.sqlite");
        if !db_path.is_file() { continue; }
        let Some(db) = open_for_sweep(&db_path, "project quota prune")? else { continue };
        while db.total_cache_bytes()? > max_project_bytes {
            if !db.prune_oldest_cache_entry_keeping_one()? {
                break;
            }
            pruned += 1;
        }
    }
    Ok(pruned)
}

fn prune_oldest_home_cache_entry_keeping_one(home: &Path) -> Result<bool> {
    let mut projects_by_size: Vec<(u64, PathBuf)> = Vec::new();
    for proj in Repo::list_projects(home)? {
        let db_path = home.join("projects").join(&proj).join("meta.sqlite");
        if !db_path.is_file() { continue; }
        if let Ok(Some(db)) = open_for_sweep(&db_path, "pool size prune") {
            projects_by_size.push((db.total_cache_bytes().unwrap_or(0), db_path));
        }
    }
    // Evict from the largest project first so one bloated repo bears eviction pressure first.
    projects_by_size.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, db_path) in projects_by_size {
        if let Some(db) = open_for_sweep(&db_path, "pool size prune")? && db.prune_oldest_cache_entry_keeping_one()? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl PeerClient {
    pub async fn admin_status(&self) -> Result<AdminStatusResponse> {
        let resp = self.send_signed(reqwest::Method::GET, "/v2/admin/status", Vec::new(), None).await?;
        Self::ensure_ok(resp, "GET /v2/admin/status").await?.json().await.context("decode AdminStatusResponse")
    }

    pub async fn admin_gc(&self) -> Result<AdminGcResponse> {
        self.post_signed_json("/v2/admin/gc", &serde_json::json!({}), "decode AdminGcResponse").await
    }

    pub async fn admin_prune(&self, req: &AdminPruneRequest) -> Result<AdminPruneResponse> {
        self.post_signed_json("/v2/admin/prune", req, "decode AdminPruneResponse").await
    }

    pub fn admin_status_blocking(&self) -> Result<AdminStatusResponse> {
        self.run_blocking(|me| async move { me.admin_status().await })
    }

    pub fn admin_gc_blocking(&self) -> Result<AdminGcResponse> {
        self.run_blocking(|me| async move { me.admin_gc().await })
    }

    pub fn admin_prune_blocking(&self, req: &AdminPruneRequest) -> Result<AdminPruneResponse> {
        let req = req.clone();
        self.run_blocking(move |me| async move { me.admin_prune(&req).await })
    }
}

/// Dispatch authenticated `/v2/admin/{status|gc|prune}` requests on `PeerServer`.
pub(crate) async fn handle_admin_endpoint(
    method: &http::Method,
    subpath: &str,
    body: &[u8],
    home: &Path,
    pool: &ObjectPool,
    gc: &Arc<GcCoordinator>,
    policy_state: &Arc<StorePolicyState>,
) -> std::result::Result<Vec<u8>, (http::StatusCode, String)> {
    match (method, subpath) {
        (&http::Method::GET, "status") => {
            let (h, p, ps) = (home.to_path_buf(), pool.clone(), policy_state.clone());
            let rep = tokio::task::spawn_blocking(move || ps.policy.collect_status(&h, &p, ps.last_gc()))
                .await
                .map_err(|e| (http::StatusCode::INTERNAL_SERVER_ERROR, format!("admin status panicked: {e}")))?
                .map_err(|e| (http::StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
            serde_json::to_vec(&rep).map_err(|e| (http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        }
        (&http::Method::POST, "gc") => {
            let rep = policy_state.policy.run_gc_cycle_with_pool(home.to_path_buf(), Some(pool), gc).await
                .map_err(|e| (http::StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
            pool.reload_packs();
            policy_state.record_gc(&rep);
            serde_json::to_vec(&rep).map_err(|e| (http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        }
        (&http::Method::POST, "prune") => {
            let req: AdminPruneRequest = serde_json::from_slice(body)
                .map_err(|e| (http::StatusCode::BAD_REQUEST, format!("invalid AdminPruneRequest JSON: {e}")))?;
            let (h, proj, cname, del_proj) = (home.to_path_buf(), req.project.clone(), req.cache_name.clone(), req.delete_project);
            let pruned_entries = tokio::task::spawn_blocking(move || {
                if del_proj { delete_project_dir(&h, &proj) } else { prune_project_caches(&h, &proj, cname.as_deref()) }
            })
                .await
                .map_err(|e| (http::StatusCode::INTERNAL_SERVER_ERROR, format!("admin prune panicked: {e}")))?
                .map_err(|e| {
                    let msg = format!("{e:#}");
                    let code = if msg.contains("not found") { http::StatusCode::NOT_FOUND } else { http::StatusCode::BAD_REQUEST };
                    (code, msg)
                })?;
            let gc_rep = if req.run_gc {
                let rep = policy_state.policy.run_gc_cycle_with_pool(home.to_path_buf(), Some(pool), gc).await
                    .map_err(|e| (http::StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
                pool.reload_packs();
                policy_state.record_gc(&rep);
                Some(rep)
            } else {
                None
            };
            serde_json::to_vec(&AdminPruneResponse { project: req.project, pruned_entries, project_deleted: req.delete_project, gc: gc_rep })
                .map_err(|e| (http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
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
        return Err(anyhow!("expected peer://, layr://, or http(s):// URL, got '{raw}'"));
    };
    PeerClient::new(http_url, cfg.peer)
}
