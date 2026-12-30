//! Layr v2 HTTP/1.1 + HTTP/2 Peer Protocol (`PeerServer` + `PeerClient`) (ADR-0007, ADR-0008).
//!
//! Serves both LAN peers (`peer://`) and hosted `layr-cloud` (`layr://`) with identical endpoints:
//! - `GET  /v2/health`
//! - `POST /v2/pair`
//! - `GET  /v2/objects/blob/{id}`
//! - `PUT  /v2/objects/blob/{id}`
//! - `GET  /v2/objects/git/{oid}`
//! - `PUT  /v2/objects/git/{oid}`
//! - `POST /v2/objects/has`
//! - `GET  /v2/projects/{project}/meta`
//! - `POST /v2/projects/{project}/push`
//! - `POST /v2/projects/{project}/run`

use crate::gc_coord::GcCoordinator;
use crate::pairing::{PairRequest, PeerPairState, handle_pair_request};
use crate::peer::{
    HEADER_PEER, HEADER_SIG, HEADER_TS, find_peer_in_home, has_cap, has_layer_cap_for_project, register_peer, sign_request,
    verify_request_sig,
};
use crate::util::project_db_path;
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use bytes::Bytes;
use http::{HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body as _, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoConnBuilder;
use layr_core::{GlobalConfig, LayerRecord, LayerVisibility, LocalPeerConfig, PeerRecord, RefRecord, Repo, SyncRefOutcome};
use layr_objects::{GitOid, ObjectId, ObjectPool};
use rayon::prelude::*;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// Maximum allowed decompressed frame length for a single object frame received over the network.
/// Prevents OOM DoS from untrusted or corrupt `raw_len` headers before calling `ObjectPool::put_blob_raw_frame`.
pub const MAX_NETWORK_FRAME_RAW_LEN: u64 = 64 * 1024 * 1024;
const MAX_BATCH_GET_BYTES: usize = 48 * 1024 * 1024;
const POOL_STATS_CACHE_TTL: Duration = Duration::from_secs(300);
const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

pub const BATCH_MAGIC: &[u8; 4] = b"LBP1";
pub const BATCH_MEDIA_TYPE: &str = "application/vnd.layr.batch-v2";
pub const BATCH_KIND_BLOB: u8 = 1;
pub const BATCH_KIND_GIT: u8 = 2;

/// One LBP1 entry: object kind, hex id and raw frame bytes.
pub type BatchFrame = (u8, String, Vec<u8>);

pub fn encode_batch_frames(items: &[BatchFrame]) -> Vec<u8> {
    let total_len = 8 + items.iter().map(|(_, id, d)| 6 + id.len() + d.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(BATCH_MAGIC);
    out.extend_from_slice(&(items.len() as u32).to_be_bytes());
    for (kind, id, data) in items {
        out.extend_from_slice(&[*kind, id.len() as u8]);
        out.extend_from_slice(id.as_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(data);
    }
    out
}

pub fn decode_batch_frames(body: &[u8]) -> Result<Vec<BatchFrame>> {
    if body.len() < 8 || &body[..4] != BATCH_MAGIC {
        bail!("invalid LBP1 batch magic");
    }
    let count = u32::from_be_bytes(body[4..8].try_into()?) as usize;
    if count > 4096 {
        bail!("too many objects in LBP1 batch ({count})");
    }
    let (mut pos, mut out) = (8usize, Vec::with_capacity(count));
    for _ in 0..count {
        if pos + 2 > body.len() {
            bail!("truncated LBP1 batch entry header");
        }
        let (kind, id_len) = (body[pos], body[pos + 1] as usize);
        pos += 2;
        if pos + id_len + 4 > body.len() {
            bail!("truncated LBP1 batch entry id");
        }
        let id = std::str::from_utf8(&body[pos..pos + id_len]).context("non-utf8 LBP1 object id")?.to_string();
        pos += id_len;
        let data_len = u32::from_be_bytes(body[pos..pos + 4].try_into()?) as usize;
        pos += 4;
        if pos + data_len > body.len() {
            bail!("truncated LBP1 batch object payload");
        }
        out.push((kind, id, body[pos..pos + data_len].to_vec()));
        pos += data_len;
    }
    if pos != body.len() {
        bail!("trailing bytes in LBP1 batch payload");
    }
    Ok(out)
}

/// Validate magic header and bounded decompressed length of an untrusted blob frame.
pub fn validate_raw_blob_frame(frame: &[u8]) -> Result<()> {
    if frame.len() < 12 {
        bail!("truncated object frame ({} bytes)", frame.len());
    }
    if &frame[..4] != b"RAW1" && &frame[..4] != b"CHK1" {
        bail!("invalid object frame magic (expected RAW1 or CHK1)");
    }
    let raw_len = u64::from_le_bytes(frame[4..12].try_into()?);
    if raw_len > MAX_NETWORK_FRAME_RAW_LEN {
        bail!("object frame raw_len {raw_len} exceeds maximum allowed {MAX_NETWORK_FRAME_RAW_LEN}");
    }
    Ok(())
}

/// Shared multi-threaded Tokio runtime used by synchronous/blocking client wrappers so they
/// work safely both outside and inside async contexts without panicking on nested runtimes.
pub(crate) fn net_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("layr-net-rt")
            .enable_all()
            .build()
            .expect("create layr-net background runtime")
    })
}

/// Run an async network future to completion from synchronous code safely.
pub(crate) fn block_on_net<F, T>(fut: F) -> T
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        // Spawn on the dedicated layr-net runtime and wait on a channel so we never nest
        // `block_on` on the caller's Tokio runtime thread.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        net_runtime().spawn(async move {
            let res = fut.await;
            let _ = tx.send(res);
        });
        rx.recv().expect("layr-net runtime task dropped")
    } else {
        net_runtime().block_on(fut)
    }
}

pub const HEADER_OBJECT_ID: &str = "x-layr-object-id";

