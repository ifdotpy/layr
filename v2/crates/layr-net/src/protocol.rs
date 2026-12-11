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

use crate::pairing::{handle_pair_request, PairRequest, PairResponse, PeerPairState};
use crate::peer::{
    find_peer_in_home, has_cap, has_layer_cap, register_peer, sign_request, verify_request_sig,
    HEADER_PEER, HEADER_SIG, HEADER_TS,
};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body as _, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoConnBuilder;
use layr_core::{
    GlobalConfig, LayerRecord, LayerVisibility, LocalPeerConfig, PeerRecord, RefRecord, Repo,
};
use layr_objects::{GitOid, ObjectId, ObjectPool};
use rayon::prelude::*;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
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
const POOL_STATS_CACHE_TTL: Duration = Duration::from_secs(5);
const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

pub const BATCH_MAGIC: &[u8; 4] = b"LBP1";
pub const BATCH_MEDIA_TYPE: &str = "application/vnd.layr.batch-v2";
pub const BATCH_KIND_BLOB: u8 = 1;
pub const BATCH_KIND_GIT: u8 = 2;

pub fn encode_batch_frames(items: &[(u8, String, Vec<u8>)]) -> Vec<u8> {
    let total_len: usize = 8 + items
        .iter()
        .map(|(_, id, d)| 2 + id.len() + 4 + d.len())
        .sum::<usize>();
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(BATCH_MAGIC);
    out.extend_from_slice(&(items.len() as u32).to_be_bytes());
    for (kind, id, data) in items {
        out.push(*kind);
        out.push(id.len() as u8);
        out.extend_from_slice(id.as_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(data);
    }
    out
}

pub fn decode_batch_frames(body: &[u8]) -> Result<Vec<(u8, String, Vec<u8>)>> {
    if body.len() < 8 || &body[..4] != BATCH_MAGIC {
        bail!("invalid LBP1 batch magic");
    }
    let count = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
    if count > 4096 {
        bail!("too many objects in LBP1 batch ({count})");
    }
    let mut pos = 8usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 2 > body.len() {
            bail!("truncated LBP1 batch entry header");
        }
        let kind = body[pos];
        let id_len = body[pos + 1] as usize;
        pos += 2;
        if pos + id_len + 4 > body.len() {
            bail!("truncated LBP1 batch entry id");
        }
        let id = std::str::from_utf8(&body[pos..pos + id_len])
            .context("non-utf8 LBP1 object id")?
            .to_string();
        pos += id_len;
        let data_len =
            u32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]) as usize;
        pos += 4;
        if pos + data_len > body.len() {
            bail!("truncated LBP1 batch object payload");
        }
        let data = body[pos..pos + data_len].to_vec();
        pos += data_len;
        out.push((kind, id, data));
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
    let magic = &frame[..4];
    if magic != b"RAW1" && magic != b"CHK1" {
        bail!("invalid object frame magic (expected RAW1 or CHK1)");
    }
    let raw_len = u64::from_le_bytes(frame[4..12].try_into()?);
    if raw_len > MAX_NETWORK_FRAME_RAW_LEN {
        bail!(
            "object frame raw_len {raw_len} exceeds maximum allowed {MAX_NETWORK_FRAME_RAW_LEN}"
        );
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

pub(crate) fn build_http_client() -> Result<reqwest::Client> {
    build_http_client_with_timeout(std::time::Duration::from_secs(120))
}

pub(crate) fn build_http_client_with_timeout(
    timeout: std::time::Duration,
) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .pool_max_idle_per_host(64)
        .tcp_nodelay(true)
        .connect_timeout(std::time::Duration::from_secs(2))
        .timeout(timeout)
        .build()
        .context("build reqwest client")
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
    pub timestamp: i64,
    #[serde(default)]
    pub raw_git_b64: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CacheEntryRecord {
    pub commit_oid: String,
    pub cache_name: String,
    pub os: String,
    pub arch: String,
    pub toolchain: String,
    pub tree_id: String,
    pub baseline_mtime: i64,
    pub bytes: u64,
    pub created_at: i64,
    pub last_used_at: i64,
}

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    pub title: String,
    pub description: String,
    pub status: String,
    pub author_peer: String,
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
}

/// Server-injected callback invoked on `POST /v2/projects/{project}/run`.
pub type RemoteRunHandler =
    Arc<dyn Fn(RemoteRunRequest) -> Result<RemoteRunResponse> + Send + Sync + 'static>;

// =============================================================================
// Shared Project Metadata Read / Apply Helpers
// =============================================================================

/// Read a project's metadata snapshot, optionally filtering to `allowed_layers` and caches.
pub fn read_project_meta_snapshot(
    repo: &Repo,
    allowed_layers: Option<&BTreeSet<String>>,
    include_caches: bool,
) -> Result<ProjectMetaSnapshot> {
    let allow_all = allowed_layers.map(|s| s.contains("*")).unwrap_or(true);
    let layer_ok = |layer: &str| -> bool {
        if allow_all {
            return true;
        }
        allowed_layers.map(|s| s.contains(layer)).unwrap_or(true)
    };

    let layers: Vec<LayerRecord> = repo
        .list_layers()?
        .into_iter()
        .filter(|l| layer_ok(&l.name))
        .collect();
    let refs: Vec<RefRecord> = repo
        .list_refs(None, None)?
        .into_iter()
        .filter(|r| layer_ok(&r.layer))
        .collect();

    let (commits, cache_entries, action_cache, changes, attachments) = repo.db.read(|conn| {
        // Commits
        let mut commits = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, timestamp, raw_git
                 FROM commits ORDER BY timestamp ASC, oid ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                let layer: String = r.get(1)?;
                let parents_s: String = r.get(3)?;
                let msg_blob: Vec<u8> = r.get(7)?;
                let has_conf: i64 = r.get(8)?;
                let raw_git: Option<Vec<u8>> = r.get(10)?;
                Ok(WireCommitRecord {
                    oid: r.get(0)?,
                    layer,
                    change_id: r.get(2)?,
                    parents: serde_json::from_str(&parents_s).unwrap_or_default(),
                    tree_id: r.get(4)?,
                    on_base: r.get(5)?,
                    author: r.get(6)?,
                    message_blob_b64: B64.encode(&msg_blob),
                    has_conflicts: has_conf != 0,
                    timestamp: r.get(9)?,
                    raw_git_b64: raw_git.map(|b| B64.encode(b)),
                })
            })?;
            for r in rows {
                let rec = r?;
                if layer_ok(&rec.layer) {
                    commits.push(rec);
                }
            }
        }

        // Cache entries
        let mut cache_entries = Vec::new();
        if include_caches {
            let mut stmt = conn.prepare(
                "SELECT commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at
                 FROM cache_entries ORDER BY last_used_at DESC",
            )?;
            let rows = stmt.query_map([], |r| {
                let bytes: i64 = r.get(7)?;
                Ok(CacheEntryRecord {
                    commit_oid: r.get(0)?,
                    cache_name: r.get(1)?,
                    os: r.get(2)?,
                    arch: r.get(3)?,
                    toolchain: r.get(4)?,
                    tree_id: r.get(5)?,
                    baseline_mtime: r.get(6)?,
                    bytes: bytes.max(0) as u64,
                    created_at: r.get(8)?,
                    last_used_at: r.get(9)?,
                })
            })?;
            for r in rows {
                cache_entries.push(r?);
            }
        }

        // Action cache entries (`cc:*` / `dm:*` / `retest:*`) are served on-demand via
        // `GET`/`PUT /v2/projects/{project}/action/{key}` rather than dumped into the full
        // ProjectMetaSnapshot JSON (which would bloat to >100 MB on large Chromium action caches).
        let action_cache = Vec::new();

        // Changes
        let mut changes = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT id, change_id, target_ref, head_oid, source_head_oid, paths_json, title, description, status, author_peer, created_at, updated_at
                 FROM changes ORDER BY updated_at DESC",
            )?;
            let rows = stmt.query_map([], |r| {
                let paths_s: String = r.get(5)?;
                Ok(ChangeRecord {
                    id: r.get(0)?,
                    change_id: r.get(1)?,
                    target_ref: r.get(2)?,
                    head_oid: r.get(3)?,
                    source_head_oid: r.get(4)?,
                    paths: serde_json::from_str(&paths_s).unwrap_or_default(),
                    title: r.get(6)?,
                    description: r.get(7)?,
                    status: r.get(8)?,
                    author_peer: r.get(9)?,
                    created_at: r.get(10)?,
                    updated_at: r.get(11)?,
                })
            })?;
            for r in rows {
                changes.push(r?);
            }
        }

        // Attachments
        let mut attachments = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at
                 FROM attachments ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                let blobs_s: String = r.get(7)?;
                Ok(AttachmentRecord {
                    id: r.get(0)?,
                    target_kind: r.get(1)?,
                    target_id: r.get(2)?,
                    kind: r.get(3)?,
                    author_peer: r.get(4)?,
                    signature: r.get(5)?,
                    payload_json: r.get(6)?,
                    blobs: serde_json::from_str(&blobs_s).unwrap_or_default(),
                    created_at: r.get(8)?,
                })
            })?;
            for r in rows {
                attachments.push(r?);
            }
        }

        Ok((commits, cache_entries, action_cache, changes, attachments))
    })?;

    Ok(ProjectMetaSnapshot {
        project: repo.project.clone(),
        layers,
        refs,
        commits,
        cache_entries,
        action_cache,
        changes,
        attachments,
    })
}