fn fallback_webpki_tls_config() -> rustls::ClientConfig {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("default rustls protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

pub fn build_http_client() -> Result<reqwest::Client> {
    build_http_client_with_timeout(Duration::from_secs(120))
}

pub fn build_http_client_with_timeout(timeout: Duration) -> Result<reqwest::Client> {
    build_http_client_with_timeouts(timeout, Some(Duration::from_secs(2)))
}

pub fn build_http_client_with_timeouts(timeout: Duration, connect_timeout: Option<Duration>) -> Result<reqwest::Client> {
    let make = || {
        let mut b = reqwest::Client::builder().pool_max_idle_per_host(64).tcp_nodelay(true).timeout(timeout);
        if let Some(ct) = connect_timeout {
            b = b.connect_timeout(ct);
        }
        b
    };
    make().build().or_else(|_| make().use_preconfigured_tls(fallback_webpki_tls_config()).build()).context("build reqwest client")
}

pub fn build_blocking_http_client(
    timeout: Duration,
    connect_timeout: Option<Duration>,
    no_proxy: bool,
) -> Result<reqwest::blocking::Client> {
    let make = || {
        let mut b = reqwest::blocking::Client::builder().timeout(timeout);
        if let Some(ct) = connect_timeout {
            b = b.connect_timeout(ct);
        }
        if no_proxy {
            b = b.no_proxy();
        }
        b
    };
    make()
        .build()
        .or_else(|_| make().use_preconfigured_tls(fallback_webpki_tls_config()).build())
        .context("build blocking reqwest client")
}

// =============================================================================
// Wire Types
// =============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthResponse {
    pub peer_id: String,
    pub name: String,
    pub pub_sign: String,
    pub pub_box: String,
    pub version: String,
    #[serde(default)]
    pub push_expect_cas: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ObjectsHasRequest {
    #[serde(default)]
    pub blobs: Vec<String>,
    #[serde(default)]
    pub git: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ObjectsHasResponse {
    #[serde(default)]
    pub have_blobs: Vec<String>,
    #[serde(default)]
    pub missing_blobs: Vec<String>,
    #[serde(default)]
    pub have_git: Vec<String>,
    #[serde(default)]
    pub missing_git: Vec<String>,
}

/// Wire representation of a commit row preserving raw `message_blob` (encrypted ciphertext for
/// private layers, UTF-8 for `main`) and raw Git commit bytes for zero-knowledge replication.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireCommitRecord {
    pub oid: String,
    pub layer: String,
    pub change_id: String,
    pub parents: Vec<String>,
    pub tree_id: String,
    #[serde(default)]
    pub on_base: Option<String>,
    pub author: String,
    pub message_blob_b64: String,
    pub has_conflicts: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_paths: Vec<String>,
    pub timestamp: i64,
    #[serde(default)]
    pub raw_git_b64: Option<String>,
}

pub use layr_cache::CacheEntryRecord;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionCacheRecord {
    pub key: String,
    pub object_id: String,
    pub bytes: u64,
    pub created_at: i64,
    pub last_used_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangeRecord {
    pub id: String,
    pub change_id: String,
    pub target_ref: String,
    pub head_oid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_head_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_target_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    pub title: String,
    pub description: String,
    pub status: String,
    pub author_peer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_at: Option<i64>,
    #[serde(default)]
    pub updated_ms: i64,
    #[serde(default)]
    pub expect_ms: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttachmentRecord {
    pub id: String,
    pub target_kind: String,
    pub target_id: String,
    pub kind: String,
    pub author_peer: String,
    pub signature: String,
    pub payload_json: String,
    #[serde(default)]
    pub blobs: Vec<String>,
    pub created_at: i64,
}

impl AttachmentRecord {
    pub const SELECT_COLS: &'static str = layr_core::db::ATTACHMENT_SELECT_COLS;

    pub fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            target_kind: r.get(1)?,
            target_id: r.get(2)?,
            kind: r.get(3)?,
            author_peer: r.get(4)?,
            signature: r.get(5)?,
            payload_json: r.get(6)?,
            blobs: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
            created_at: r.get(8)?,
        })
    }

    pub fn insert_ignore_tx(&self, tx: &rusqlite::Transaction<'_>) -> Result<usize> {
        layr_core::db::insert_attachment_ignore_tx(
            tx,
            &self.id,
            &self.target_kind,
            &self.target_id,
            &self.kind,
            &self.author_peer,
            &self.signature,
            &self.payload_json,
            &serde_json::to_string(&self.blobs)?,
            self.created_at,
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ProjectMetaSnapshot {
    pub project: String,
    #[serde(default)]
    pub layers: Vec<LayerRecord>,
    #[serde(default)]
    pub refs: Vec<RefRecord>,
    #[serde(default)]
    pub commits: Vec<WireCommitRecord>,
    #[serde(default)]
    pub cache_entries: Vec<CacheEntryRecord>,
    #[serde(default)]
    pub action_cache: Vec<ActionCacheRecord>,
    #[serde(default)]
    pub changes: Vec<ChangeRecord>,
    #[serde(default)]
    pub attachments: Vec<AttachmentRecord>,
}

/// Result of a conditional `/meta` request.
#[derive(Debug)]
pub enum MetaFetch {
    /// The peer's snapshot still has the ETag that was sent.
    NotModified,
    /// A full snapshot, with the peer's ETag when it sends one.
    Changed { snapshot: Box<ProjectMetaSnapshot>, etag: Option<String> },
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ProjectPushRequest {
    #[serde(default)]
    pub layers: Vec<LayerRecord>,
    #[serde(default)]
    pub refs: Vec<RefRecord>,
    #[serde(default)]
    pub commits: Vec<WireCommitRecord>,
    #[serde(default)]
    pub cache_entries: Vec<CacheEntryRecord>,
    #[serde(default)]
    pub action_cache: Vec<ActionCacheRecord>,
    #[serde(default)]
    pub changes: Vec<ChangeRecord>,
    #[serde(default)]
    pub attachments: Vec<AttachmentRecord>,
    /// Optional atomic compare-and-swap precondition on `refs/heads/main` checked inside the
    /// receiver's SQLite write transaction (`layr push --expect`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_main_oid: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ProjectPushResponse {
    pub accepted_layers: usize,
    pub accepted_commits: usize,
    pub accepted_refs: usize,
    pub accepted_caches: usize,
    #[serde(default)]
    pub accepted_action_caches: usize,
    pub accepted_changes: usize,
    pub accepted_attachments: usize,
    /// Received branch refs not written because they would move back (the sender is behind).
    #[serde(default)]
    pub skipped_refs: usize,
    /// Received branch refs refused because a local line stands on a divergent commit (#497).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused_refs: Vec<String>,
}

/// Request payload for `POST /v2/projects/{project}/run` (`layr run --on <peer>`, ADR-0007).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteRunRequest {
    #[serde(default)]
    pub project: String,
    pub commit_oid: String,
    #[serde(default)]
    pub layers: BTreeMap<String, String>,
    pub command: Vec<String>,
    #[serde(default)]
    pub check_name: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub save_caches: bool,
    #[serde(default)]
    pub requester_peer_id: Option<String>,
}

/// Response payload for `POST /v2/projects/{project}/run`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteRunResponse {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub runner_peer_id: String,
    #[serde(default)]
    pub check_attachment: Option<AttachmentRecord>,
    #[serde(default)]
    pub updated_caches: Vec<CacheEntryRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_caches: Vec<layr_cache::SkippedSave>,
}

/// Server-injected callback invoked on `POST /v2/projects/{project}/run`.
pub type RemoteRunHandler = Arc<dyn Fn(RemoteRunRequest) -> Result<RemoteRunResponse> + Send + Sync + 'static>;

// =============================================================================
// Shared Project Metadata Read / Apply Helpers
// =============================================================================

/// Read a project's metadata snapshot, optionally filtering to `allowed_layers` and caches.
pub fn read_project_meta_snapshot(
    repo: &Repo,
    allowed_layers: Option<&BTreeSet<String>>,
    include_caches: bool,
) -> Result<ProjectMetaSnapshot> {
    let all_layers = repo.list_layers()?;
    let wildcard_layers: HashSet<String> =
        all_layers.iter().filter(|l| l.visibility != LayerVisibility::Git).map(|l| l.name.clone()).collect();
    let layer_ok = |layer: &str| -> bool {
        match allowed_layers {
            None => true,
            Some(s) => {
                s.contains(layer) || (s.contains("*") && (layer == layr_core::MAIN_LAYER || wildcard_layers.contains(layer)))
            }
        }
    };
    let layers: Vec<LayerRecord> = all_layers.into_iter().filter(|l| layer_ok(&l.name)).collect();
    let all_refs = repo.list_refs(None, None)?;
    let mut disallowed_ref_names = HashSet::new();
    let mut refs = Vec::new();
    for r in all_refs {
        if layer_ok(&r.layer) && layr_core::git::validate_git_ref_name(&r.name).is_ok() {
            refs.push(r);
        } else {
            disallowed_ref_names.insert(r.name);
        }
    }

    fn query_rows<T>(
        conn: &rusqlite::Connection,
        sql: &str,
        f: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let mut stmt = conn.prepare(sql)?;
        Ok(stmt.query_map([], f)?.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    let (commits, cache_entries, action_cache, changes, attachments) = repo.db.read(|conn| {
        let commits: Vec<WireCommitRecord> = query_rows(
            conn,
            "SELECT oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, conflict_paths_json, timestamp, raw_git
             FROM commits ORDER BY timestamp ASC, oid ASC",
            |r| {
                let msg_blob: Vec<u8> = r.get(7)?;
                let raw_git: Option<Vec<u8>> = r.get(11)?;
                Ok(WireCommitRecord {
                    oid: r.get(0)?,
                    layer: r.get(1)?,
                    change_id: r.get(2)?,
                    parents: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
                    tree_id: r.get(4)?,
                    on_base: r.get(5)?,
                    author: r.get(6)?,
                    message_blob_b64: B64.encode(&msg_blob),
                    has_conflicts: r.get::<_, i64>(8)? != 0,
                    conflict_paths: serde_json::from_str(&r.get::<_, String>(9)?).unwrap_or_default(),
                    timestamp: r.get(10)?,
                    raw_git_b64: raw_git.map(|b| B64.encode(b)),
                })
            },
        )?
        .into_iter()
        .filter(|r| layer_ok(&r.layer))
        .collect();

        let cache_entries = if include_caches {
            query_rows(
                conn,
                &format!("SELECT {} FROM cache_entries ORDER BY last_used_at DESC", layr_cache::ENTRY_COLUMNS),
                layr_cache::cache_entry_from_row,
            )?
        } else {
            Vec::new()
        };

        // Action cache entries (`cc:*` / `dm:*`) are served on-demand via
        // `GET`/`PUT /v2/projects/{project}/action/{key}` rather than dumped into ProjectMetaSnapshot.
        let changes: Vec<ChangeRecord> = query_rows(
            conn,
            "SELECT id, change_id, target_ref, head_oid, source_head_oid, expected_target_oid, paths_json, title, description, status, author_peer, queued_at, created_at, updated_at, updated_ms, expect_ms
             FROM changes ORDER BY CASE WHEN COALESCE(queued_at, updated_at, created_at) < 1000000000000 THEN COALESCE(queued_at, updated_at, created_at) * 1000 ELSE COALESCE(queued_at, updated_at, created_at) END ASC, created_at ASC, id ASC",
            change_from_wire_row,
        )?.into_iter().filter(|c| layr_core::git::validate_git_ref_name(&c.target_ref).is_ok()).collect();

        let attachments = query_rows(
            conn,
            &format!("SELECT {} FROM attachments ORDER BY created_at ASC", AttachmentRecord::SELECT_COLS),
            AttachmentRecord::from_row,
        )?;

        Ok((commits, cache_entries, Vec::new(), changes, attachments))
    })?;

    let mut snap = ProjectMetaSnapshot {
        project: repo.project.clone(),
        layers,
        refs,
        commits,
        cache_entries,
        action_cache,
        changes,
        attachments,
    };
    filter_attachments_to_snapshot(&mut snap, allowed_layers, &disallowed_ref_names);
    Ok(snap)
}

/// Filter encrypted commits in an outgoing push snapshot to those transitively reachable from
/// same-layer refs, excluding abandoned/amended rows while keeping `GET /meta` responses complete.
pub(crate) fn prune_unreachable_encrypted_commits(snap: &mut ProjectMetaSnapshot) {
    let enc_layers: HashSet<&str> = snap.layers.iter().filter(|l| l.visibility.is_encrypted()).map(|l| l.name.as_str()).collect();
    if enc_layers.is_empty() {
        return;
    }
    let enc_parents: std::collections::HashMap<(&str, &str), &[String]> = snap
        .commits
        .iter()
        .filter(|c| enc_layers.contains(c.layer.as_str()))
        .map(|c| ((c.layer.as_str(), c.oid.as_str()), c.parents.as_slice()))
        .collect();
    let (mut reachable, mut q): (HashSet<(String, String)>, std::collections::VecDeque<(String, String)>) = (
        HashSet::new(),
        snap.refs
            .iter()
            .filter(|r| enc_layers.contains(r.layer.as_str()))
            .map(|r| (r.layer.clone(), r.target_oid.clone()))
            .collect(),
    );
    while let Some((lay, oid)) = q.pop_front() {
        if !reachable.insert((lay.clone(), oid.clone())) {
            continue;
        }
        if let Some(ps) = enc_parents.get(&(lay.as_str(), oid.as_str())) {
            for p in *ps {
                q.push_back((lay.clone(), p.clone()));
            }
        }
    }
    snap.commits.retain(|c| !enc_layers.contains(c.layer.as_str()) || reachable.contains(&(c.layer.clone(), c.oid.clone())));
}

fn change_from_wire_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ChangeRecord> {
    Ok(ChangeRecord {
        id: r.get(0)?,
        change_id: r.get(1)?,
        target_ref: r.get(2)?,
        head_oid: r.get(3)?,
        source_head_oid: r.get(4)?,
        expected_target_oid: r.get(5)?,
        paths: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
        title: r.get(7)?,
        description: r.get(8)?,
        status: r.get(9)?,
        author_peer: r.get(10)?,
        queued_at: r.get(11)?,
        created_at: r.get(12)?,
        updated_at: r.get(13)?,
        updated_ms: r.get(14)?,
        expect_ms: r.get(15)?,
    })
}

/// Clamp incoming wire change timestamps to prevent SQLite INTEGER->REAL overflow and `0` spoofing.
pub(crate) fn sanitize_wire_change(mut c: ChangeRecord, now_s: i64) -> ChangeRecord {
    let max_s = now_s.saturating_add(86_400);
    let max_ms = max_s.saturating_mul(1000);
    c.created_at = c.created_at.clamp(0, max_s);
    c.updated_at = c.updated_at.clamp(0, max_s);
    c.updated_ms = c.updated_ms.clamp(0, max_ms);
    c.expect_ms = if c.expected_target_oid.is_some() { c.expect_ms.clamp(0, max_ms) } else { 0 };
    c.queued_at = c.queued_at.map(|q| {
        if q == 0 && c.created_at == 0 {
            return now_s.saturating_mul(1000);
        }
        let ms = if q < 1_000_000_000_000 { q.saturating_mul(1000) } else { q };
        ms.clamp(c.created_at.saturating_mul(1000), max_ms)
    });
    c
}

/// Product of two independent associative/commutative LWW semilattices (shared by Peer & S3):
/// 1) Status/head register: `(status == "merged", eff_ms, status_rank, head_oid)` where `merged`
///    is strictly terminal and `eff_ms` uses honest milliseconds (v2.6.4 `closed` maps to `s*1000+999`).
/// 2) Expect guard register: `Some` always beats `None` (never drops a local `--expect` CAS guard);
///    two `Some` values resolve by `(expect_ms, oid)` independently of status updates.
pub(crate) fn merge_change_record(a: &ChangeRecord, b: &ChangeRecord) -> ChangeRecord {
    fn eff_ms(c: &ChangeRecord) -> i64 {
        if c.updated_ms > 0 {
            c.updated_ms
        } else {
            c.updated_at.saturating_mul(1000).saturating_add(if c.status == "closed" { 999 } else { 0 })
        }
    }
    fn key(c: &ChangeRecord) -> (bool, i64, u8, &str) {
        let rank = match c.status.as_str() {
            "merged" => 4u8,
            "closed" => 3,
            "queued" => 2,
            _ => 1,
        };
        (c.status == "merged", eff_ms(c), rank, c.head_oid.as_str())
    }
    let (ka, kb) = (key(a), key(b));
    let (win, lose) = if kb > ka { (b, a) } else { (a, b) };
    let mut out = win.clone();
    out.created_at = a.created_at.min(b.created_at);
    if out.source_head_oid.is_none() {
        out.source_head_oid = lose.source_head_oid.clone();
    }
    if out.paths.is_empty() {
        out.paths = lose.paths.clone();
    }
    let (e_oid, e_ms) = match (&a.expected_target_oid, &b.expected_target_oid) {
        (Some(ea), Some(eb)) if (b.expect_ms, eb.as_str()) > (a.expect_ms, ea.as_str()) => (Some(eb.clone()), b.expect_ms),
        (Some(ea), Some(_)) => (Some(ea.clone()), a.expect_ms),
        (Some(e), None) => (Some(e.clone()), a.expect_ms),
        (None, Some(e)) => (Some(e.clone()), b.expect_ms),
        (None, None) => (None, 0),
    };
    out.expected_target_oid = e_oid;
    out.expect_ms = e_ms;
    out.queued_at = if ka == kb {
        match (a.queued_at, b.queued_at) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (x, y) => x.or(y),
        }
    } else if win.status == "queued" && lose.status != "queued" && win.queued_at.is_none() {
        Some(win.updated_at.saturating_mul(1000))
    } else {
        win.queued_at.or(lose.queued_at)
    };
    out
}

/// Positive allowlist attachment filter shared by export (`read_project_meta_snapshot`) and
/// import/pull (`filter_snapshot_by_layers`): retains an attachment ONLY if its target is present
/// in the allowed snapshot (and for `ref`, unambiguously in allowed refs, never in disallowed layers).
pub fn filter_attachments_to_snapshot(
    snap: &mut ProjectMetaSnapshot,
    allowed_layers: Option<&BTreeSet<String>>,
    disallowed_ref_names: &HashSet<String>,
) {
    let allow_all = allowed_layers.is_none_or(|set| set.contains("*"));
    let layer_ok = |l: &str| allow_all || allowed_layers.is_some_and(|set| set.contains(l));
    let commit_ids: HashSet<&str> = snap.commits.iter().map(|c| c.oid.as_str()).collect();
    let ref_names: HashSet<&str> = snap.refs.iter().map(|r| r.name.as_str()).collect();
    let change_ids: HashSet<&str> = snap.changes.iter().flat_map(|c| [c.id.as_str(), c.change_id.as_str()]).collect();
    snap.attachments.retain(|att| match att.target_kind.as_str() {
        "commit" => commit_ids.contains(att.target_id.as_str()),
        "change" => change_ids.contains(att.target_id.as_str()) && layer_ok("main"),
        "ref" => {
            if !allow_all && disallowed_ref_names.contains(&att.target_id) {
                return false;
            }
            if let Some(rest) = att.target_id.strip_prefix("refs/layers/") {
                rest.split('/').next().is_some_and(layer_ok) && ref_names.contains(att.target_id.as_str())
            } else {
                layer_ok("main") && ref_names.contains(att.target_id.as_str())
            }
        }
        _ => allow_all,
    });
}

#[derive(Debug)]
pub(crate) struct HttpError {
    pub status: StatusCode,
    pub message: String,
}

impl HttpError {
    pub fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        Self { status, message: msg.into() }
    }
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }
    pub fn unauthorized(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, msg)
    }
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, msg)
    }
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, msg)
    }
    pub fn internal(err: anyhow::Error) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
    }
    pub fn storage(err: anyhow::Error) -> Self {
        for cause in err.chain() {
            let mapped = if let Some(rusqlite::Error::SqliteFailure(ffi, _)) = cause.downcast_ref() {
                match ffi.code {
                    rusqlite::ErrorCode::ReadOnly => Some((StatusCode::SERVICE_UNAVAILABLE, "readonly_db")),
                    rusqlite::ErrorCode::DiskFull => Some((StatusCode::INSUFFICIENT_STORAGE, "storage_full")),
                    _ => None,
                }
            } else if let Some(io) = cause.downcast_ref::<std::io::Error>() {
                match io.kind() {
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
                        Some((StatusCode::SERVICE_UNAVAILABLE, "readonly_db"))
                    }
                    std::io::ErrorKind::StorageFull => Some((StatusCode::INSUFFICIENT_STORAGE, "storage_full")),
                    _ => None,
                }
            } else {
                None
            };
            if let Some((status, code)) = mapped {
                return Self::new(status, format!("{code}: {err}"));
            }
        }
        let msg = err.to_string();
        if msg.contains("readonly database") {
            Self::new(StatusCode::SERVICE_UNAVAILABLE, format!("readonly_db: {msg}"))
        } else {
            Self::new(StatusCode::INTERNAL_SERVER_ERROR, msg)
        }
    }
}