#[derive(Debug)]
pub(crate) struct HttpError {
    pub status: StatusCode,
    pub message: String,
}

impl HttpError {
    pub fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        Self {
            status,
            message: msg.into(),
        }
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
}

/// Apply a `ProjectPushRequest` to `repo.db`, enforcing capability checks (when `peer_opt` is
/// supplied) and strict zero-leak / layer-isolation invariants.
pub(crate) fn apply_project_meta_checked(
    repo: &Repo,
    req: &ProjectPushRequest,
    peer_opt: Option<&PeerRecord>,
) -> std::result::Result<ProjectPushResponse, HttpError> {
    // 1. Validate capabilities & zero-leak invariants BEFORE taking any write transaction.
    for layer in &req.layers {
        if layer.name == "main" && layer.visibility != LayerVisibility::Public {
            return Err(HttpError::bad_request("layer 'main' must be public"));
        }
        if layer.name != "main" {
            if let Some(peer) = peer_opt {
                if !has_layer_cap(peer, &layer.name) {
                    return Err(HttpError::forbidden(format!(
                        "peer '{}' lacks capability 'layer:{}'",
                        peer.peer_id, layer.name
                    )));
                }
            }
        }
    }

    let mut layer_vis: BTreeMap<String, LayerVisibility> = repo
        .list_layers()
        .map_err(HttpError::internal)?
        .into_iter()
        .map(|l| (l.name, l.visibility))
        .collect();
    for layer in &req.layers {
        layer_vis.insert(layer.name.clone(), layer.visibility.clone());
    }

    let mut incoming_commits: BTreeMap<String, (&WireCommitRecord, Vec<u8>, Option<Vec<u8>>)> =
        BTreeMap::new();
    for c in &req.commits {
        if let Some(peer) = peer_opt {
            if !has_layer_cap(peer, &c.layer) {
                return Err(HttpError::forbidden(format!(
                    "peer '{}' lacks capability 'layer:{}'",
                    peer.peer_id, c.layer
                )));
            }
        }
        let msg_blob = B64
            .decode(&c.message_blob_b64)
            .map_err(|e| HttpError::bad_request(format!("bad message_blob_b64: {e}")))?;
        let raw_git = match &c.raw_git_b64 {
            Some(s) => Some(
                B64.decode(s)
                    .map_err(|e| HttpError::bad_request(format!("bad raw_git_b64: {e}")))?,
            ),
            None => None,
        };

        let vis = layer_vis.get(&c.layer).cloned().unwrap_or_else(|| {
            if c.layer == "main" {
                LayerVisibility::Public
            } else {
                LayerVisibility::Private
            }
        });
        if c.layer == "main" {
            if c.on_base.is_some() {
                return Err(HttpError::bad_request(
                    "zero-leak violation: public layer 'main' commit must not set on_base",
                ));
            }
            if GitOid::from_hex(&c.oid).is_err() || GitOid::from_hex(&c.tree_id).is_err() {
                return Err(HttpError::bad_request(format!(
                    "public layer 'main' commit '{}' must use canonical 40-char Git SHA-1 OIDs",
                    c.oid
                )));
            }
        } else if vis == LayerVisibility::Git {
            if GitOid::from_hex(&c.oid).is_err() || GitOid::from_hex(&c.tree_id).is_err() {
                return Err(HttpError::bad_request(format!(
                    "git layer '{}' commit '{}' must use canonical 40-char Git SHA-1 OIDs",
                    c.layer, c.oid
                )));
            }
            if let Some(base) = &c.on_base {
                if GitOid::from_hex(base).is_err() {
                    return Err(HttpError::bad_request(format!(
                        "invalid on_base GitOid '{base}' on git layer commit '{}'",
                        c.oid
                    )));
                }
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
            if let Some(base) = &c.on_base {
                if GitOid::from_hex(base).is_err() {
                    return Err(HttpError::bad_request(format!(
                        "invalid on_base GitOid '{base}' on private commit '{}'",
                        c.oid
                    )));
                }
            }
        }
        incoming_commits.insert(c.oid.clone(), (c, msg_blob, raw_git));
    }

    for r in &req.refs {
        if let Some(peer) = peer_opt {
            if !has_layer_cap(peer, &r.layer) {
                return Err(HttpError::forbidden(format!(
                    "peer '{}' lacks capability 'layer:{}'",
                    peer.peer_id, r.layer
                )));
            }
        }
        // Enforce protected ref invariants (refuse conflicted commits on protected refs).
        if r.layer == "main" {
            if let Ok(Some(_prot)) = repo.get_protection(&r.name) {
                let has_conflicts = if let Some((c, _, _)) = incoming_commits.get(&r.target_oid) {
                    c.has_conflicts
                } else {
                    repo.get_commit(&r.target_oid)
                        .ok()
                        .flatten()
                        .map(|c| c.has_conflicts)
                        .unwrap_or(false)
                };
                if has_conflicts {
                    return Err(HttpError::forbidden(format!(
                        "protected ref '{}' refuses commit '{}' with unresolved conflicts",
                        r.name, r.target_oid
                    )));
                }
            }
        }
    }

    // 2. Apply all metadata in a single fast millisecond transaction.
    let existing_layers: BTreeMap<String, LayerRecord> = repo
        .list_layers()
        .map_err(HttpError::internal)?
        .into_iter()
        .map(|l| (l.name.clone(), l))
        .collect();

    let mut resp = ProjectPushResponse::default();
    let res: Result<()> = repo.db.write(|tx| {
        // Layers (merge wrapped_keys so existing peer grants are preserved)
        for layer in &req.layers {
            let mut merged_keys = existing_layers
                .get(&layer.name)
                .map(|e| e.wrapped_keys.clone())
                .unwrap_or_default();
            for wk in &layer.wrapped_keys {
                merged_keys.retain(|x| x.peer_id != wk.peer_id);
                merged_keys.push(wk.clone());
            }
            let paths = if !layer.paths.is_empty() {
                layer.paths.clone()
            } else {
                existing_layers
                    .get(&layer.name)
                    .map(|e| e.paths.clone())
                    .unwrap_or_default()
            };
            let key_id = layer
                .key_id
                .clone()
                .or_else(|| existing_layers.get(&layer.name).and_then(|e| e.key_id.clone()));
            let remote_url = layer
                .remote_url
                .clone()
                .or_else(|| existing_layers.get(&layer.name).and_then(|e| e.remote_url.clone()));
            tx.execute(
                "INSERT INTO layers(name, visibility, key_id, wrapped_keys_json, paths_json, remote_url, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(name) DO UPDATE SET
                   key_id = COALESCE(excluded.key_id, layers.key_id),
                   wrapped_keys_json = excluded.wrapped_keys_json,
                   paths_json = CASE WHEN excluded.paths_json != '[]' THEN excluded.paths_json ELSE layers.paths_json END,
                   remote_url = COALESCE(excluded.remote_url, layers.remote_url)",
                params![
                    layer.name,
                    layer.visibility.as_str(),
                    key_id,
                    serde_json::to_string(&merged_keys)?,
                    serde_json::to_string(&paths)?,
                    remote_url,
                    layer.created_at,
                ],
            )?;
            resp.accepted_layers += 1;
        }

        // Commits
        for (c, msg_blob, raw_git) in incoming_commits.values() {
            let changed = tx.execute(
                "INSERT OR IGNORE INTO commits(oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, timestamp, raw_git)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    c.oid,
                    c.layer,
                    c.change_id,
                    serde_json::to_string(&c.parents)?,
                    c.tree_id,
                    c.on_base,
                    c.author,
                    msg_blob,
                    if c.has_conflicts { 1 } else { 0 },
                    c.timestamp,
                    raw_git,
                ],
            )?;
            if changed > 0 {
                resp.accepted_commits += 1;
            }
        }

        // Refs (respect immutability AND never rewind local refs/heads/* on pull!)
        for r in &req.refs {
            let existing: Option<(String, i64)> = tx
                .query_row(
                    "SELECT target_oid, immutable FROM refs WHERE layer = ?1 AND name = ?2",
                    params![r.layer, r.name],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .ok();
            if let Some((cur_target, imm)) = existing {
                if imm != 0 && cur_target != r.target_oid {
                    bail!(
                        "ref '{}' in layer '{}' is immutable and cannot be moved",
                        r.name,
                        r.layer
                    );
                }
                if peer_opt.is_none()
                    && (r.name.starts_with("refs/heads/") || r.name.contains("/heads/"))
                    && cur_target != r.target_oid
                {
                    // On local pull (`peer_opt.is_none()`), advance `refs/heads/*` ONLY if
                    // `cur_target` is an ancestor of `r.target_oid` (never rewind local ahead commits).
                    let is_ff = {
                        let mut q = std::collections::VecDeque::new();
                        let mut seen = std::collections::HashSet::new();
                        q.push_back(r.target_oid.clone());
                        let mut found = false;
                        while let Some(cur) = q.pop_front() {
                            if cur == cur_target {
                                found = true;
                                break;
                            }
                            if !seen.insert(cur.clone()) {
                                continue;
                            }
                            if let Ok(pj) = tx.query_row(
                                "SELECT parents_json FROM commits WHERE oid = ?1",
                                params![&cur],
                                |row| row.get::<_, String>(0),
                            ) {
                                if let Ok(parents) = serde_json::from_str::<Vec<String>>(&pj) {
                                    for p in parents {
                                        q.push_back(p);
                                    }
                                }
                            }
                        }
                        found
                    };
                    if !is_ff {
                        continue;
                    }
                }
            }
            tx.execute(
                "INSERT INTO refs(layer, name, target_oid, immutable, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(layer, name) DO UPDATE SET
                   target_oid = excluded.target_oid,
                   immutable = MAX(refs.immutable, excluded.immutable),
                   updated_at = excluded.updated_at",
                params![
                    r.layer,
                    r.name,
                    r.target_oid,
                    if r.immutable { 1 } else { 0 },
                    r.updated_at,
                ],
            )?;
            resp.accepted_refs += 1;
        }

        // Cache entries
        for ce in &req.cache_entries {
            tx.execute(
                "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(commit_oid, cache_name, os, arch, toolchain) DO UPDATE SET
                   tree_id = excluded.tree_id,
                   baseline_mtime = excluded.baseline_mtime,
                   bytes = excluded.bytes,
                   last_used_at = MAX(cache_entries.last_used_at, excluded.last_used_at)",
                params![
                    ce.commit_oid,
                    ce.cache_name,
                    ce.os,
                    ce.arch,
                    ce.toolchain,
                    ce.tree_id,
                    ce.baseline_mtime,
                    ce.bytes as i64,
                    ce.created_at,
                    ce.last_used_at,
                ],
            )?;
            resp.accepted_caches += 1;
        }

        // Action cache entries (layr-cc / retest)
        for ac in &req.action_cache {
            tx.execute(
                "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(key) DO UPDATE SET
                   object_id = excluded.object_id,
                   bytes = excluded.bytes,
                   last_used_at = MAX(action_cache.last_used_at, excluded.last_used_at)",
                params![
                    ac.key,
                    ac.object_id,
                    ac.bytes as i64,
                    ac.created_at,
                    ac.last_used_at,
                ],
            )?;
            resp.accepted_action_caches += 1;
        }

        // Changes
        for ch in &req.changes {
            // Deterministic convergence at equal timestamps: prefer higher lifecycle rank
            // (`merged` > `closed` > `queued` > `open`), then lexicographically larger `head_oid`.
            let incoming_wins_sql = "
                excluded.updated_at > changes.updated_at
                OR (excluded.updated_at = changes.updated_at AND (
                    (CASE excluded.status WHEN 'merged' THEN 4 WHEN 'closed' THEN 3 WHEN 'queued' THEN 2 ELSE 1 END)
                    > (CASE changes.status WHEN 'merged' THEN 4 WHEN 'closed' THEN 3 WHEN 'queued' THEN 2 ELSE 1 END)
                    OR (excluded.status = changes.status AND excluded.head_oid > changes.head_oid)
                ))";
            let sql = format!(
                "INSERT INTO changes(id, change_id, target_ref, head_oid, source_head_oid, paths_json, title, description, status, author_peer, created_at, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(id) DO UPDATE SET
                   head_oid = CASE WHEN {incoming_wins_sql} THEN excluded.head_oid ELSE changes.head_oid END,
                   source_head_oid = CASE WHEN {incoming_wins_sql} THEN COALESCE(excluded.source_head_oid, changes.source_head_oid) ELSE COALESCE(changes.source_head_oid, excluded.source_head_oid) END,
                   paths_json = CASE WHEN {incoming_wins_sql} AND excluded.paths_json != '[]' THEN excluded.paths_json WHEN changes.paths_json = '[]' THEN excluded.paths_json ELSE changes.paths_json END,
                   title = CASE WHEN {incoming_wins_sql} THEN excluded.title ELSE changes.title END,
                   description = CASE WHEN {incoming_wins_sql} THEN excluded.description ELSE changes.description END,
                   status = CASE WHEN {incoming_wins_sql} THEN excluded.status ELSE changes.status END,
                   updated_at = MAX(changes.updated_at, excluded.updated_at)"
            );
            let paths_json = serde_json::to_string(&ch.paths)?;
            tx.execute(
                &sql,
                params![
                    ch.id,
                    ch.change_id,
                    ch.target_ref,
                    ch.head_oid,
                    ch.source_head_oid,
                    paths_json,
                    ch.title,
                    ch.description,
                    ch.status,
                    ch.author_peer,
                    ch.created_at,
                    ch.updated_at,
                ],
            )?;
            resp.accepted_changes += 1;
        }

        // Attachments (immutable signed facts)
        for att in &req.attachments {
            let changed = tx.execute(
                "INSERT OR IGNORE INTO attachments(id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    att.id,
                    att.target_kind,
                    att.target_id,
                    att.kind,
                    att.author_peer,
                    att.signature,
                    att.payload_json,
                    serde_json::to_string(&att.blobs)?,
                    att.created_at,
                ],
            )?;
            if changed > 0 {
                resp.accepted_attachments += 1;
            }
        }

        Ok(())
    });

    res.map_err(|e| {
        if e.to_string().contains("immutable") {
            HttpError::forbidden(e.to_string())
        } else {
            HttpError::internal(e)
        }
    })?;

    Ok(resp)
}