/// Insert an action cache row, or point an existing key at the new object without moving `last_used_at` back.
fn upsert_action_cache(tx: &rusqlite::Transaction<'_>, ac: &ActionCacheRecord) -> Result<()> {
    tx.execute(
        "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at) VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(key) DO UPDATE SET object_id = excluded.object_id, bytes = excluded.bytes,
           last_used_at = MAX(action_cache.last_used_at, excluded.last_used_at)",
        params![ac.key, ac.object_id, ac.bytes as i64, ac.created_at, ac.last_used_at],
    )?;
    Ok(())
}

fn next_queue_seq(tx: &rusqlite::Transaction<'_>) -> Result<i64> {
    Ok(tx.query_row("SELECT COALESCE(MAX(queue_seq), 0) FROM changes", [], |r| r.get::<_, i64>(0))?.saturating_add(1))
}

/// Apply a `ProjectPushRequest` to `repo.db`, enforcing capability checks (when `peer_opt` is
/// supplied) and strict zero-leak / layer-isolation invariants.
/// `source` names the other side in the `sync` op_log entry (a remote name or a peer).
pub(crate) fn apply_project_meta_checked(
    repo: &Repo,
    req: &ProjectPushRequest,
    peer_opt: Option<&PeerRecord>,
    source: &str,
) -> std::result::Result<ProjectPushResponse, HttpError> {
    apply_project_meta_opts(repo, req, peer_opt, source, false, true)
}

pub(crate) fn apply_project_meta_opts(
    repo: &Repo,
    req: &ProjectPushRequest,
    peer_opt: Option<&PeerRecord>,
    source: &str,
    allow_unhydrated: bool,
    hold_barrier: bool,
) -> std::result::Result<ProjectPushResponse, HttpError> {
    // 1. Validate capabilities & zero-leak invariants BEFORE taking any write transaction.
    let require_cap = |layer: &str| -> Result<(), HttpError> {
        if let Some(peer) = peer_opt
            && !has_layer_cap_for_project(peer, &repo.project, layer)
        {
            return Err(HttpError::forbidden(format!("peer '{}' lacks capability 'layer:{layer}'", peer.peer_id)));
        }
        Ok(())
    };
    for layer in &req.layers {
        if layer.name == "main" {
            if layer.visibility != LayerVisibility::Public {
                return Err(HttpError::bad_request("layer 'main' must be public"));
            }
        } else {
            layr_core::layer::validate_non_main_layer_name(&layer.name).map_err(|e| HttpError::bad_request(e.to_string()))?;
            require_cap(&layer.name)?;
        }
    }

    let existing_layers = repo.list_layers().map_err(HttpError::internal)?;
    let mut layer_vis: BTreeMap<String, LayerVisibility> =
        existing_layers.iter().map(|l| (l.name.clone(), l.visibility.clone())).collect();
    let trusted_peers = crate::peer::load_merged_peers(repo);
    let existing_by_name: BTreeMap<String, LayerRecord> = existing_layers.iter().map(|l| (l.name.clone(), l.clone())).collect();
    let local_peer_id = repo.global_cfg.peer.id.clone();
    let local_box_sec = repo.global_cfg.peer.box_secret_bytes().ok();
    let active_keys = repo.layer_keys().unwrap_or_default();
    let wk_signed_by_trusted =
        |wk: &layr_objects::WrappedLayerKey, lname: &str, kid: &str, fallback_paths: &[String]| -> Option<&PeerRecord> {
            let (spid, sig) = (wk.signer_peer_id.as_deref()?, wk.signature_b64.as_deref()?);
            let tp = trusted_peers.get(spid)?;
            let sp = wk.signed_paths.as_deref().unwrap_or(fallback_paths);
            let payload = wk.rotation_signature_payload(&repo.project, lname, kid, sp);
            layr_core::verify_peer_signature(&tp.pub_sign, payload.as_bytes(), sig).unwrap_or(false).then_some(tp)
        };
    let is_auth_signer = |tp: &PeerRecord, ex: &LayerRecord| -> bool {
        let ex_local = ex.wrapped_keys.iter().find(|w| w.peer_id == local_peer_id);
        let ex_unsigned = ex_local.is_some_and(|w| w.signer_peer_id.is_none() && w.key_epoch == 0);
        let ex_grantor = ex.key_id.as_deref().and_then(|ekid| {
            ex_local.and_then(|w| wk_signed_by_trusted(w, &ex.name, ekid, &ex.paths).map(|p| p.peer_id.as_str()))
        });
        let ex_owner = ex_local.is_none()
            && ex.key_id.as_deref().is_some_and(|ekid| {
                ex.wrapped_keys
                    .iter()
                    .any(|w| wk_signed_by_trusted(w, &ex.name, ekid, &ex.paths).is_some_and(|p| p.peer_id == tp.peer_id))
            });
        tp.caps.iter().any(|c| c == "admin")
            || has_layer_cap_for_project(tp, &repo.project, &ex.name)
            || ex_grantor == Some(tp.peer_id.as_str())
            || ex_owner
            || (ex_unsigned && tp.caps.iter().any(|c| c == "write"))
    };
    let mut sanitized_layers: Vec<(LayerRecord, bool)> = Vec::with_capacity(req.layers.len());
    let mut candidate_layers = existing_layers.clone();
    let mut seen_req_layers = HashSet::new();
    let mut routing_changed = false;
    for raw_layer in &req.layers {
        if !seen_req_layers.insert(raw_layer.name.as_str()) {
            return Err(HttpError::bad_request(format!("duplicate layer '{}' in push request", raw_layer.name)));
        }
        let mut layer = raw_layer.clone();
        let ex_opt = existing_by_name.get(&layer.name);
        let sig_paths = if layer.paths.is_empty() { ex_opt.map(|e| e.paths.as_slice()).unwrap_or(&[]) } else { &layer.paths };
        let introducing_paths = !layer.paths.is_empty() && ex_opt.is_none_or(|e| e.paths.is_empty());
        let has_any_signed = layer.wrapped_keys.iter().any(|w| w.signer_peer_id.is_some());
        let trusted_covers_paths = !layer.paths.is_empty()
            && layer.key_id.as_deref().is_some_and(|kid| {
                layer.wrapped_keys.iter().any(|w| {
                    w.signed_paths.as_deref() == Some(layer.paths.as_slice())
                        && wk_signed_by_trusted(w, &layer.name, kid, sig_paths).is_some()
                })
            });
        let mut kept_wks = Vec::with_capacity(layer.wrapped_keys.len());
        let mut clamp_paths: Vec<String> = Vec::new();
        let mut heal_legacy_kid: Option<String> = None;
        for mut wk in layer.wrapped_keys.drain(..) {
            let mut wk_trusted_sig = false;
            if let Some(spid) = wk.signer_peer_id.as_deref()
                && trusted_peers.contains_key(spid)
            {
                if layer.key_id.as_deref().and_then(|kid| wk_signed_by_trusted(&wk, &layer.name, kid, sig_paths)).is_none() {
                    return Err(HttpError::bad_request(format!(
                        "layer '{}' signature verification failed for peer '{spid}'",
                        layer.name
                    )));
                }
                if introducing_paths
                    && let Some(sp) = wk.signed_paths.as_deref()
                    && sp != layer.paths.as_slice()
                {
                    if !sp.iter().all(|p| layer.paths.contains(p)) {
                        return Err(HttpError::bad_request(format!(
                            "layer '{}' signature verification failed for peer '{spid}'",
                            layer.name
                        )));
                    }
                    if !trusted_covers_paths {
                        for p in sp {
                            if !clamp_paths.contains(p) {
                                clamp_paths.push(p.clone());
                            }
                        }
                    }
                }
                wk_trusted_sig = true;
            } else {
                wk.key_epoch = 0;
                wk.signer_peer_id = None;
                wk.signature_b64 = None;
                wk.signed_paths = None;
            }
            if wk.peer_id == local_peer_id
                && layer.visibility.is_encrypted()
                && let Some(ref sec) = local_box_sec
            {
                let Ok(unwrapped) = layr_objects::unwrap_layer_key(&wk, &layer.name, sec) else {
                    continue;
                };
                if let Some(ex) = ex_opt {
                    let ex_ep =
                        ex.wrapped_keys.iter().filter(|w| w.signer_peer_id.is_some()).map(|w| w.key_epoch).max().unwrap_or(0);
                    let ex_has_signed = ex.wrapped_keys.iter().any(|w| w.signer_peer_id.is_some());
                    let leg_heal = !ex_has_signed
                        && has_any_signed
                        && layer.key_id.as_deref() == Some(unwrapped.key_id().as_str())
                        && active_keys.get(&layer.name).is_some_and(|k| k.key_id() == unwrapped.key_id());
                    let exp = if (wk_trusted_sig && wk.key_epoch > ex_ep) || leg_heal || ex.key_id.is_none() {
                        layer.key_id.as_deref()
                    } else {
                        ex.key_id.as_deref()
                    };
                    if (ex.key_id.is_some() || has_any_signed) && exp.is_some_and(|kid| unwrapped.key_id() != kid) {
                        continue;
                    }
                    if ex.key_id.is_none()
                        && !has_any_signed
                        && layer.key_id.as_deref().is_some_and(|kid| unwrapped.key_id() != kid)
                    {
                        heal_legacy_kid = Some(unwrapped.key_id());
                    }
                } else if has_any_signed {
                    if layer.key_id.as_deref().is_some_and(|kid| unwrapped.key_id() != kid) {
                        continue;
                    }
                } else if layer.key_id.as_deref().is_some_and(|kid| unwrapped.key_id() != kid) {
                    heal_legacy_kid = Some(unwrapped.key_id());
                }
            }
            kept_wks.push(wk);
        }
        layer.wrapped_keys = kept_wks;
        if introducing_paths && !trusted_covers_paths && !clamp_paths.is_empty() {
            layer.paths = clamp_paths;
        }
        if let Some(hkid) = heal_legacy_kid {
            layer.key_id = Some(hkid);
        }
        let mut allow_widen = false;
        if let Some(ex_vis) = layer_vis.get(&layer.name) {
            if *ex_vis != layer.visibility {
                return Err(HttpError::bad_request(format!(
                    "cannot change existing layer '{}' visibility from '{}' to '{}'",
                    layer.name,
                    ex_vis.as_str(),
                    layer.visibility.as_str()
                )));
            }
            if !layer.paths.is_empty()
                && let Some(cand) = candidate_layers.iter_mut().find(|l| l.name == layer.name)
            {
                let is_superset = !cand.paths.is_empty() && layr_core::layer::strictly_widens_paths(&layer.paths, &cand.paths);
                let auth_widen = is_superset
                    && ex_opt.is_some_and(|ex| {
                        layer.key_id.as_deref().is_some_and(|kid| {
                            layer.wrapped_keys.iter().any(|w| {
                                w.signed_paths.as_deref() == Some(layer.paths.as_slice())
                                    && wk_signed_by_trusted(w, &layer.name, kid, &layer.paths)
                                        .is_some_and(|tp| is_auth_signer(tp, ex))
                            })
                        })
                    });
                if cand.paths.is_empty() || auth_widen {
                    cand.paths = layer.paths.clone();
                    routing_changed = true;
                    allow_widen = auth_widen;
                }
            }
        } else {
            layer_vis.insert(layer.name.clone(), layer.visibility.clone());
            candidate_layers.push(layer.clone());
            routing_changed |= !layer.paths.is_empty();
        }
        sanitized_layers.push((layer, allow_widen));
    }
    if routing_changed {
        repo.verify_layer_routing_preserved(&existing_layers, &candidate_layers)
            .map_err(|e| HttpError::bad_request(e.to_string()))?;
    }
    let verified_rotation_layer = |layer: &LayerRecord| -> Option<LayerRecord> {
        let new_kid = layer.key_id.as_deref()?;
        if !layer.visibility.is_encrypted() || layer.wrapped_keys.is_empty() {
            return None;
        }
        let ex = existing_by_name.get(&layer.name)?;
        if ex.key_id.as_deref() == Some(new_kid) || repo.layer_key_history(&layer.name).iter().any(|hk| hk.key_id() == new_kid) {
            return None;
        }
        let ex_epoch = ex
            .key_id
            .as_deref()
            .map(|ekid| {
                ex.wrapped_keys
                    .iter()
                    .filter(|w| wk_signed_by_trusted(w, &layer.name, ekid, &ex.paths).is_some())
                    .map(|w| w.key_epoch)
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        let sig_paths = if layer.paths.is_empty() { &ex.paths } else { &layer.paths };
        let mut verified_wks: Vec<layr_objects::WrappedLayerKey> = layer
            .wrapped_keys
            .iter()
            .filter(|wk| {
                wk.key_epoch > ex_epoch
                    && wk_signed_by_trusted(wk, &layer.name, new_kid, sig_paths).is_some_and(|tp| is_auth_signer(tp, ex))
            })
            .cloned()
            .collect();
        let max_ep = verified_wks.iter().map(|w| w.key_epoch).max()?;
        verified_wks.retain(|w| w.key_epoch == max_ep);
        if layer.wrapped_keys.iter().any(|w| w.peer_id == local_peer_id)
            && !verified_wks.iter().any(|w| w.peer_id == local_peer_id)
        {
            return None;
        }
        let mut filtered = layer.clone();
        filtered.wrapped_keys = verified_wks;
        Some(filtered)
    };
    let mut resolved_layers: Vec<(LayerRecord, bool, bool, bool)> = Vec::with_capacity(sanitized_layers.len());
    for (layer, allow_widen) in &sanitized_layers {
        if let Some(rot_layer) = verified_rotation_layer(layer) {
            if let Some(old_key) = active_keys.get(&layer.name) {
                repo.archive_layer_key(&layer.name, old_key)
                    .map_err(|e| HttpError::internal(anyhow!("archive layer '{}' key history: {e}", layer.name)))?;
            }
            resolved_layers.push((rot_layer, true, true, *allow_widen));
        } else {
            let heal_kid = existing_by_name.get(&layer.name).is_some_and(|ex| {
                ex.key_id != layer.key_id
                    && !ex.wrapped_keys.iter().any(|w| w.signer_peer_id.is_some())
                    && layer.wrapped_keys.iter().any(|w| w.signer_peer_id.is_some())
                    && active_keys.get(&layer.name).is_some_and(|k| Some(k.key_id().as_str()) == layer.key_id.as_deref())
            });
            resolved_layers.push((layer.clone(), heal_kid, false, *allow_widen));
        }
    }

    let mut incoming_commits: BTreeMap<String, (&WireCommitRecord, Vec<u8>, Option<Vec<u8>>)> = BTreeMap::new();
    for c in &req.commits {
        require_cap(&c.layer)?;
        let msg_blob =
            B64.decode(&c.message_blob_b64).map_err(|e| HttpError::bad_request(format!("bad message_blob_b64: {e}")))?;
        let raw_git = match &c.raw_git_b64 {
            Some(s) => Some(B64.decode(s).map_err(|e| HttpError::bad_request(format!("bad raw_git_b64: {e}")))?),
            None => None,
        };
        let vis = layer_vis
            .get(&c.layer)
            .cloned()
            .unwrap_or_else(|| if c.layer == layr_core::MAIN_LAYER { LayerVisibility::Public } else { LayerVisibility::Private });
        if c.layer == layr_core::MAIN_LAYER || vis == LayerVisibility::Git {
            if c.layer == layr_core::MAIN_LAYER && c.on_base.is_some() {
                return Err(HttpError::bad_request("zero-leak violation: public layer 'main' commit must not set on_base"));
            }
            if GitOid::from_hex(&c.oid).is_err() || GitOid::from_hex(&c.tree_id).is_err() {
                let kind = if c.layer == layr_core::MAIN_LAYER { "public" } else { "git" };
                return Err(HttpError::bad_request(format!(
                    "{kind} layer '{}' commit '{}' must use canonical 40-char Git SHA-1 OIDs",
                    c.layer, c.oid
                )));
            }
        } else {
            if ObjectId::from_hex(&c.oid).is_err() || ObjectId::from_hex(&c.tree_id).is_err() {
                return Err(HttpError::bad_request(format!(
                    "private layer '{}' commit '{}' must use 64-char BLAKE3 ObjectIds",
                    c.layer, c.oid
                )));
            }
            if msg_blob.len() < 5 || &msg_blob[..5] != b"LYRE1" {
                return Err(HttpError::bad_request(format!(
                    "zero-leak violation: private layer '{}' commit '{}' message_blob is not AEAD encrypted (missing LYRE1 header)",
                    c.layer, c.oid
                )));
            }
        }
        if c.on_base.as_deref().is_some_and(|b| GitOid::from_hex(b).is_err()) {
            return Err(HttpError::bad_request(format!("invalid on_base GitOid on layer '{}' commit '{}'", c.layer, c.oid)));
        }
        incoming_commits.insert(c.oid.clone(), (c, msg_blob, raw_git));
    }

    for r in &req.refs {
        require_cap(&r.layer)?;
    }

    // 2. Apply all metadata in a single fast millisecond transaction (holding shared GC barrier).
    let gc_barrier = hold_barrier.then(|| repo.pool.lock_gc_shared().map_err(HttpError::internal)).transpose()?;
    let mut resp = ProjectPushResponse::default();
    let res: Result<Vec<String>> = repo.db.write(|tx| {
        // Atomic CAS precondition for `layr push --expect` checked inside the write transaction.
        if let Some(ref exp_main) = req.expected_main_oid {
            let cur_main: Option<String> = tx
                .query_row(
                    "SELECT target_oid FROM refs WHERE layer = 'main' AND name = 'refs/heads/main'",
                    [],
                    |row| row.get(0),
                )
                .ok();
            if cur_main.as_deref() != Some(exp_main.as_str()) {
                bail!(
                    "push lease mismatch on refs/heads/main: expected {exp_main}, actual {}; remote untouched",
                    cur_main.as_deref().unwrap_or("<missing>")
                );
            }
        }

        // Layers (shared trust-boundary merge: immutable visibility, preserve local remote_url & paths,
        // accept key rotation ONLY when cryptographically signed by a trusted peer!)
        for (layer, allow_key_upd, replace_all, allow_widen) in &resolved_layers {
            Repo::merge_wire_layer_tx(tx, layer, *allow_key_upd, *replace_all, *allow_widen)?;
            resp.accepted_layers += 1;
        }

        // Commits
        for (c, msg_blob, raw_git) in incoming_commits.values() {
            let changed = tx.execute(
                "INSERT OR IGNORE INTO commits(oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, conflict_paths_json, timestamp, raw_git)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    c.oid, c.layer, c.change_id, serde_json::to_string(&c.parents)?, c.tree_id, c.on_base,
                    c.author, msg_blob, i32::from(c.has_conflicts), serde_json::to_string(&c.conflict_paths)?,
                    c.timestamp, raw_git,
                ],
            )?;
            if changed > 0 {
                resp.accepted_commits += 1;
            }
        }

        // Changes: validate target_ref, sanitize timestamps, and merge via the single CRDT join.
        let now_s = layr_core::now_unix();
        let mut ordered_changes: Vec<ChangeRecord> = Vec::with_capacity(req.changes.len());
        for ch in &req.changes {
            layr_core::git::validate_git_ref_name(&ch.target_ref)?;
            ordered_changes.push(sanitize_wire_change(ch.clone(), now_s));
        }
        ordered_changes.sort_by_key(|c| (c.queued_at.unwrap_or_else(|| c.updated_at.saturating_mul(1000)), c.created_at, c.id.clone()));
        for ch in ordered_changes {
            let existing: Option<(ChangeRecord, Option<i64>)> = tx.query_row(
                "SELECT id, change_id, target_ref, head_oid, source_head_oid, expected_target_oid, paths_json, title, description, status, author_peer, queued_at, created_at, updated_at, updated_ms, expect_ms, queue_seq FROM changes WHERE id = ?1",
                params![ch.id],
                |r| Ok((change_from_wire_row(r)?, r.get(16)?)),
            ).optional()?;
            let (mut merged, next_seq) = match existing {
                Some((cur, cur_seq)) => {
                    let mut m = merge_change_record(&cur, &ch);
                    // Preserve immutable identity fields of an already-known local change.
                    m.change_id = cur.change_id;
                    m.target_ref = cur.target_ref;
                    m.author_peer = cur.author_peer;
                    m.created_at = cur.created_at;
                    let bump = m.status == "queued" && (cur.status != "queued" || cur_seq.is_none() || (m.queued_at.is_some() && cur.queued_at.is_some_and(|cq| m.queued_at.unwrap() > cq)));
                    let seq = if bump { Some(next_queue_seq(tx)?) } else { cur_seq };
                    (m, seq)
                }
                None => {
                    let mut m = ch;
                    if m.status == "queued" && m.queued_at.is_none() { m.queued_at = Some(m.updated_at.saturating_mul(1000)); }
                    let seq = if m.status == "queued" { Some(next_queue_seq(tx)?) } else { None };
                    (m, seq)
                }
            };
            if merged.queued_at.is_some() { merged.queued_at = merged.queued_at.map(|q| q.max(merged.created_at.saturating_mul(1000))); }
            let paths_json = serde_json::to_string(&merged.paths)?;
            tx.execute(
                "INSERT OR REPLACE INTO changes(id, change_id, target_ref, head_oid, source_head_oid, expected_target_oid, paths_json, title, description, status, author_peer, created_at, updated_at, queued_at, updated_ms, expect_ms, queue_seq)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![merged.id, merged.change_id, merged.target_ref, merged.head_oid, merged.source_head_oid, merged.expected_target_oid, paths_json, merged.title, merged.description, merged.status, merged.author_peer, merged.created_at, merged.updated_at, merged.queued_at, merged.updated_ms, merged.expect_ms, next_seq],
            )?;
            resp.accepted_changes += 1;
        }

        // Attachments (immutable signed facts — reject malformed payloads and forged signatures)
        for att in &req.attachments {
            let Ok(payload_v) = serde_json::from_str::<serde_json::Value>(&att.payload_json) else { continue; };
            let author_known: bool = tx.query_row("SELECT 1 FROM peers WHERE peer_id = ?1", params![att.author_peer], |_| Ok(true)).optional()?.unwrap_or(false);
            if author_known && !Repo::verify_attachment_sig_conn(tx, &att.target_kind, &att.target_id, &att.kind, &att.author_peer, &att.signature, &payload_v, &att.blobs, att.created_at).unwrap_or(false) { continue; }
            if att.insert_ignore_tx(tx)? > 0 { resp.accepted_attachments += 1; }
        }

        // Refs: every write goes through `Repo::apply_synced_ref_tx` (fast-forward rules, #497),
        // full protection gates on peer push, and one `sync` op_log entry for what moved.
        let before_refs = Repo::synced_refs_before_tx(tx)?;
        let (mut moved, mut main_moved) = (Vec::<(String, Option<String>, String)>::new(), Vec::new());
        for r in &req.refs {
            layr_core::git::validate_git_ref_name(&r.name)?;
            let gate = |existing: Option<&str>| -> Result<()> {
                if r.layer != layr_core::MAIN_LAYER { return Ok(()); }
                if r.name == "refs/heads/main" && existing != Some(r.target_oid.as_str()) {
                    let has_obj = GitOid::from_hex(&r.target_oid).is_ok_and(|g| repo.pool.has_git(&g));
                    let is_lazy: bool = tx.query_row("SELECT mount_kind = 'lazy' FROM lines WHERE name = 'main'", [], |row| row.get(0)).optional()?.unwrap_or(false);
                    if has_obj || (!allow_unhydrated && !is_lazy && tx.query_row("SELECT EXISTS(SELECT 1 FROM layers WHERE visibility IN ('private', 'asset'))", [], |row| row.get::<_, i64>(0)).unwrap_or(0) != 0) {
                        repo.verify_main_commit_routing_and_sync_tx(tx, existing, &r.target_oid, true, false)?;
                    }
                }
                let prot_row: Option<(String, i64)> = tx.query_row("SELECT checks_json, require_approval FROM protections WHERE ref_name = ?1", params![&r.name], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
                let Some((checks_json, req_app)) = prot_row else { return Ok(()); };
                let target_row: Option<(String, i64)> = tx.query_row("SELECT layer, has_conflicts FROM commits WHERE oid = ?1", params![&r.target_oid], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
                let Some((c_layer, has_c)) = target_row else { bail!("protected ref '{}' target commit '{}' not found", r.name, r.target_oid); };
                if c_layer != layr_core::MAIN_LAYER || has_c != 0 { bail!("protected ref '{}' refuses commit '{}' with unresolved conflicts", r.name, r.target_oid); }
                if peer_opt.is_some() && existing != Some(r.target_oid.as_str()) {
                    let checks: Vec<String> = serde_json::from_str(&checks_json).unwrap_or_default();
                    if !checks.is_empty() {
                        let trusted_cfg = repo.load_effective_config_at_commit_conn(tx, existing)?;
                        let missing = Repo::missing_required_checks_conn(tx, &checks, &trusted_cfg, &r.target_oid)?;
                        if !missing.is_empty() { bail!("protected ref '{}' requires passing checks for {}: {}", r.name, layr_core::short_oid(&r.target_oid), missing.join(", ")); }
                    }
                    if req_app != 0 && !Repo::has_commit_approval_conn(tx, &r.target_oid)? { bail!("protected ref '{}' requires review approval for {}", r.name, layr_core::short_oid(&r.target_oid)); }
                }
                Ok(())
            };
            match Repo::apply_synced_ref_tx(tx, r, peer_opt.is_none(), gate)? {
                SyncRefOutcome::Unchanged => resp.accepted_refs += 1,
                SyncRefOutcome::Applied { old } => {
                    resp.accepted_refs += 1;
                    if r.layer == layr_core::MAIN_LAYER { main_moved.push(r.name.clone()); }
                    moved.push((r.name.clone(), old, r.target_oid.clone()));
                }
                SyncRefOutcome::Skipped => resp.skipped_refs += 1,
                SyncRefOutcome::Refused(why) => resp.refused_refs.push(why),
            }
        }
        Repo::record_synced_refs_tx(tx, source, &before_refs, &moved)?;

        for ce in &req.cache_entries {
            ce.warm_root().apply_synced_tx(tx, &ce.commit_oid, ce.created_at, ce.last_used_at)?;
            resp.accepted_caches += 1;
        }
        for ac in &req.action_cache {
            upsert_action_cache(tx, ac)?;
            resp.accepted_action_caches += 1;
        }
        Ok(main_moved)
    });
    drop(gc_barrier);
    let main_moved = res.map_err(|e| {
        let msg = e.to_string();
        if msg.contains("immutable") || msg.contains("protected ref") {
            HttpError::forbidden(msg)
        } else if msg.contains("invalid Git ref name")
            || msg.contains("refusing ")
            || msg.contains("encrypted layer")
            || msg.contains("missing git object")
        {
            HttpError::bad_request(msg)
        } else if msg.contains("push lease mismatch") {
            HttpError { status: StatusCode::CONFLICT, message: msg }
        } else {
            HttpError::internal(e)
        }
    })?;
    repo.mirror_moved_main_refs(&main_moved);
    Ok(resp)
}

#[derive(Default)]
struct ServerMetrics {
    requests_total: AtomicU64,
    action_hits_total: AtomicU64,
    action_misses_total: AtomicU64,
    meta_not_modified_total: AtomicU64,
    bytes_sent_total: AtomicU64,
    bytes_received_total: AtomicU64,
    pool_stats_cache: Mutex<Option<(Instant, u64, u64)>>,
}

impl ServerMetrics {
    fn new() -> Self {
        Self::default()
    }
    fn record_stored(&self, count: u64, bytes: u64) {
        if let Some((_, b, sz)) = self.pool_stats_cache.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            *b += count;
            *sz += bytes;
        }
    }
    async fn pool_stats(&self, pool: ObjectPool) -> (u64, u64) {
        if let Some((at, blobs, bytes)) = *self.pool_stats_cache.lock().unwrap_or_else(|e| e.into_inner())
            && at.elapsed() < POOL_STATS_CACHE_TTL
        {
            return (blobs, bytes);
        }
        let (blobs, bytes) = tokio::task::spawn_blocking(move || pool.disk_stats().unwrap_or((0, 0))).await.unwrap_or((0, 0));
        *self.pool_stats_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), blobs, bytes));
        (blobs, bytes)
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ProjectActionCacheCounters {
    hits: u64,
    direct_hits: u64,
    remote_hits: u64,
    remote_errors: u64,
    misses: u64,
}

fn escape_prom_label(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

async fn render_prometheus_metrics(state: &ServerState) -> String {
    use std::fmt::Write as _;
    let m = &state.metrics;
    let (pool_blobs, pool_bytes) = m.pool_stats(state.pool.clone()).await;
    let count = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
    let projects_dir = state.home.join("projects");
    let project_stats: Vec<(String, ProjectActionCacheCounters)> = tokio::task::spawn_blocking(move || {
        let mut items = Vec::new();
        for entry in std::fs::read_dir(&projects_dir).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.is_dir()
                && let Some(name) = entry.file_name().to_str().map(str::to_string)
                && let Ok(raw) = std::fs::read_to_string(p.join("action_cache_stats.json"))
                && let Ok(c) = serde_json::from_str::<ProjectActionCacheCounters>(&raw)
            {
                items.push((name, c));
            }
        }
        items.sort_by(|a, b| a.0.cmp(&b.0));
        items
    })
    .await
    .unwrap_or_default();

    let mut out = String::with_capacity(1024 + project_stats.len() * 256);
    for (name, ty, help, val) in [
        (
            "layr_peer_requests_total",
            "counter",
            "Total HTTP requests handled by this Layr peer server.",
            count(&m.requests_total),
        ),
        (
            "layr_peer_action_hits_total",
            "counter",
            "Total remote action cache hits served by this Layr peer server.",
            count(&m.action_hits_total),
        ),
        (
            "layr_peer_action_misses_total",
            "counter",
            "Total remote action cache misses on this Layr peer server.",
            count(&m.action_misses_total),
        ),
        (
            "layr_peer_meta_not_modified_total",
            "counter",
            "Project meta requests answered 304 Not Modified by this Layr peer server.",
            count(&m.meta_not_modified_total),
        ),
        (
            "layr_peer_bytes_sent_total",
            "counter",
            "Total HTTP response body bytes sent by this Layr peer server.",
            count(&m.bytes_sent_total),
        ),
        (
            "layr_peer_bytes_received_total",
            "counter",
            "Total HTTP request body bytes received by this Layr peer server.",
            count(&m.bytes_received_total),
        ),
        ("layr_object_pool_blobs", "gauge", "Total objects stored in the local Layr object pool.", pool_blobs),
        ("layr_object_pool_bytes", "gauge", "Total bytes stored in the local Layr object pool.", pool_bytes),
    ] {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {ty}\n{name} {val}");
    }
    let proj_metrics: &[(&str, &str, fn(&ProjectActionCacheCounters) -> u64)] = &[
        ("layr_action_cache_hits_total", "Total action cache hits per project.", |s| s.hits),
        ("layr_action_cache_direct_hits_total", "Total direct-mode action cache hits per project.", |s| s.direct_hits),
        ("layr_action_cache_remote_hits_total", "Total remote peer action cache hits per project.", |s| s.remote_hits),
        ("layr_action_cache_remote_errors_total", "Total remote action cache errors per project.", |s| s.remote_errors),
        ("layr_action_cache_misses_total", "Total action cache misses per project.", |s| s.misses),
    ];
    for &(name, help, get) in proj_metrics {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} counter");
        for (proj, stats) in &project_stats {
            let _ = writeln!(out, "{name}{{project=\"{}\"}} {}", escape_prom_label(proj), get(stats));
        }
    }

    out
}