// =============================================================================
// PeerServer (HTTP/1.1 + HTTP/2 over hyper + tokio)
// =============================================================================

struct ServerMetrics {
    requests_total: AtomicU64,
    action_hits_total: AtomicU64,
    action_misses_total: AtomicU64,
    bytes_sent_total: AtomicU64,
    bytes_received_total: AtomicU64,
    pool_stats_cache: Mutex<Option<(Instant, u64, u64)>>,
}

impl ServerMetrics {
    fn new() -> Self {
        Self {
            requests_total: AtomicU64::new(0),
            action_hits_total: AtomicU64::new(0),
            action_misses_total: AtomicU64::new(0),
            bytes_sent_total: AtomicU64::new(0),
            bytes_received_total: AtomicU64::new(0),
            pool_stats_cache: Mutex::new(None),
        }
    }

    fn invalidate_pool_stats(&self) {
        let mut guard = self
            .pool_stats_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    async fn pool_stats(&self, pool: ObjectPool) -> (u64, u64) {
        {
            let guard = self
                .pool_stats_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((captured_at, blobs, bytes)) = *guard {
                if captured_at.elapsed() < POOL_STATS_CACHE_TTL {
                    return (blobs, bytes);
                }
            }
        }
        let (blobs, bytes) = tokio::task::spawn_blocking(move || pool.disk_stats().unwrap_or((0, 0)))
            .await
            .unwrap_or((0, 0));
        let mut guard = self
            .pool_stats_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some((Instant::now(), blobs, bytes));
        (blobs, bytes)
    }
}

#[derive(Deserialize, Default)]
struct ProjectActionCacheCounters {
    #[serde(default)]
    hits: u64,
    #[serde(default)]
    direct_hits: u64,
    #[serde(default)]
    remote_hits: u64,
    #[serde(default)]
    remote_errors: u64,
    #[serde(default)]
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