struct ServerState {
    home: PathBuf,
    pool: ObjectPool,
    gc: Arc<GcCoordinator>,
    policy: Arc<crate::policy::StorePolicyState>,
    pair_state: Option<Arc<PeerPairState>>,
    remote_run_handler: Option<RemoteRunHandler>,
    metrics: ServerMetrics,
}

/// Live HTTP/1.1 + HTTP/2 Peer Server serving objects, metadata, pairing, and remote runs.
pub struct PeerServer {
    local_addr: SocketAddr,
    pool: ObjectPool,
    gc: Arc<GcCoordinator>,
    policy: Arc<crate::policy::StorePolicyState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl PeerServer {
    /// Bind and start serving Layr v2 peer endpoints on `listen_addr` (e.g. `"127.0.0.1:0"`).
    pub async fn bind(
        home: impl AsRef<Path>,
        listen_addr: &str,
        pair_state: Option<Arc<PeerPairState>>,
        remote_run_handler: Option<RemoteRunHandler>,
    ) -> Result<Self> {
        Self::bind_with_policy(home, listen_addr, pair_state, remote_run_handler, crate::policy::StorePolicy::default()).await
    }

    pub async fn bind_with_policy(
        home: impl AsRef<Path>,
        listen_addr: &str,
        pair_state: Option<Arc<PeerPairState>>,
        remote_run_handler: Option<RemoteRunHandler>,
        store_policy: crate::policy::StorePolicy,
    ) -> Result<Self> {
        let home = home.as_ref().to_path_buf();
        let _ = GlobalConfig::load_or_init(&home)?;
        let pool = ObjectPool::open(home.join("objects"))?;
        let gc = Arc::new(GcCoordinator::new());
        let policy = Arc::new(crate::policy::StorePolicyState::new(store_policy));
        let listener = TcpListener::bind(listen_addr).await.with_context(|| format!("bind PeerServer on {listen_addr}"))?;
        let local_addr = listener.local_addr()?;
        let state = Arc::new(ServerState {
            home,
            pool: pool.clone(),
            gc: gc.clone(),
            policy: policy.clone(),
            pair_state,
            remote_run_handler,
            metrics: ServerMetrics::new(),
        });
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue; };
                        let _ = stream.set_nodelay(true);
                        let state = state.clone();
                        tokio::spawn(async move {
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let state = state.clone();
                                async move { Ok::<_, std::convert::Infallible>(handle_http_request(state, req).await) }
                            });
                            let _ = AutoConnBuilder::new(TokioExecutor::new()).serve_connection(TokioIo::new(stream), svc).await;
                        });
                    }
                }
            }
        });
        Ok(Self { local_addr, pool, gc, policy, shutdown_tx: Some(shutdown_tx), task: Some(task) })
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
    pub fn http_url(&self) -> String {
        format!("http://{}", self.local_addr)
    }
    pub fn peer_url(&self) -> String {
        format!("peer://{}", self.local_addr)
    }
    pub fn gc_coordinator(&self) -> Arc<GcCoordinator> {
        self.gc.clone()
    }
    pub fn policy_state(&self) -> Arc<crate::policy::StorePolicyState> {
        self.policy.clone()
    }
    pub fn object_pool(&self) -> ObjectPool {
        self.pool.clone()
    }
    /// Gracefully stop accepting new connections.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }
    fn stop_inner(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

impl Drop for PeerServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn reply(status: StatusCode, content_type: &'static str, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    let mut resp = Response::new(Full::new(body.into()));
    *resp.status_mut() = status;
    resp.headers_mut().insert(http::header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp
}

fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response<Full<Bytes>> {
    reply(status, "application/json", serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec()))
}

/// Strong ETag of a `/meta` reply body.
pub fn meta_etag(body: &[u8]) -> String {
    format!("\"m-{}\"", &blake3::hash(body).to_hex()[..32])
}

fn if_none_match(headers: &http::HeaderMap, etag: &str) -> bool {
    headers
        .get_all(http::header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.split(',').any(|tag| tag.trim() == etag))
}

fn error_response(err: HttpError) -> Response<Full<Bytes>> {
    json_response(err.status, &serde_json::json!({ "error": err.message }))
}

async fn handle_http_request(state: Arc<ServerState>, req: Request<Incoming>) -> Response<Full<Bytes>> {
    state.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
    let resp = match dispatch_request(state.clone(), req).await {
        Ok(resp) => resp,
        Err(err) => error_response(err),
    };
    if let Some(len) = resp.body().size_hint().exact() {
        state.metrics.bytes_sent_total.fetch_add(len, Ordering::Relaxed);
    }
    resp
}

fn authenticate_request(
    home: &Path,
    project_opt: Option<&str>,
    method: &Method,
    path_and_query: &str,
    headers: &http::HeaderMap,
    body: &[u8],
    required_cap: &str,
) -> std::result::Result<PeerRecord, HttpError> {
    let header_str = |name: &'static str| -> std::result::Result<&str, HttpError> {
        headers.get(name).and_then(|v| v.to_str().ok()).ok_or_else(|| HttpError::unauthorized(format!("missing {name} header")))
    };
    let (peer_id, ts, sig) = (header_str(HEADER_PEER)?, header_str(HEADER_TS)?, header_str(HEADER_SIG)?);
    let peer = find_peer_in_home(home, project_opt, peer_id)
        .map_err(HttpError::internal)?
        .ok_or_else(|| HttpError::unauthorized(format!("unknown peer '{peer_id}'")))?;
    verify_request_sig(&peer, method.as_str(), path_and_query, ts, body, sig)
        .map_err(|e| HttpError::unauthorized(e.to_string()))?;
    if !has_cap(&peer, required_cap) {
        return Err(HttpError::forbidden(format!("peer '{}' lacks required capability '{required_cap}'", peer.peer_id)));
    }
    Ok(peer)
}

fn parse_body_json<T: for<'de> Deserialize<'de>>(body: &[u8], label: &str) -> std::result::Result<T, HttpError> {
    serde_json::from_slice(body).map_err(|e| HttpError::bad_request(format!("invalid {label} JSON: {e}")))
}

async fn dispatch_request(
    state: Arc<ServerState>,
    req: Request<Incoming>,
) -> std::result::Result<Response<Full<Bytes>>, HttpError> {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let path = uri.path().to_string();
    let path_and_query = uri.path_and_query().map(|pq| pq.as_str().to_string()).unwrap_or_else(|| path.clone());
    // Peer query params stay raw (matching client serialization and signed `path_and_query`)
    // so literal percent-containing identifiers like `team%41` round-trip unchanged.
    let query: BTreeMap<String, String> = uri
        .query()
        .unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (k.to_owned(), v.to_owned())
        })
        .collect();
    let headers = req.headers().clone();

    let body_bytes =
        req.into_body().collect().await.map_err(|e| HttpError::bad_request(format!("read request body: {e}")))?.to_bytes();
    state.metrics.bytes_received_total.fetch_add(body_bytes.len() as u64, Ordering::Relaxed);

    // 1. GET /v2/health
    if method == Method::GET && path == "/v2/health" {
        let cfg = GlobalConfig::load_or_init(&state.home).map_err(HttpError::internal)?;
        return Ok(json_response(
            StatusCode::OK,
            &HealthResponse {
                peer_id: cfg.peer.id,
                name: cfg.peer.name,
                pub_sign: cfg.peer.sign_public_b64,
                pub_box: cfg.peer.box_public_b64,
                version: "2".into(),
                push_expect_cas: true,
            },
        ));
    }
    if method == Method::GET && path == "/metrics" {
        return Ok(reply(StatusCode::OK, PROMETHEUS_CONTENT_TYPE, render_prometheus_metrics(&state).await));
    }
    if method == Method::POST && path == "/v2/pair" {
        let Some(ps) = &state.pair_state else {
            return Err(HttpError::forbidden("pairing is not enabled on this server"));
        };
        let pair_req: PairRequest = parse_body_json(&body_bytes, "PairRequest")?;
        let resp = handle_pair_request(&state.home, ps, pair_req).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("pairing code") { HttpError::unauthorized(msg) } else { HttpError::bad_request(msg) }
        })?;
        return Ok(json_response(StatusCode::OK, &resp));
    }

    let auth = |project: Option<&str>, scope: &str| {
        authenticate_request(&state.home, project, &method, &path_and_query, &headers, &body_bytes, scope)
    };
    let open_or_init_repo = |project: &str, peer: &PeerRecord| -> std::result::Result<Repo, HttpError> {
        if project_db_path(&state.home, project).is_file() {
            Repo::open(&state.home, project).map_err(HttpError::storage)
        } else {
            let r = Repo::init(&state.home, project).map_err(HttpError::storage)?;
            let _ = register_peer(&r.db, peer);
            Ok(r)
        }
    };

    if let Some(sub) = path.strip_prefix("/v2/admin/") {
        let _peer = auth(None, if method == Method::GET { "read" } else { "write" })?;
        let body =
            crate::policy::handle_admin_endpoint(&method, sub, &body_bytes, &state.home, &state.pool, &state.gc, &state.policy)
                .await
                .map_err(|(s, m)| HttpError::new(s, m))?;
        return Ok(reply(StatusCode::OK, "application/json", body));
    }

    // 3. POST /v2/objects/has
    if method == Method::POST && path == "/v2/objects/has" {
        let _peer = auth(None, "read")?;
        let req_obj: ObjectsHasRequest = parse_body_json(&body_bytes, "ObjectsHasRequest")?;
        let (pool, gc, _gc_guard) = (state.pool.clone(), state.gc.clone(), state.gc.read_owned().await);
        let resp = tokio::task::spawn_blocking(move || {
            let _g = _gc_guard;
            let blob_res: Vec<_> = req_obj
                .blobs
                .into_par_iter()
                .filter_map(|s| ObjectId::from_hex(&s).ok().map(|id| (pool.touch_blob_if_present(&id), id, s)))
                .collect();
            let (oids, names): (Vec<_>, Vec<_>) =
                req_obj.git.into_iter().filter_map(|s| GitOid::from_hex(&s).ok().map(|oid| (oid, s))).unzip();
            let missing = pool.missing_git_for_transfer(&oids).map_err(HttpError::internal)?;
            let (mut resp, mut pin_b, mut pin_g) = (ObjectsHasResponse::default(), Vec::new(), Vec::new());
            for (have, id, s) in blob_res {
                if have {
                    pin_b.push(id);
                    resp.have_blobs.push(s);
                } else {
                    resp.missing_blobs.push(s);
                }
            }
            for (oid, s) in oids.into_iter().zip(names) {
                if missing.contains(&oid) {
                    resp.missing_git.push(s);
                } else {
                    pin_g.push(oid);
                    resp.have_git.push(s);
                }
            }
            gc.pin_objects(&pin_b, &pin_g);
            Ok::<_, HttpError>(resp)
        })
        .await
        .map_err(|e| HttpError::internal(anyhow!("objects/has task panicked: {e}")))??;
        return Ok(json_response(StatusCode::OK, &resp));
    }

    // 3b. POST /v2/objects/batch-put (LBP1 binary batch upload)
    if method == Method::POST && path == "/v2/objects/batch-put" {
        let _peer = auth(None, "write")?;
        let (pool, gc, gc_guard, body_for_put) =
            (state.pool.clone(), state.gc.clone(), state.gc.read_owned().await, body_bytes.clone());
        let (stored_blobs, stored_git) = tokio::task::spawn_blocking(move || {
            let _gc_guard = gc_guard;
            let frames = decode_batch_frames(&body_for_put).map_err(|e| HttpError::bad_request(e.to_string()))?;
            let (mut parsed_blobs, mut parsed_git) = (Vec::new(), Vec::new());
            for (kind, id, data) in frames {
                match kind {
                    BATCH_KIND_BLOB => parsed_blobs.push((
                        ObjectId::from_hex(&id).map_err(|e| HttpError::bad_request(format!("invalid blob id: {e}")))?,
                        data,
                    )),
                    BATCH_KIND_GIT => parsed_git.push((
                        GitOid::from_hex(&id).map_err(|e| HttpError::bad_request(format!("invalid git oid: {e}")))?,
                        data,
                    )),
                    _ => return Err(HttpError::bad_request("unknown LBP1 batch object kind")),
                }
            }
            let (nb, ng) = (parsed_blobs.len(), parsed_git.len());
            parsed_blobs
                .par_iter()
                .try_for_each(|(oid, data)| pool.put_blob_raw_frame(oid, data, false))
                .map_err(HttpError::internal)?;
            parsed_git.par_iter().try_for_each(|(oid, data)| pool.put_git_raw(oid, data)).map_err(HttpError::internal)?;
            gc.pin_objects(
                &parsed_blobs.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                &parsed_git.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            );
            Ok::<_, HttpError>((nb, ng))
        })
        .await
        .map_err(|e| HttpError::internal(anyhow!("objects/batch-put task panicked: {e}")))??;
        state.metrics.record_stored((stored_blobs + stored_git) as u64, body_bytes.len() as u64);
        return Ok(json_response(
            StatusCode::OK,
            &serde_json::json!({ "stored_blobs": stored_blobs, "stored_git": stored_git, "skipped": 0 }),
        ));
    }

    // 3c. POST /v2/objects/batch-get (JSON request -> LBP1 binary response)
    if method == Method::POST && path == "/v2/objects/batch-get" {
        let _peer = auth(None, "read")?;
        let req_obj: ObjectsHasRequest = parse_body_json(&body_bytes, "batch-get")?;
        let pool = state.pool.clone();
        let encoded = tokio::task::spawn_blocking(move || {
            let blob_frames: Vec<_> = req_obj
                .blobs
                .into_par_iter()
                .filter_map(|s| {
                    ObjectId::from_hex(&s).ok().and_then(|id| pool.get_blob_raw_frame(&id).ok()).map(|f| (BATCH_KIND_BLOB, s, f))
                })
                .collect();
            let git_frames: Vec<_> = req_obj
                .git
                .into_par_iter()
                .filter_map(|s| {
                    GitOid::from_hex(&s).ok().and_then(|oid| pool.get_git_raw(&oid).ok()).map(|r| (BATCH_KIND_GIT, s, r))
                })
                .collect();
            let (mut items, mut total_bytes) = (Vec::with_capacity(blob_frames.len() + git_frames.len()), 0usize);
            for (kind, id_str, data) in blob_frames.into_iter().chain(git_frames) {
                if !items.is_empty() && total_bytes + data.len() > MAX_BATCH_GET_BYTES {
                    break;
                }
                total_bytes += data.len();
                items.push((kind, id_str, data));
            }
            encode_batch_frames(&items)
        })
        .await
        .map_err(|e| HttpError::internal(anyhow!("objects/batch-get task panicked: {e}")))?;
        return Ok(reply(StatusCode::OK, "application/octet-stream", encoded));
    }

    // 4 & 5. GET/PUT /v2/objects/{blob,git}/{id}
    if let Some((is_blob, id_hex)) = path
        .strip_prefix("/v2/objects/blob/")
        .map(|s| (true, s))
        .or_else(|| path.strip_prefix("/v2/objects/git/").map(|s| (false, s)))
    {
        if id_hex.contains('/') || id_hex.is_empty() {
            return Err(HttpError::bad_request(if is_blob { "invalid blob id path" } else { "invalid git oid path" }));
        }
        let pool = &state.pool;
        match method {
            Method::GET => {
                let _peer = auth(None, "read")?;
                let bytes = if is_blob {
                    let oid =
                        ObjectId::from_hex(id_hex).map_err(|e| HttpError::bad_request(format!("invalid blob ObjectId: {e}")))?;
                    if !pool.has_blob(&oid) {
                        return Err(HttpError::not_found(format!("blob {oid} not found")));
                    }
                    pool.get_blob_raw_frame(&oid).map_err(HttpError::internal)?
                } else {
                    let git_oid = GitOid::from_hex(id_hex).map_err(|e| HttpError::bad_request(format!("invalid GitOid: {e}")))?;
                    if !pool.has_git(&git_oid) {
                        return Err(HttpError::not_found(format!("git object {git_oid} not found")));
                    }
                    pool.get_git_raw(&git_oid).map_err(HttpError::internal)?
                };
                return Ok(reply(StatusCode::OK, "application/octet-stream", bytes));
            }
            Method::PUT => {
                let (_peer, _gc_guard) = (auth(None, "write")?, state.gc.read_owned().await);
                let (key, val) = if is_blob {
                    let oid =
                        ObjectId::from_hex(id_hex).map_err(|e| HttpError::bad_request(format!("invalid blob ObjectId: {e}")))?;
                    let is_private = query.get("private").is_some_and(|v| v == "1" || v == "true");
                    validate_raw_blob_frame(&body_bytes).map_err(|e| HttpError::bad_request(e.to_string()))?;
                    pool.put_blob_raw_frame(&oid, &body_bytes, is_private).map_err(|e| HttpError::bad_request(e.to_string()))?;
                    state.gc.pin_objects(&[oid], &[]);
                    ("id", oid.to_hex())
                } else {
                    let git_oid = GitOid::from_hex(id_hex).map_err(|e| HttpError::bad_request(format!("invalid GitOid: {e}")))?;
                    pool.put_git_raw(&git_oid, &body_bytes).map_err(|e| HttpError::bad_request(e.to_string()))?;
                    state.gc.pin_objects(&[], &[git_oid]);
                    ("oid", git_oid.to_hex())
                };
                state.metrics.record_stored(1, body_bytes.len() as u64);
                return Ok(json_response(StatusCode::OK, &serde_json::json!({ "stored": true, key: val })));
            }
            _ => return Err(HttpError::new(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")),
        }
    }

    // 6. /v2/projects/{project}/{meta|push|run} and /v2/projects/{project}/action/{key}
    if let Some(rest) = path.strip_prefix("/v2/projects/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if !parts.is_empty() && (parts[0].contains("..") || parts[0].contains('\\')) {
            return Err(HttpError::bad_request("invalid project name"));
        }
        if parts.len() == 3 && !parts[0].is_empty() && parts[1] == "action" {
            let (project, key) = (parts[0], parts[2]);
            if key.is_empty()
                || key.len() > 256
                || !key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.'))
            {
                return Err(HttpError::bad_request("invalid action cache key"));
            }
            match method {
                Method::GET => {
                    let _peer = auth(Some(project), "read")?;
                    if !project_db_path(&state.home, project).is_file() {
                        return Err(HttpError::not_found(format!("project '{project}' not found")));
                    }
                    let repo = Repo::open(&state.home, project).map_err(HttpError::storage)?;
                    let oid_opt = repo
                        .db
                        .query_opt("SELECT object_id FROM action_cache WHERE key = ?1", params![key], |r| r.get::<_, String>(0))
                        .map_err(HttpError::internal)?
                        .and_then(|s| ObjectId::from_hex(&s).ok());
                    let Some(oid) = oid_opt else {
                        state.metrics.action_misses_total.fetch_add(1, Ordering::Relaxed);
                        return Err(HttpError::not_found(format!("action key '{key}' not found")));
                    };
                    let Ok(payload) = state.pool.get_blob(&oid) else {
                        state.metrics.action_misses_total.fetch_add(1, Ordering::Relaxed);
                        return Err(HttpError::not_found(format!("action blob {oid} not found")));
                    };
                    state.metrics.action_hits_total.fetch_add(1, Ordering::Relaxed);
                    let now = layr_core::now_unix();
                    let _ = repo.db.write(|tx| {
                        tx.execute("UPDATE action_cache SET last_used_at = ?1 WHERE key = ?2", params![now, key])?;
                        Ok(())
                    });
                    let mut resp = reply(StatusCode::OK, "application/octet-stream", payload);
                    resp.headers_mut().insert(HEADER_OBJECT_ID, HeaderValue::from_str(&oid.to_hex()).expect("hex object id"));
                    return Ok(resp);
                }
                Method::PUT => {
                    let peer = auth(Some(project), "write")?;
                    let expected_oid_hex = headers
                        .get(HEADER_OBJECT_ID)
                        .and_then(|v| v.to_str().ok())
                        .ok_or_else(|| HttpError::bad_request(format!("missing {HEADER_OBJECT_ID} header")))?;
                    let expected_oid = ObjectId::from_hex(expected_oid_hex)
                        .map_err(|e| HttpError::bad_request(format!("invalid object id: {e}")))?;
                    let computed_oid = ObjectPool::blob_object_id(&body_bytes).map_err(HttpError::internal)?;
                    if computed_oid != expected_oid {
                        return Err(HttpError::bad_request(format!(
                            "action payload digest mismatch: header={expected_oid} computed={computed_oid}"
                        )));
                    }
                    let repo = open_or_init_repo(project, &peer)?;
                    repo.db.ensure_writable().map_err(HttpError::storage)?;
                    let _gc_guard = state.gc.read_owned().await;
                    let _gc_barrier = state.pool.lock_gc_shared().map_err(HttpError::storage)?;
                    let now = layr_core::now_unix();
                    let row = ActionCacheRecord {
                        key: key.to_string(),
                        object_id: computed_oid.to_hex(),
                        bytes: body_bytes.len() as u64,
                        created_at: now,
                        last_used_at: now,
                    };
                    let stored_oid = repo
                        .db
                        .write(|tx| {
                            upsert_action_cache(tx, &row)?;
                            state.pool.put_blob(&body_bytes)
                        })
                        .map_err(HttpError::storage)?;
                    state.gc.pin_objects(&[stored_oid], &[]);
                    state.metrics.record_stored(1, body_bytes.len() as u64);
                    state.gc.note_metadata_commit();
                    return Ok(json_response(
                        StatusCode::OK,
                        &serde_json::json!({ "stored": true, "key": key, "object_id": stored_oid.to_hex() }),
                    ));
                }
                _ => return Err(HttpError::new(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")),
            }
        }
        if parts.len() == 2 && !parts[0].is_empty() {
            let (project, action) = (parts[0], parts[1]);
            match (method.clone(), action) {
                (Method::GET, "meta") => {
                    let peer = auth(Some(project), "read")?;
                    if !project_db_path(&state.home, project).is_file() {
                        return Err(HttpError::not_found(format!("project '{project}' not found")));
                    }
                    let repo = Repo::open(&state.home, project).map_err(HttpError::storage)?;
                    let include_caches = query.get("include_caches").is_none_or(|v| v != "0" && v != "false");
                    let requested: Option<BTreeSet<String>> = query
                        .get("layers")
                        .map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect());
                    let effective: BTreeSet<String> = repo
                        .list_layers()
                        .map_err(HttpError::internal)?
                        .into_iter()
                        .map(|l| l.name)
                        .filter(|lname| {
                            requested.as_ref().is_none_or(|s| s.contains("*") || s.contains(lname))
                                && has_layer_cap_for_project(&peer, project, lname)
                        })
                        .collect();
                    let mut snap =
                        read_project_meta_snapshot(&repo, Some(&effective), include_caches).map_err(HttpError::internal)?;
                    if let Some(since_ts) = query.get("since_ts").and_then(|s| s.parse::<i64>().ok()) {
                        snap.commits.retain(|c| c.timestamp >= since_ts);
                        snap.cache_entries.retain(|ce| ce.last_used_at >= since_ts);
                        snap.changes.retain(|ch| ch.updated_at >= since_ts);
                        snap.attachments.retain(|att| att.created_at >= since_ts);
                    }
                    // The ETag is the digest of the exact reply. A client that sends it back
                    // gets 304 without a body while nothing it can see has changed.
                    let body = serde_json::to_vec(&snap).map_err(|e| HttpError::internal(e.into()))?;
                    let etag = meta_etag(&body);
                    let reply = Response::builder().header(http::header::ETAG, &etag);
                    if if_none_match(&headers, &etag) {
                        state.metrics.meta_not_modified_total.fetch_add(1, Ordering::Relaxed);
                        return Ok(reply
                            .status(StatusCode::NOT_MODIFIED)
                            .body(Full::new(Bytes::new()))
                            .expect("build 304 response"));
                    }
                    return Ok(reply
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .body(Full::new(Bytes::from(body)))
                        .expect("build meta response"));
                }
                (Method::POST, "push") => {
                    let (peer, push_req, _gc_guard) = (
                        auth(Some(project), "write")?,
                        parse_body_json::<ProjectPushRequest>(&body_bytes, "ProjectPushRequest")?,
                        state.gc.read_owned().await,
                    );
                    if let Err(msg) = state.policy.policy.validate_push_entries(&push_req.cache_entries) {
                        return Err(HttpError::new(StatusCode::PAYLOAD_TOO_LARGE, msg));
                    }
                    let repo = open_or_init_repo(project, &peer)?;
                    let source = format!("peer {} ({})", peer.name, layr_core::short_oid(&peer.peer_id));
                    let (peer_c, source_c) = (peer.clone(), source.clone());
                    let has_caches = !push_req.cache_entries.is_empty();
                    let resp = tokio::task::spawn_blocking(move || {
                        apply_project_meta_checked(&repo, &push_req, Some(&peer_c), &source_c)
                    })
                    .await
                    .map_err(|e| HttpError::internal(anyhow!("push apply task panicked: {e}")))??;
                    state.gc.note_metadata_commit();
                    for why in &resp.refused_refs {
                        eprintln!("layr peer: refused ref from {source} for '{project}': {why}");
                    }
                    if has_caches && state.policy.policy.max_pool_bytes > 0 {
                        let st = state.clone();
                        tokio::spawn(async move {
                            st.policy.maybe_signal_watermark(st.metrics.pool_stats(st.pool.clone()).await.1);
                        });
                    }
                    return Ok(json_response(StatusCode::OK, &resp));
                }
                (Method::POST, "run") => {
                    let peer = auth(Some(project), "run")?;
                    let Some(handler) = state.remote_run_handler.clone() else {
                        return Err(HttpError::new(
                            StatusCode::NOT_IMPLEMENTED,
                            "remote run execution is not enabled on this peer",
                        ));
                    };
                    let mut run_req: RemoteRunRequest = parse_body_json(&body_bytes, "RemoteRunRequest")?;
                    run_req.project = project.to_string();
                    run_req.requester_peer_id = Some(peer.peer_id);
                    let run_resp = tokio::task::spawn_blocking(move || handler(run_req))
                        .await
                        .map_err(|e| HttpError::internal(anyhow!("remote run task panicked: {e}")))?
                        .map_err(HttpError::internal)?;
                    return Ok(json_response(StatusCode::OK, &run_resp));
                }
                _ => {}
            }
        }
    }

    Err(HttpError::not_found(format!("unknown endpoint: {method} {path}")))
}

// =============================================================================
// PeerClient (Async + Blocking wrappers with Ed25519 request signing)
// =============================================================================

/// Signed HTTP/1.1 + HTTP/2 client for talking to any `peer://` or `layr://` server.
#[derive(Clone)]
pub struct PeerClient {
    base_url: String,
    local_peer: LocalPeerConfig,
    client: reqwest::Client,
    bearer_token: Option<String>,
}

fn resolve_bearer_token(explicit: Option<&str>) -> Option<String> {
    let read_val = |raw: &str| -> Option<String> {
        let t = raw.trim();
        if t.is_empty() {
            return None;
        }
        if let Some(p) = t.strip_prefix("file:").or_else(|| t.strip_prefix('@')) {
            let tok = std::fs::read_to_string(p.trim()).ok()?.trim().to_string();
            return (!tok.is_empty()).then_some(tok);
        }
        Some(t.to_string())
    };
    explicit
        .and_then(read_val)
        .or_else(|| std::env::var("LAYR_GATEWAY_TOKEN").ok().and_then(|v| read_val(&v)))
        .or_else(|| std::env::var("LAYR_GATEWAY_TOKEN_FILE").ok().and_then(|p| read_val(&format!("file:{}", p.trim()))))
}

impl std::fmt::Debug for PeerClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerClient").field("base_url", &self.base_url).field("peer_id", &self.local_peer.id).finish()
    }
}