    let requests = state.metrics.requests_total.load(Ordering::Relaxed);
    let action_hits = state.metrics.action_hits_total.load(Ordering::Relaxed);
    let action_misses = state.metrics.action_misses_total.load(Ordering::Relaxed);
    let bytes_sent = state.metrics.bytes_sent_total.load(Ordering::Relaxed);
    let bytes_received = state.metrics.bytes_received_total.load(Ordering::Relaxed);
    let (pool_blobs, pool_bytes) = state.metrics.pool_stats(state.pool.clone()).await;

    let projects_dir = state.home.join("projects");
    let project_stats: Vec<(String, ProjectActionCacheCounters)> = tokio::task::spawn_blocking(move || {
        let mut items = Vec::new();
        let Ok(rd) = std::fs::read_dir(&projects_dir) else {
            return items;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let stats_path = path.join("action_cache_stats.json");
            if !stats_path.is_file() {
                continue;
            }
            let Some(proj_name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if let Ok(raw) = std::fs::read_to_string(&stats_path) {
                if let Ok(counters) = serde_json::from_str::<ProjectActionCacheCounters>(&raw) {
                    items.push((proj_name, counters));
                }
            }
        }
        items.sort_by(|a, b| a.0.cmp(&b.0));
        items
    })
    .await
    .unwrap_or_default();

    let mut out = String::with_capacity(1024 + project_stats.len() * 256);
    let _ = writeln!(out, "# HELP layr_peer_requests_total Total HTTP requests handled by this Layr peer server.");
    let _ = writeln!(out, "# TYPE layr_peer_requests_total counter");
    let _ = writeln!(out, "layr_peer_requests_total {requests}");

    let _ = writeln!(out, "# HELP layr_peer_action_hits_total Total remote action cache hits served by this Layr peer server.");
    let _ = writeln!(out, "# TYPE layr_peer_action_hits_total counter");
    let _ = writeln!(out, "layr_peer_action_hits_total {action_hits}");

    let _ = writeln!(out, "# HELP layr_peer_action_misses_total Total remote action cache misses on this Layr peer server.");
    let _ = writeln!(out, "# TYPE layr_peer_action_misses_total counter");
    let _ = writeln!(out, "layr_peer_action_misses_total {action_misses}");

    let _ = writeln!(out, "# HELP layr_peer_bytes_sent_total Total HTTP response body bytes sent by this Layr peer server.");
    let _ = writeln!(out, "# TYPE layr_peer_bytes_sent_total counter");
    let _ = writeln!(out, "layr_peer_bytes_sent_total {bytes_sent}");

    let _ = writeln!(out, "# HELP layr_peer_bytes_received_total Total HTTP request body bytes received by this Layr peer server.");
    let _ = writeln!(out, "# TYPE layr_peer_bytes_received_total counter");
    let _ = writeln!(out, "layr_peer_bytes_received_total {bytes_received}");

    let _ = writeln!(out, "# HELP layr_object_pool_blobs Total objects stored in the local Layr object pool.");
    let _ = writeln!(out, "# TYPE layr_object_pool_blobs gauge");
    let _ = writeln!(out, "layr_object_pool_blobs {pool_blobs}");

    let _ = writeln!(out, "# HELP layr_object_pool_bytes Total bytes stored in the local Layr object pool.");
    let _ = writeln!(out, "# TYPE layr_object_pool_bytes gauge");
    let _ = writeln!(out, "layr_object_pool_bytes {pool_bytes}");

    let _ = writeln!(out, "# HELP layr_action_cache_hits_total Total action cache hits per project.");
    let _ = writeln!(out, "# TYPE layr_action_cache_hits_total counter");
    for (proj, stats) in &project_stats {
        let p = escape_prom_label(proj);
        let _ = writeln!(out, "layr_action_cache_hits_total{{project=\"{p}\"}} {}", stats.hits);
    }

    let _ = writeln!(out, "# HELP layr_action_cache_direct_hits_total Total direct-mode action cache hits per project.");
    let _ = writeln!(out, "# TYPE layr_action_cache_direct_hits_total counter");
    for (proj, stats) in &project_stats {
        let p = escape_prom_label(proj);
        let _ = writeln!(
            out,
            "layr_action_cache_direct_hits_total{{project=\"{p}\"}} {}",
            stats.direct_hits
        );
    }

    let _ = writeln!(out, "# HELP layr_action_cache_remote_hits_total Total remote peer action cache hits per project.");
    let _ = writeln!(out, "# TYPE layr_action_cache_remote_hits_total counter");
    for (proj, stats) in &project_stats {
        let p = escape_prom_label(proj);
        let _ = writeln!(
            out,
            "layr_action_cache_remote_hits_total{{project=\"{p}\"}} {}",
            stats.remote_hits
        );
    }

    let _ = writeln!(out, "# HELP layr_action_cache_remote_errors_total Total remote action cache errors per project.");
    let _ = writeln!(out, "# TYPE layr_action_cache_remote_errors_total counter");
    for (proj, stats) in &project_stats {
        let p = escape_prom_label(proj);
        let _ = writeln!(
            out,
            "layr_action_cache_remote_errors_total{{project=\"{p}\"}} {}",
            stats.remote_errors
        );
    }

    let _ = writeln!(out, "# HELP layr_action_cache_misses_total Total action cache misses per project.");
    let _ = writeln!(out, "# TYPE layr_action_cache_misses_total counter");
    for (proj, stats) in &project_stats {
        let p = escape_prom_label(proj);
        let _ = writeln!(
            out,
            "layr_action_cache_misses_total{{project=\"{p}\"}} {}",
            stats.misses
        );
    }

    out
}

struct ServerState {
    home: PathBuf,
    pool: ObjectPool,
    pair_state: Option<Arc<PeerPairState>>,
    remote_run_handler: Option<RemoteRunHandler>,
    metrics: ServerMetrics,
}

/// Live HTTP/1.1 + HTTP/2 Peer Server serving objects, metadata, pairing, and remote runs.
pub struct PeerServer {
    local_addr: SocketAddr,
    pair_state: Option<Arc<PeerPairState>>,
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
        let home = home.as_ref().to_path_buf();
        let _ = GlobalConfig::load_or_init(&home)?;
        let pool = ObjectPool::open(home.join("objects"))?;

        let listener = TcpListener::bind(listen_addr)
            .await
            .with_context(|| format!("bind PeerServer on {listen_addr}"))?;
        let local_addr = listener.local_addr()?;

        let state = Arc::new(ServerState {
            home,
            pool,
            pair_state: pair_state.clone(),
            remote_run_handler,
            metrics: ServerMetrics::new(),
        });

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        break;
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _peer_addr)) = accepted else {
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let state = state.clone();
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let state = state.clone();
                                async move {
                                    Ok::<_, std::convert::Infallible>(handle_http_request(state, req).await)
                                }
                            });
                            let builder = AutoConnBuilder::new(TokioExecutor::new());
                            let _ = builder.serve_connection(io, svc).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            local_addr,
            pair_state,
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        })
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

    pub fn pair_code(&self) -> Option<String> {
        self.pair_state.as_ref().map(|s| s.code())
    }

    pub fn pair_state(&self) -> Option<Arc<PeerPairState>> {
        self.pair_state.clone()
    }

    /// Gracefully stop accepting new connections.
    pub fn shutdown(mut self) {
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
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response<Full<Bytes>> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(bytes)))
        .expect("build json response")
}

fn error_response(err: HttpError) -> Response<Full<Bytes>> {
    json_response(err.status, &serde_json::json!({ "error": err.message }))
}

fn binary_response(status: StatusCode, data: Vec<u8>) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/octet-stream")
        .body(Full::new(Bytes::from(data)))
        .expect("build binary response")
}

async fn handle_http_request(
    state: Arc<ServerState>,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    state.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
    let resp = match dispatch_request(state.clone(), req).await {
        Ok(resp) => resp,
        Err(err) => error_response(err),
    };
    if let Some(len) = resp.body().size_hint().exact() {
        state
            .metrics
            .bytes_sent_total
            .fetch_add(len, Ordering::Relaxed);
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
    let peer_id = headers
        .get(HEADER_PEER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| HttpError::unauthorized("missing X-Layr-Peer header"))?;
    let ts = headers
        .get(HEADER_TS)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| HttpError::unauthorized("missing X-Layr-Ts header"))?;
    let sig = headers
        .get(HEADER_SIG)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| HttpError::unauthorized("missing X-Layr-Sig header"))?;

    let peer = find_peer_in_home(home, project_opt, peer_id)
        .map_err(HttpError::internal)?
        .ok_or_else(|| HttpError::unauthorized(format!("unknown peer '{peer_id}'")))?;

    verify_request_sig(&peer, method.as_str(), path_and_query, ts, body, sig)
        .map_err(|e| HttpError::unauthorized(e.to_string()))?;

    if !has_cap(&peer, required_cap) {
        return Err(HttpError::forbidden(format!(
            "peer '{}' lacks required capability '{required_cap}'",
            peer.peer_id
        )));
    }
    Ok(peer)
}

fn parse_query_params(query: Option<&str>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(q) = query else { return map };
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        } else {
            map.insert(pair.to_string(), String::new());
        }
    }
    map
}

async fn dispatch_request(
    state: Arc<ServerState>,
    req: Request<Incoming>,
) -> std::result::Result<Response<Full<Bytes>>, HttpError> {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let path = uri.path().to_string();
    let path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| path.clone());
    let query = parse_query_params(uri.query());
    let headers = req.headers().clone();

    let body_bytes = req
        .into_body()
        .collect()
        .await
        .map_err(|e| HttpError::bad_request(format!("read request body: {e}")))?
        .to_bytes();
    state
        .metrics
        .bytes_received_total
        .fetch_add(body_bytes.len() as u64, Ordering::Relaxed);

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
                version: "2".to_string(),
            },
        ));
    }

    // 1b. GET /metrics (Prometheus text exposition format 0.0.4, unauthenticated)
    if method == Method::GET && path == "/metrics" {
        let body = render_prometheus_metrics(&state).await;
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", PROMETHEUS_CONTENT_TYPE)
            .body(Full::new(Bytes::from(body)))
            .expect("build metrics response"));
    }

    // 2. POST /v2/pair
    if method == Method::POST && path == "/v2/pair" {
        let Some(ps) = &state.pair_state else {
            return Err(HttpError::forbidden("pairing is not enabled on this server"));
        };
        let pair_req: PairRequest = serde_json::from_slice(&body_bytes)
            .map_err(|e| HttpError::bad_request(format!("invalid PairRequest JSON: {e}")))?;
        let resp = handle_pair_request(&state.home, ps, pair_req).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("pairing code") {
                HttpError::unauthorized(msg)
            } else {
                HttpError::bad_request(msg)
            }
        })?;
        return Ok(json_response(StatusCode::OK, &resp));
    }

    // 3. POST /v2/objects/has
    if method == Method::POST && path == "/v2/objects/has" {
        let _peer = authenticate_request(
            &state.home,
            None,
            &method,
            &path_and_query,
            &headers,
            &body_bytes,
            "read",
        )?;
        let req_obj: ObjectsHasRequest = serde_json::from_slice(&body_bytes)
            .map_err(|e| HttpError::bad_request(format!("invalid ObjectsHasRequest JSON: {e}")))?;
        let pool = state.pool.clone();
        let resp = tokio::task::spawn_blocking(move || {
            let blob_res: Vec<(bool, String)> = req_obj
                .blobs
                .into_par_iter()
                .filter_map(|id_str| {
                    ObjectId::from_hex(&id_str)
                        .ok()
                        .map(|id| (pool.has_blob(&id), id_str))
                })
                .collect();
            let git_res: Vec<(bool, String)> = req_obj
                .git
                .into_par_iter()
                .filter_map(|oid_str| {
                    GitOid::from_hex(&oid_str)
                        .ok()
                        .map(|oid| (pool.has_git(&oid), oid_str))
                })
                .collect();
            let mut resp = ObjectsHasResponse::default();
            for (have, id_str) in blob_res {
                if have {
                    resp.have_blobs.push(id_str);
                } else {
                    resp.missing_blobs.push(id_str);
                }
            }
            for (have, oid_str) in git_res {
                if have {
                    resp.have_git.push(oid_str);
                } else {
                    resp.missing_git.push(oid_str);
                }
            }
            resp
        })
        .await
        .map_err(|e| HttpError::internal(anyhow!("objects/has task panicked: {e}")))?;
        return Ok(json_response(StatusCode::OK, &resp));
    }

    // 3b. POST /v2/objects/batch-put (LBP1 binary batch upload)
    if method == Method::POST && path == "/v2/objects/batch-put" {
        let _peer = authenticate_request(
            &state.home,
            None,
            &method,
            &path_and_query,
            &headers,
            &body_bytes,
            "write",
        )?;
        let pool = state.pool.clone();
        let body_for_put = body_bytes.clone();
        let (stored_blobs, stored_git) = tokio::task::spawn_blocking(move || {
            let frames = decode_batch_frames(&body_for_put)
                .map_err(|e| HttpError::bad_request(e.to_string()))?;
            let mut parsed_blobs: Vec<(ObjectId, Vec<u8>)> = Vec::new();
            let mut parsed_git: Vec<(GitOid, Vec<u8>)> = Vec::new();
            for (kind, id, data) in frames {
                match kind {
                    BATCH_KIND_BLOB => {
                        let oid = ObjectId::from_hex(&id)
                            .map_err(|e| HttpError::bad_request(format!("invalid blob id: {e}")))?;
                        parsed_blobs.push((oid, data));
                    }
                    BATCH_KIND_GIT => {
                        let oid = GitOid::from_hex(&id)
                            .map_err(|e| HttpError::bad_request(format!("invalid git oid: {e}")))?;
                        parsed_git.push((oid, data));
                    }
                    _ => return Err(HttpError::bad_request("unknown LBP1 batch object kind")),
                }
            }
            let nb = parsed_blobs.len();
            let ng = parsed_git.len();
            parsed_blobs
                .par_iter()
                .try_for_each(|(oid, data)| pool.put_blob_raw_frame(oid, data, false))
                .map_err(HttpError::internal)?;
            parsed_git
                .par_iter()
                .try_for_each(|(oid, data)| pool.put_git_raw(oid, data))
                .map_err(HttpError::internal)?;
            Ok::<_, HttpError>((nb, ng))
        })
        .await
        .map_err(|e| HttpError::internal(anyhow!("objects/batch-put task panicked: {e}")))??;
        state.metrics.invalidate_pool_stats();
        return Ok(json_response(
            StatusCode::OK,
            &serde_json::json!({
                "stored_blobs": stored_blobs,
                "stored_git": stored_git,
                "skipped": 0,
            }),
        ));
    }

    // 3c. POST /v2/objects/batch-get (JSON request -> LBP1 binary response)
    if method == Method::POST && path == "/v2/objects/batch-get" {
        let _peer = authenticate_request(
            &state.home,
            None,
            &method,
            &path_and_query,
            &headers,
            &body_bytes,
            "read",
        )?;
        let req_obj: ObjectsHasRequest = serde_json::from_slice(&body_bytes)
            .map_err(|e| HttpError::bad_request(format!("invalid batch-get JSON: {e}")))?;
        let pool = state.pool.clone();
        let encoded = tokio::task::spawn_blocking(move || {
            let blob_frames: Vec<(String, Vec<u8>)> = req_obj
                .blobs
                .into_par_iter()
                .filter_map(|id_str| {
                    let id = ObjectId::from_hex(&id_str).ok()?;
                    let frame = pool.get_blob_raw_frame(&id).ok()?;
                    Some((id_str, frame))
                })
                .collect();
            let git_frames: Vec<(String, Vec<u8>)> = req_obj
                .git
                .into_par_iter()
                .filter_map(|oid_str| {
                    let oid = GitOid::from_hex(&oid_str).ok()?;
                    let raw = pool.get_git_raw(&oid).ok()?;
                    Some((oid_str, raw))
                })
                .collect();
            let mut items: Vec<(u8, String, Vec<u8>)> =
                Vec::with_capacity(blob_frames.len() + git_frames.len());
            let mut total_bytes = 0usize;
            for (id_str, frame) in blob_frames {
                if !items.is_empty() && total_bytes + frame.len() > MAX_BATCH_GET_BYTES {
                    break;
                }
                total_bytes += frame.len();
                items.push((BATCH_KIND_BLOB, id_str, frame));
            }
            for (oid_str, raw) in git_frames {
                if !items.is_empty() && total_bytes + raw.len() > MAX_BATCH_GET_BYTES {
                    break;
                }
                total_bytes += raw.len();
                items.push((BATCH_KIND_GIT, oid_str, raw));
            }
            encode_batch_frames(&items)
        })
        .await
        .map_err(|e| HttpError::internal(anyhow!("objects/batch-get task panicked: {e}")))?;
        return Ok(binary_response(StatusCode::OK, encoded));
    }

    // 4. GET/PUT /v2/objects/blob/{id}
    if let Some(id_hex) = path.strip_prefix("/v2/objects/blob/") {
        if id_hex.contains('/') || id_hex.is_empty() {
            return Err(HttpError::bad_request("invalid blob id path"));
        }
        let oid = ObjectId::from_hex(id_hex)
            .map_err(|e| HttpError::bad_request(format!("invalid blob ObjectId: {e}")))?;
        let pool = ObjectPool::open(state.home.join("objects")).map_err(HttpError::internal)?;
        match method {
            Method::GET => {
                let _peer = authenticate_request(
                    &state.home,
                    None,
                    &method,
                    &path_and_query,
                    &headers,
                    &body_bytes,
                    "read",
                )?;
                if !pool.has_blob(&oid) {
                    return Err(HttpError::not_found(format!("blob {oid} not found")));
                }
                let frame = pool.get_blob_raw_frame(&oid).map_err(HttpError::internal)?;
                return Ok(binary_response(StatusCode::OK, frame));
            }
            Method::PUT => {
                let _peer = authenticate_request(
                    &state.home,
                    None,
                    &method,
                    &path_and_query,
                    &headers,
                    &body_bytes,
                    "write",
                )?;
                let is_private = query.get("private").map(|v| v == "1" || v == "true").unwrap_or(false);
                validate_raw_blob_frame(&body_bytes)
                    .map_err(|e| HttpError::bad_request(e.to_string()))?;
                pool.put_blob_raw_frame(&oid, &body_bytes, is_private)
                    .map_err(|e| HttpError::bad_request(e.to_string()))?;
                state.metrics.invalidate_pool_stats();
                return Ok(json_response(
                    StatusCode::OK,
                    &serde_json::json!({ "stored": true, "id": oid.to_hex() }),
                ));
            }
            _ => return Err(HttpError::new(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")),
        }
    }

    // 5. GET/PUT /v2/objects/git/{oid}
    if let Some(oid_hex) = path.strip_prefix("/v2/objects/git/") {
        if oid_hex.contains('/') || oid_hex.is_empty() {
            return Err(HttpError::bad_request("invalid git oid path"));
        }
        let git_oid = GitOid::from_hex(oid_hex)
            .map_err(|e| HttpError::bad_request(format!("invalid GitOid: {e}")))?;
        let pool = ObjectPool::open(state.home.join("objects")).map_err(HttpError::internal)?;
        match method {
            Method::GET => {
                let _peer = authenticate_request(
                    &state.home,
                    None,
                    &method,
                    &path_and_query,
                    &headers,
                    &body_bytes,
                    "read",
                )?;
                if !pool.has_git(&git_oid) {
                    return Err(HttpError::not_found(format!("git object {git_oid} not found")));
                }
                let raw = pool.get_git_raw(&git_oid).map_err(HttpError::internal)?;
                return Ok(binary_response(StatusCode::OK, raw));
            }
            Method::PUT => {
                let _peer = authenticate_request(
                    &state.home,
                    None,
                    &method,
                    &path_and_query,
                    &headers,
                    &body_bytes,
                    "write",
                )?;
                pool.put_git_raw(&git_oid, &body_bytes)
                    .map_err(|e| HttpError::bad_request(e.to_string()))?;
                state.metrics.invalidate_pool_stats();
                return Ok(json_response(
                    StatusCode::OK,
                    &serde_json::json!({ "stored": true, "oid": git_oid.to_hex() }),
                ));
            }
            _ => return Err(HttpError::new(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")),
        }
    }

    // 6. /v2/projects/{project}/{meta|push|run} and /v2/projects/{project}/action/{key}
    if let Some(rest) = path.strip_prefix("/v2/projects/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() == 3 && !parts[0].is_empty() && parts[1] == "action" {
            let project = parts[0];
            let key = parts[2];
            if project.contains("..") || project.contains('\\') {
                return Err(HttpError::bad_request("invalid project name"));
            }
            if key.is_empty()
                || key.len() > 256
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.'))
            {
                return Err(HttpError::bad_request("invalid action cache key"));
            }
            match method {
                Method::GET => {
                    let _peer = authenticate_request(
                        &state.home,
                        Some(project),
                        &method,
                        &path_and_query,
                        &headers,
                        &body_bytes,
                        "read",
                    )?;
                    let repo = Repo::open(&state.home, project)
                        .map_err(|_| HttpError::not_found(format!("project '{project}' not found")))?;
                    let oid_opt: Option<ObjectId> = repo
                        .db
                        .read(|conn| {
                            let mut stmt = conn
                                .prepare("SELECT object_id FROM action_cache WHERE key = ?1")?;
                            let mut rows = stmt.query(params![key])?;
                            if let Some(r) = rows.next()? {
                                let hex_s: String = r.get(0)?;
                                Ok(ObjectId::from_hex(&hex_s).ok())
                            } else {
                                Ok(None)
                            }
                        })
                        .map_err(HttpError::internal)?;
                    let Some(oid) = oid_opt else {
                        state
                            .metrics
                            .action_misses_total
                            .fetch_add(1, Ordering::Relaxed);
                        return Err(HttpError::not_found(format!("action key '{key}' not found")));
                    };
                    let payload = match state.pool.get_blob(&oid) {
                        Ok(p) => p,
                        Err(_) => {
                            state
                                .metrics
                                .action_misses_total
                                .fetch_add(1, Ordering::Relaxed);
                            return Err(HttpError::not_found(format!(
                                "action blob {oid} not found"
                            )));
                        }
                    };
                    state
                        .metrics
                        .action_hits_total
                        .fetch_add(1, Ordering::Relaxed);
                    let now = layr_core::now_unix();
                    let _ = repo.db.write(|tx| {
                        tx.execute(
                            "UPDATE action_cache SET last_used_at = ?1 WHERE key = ?2",
                            params![now, key],
                        )?;
                        Ok(())
                    });
                    return Ok(Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/octet-stream")
                        .header(HEADER_OBJECT_ID, oid.to_hex())
                        .body(Full::new(Bytes::from(payload)))
                        .expect("build action response"));
                }
                Method::PUT => {
                    let peer = authenticate_request(
                        &state.home,
                        Some(project),
                        &method,
                        &path_and_query,
                        &headers,
                        &body_bytes,
                        "write",
                    )?;
                    let expected_oid_hex = headers
                        .get(HEADER_OBJECT_ID)
                        .and_then(|v| v.to_str().ok())
                        .ok_or_else(|| {
                            HttpError::bad_request(format!("missing {HEADER_OBJECT_ID} header"))
                        })?;
                    let expected_oid = ObjectId::from_hex(expected_oid_hex)
                        .map_err(|e| HttpError::bad_request(format!("invalid object id: {e}")))?;
                    let stored_oid = state
                        .pool
                        .put_blob(&body_bytes)
                        .map_err(HttpError::internal)?;
                    if stored_oid != expected_oid {
                        return Err(HttpError::bad_request(format!(
                            "action payload digest mismatch: header={expected_oid} computed={stored_oid}"
                        )));
                    }
                    state.metrics.invalidate_pool_stats();
                    let repo = if state
                        .home
                        .join("projects")
                        .join(project)
                        .join("meta.sqlite")
                        .is_file()
                    {
                        Repo::open(&state.home, project).map_err(HttpError::internal)?
                    } else {
                        let r = Repo::init(&state.home, project).map_err(HttpError::internal)?;
                        let _ = register_peer(&r.db, &peer);
                        r
                    };
                    let now = layr_core::now_unix();
                    let stored_len = body_bytes.len() as i64;
                    repo.db
                        .write(|tx| {
                            tx.execute(
                                "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at)
                                 VALUES(?1, ?2, ?3, ?4, ?5)
                                 ON CONFLICT(key) DO UPDATE SET
                                   object_id = excluded.object_id,
                                   bytes = excluded.bytes,
                                   last_used_at = MAX(action_cache.last_used_at, excluded.last_used_at)",
                                params![key, stored_oid.to_hex(), stored_len, now, now],
                            )?;
                            Ok(())
                        })
                        .map_err(HttpError::internal)?;
                    return Ok(json_response(
                        StatusCode::OK,
                        &serde_json::json!({
                            "stored": true,
                            "key": key,
                            "object_id": stored_oid.to_hex(),
                        }),
                    ));
                }
                _ => {
                    return Err(HttpError::new(
                        StatusCode::METHOD_NOT_ALLOWED,
                        "method not allowed",
                    ))
                }
            }
        }
        if parts.len() == 2 && !parts[0].is_empty() {
            let project = parts[0];
            let action = parts[1];
            // Basic path traversal protection on project name
            if project.contains("..") || project.contains('\\') {
                return Err(HttpError::bad_request("invalid project name"));
            }
            match (method.clone(), action) {
                (Method::GET, "meta") => {
                    let peer = authenticate_request(
                        &state.home,
                        Some(project),
                        &method,
                        &path_and_query,
                        &headers,
                        &body_bytes,
                        "read",
                    )?;
                    let repo = Repo::open(&state.home, project)
                        .map_err(|_| HttpError::not_found(format!("project '{project}' not found")))?;
                    let include_caches = query
                        .get("include_caches")
                        .map(|v| v != "0" && v != "false")
                        .unwrap_or(true);
                    let requested: Option<BTreeSet<String>> = query.get("layers").map(|s| {
                        s.split(',')
                            .map(|x| x.trim().to_string())
                            .filter(|x| !x.is_empty())
                            .collect()
                    });
                    // Intersect requested layers with peer's authorized layers.
                    let all_layers: Vec<String> = repo
                        .list_layers()
                        .map_err(HttpError::internal)?
                        .into_iter()
                        .map(|l| l.name)
                        .collect();
                    let mut effective = BTreeSet::new();
                    for lname in all_layers {
                        let req_ok = match &requested {
                            None => true,
                            Some(set) => set.contains("*") || set.contains(&lname),
                        };
                        if req_ok && has_layer_cap(&peer, &lname) {
                            effective.insert(lname);
                        }
                    }
                    let mut snap = read_project_meta_snapshot(&repo, Some(&effective), include_caches)
                        .map_err(HttpError::internal)?;
                    if let Some(since_ts) = query.get("since_ts").and_then(|s| s.parse::<i64>().ok()) {
                        snap.commits.retain(|c| c.timestamp >= since_ts);
                        snap.cache_entries.retain(|ce| ce.last_used_at >= since_ts);
                        snap.changes.retain(|ch| ch.updated_at >= since_ts);
                        snap.attachments.retain(|att| att.created_at >= since_ts);
                    }
                    return Ok(json_response(StatusCode::OK, &snap));
                }
                (Method::POST, "push") => {
                    let peer = authenticate_request(
                        &state.home,
                        Some(project),
                        &method,
                        &path_and_query,
                        &headers,
                        &body_bytes,
                        "write",
                    )?;
                    let push_req: ProjectPushRequest = serde_json::from_slice(&body_bytes)
                        .map_err(|e| HttpError::bad_request(format!("invalid ProjectPushRequest JSON: {e}")))?;
                    let repo = if state
                        .home
                        .join("projects")
                        .join(project)
                        .join("meta.sqlite")
                        .is_file()
                    {
                        Repo::open(&state.home, project).map_err(HttpError::internal)?
                    } else {
                        let r = Repo::init(&state.home, project).map_err(HttpError::internal)?;
                        let _ = register_peer(&r.db, &peer);
                        r
                    };
                    let resp = apply_project_meta_checked(&repo, &push_req, Some(&peer))?;
                    return Ok(json_response(StatusCode::OK, &resp));
                }
                (Method::POST, "run") => {
                    let peer = authenticate_request(
                        &state.home,
                        Some(project),
                        &method,
                        &path_and_query,
                        &headers,
                        &body_bytes,
                        "run",
                    )?;
                    let Some(handler) = state.remote_run_handler.clone() else {
                        return Err(HttpError::new(
                            StatusCode::NOT_IMPLEMENTED,
                            "remote run execution is not enabled on this peer",
                        ));
                    };
                    let mut run_req: RemoteRunRequest = serde_json::from_slice(&body_bytes)
                        .map_err(|e| HttpError::bad_request(format!("invalid RemoteRunRequest JSON: {e}")))?;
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
    let read_token_value = |raw: &str| -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(path) = trimmed
            .strip_prefix("file:")
            .or_else(|| trimmed.strip_prefix('@'))
        {
            let content = std::fs::read_to_string(path.trim()).ok()?;
            let tok = content.trim().to_string();
            return if tok.is_empty() { None } else { Some(tok) };
        }
        Some(trimmed.to_string())
    };

    if let Some(tok) = explicit.and_then(read_token_value) {
        return Some(tok);
    }
    if let Ok(val) = std::env::var("LAYR_GATEWAY_TOKEN") {
        if let Some(tok) = read_token_value(&val) {
            return Some(tok);
        }
    }
    if let Ok(path) = std::env::var("LAYR_GATEWAY_TOKEN_FILE") {
        let path = path.trim();
        if !path.is_empty() {
            if let Ok(content) = std::fs::read_to_string(path) {
                let tok = content.trim().to_string();
                if !tok.is_empty() {
                    return Some(tok);
                }
            }
        }
    }
    None
}

impl std::fmt::Debug for PeerClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerClient")
            .field("base_url", &self.base_url)
            .field("peer_id", &self.local_peer.id)
            .finish()
    }
}

impl PeerClient {
    pub fn new(base_url: impl Into<String>, local_peer: LocalPeerConfig) -> Result<Self> {
        Self::new_with_timeout(base_url, local_peer, std::time::Duration::from_secs(120))
    }

    pub fn new_with_timeout(
        base_url: impl Into<String>,
        local_peer: LocalPeerConfig,
        timeout: std::time::Duration,
    ) -> Result<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let client = build_http_client_with_timeout(timeout)?;
        let bearer_token = resolve_bearer_token(None);
        Ok(Self {
            base_url,
            local_peer,
            client,
            bearer_token,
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

    async fn send_signed(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<reqwest::Response> {
        let auth = sign_request(&self.local_peer, method.as_str(), path_and_query, &body)?;
        let url = format!("{}{}", self.base_url, path_and_query);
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
        if !body.is_empty() {
            req = req.body(body);
        }
        req.send().await.with_context(|| format!("HTTP request {url}"))
    }

    // --- Async API ---

    pub async fn health(&self) -> Result<HealthResponse> {
        let url = format!("{}/v2/health", self.base_url);
        let resp = self.client.get(&url).send().await.with_context(|| format!("GET {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("GET /v2/health failed ({status}): {}", text.trim());
        }
        resp.json().await.context("decode HealthResponse")
    }

    pub async fn metrics(&self) -> Result<String> {
        let url = format!("{}/metrics", self.base_url);
        let resp = self.client.get(&url).send().await.with_context(|| format!("GET {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("GET /metrics failed ({status}): {}", text.trim());
        }
        resp.text().await.context("decode Prometheus metrics body")
    }

    pub async fn pair(&self, req: &PairRequest) -> Result<PairResponse> {
        let url = format!("{}/v2/pair", self.base_url);
        let resp = self
            .client
            .post(&url)
            .json(req)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("POST /v2/pair failed ({status}): {}", text.trim());
        }
        resp.json().await.context("decode PairResponse")
    }

    pub async fn has_objects(
        &self,
        blobs: &[ObjectId],
        git: &[GitOid],
    ) -> Result<ObjectsHasResponse> {
        let payload = ObjectsHasRequest {
            blobs: blobs.iter().map(|id| id.to_hex()).collect(),
            git: git.iter().map(|id| id.to_hex()).collect(),
        };
        let body = serde_json::to_vec(&payload)?;
        let resp = self
            .send_signed(
                reqwest::Method::POST,
                "/v2/objects/has",
                body,
                Some("application/json"),
            )
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("POST /v2/objects/has failed ({status}): {}", text.trim());
        }
        resp.json().await.context("decode ObjectsHasResponse")
    }

    pub async fn get_blob(&self, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        let path = format!("/v2/objects/blob/{}", id.to_hex());
        let resp = self
            .send_signed(reqwest::Method::GET, &path, Vec::new(), None)
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("GET {path} failed ({status}): {}", text.trim());
        }
        Ok(Some(resp.bytes().await?.to_vec()))
    }

    pub async fn put_blob(&self, id: &ObjectId, frame: &[u8], private: bool) -> Result<()> {
        let path = if private {
            format!("/v2/objects/blob/{}?private=1", id.to_hex())
        } else {
            format!("/v2/objects/blob/{}", id.to_hex())
        };
        let resp = self
            .send_signed(
                reqwest::Method::PUT,
                &path,
                frame.to_vec(),
                Some("application/octet-stream"),
            )
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("PUT {path} failed ({status}): {}", text.trim());
        }
        Ok(())
    }

    pub async fn get_git(&self, oid: &GitOid) -> Result<Option<Vec<u8>>> {
        let path = format!("/v2/objects/git/{}", oid.to_hex());
        let resp = self
            .send_signed(reqwest::Method::GET, &path, Vec::new(), None)
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("GET {path} failed ({status}): {}", text.trim());
        }
        Ok(Some(resp.bytes().await?.to_vec()))
    }

    pub async fn put_git(&self, oid: &GitOid, raw: &[u8]) -> Result<()> {
        let path = format!("/v2/objects/git/{}", oid.to_hex());
        let resp = self
            .send_signed(
                reqwest::Method::PUT,
                &path,
                raw.to_vec(),
                Some("application/octet-stream"),
            )
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("PUT {path} failed ({status}): {}", text.trim());
        }
        Ok(())
    }

    /// Batch-upload blobs & git objects in a single `LBP1` binary HTTP/2 request.
    /// Returns `Ok(true)` on success, `Ok(false)` if the remote does not support `batch-put` (404/405).
    pub async fn batch_put(&self, items: &[(u8, String, Vec<u8>)]) -> Result<bool> {
        if items.is_empty() {
            return Ok(true);
        }
        let payload = encode_batch_frames(items);
        let resp = self
            .send_signed(
                reqwest::Method::POST,
                "/v2/objects/batch-put",
                payload,
                Some(BATCH_MEDIA_TYPE),
            )
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
        {
            return Ok(false);
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("POST /v2/objects/batch-put failed ({status}): {}", text.trim());
        }
        Ok(true)
    }

    /// Batch-download blobs & git objects in a single `LBP1` binary HTTP/2 reply.
    /// Returns `Ok(None)` if the remote does not support `batch-get` (404/405).
    pub async fn batch_get(
        &self,
        blobs: &[String],
        git: &[String],
    ) -> Result<Option<Vec<(u8, String, Vec<u8>)>>> {
        if blobs.is_empty() && git.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let body = serde_json::to_vec(&ObjectsHasRequest {
            blobs: blobs.to_vec(),
            git: git.to_vec(),
        })?;
        let resp = self
            .send_signed(
                reqwest::Method::POST,
                "/v2/objects/batch-get",
                body,
                Some("application/json"),
            )
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
        {
            return Ok(None);
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("POST /v2/objects/batch-get failed ({status}): {}", text.trim());
        }
        let bytes = resp.bytes().await?;
        Ok(Some(decode_batch_frames(&bytes)?))
    }

    pub async fn get_project_meta(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
    ) -> Result<ProjectMetaSnapshot> {
        self.get_project_meta_since(project, layers, include_caches, None)
            .await
    }

    pub async fn get_project_meta_since(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
        since_ts: Option<i64>,
    ) -> Result<ProjectMetaSnapshot> {
        let mut params = Vec::new();
        if let Some(ls) = layers {
            if !ls.is_empty() {
                params.push(format!("layers={}", ls.join(",")));
            }
        }
        params.push(format!(
            "include_caches={}",
            if include_caches { "1" } else { "0" }
        ));
        if let Some(ts) = since_ts {
            params.push(format!("since_ts={ts}"));
        }
        let path = format!("/v2/projects/{project}/meta?{}", params.join("&"));
        let resp = self
            .send_signed(reqwest::Method::GET, &path, Vec::new(), None)
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("GET {path} failed ({status}): {}", text.trim());
        }
        resp.json().await.context("decode ProjectMetaSnapshot")
    }

    pub async fn push_project_meta(
        &self,
        project: &str,
        req: &ProjectPushRequest,
    ) -> Result<ProjectPushResponse> {
        let path = format!("/v2/projects/{project}/push");
        let body = serde_json::to_vec(req)?;
        let resp = self
            .send_signed(
                reqwest::Method::POST,
                &path,
                body,
                Some("application/json"),
            )
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("POST {path} failed ({status}): {}", text.trim());
        }
        resp.json().await.context("decode ProjectPushResponse")
    }

    pub async fn remote_run(
        &self,
        project: &str,
        req: &RemoteRunRequest,
    ) -> Result<RemoteRunResponse> {
        let path = format!("/v2/projects/{project}/run");
        let body = serde_json::to_vec(req)?;
        let resp = self
            .send_signed(
                reqwest::Method::POST,
                &path,
                body,
                Some("application/json"),
            )
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("POST {path} failed ({status}): {}", text.trim());
        }
        resp.json().await.context("decode RemoteRunResponse")
    }

    // --- Blocking Wrappers (safe inside or outside Tokio runtimes) ---

    pub fn health_blocking(&self) -> Result<HealthResponse> {
        let me = self.clone();
        block_on_net(async move { me.health().await })
    }

    pub fn has_objects_blocking(
        &self,
        blobs: &[ObjectId],
        git: &[GitOid],
    ) -> Result<ObjectsHasResponse> {
        let me = self.clone();
        let blobs = blobs.to_vec();
        let git = git.to_vec();
        block_on_net(async move { me.has_objects(&blobs, &git).await })
    }

    pub fn get_blob_blocking(&self, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        let me = self.clone();
        let id = *id;
        block_on_net(async move { me.get_blob(&id).await })
    }

    pub fn put_blob_blocking(&self, id: &ObjectId, frame: &[u8], private: bool) -> Result<()> {
        let me = self.clone();
        let id = *id;
        let frame = frame.to_vec();
        block_on_net(async move { me.put_blob(&id, &frame, private).await })
    }

    pub fn get_git_blocking(&self, oid: &GitOid) -> Result<Option<Vec<u8>>> {
        let me = self.clone();
        let oid = *oid;
        block_on_net(async move { me.get_git(&oid).await })
    }

    pub fn put_git_blocking(&self, oid: &GitOid, raw: &[u8]) -> Result<()> {
        let me = self.clone();
        let oid = *oid;
        let raw = raw.to_vec();
        block_on_net(async move { me.put_git(&oid, &raw).await })
    }

    pub fn get_project_meta_blocking(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
    ) -> Result<ProjectMetaSnapshot> {
        let me = self.clone();
        let project = project.to_string();
        let layers = layers.map(|s| s.to_vec());
        block_on_net(async move {
            me.get_project_meta(&project, layers.as_deref(), include_caches)
                .await
        })
    }

    pub fn push_project_meta_blocking(
        &self,
        project: &str,
        req: &ProjectPushRequest,
    ) -> Result<ProjectPushResponse> {
        let me = self.clone();
        let project = project.to_string();
        let req = req.clone();
        block_on_net(async move { me.push_project_meta(&project, &req).await })
    }

    pub async fn get_action(
        &self,
        project: &str,
        key: &str,
    ) -> Result<Option<(ObjectId, Vec<u8>)>> {
        let path = format!("/v2/projects/{project}/action/{key}");
        let resp = self
            .send_signed(reqwest::Method::GET, &path, Vec::new(), None)
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("GET {path} failed ({status}): {}", text.trim());
        }
        let oid_hex = resp
            .headers()
            .get(HEADER_OBJECT_ID)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow!("GET {path} missing {HEADER_OBJECT_ID} header"))?;
        let oid = ObjectId::from_hex(oid_hex)?;
        let bytes = resp.bytes().await?.to_vec();
        Ok(Some((oid, bytes)))
    }

    pub async fn put_action(
        &self,
        project: &str,
        key: &str,
        oid: &ObjectId,
        payload: &[u8],
    ) -> Result<()> {
        let path = format!("/v2/projects/{project}/action/{key}");
        let auth = sign_request(&self.local_peer, "PUT", &path, payload)?;
        let url = format!("{}{}", self.base_url, path);
        let mut req = self
            .client
            .request(reqwest::Method::PUT, &url)
            .header(HEADER_PEER, auth.peer_id)
            .header(HEADER_TS, auth.ts)
            .header(HEADER_SIG, auth.sig)
            .header(HEADER_OBJECT_ID, oid.to_hex())
            .header("content-type", "application/octet-stream");
        if let Some(tok) = &self.bearer_token {
            req = req.header("authorization", format!("Bearer {tok}"));
        }
        let resp = req
            .body(payload.to_vec())
            .send()
            .await
            .with_context(|| format!("PUT {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("PUT {path} failed ({status}): {}", text.trim());
        }
        Ok(())
    }

    pub fn get_action_blocking(
        &self,
        project: &str,
        key: &str,
    ) -> Result<Option<(ObjectId, Vec<u8>)>> {
        let me = self.clone();
        let project = project.to_string();
        let key = key.to_string();
        block_on_net(async move { me.get_action(&project, &key).await })
    }

    pub fn put_action_blocking(
        &self,
        project: &str,
        key: &str,
        oid: &ObjectId,
        payload: &[u8],
    ) -> Result<()> {
        let me = self.clone();
        let project = project.to_string();
        let key = key.to_string();
        let oid = *oid;
        let payload = payload.to_vec();
        block_on_net(async move { me.put_action(&project, &key, &oid, &payload).await })
    }

    pub fn remote_run_blocking(
        &self,
        project: &str,
        req: &RemoteRunRequest,
    ) -> Result<RemoteRunResponse> {
        let me = self.clone();
        let project = project.to_string();
        let req = req.clone();
        block_on_net(async move { me.remote_run(&project, &req).await })
    }
}