impl PeerClient {
    pub fn new(base_url: impl Into<String>, local_peer: LocalPeerConfig) -> Result<Self> {
        Self::new_with_timeout(base_url, local_peer, Duration::from_secs(120))
    }

    pub fn new_with_timeout(base_url: impl Into<String>, local_peer: LocalPeerConfig, timeout: Duration) -> Result<Self> {
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            local_peer,
            client: build_http_client_with_timeout(timeout)?,
            bearer_token: resolve_bearer_token(None),
        })
    }

    /// Attach an explicit Bearer token (inline token or `@/path/to/file` / `file:/path/to/file`),
    /// falling back to `LAYR_GATEWAY_TOKEN` / `LAYR_GATEWAY_TOKEN_FILE` if `None`.
    pub fn with_bearer_token(mut self, token: Option<String>) -> Self {
        self.bearer_token = resolve_bearer_token(token.as_deref());
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn send_signed_extra(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: Vec<u8>,
        content_type: Option<&str>,
        extra_headers: &[(&str, &str)],
    ) -> Result<reqwest::Response> {
        let auth = sign_request(&self.local_peer, method.as_str(), path_and_query, &body)?;
        let url = format!("{}{path_and_query}", self.base_url);
        let mut req = self
            .client
            .request(method, &url)
            .header(HEADER_PEER, auth.peer_id)
            .header(HEADER_TS, auth.ts)
            .header(HEADER_SIG, auth.sig);
        if let Some(tok) = &self.bearer_token {
            req = req.header("authorization", format!("Bearer {tok}"));
        }
        if let Some(ct) = content_type {
            req = req.header("content-type", ct);
        }
        for (k, v) in extra_headers {
            req = req.header(*k, *v);
        }
        if !body.is_empty() {
            req = req.body(body);
        }
        req.send().await.with_context(|| format!("HTTP request {url}"))
    }

    pub(crate) async fn send_signed(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<reqwest::Response> {
        self.send_signed_extra(method, path_and_query, body, content_type, &[]).await
    }
    pub(crate) async fn ensure_ok(resp: reqwest::Response, label: &str) -> Result<reqwest::Response> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().await.unwrap_or_default();
        let hint = if body.contains("unknown v2 endpoint") {
            "; a Layr Cloud remote URL must name this project: <origin>/v2/p/<project>"
        } else {
            ""
        };
        bail!("{label} failed ({status}): {}{hint}", body.trim())
    }
    /// Signed `GET`; a 404 reply is `None`.
    async fn get_opt(&self, path: &str) -> Result<Option<reqwest::Response>> {
        let resp = self.send_signed(reqwest::Method::GET, path, Vec::new(), None).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Self::ensure_ok(resp, &format!("GET {path}")).await.map(Some)
    }
    async fn get_opt_bytes(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let Some(resp) = self.get_opt(path).await? else { return Ok(None) };
        Ok(Some(resp.bytes().await?.to_vec()))
    }
    /// Unsigned `GET` of a public endpoint.
    async fn get_public(&self, path: &str) -> Result<reqwest::Response> {
        let url = format!("{}{path}", self.base_url);
        let resp = self.client.get(&url).send().await.with_context(|| format!("GET {url}"))?;
        Self::ensure_ok(resp, &format!("GET {path}")).await
    }
    pub(crate) async fn post_signed_json<Req: Serialize + ?Sized, Resp: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        req: &Req,
        decode_label: &'static str,
    ) -> Result<Resp> {
        let resp = self.send_signed(reqwest::Method::POST, path, serde_json::to_vec(req)?, Some("application/json")).await?;
        Self::ensure_ok(resp, &format!("POST {path}")).await?.json().await.context(decode_label)
    }
    fn project_meta_path(project: &str, layers: Option<&[String]>, include_caches: bool, since_ts: Option<i64>) -> String {
        let mut params = Vec::new();
        if let Some(ls) = layers.filter(|l| !l.is_empty()) {
            params.push(format!("layers={}", ls.join(",")));
        }
        params.push(format!("include_caches={}", usize::from(include_caches)));
        if let Some(ts) = since_ts {
            params.push(format!("since_ts={ts}"));
        }
        format!("/v2/projects/{project}/meta?{}", params.join("&"))
    }

    async fn put_signed_bytes(&self, path: &str, body: &[u8], extra_headers: &[(&str, &str)]) -> Result<()> {
        let resp = self
            .send_signed_extra(reqwest::Method::PUT, path, body.to_vec(), Some("application/octet-stream"), extra_headers)
            .await?;
        Self::ensure_ok(resp, &format!("PUT {path}")).await?;
        Ok(())
    }

    // --- Async API ---

    pub async fn health(&self) -> Result<HealthResponse> {
        self.get_public("/v2/health").await?.json().await.context("decode HealthResponse")
    }

    pub async fn metrics(&self) -> Result<String> {
        self.get_public("/metrics").await?.text().await.context("decode Prometheus metrics body")
    }

    pub async fn has_objects(&self, blobs: &[ObjectId], git: &[GitOid]) -> Result<ObjectsHasResponse> {
        let payload = ObjectsHasRequest {
            blobs: blobs.iter().map(ObjectId::to_hex).collect(),
            git: git.iter().map(GitOid::to_hex).collect(),
        };
        self.post_signed_json("/v2/objects/has", &payload, "decode ObjectsHasResponse").await
    }

    pub async fn get_blob(&self, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        self.get_opt_bytes(&format!("/v2/objects/blob/{}", id.to_hex())).await
    }
    pub async fn put_blob(&self, id: &ObjectId, frame: &[u8], private: bool) -> Result<()> {
        self.put_signed_bytes(&format!("/v2/objects/blob/{}{}", id.to_hex(), if private { "?private=1" } else { "" }), frame, &[])
            .await
    }
    pub async fn get_git(&self, oid: &GitOid) -> Result<Option<Vec<u8>>> {
        self.get_opt_bytes(&format!("/v2/objects/git/{}", oid.to_hex())).await
    }
    pub async fn put_git(&self, oid: &GitOid, raw: &[u8]) -> Result<()> {
        self.put_signed_bytes(&format!("/v2/objects/git/{}", oid.to_hex()), raw, &[]).await
    }

    /// Batch-upload blobs & git objects in a single `LBP1` binary HTTP/2 request.
    /// Returns `Ok(true)` on success, `Ok(false)` if the remote does not support `batch-put` (404/405).
    pub async fn batch_put(&self, items: &[BatchFrame]) -> Result<bool> {
        if items.is_empty() {
            return Ok(true);
        }
        let resp = self
            .send_signed(reqwest::Method::POST, "/v2/objects/batch-put", encode_batch_frames(items), Some(BATCH_MEDIA_TYPE))
            .await?;
        if matches!(resp.status(), reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED) {
            return Ok(false);
        }
        Self::ensure_ok(resp, "POST /v2/objects/batch-put").await?;
        Ok(true)
    }

    /// Batch-download blobs & git objects in a single `LBP1` binary HTTP/2 reply.
    /// Returns `Ok(None)` if the remote does not support `batch-get` (404/405).
    pub async fn batch_get(&self, blobs: &[String], git: &[String]) -> Result<Option<Vec<BatchFrame>>> {
        if blobs.is_empty() && git.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let body = serde_json::to_vec(&ObjectsHasRequest { blobs: blobs.to_vec(), git: git.to_vec() })?;
        let resp = self.send_signed(reqwest::Method::POST, "/v2/objects/batch-get", body, Some("application/json")).await?;
        if matches!(resp.status(), reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED) {
            return Ok(None);
        }
        Ok(Some(decode_batch_frames(&Self::ensure_ok(resp, "POST /v2/objects/batch-get").await?.bytes().await?)?))
    }

    pub async fn get_project_meta(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
    ) -> Result<ProjectMetaSnapshot> {
        self.get_project_meta_since(project, layers, include_caches, None).await
    }

    pub async fn get_project_meta_since(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
        since_ts: Option<i64>,
    ) -> Result<ProjectMetaSnapshot> {
        let path = Self::project_meta_path(project, layers, include_caches, since_ts);
        Self::ensure_ok(self.send_signed(reqwest::Method::GET, &path, Vec::new(), None).await?, &format!("GET {path}"))
            .await?
            .json()
            .await
            .context("decode ProjectMetaSnapshot")
    }

    /// Like [`Self::get_project_meta`], but sends `etag` as `If-None-Match`. A peer that
    /// supports it answers 304, and the result is [`MetaFetch::NotModified`]. Older peers
    /// ignore the header and send the full snapshot without an ETag.
    pub async fn get_project_meta_if_changed(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
        etag: Option<&str>,
    ) -> Result<MetaFetch> {
        let path = Self::project_meta_path(project, layers, include_caches, None);
        let extra: Vec<(&str, &str)> = etag.map(|e| ("if-none-match", e)).into_iter().collect();
        let resp = self.send_signed_extra(reqwest::Method::GET, &path, Vec::new(), None, &extra).await?;
        if etag.is_some() && resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(MetaFetch::NotModified);
        }
        let resp = Self::ensure_ok(resp, &format!("GET {path}")).await?;
        let etag = resp.headers().get(reqwest::header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_string);
        let snapshot = resp.json().await.context("decode ProjectMetaSnapshot")?;
        Ok(MetaFetch::Changed { snapshot: Box::new(snapshot), etag })
    }

    pub async fn get_project_meta_opt(&self, project: &str, include_caches: bool) -> Result<Option<ProjectMetaSnapshot>> {
        let Some(resp) = self.get_opt(&Self::project_meta_path(project, None, include_caches, None)).await? else {
            return Ok(None);
        };
        resp.json().await.context("decode ProjectMetaSnapshot").map(Some)
    }

    pub async fn push_project_meta(&self, project: &str, req: &ProjectPushRequest) -> Result<ProjectPushResponse> {
        self.post_signed_json(&format!("/v2/projects/{project}/push"), req, "decode ProjectPushResponse").await
    }
    pub async fn remote_run(&self, project: &str, req: &RemoteRunRequest) -> Result<RemoteRunResponse> {
        self.post_signed_json(&format!("/v2/projects/{project}/run"), req, "decode RemoteRunResponse").await
    }
    pub async fn get_action(&self, project: &str, key: &str) -> Result<Option<(ObjectId, Vec<u8>)>> {
        let path = format!("/v2/projects/{project}/action/{key}");
        let Some(resp) = self.get_opt(&path).await? else { return Ok(None) };
        let oid_hex = resp
            .headers()
            .get(HEADER_OBJECT_ID)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow!("GET {path} missing {HEADER_OBJECT_ID} header"))?;
        Ok(Some((ObjectId::from_hex(oid_hex)?, resp.bytes().await?.to_vec())))
    }
    pub async fn put_action(&self, project: &str, key: &str, oid: &ObjectId, payload: &[u8]) -> Result<()> {
        self.put_signed_bytes(&format!("/v2/projects/{project}/action/{key}"), payload, &[(HEADER_OBJECT_ID, &oid.to_hex())])
            .await
    }

    // --- Blocking Wrappers (safe inside or outside Tokio runtimes) ---

    pub(crate) fn run_blocking<F, Fut, T>(&self, f: F) -> T
    where
        F: FnOnce(Self) -> Fut,
        Fut: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        block_on_net(f(self.clone()))
    }
    pub fn get_project_meta_blocking(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
    ) -> Result<ProjectMetaSnapshot> {
        let (p, l) = (project.to_string(), layers.map(|s| s.to_vec()));
        self.run_blocking(move |me| async move { me.get_project_meta(&p, l.as_deref(), include_caches).await })
    }
    pub fn get_project_meta_if_changed_blocking(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
        etag: Option<&str>,
    ) -> Result<MetaFetch> {
        let (p, l, e) = (project.to_string(), layers.map(|s| s.to_vec()), etag.map(str::to_string));
        self.run_blocking(move |me| async move {
            me.get_project_meta_if_changed(&p, l.as_deref(), include_caches, e.as_deref()).await
        })
    }
    pub fn get_project_meta_opt_blocking(&self, project: &str, include_caches: bool) -> Result<Option<ProjectMetaSnapshot>> {
        let p = project.to_string();
        self.run_blocking(move |me| async move { me.get_project_meta_opt(&p, include_caches).await })
    }
    pub fn push_project_meta_blocking(&self, project: &str, req: &ProjectPushRequest) -> Result<ProjectPushResponse> {
        let (p, r) = (project.to_string(), req.clone());
        self.run_blocking(move |me| async move { me.push_project_meta(&p, &r).await })
    }
    pub fn get_action_blocking(&self, project: &str, key: &str) -> Result<Option<(ObjectId, Vec<u8>)>> {
        let (p, k) = (project.to_string(), key.to_string());
        self.run_blocking(move |me| async move { me.get_action(&p, &k).await })
    }
    pub fn put_action_blocking(&self, project: &str, key: &str, oid: &ObjectId, payload: &[u8]) -> Result<()> {
        let (p, k, o, d) = (project.to_string(), key.to_string(), *oid, payload.to_vec());
        self.run_blocking(move |me| async move { me.put_action(&p, &k, &o, &d).await })
    }
    pub fn remote_run_blocking(&self, project: &str, req: &RemoteRunRequest) -> Result<RemoteRunResponse> {
        let (p, r) = (project.to_string(), req.clone());
        self.run_blocking(move |me| async move { me.remote_run(&p, &r).await })
    }
}
