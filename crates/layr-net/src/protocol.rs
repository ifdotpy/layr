//! Layr v2.2 Peer Protocol (`PeerServer` + `PeerClient`) (ADR-0007, ADR-0008, ADR-0010).
//!
//! Serves both LAN peers (`peer://`) and hosted `layr-cloud` (`layr://`).
//! See `docs/protocol.md` for the full wire specification.

pub use crate::negotiate::meta_etag;
pub use crate::wire::{
    BATCH_KIND_BLOB, BATCH_KIND_GIT, BATCH_KIND_GIT_RAW, BATCH_MAGIC, BATCH_MEDIA_TYPE, BatchFrame, HEADER_PROTO, IDS_MAGIC,
    IDS_MEDIA_TYPE, MAX_NETWORK_FRAME_RAW_LEN, PROTO_VERSION, decode_batch_frames, encode_batch_frames, validate_raw_blob_frame,
};
use crate::{
    gc_coord::GcCoordinator,
    http_client::{MeteredHttpClient, MeteredResponse},
    negotiate::{
        MAX_HAVE_OIDS, canonical_meta_etag, check_push_parents_reachable, csv_param, filter_snapshot_for_have, if_none_match,
        ref_key,
    },
    pairing::{PairRequest, PeerPairState, handle_pair_request},
    peer::*,
    policy::StorePolicyState,
    transfer::{check_has_objects, parse_obj, read_batch_get_frames, store_batch_frames},
    util::project_db_path,
    wire::*,
};
use anyhow::{Context, Error as AnyError, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use bytes::Bytes;
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::{
    body::{Body as _, Incoming},
    service::service_fn,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as AutoConnBuilder,
};
use layr_core::{
    GlobalConfig, LayerRecord,
    LayerVisibility::*,
    LocalPeerConfig, MAIN_LAYER, MirrorReconcile, PeerRecord, ProjectDb, RefRecord, Repo,
    SyncRefOutcome::*,
    db::{ATTACHMENT_SELECT_COLS, insert_attachment_ignore_tx},
    git::validate_git_ref_name,
    layer::{strictly_widens_paths, validate_non_main_layer_name},
    now_unix, short_oid, verify_peer_signature,
};
use layr_objects::{
    GitHashAlgo, GitObjKind, GitOid, ObjectId, ObjectPool, WrappedLayerKey,
    cost::{Cost, NetOp, inc, net_op::peer},
    decode_git_commit,
    fsutil::unpoison,
    git_hash_with, unwrap_layer_key,
};
use rusqlite::{OptionalExtension, Result as SqlResult, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_slice, from_str, json, to_string, to_vec};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    env, fmt, fs,
    future::Future,
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU8, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, spawn, sync::oneshot, task::spawn_blocking};
use tokio::{
    runtime::{Builder as RtBuilder, Handle, Runtime, RuntimeFlavor},
    select,
    task::{JoinHandle, block_in_place},
};
fn parse_oid(h: &str) -> Result<GitOid> {
    GitOid::from_hex(h)
}
fn method_not_allowed() -> HttpError {
    http_err(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")
}

const POOL_STATS_CACHE_TTL: Duration = Duration::from_secs(300);
pub const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";
const ACTION_LAST_USED_MIN_UPDATE_SECS: i64 = 3600;

/// Shared multi-threaded Tokio runtime used by synchronous/blocking client wrappers so they
/// work safely both outside and inside async contexts without panicking on nested runtimes.
pub(crate) fn net_runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        RtBuilder::new_multi_thread()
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
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    if let Ok(h) = Handle::try_current() {
        // Spawn on the dedicated layr-net runtime and wait on a channel so we never nest
        // `block_on` on the caller's Tokio runtime thread.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        net_runtime().spawn(async move {
            let res = fut.await;
            let _ = tx.send(res);
        });
        let recv = || rx.recv().expect("layr-net runtime task dropped");
        if matches!(h.runtime_flavor(), RuntimeFlavor::MultiThread) { block_in_place(recv) } else { recv() }
    } else {
        net_runtime().block_on(fut)
    }
}

pub const HEADER_OBJECT_ID: &str = "x-layr-object-id";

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
    pub const SELECT_COLS: &'static str = ATTACHMENT_SELECT_COLS;

    pub fn from_row(r: &Row<'_>) -> SqlResult<Self> {
        Ok(Self {
            id: r.get(0)?,
            target_kind: r.get(1)?,
            target_id: r.get(2)?,
            kind: r.get(3)?,
            author_peer: r.get(4)?,
            signature: r.get(5)?,
            payload_json: r.get(6)?,
            blobs: from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
            created_at: r.get(8)?,
        })
    }

    pub fn insert_ignore_tx(&self, tx: &Transaction<'_>) -> Result<usize> {
        insert_attachment_ignore_tx(
            tx,
            &self.id,
            &self.target_kind,
            &self.target_id,
            &self.kind,
            &self.author_peer,
            &self.signature,
            &self.payload_json,
            &to_string(&self.blobs)?,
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
    /// Client `have` commit OIDs whose full object closure the server holds (v2.2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub common: Vec<String>,
    /// Project Git hash algorithm (`"sha256"` for SHA-256 projects; omitted for SHA-1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_hash_algo: Option<String>,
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
    /// True when `commits` was trimmed against `GET /meta?have=...` `common` (v2.2 delta push).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delta: bool,
    /// Project Git hash algorithm (`"sha256"` for SHA-256 projects; omitted for SHA-1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_hash_algo: Option<String>,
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
    let wildcard_layers: HashSet<_> = all_layers.iter().filter(|l| l.visibility != Git).map(|l| l.name.clone()).collect();
    let layer_ok = |layer: &str| -> bool {
        match allowed_layers {
            None => true,
            Some(s) => s.contains(layer) || (s.contains("*") && (layer == MAIN_LAYER || wildcard_layers.contains(layer))),
        }
    };
    let layers: Vec<_> = all_layers.into_iter().filter(|l| layer_ok(&l.name)).collect();
    let all_refs = repo.list_refs(None, None)?;
    let mut disallowed_ref_names = HashSet::new();
    let mut refs = vec![];
    for r in all_refs {
        if layer_ok(&r.layer) && validate_git_ref_name(&r.name).is_ok() {
            refs.push(r);
        } else {
            disallowed_ref_names.insert(r.name);
        }
    }

    fn query_rows<T>(conn: &rusqlite::Connection, sql: &str, f: impl FnMut(&Row<'_>) -> SqlResult<T>) -> Result<Vec<T>> {
        let mut stmt = conn.prepare(sql)?;
        Ok(stmt.query_map([], f)?.collect::<SqlResult<Vec<_>>>()?)
    }

    let (commits, cache_entries, action_cache, changes, attachments) = repo.db.read(|conn| {
        let commits = query_rows(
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
                    parents: from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
                    tree_id: r.get(4)?,
                    on_base: r.get(5)?,
                    author: r.get(6)?,
                    message_blob_b64: B64.encode(&msg_blob),
                    has_conflicts: r.get::<_, i64>(8)? != 0,
                    conflict_paths: from_str(&r.get::<_, String>(9)?).unwrap_or_default(),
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
            vec![]
        };

        // Action cache entries (`cc:*` / `dm:*`) are served on-demand via
        // `GET`/`PUT /v2/projects/{project}/action/{key}` rather than dumped into ProjectMetaSnapshot.
        let changes: Vec<_> = query_rows(
            conn,
            "SELECT id, change_id, target_ref, head_oid, source_head_oid, expected_target_oid, paths_json, title, description, status, author_peer, queued_at, created_at, updated_at, updated_ms, expect_ms
             FROM changes ORDER BY CASE WHEN COALESCE(queued_at, updated_at, created_at) < 1000000000000 THEN COALESCE(queued_at, updated_at, created_at) * 1000 ELSE COALESCE(queued_at, updated_at, created_at) END ASC, created_at ASC, id ASC",
            change_from_wire_row,
        )?.into_iter().filter(|c| validate_git_ref_name(&c.target_ref).is_ok()).collect();

        let attachments = query_rows(
            conn,
            &format!("SELECT {} FROM attachments ORDER BY created_at ASC", AttachmentRecord::SELECT_COLS),
            AttachmentRecord::from_row,
        )?;

        Ok((commits, cache_entries, vec![], changes, attachments))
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
        common: vec![],
        git_hash_algo: (repo.git_hash_algo() == GitHashAlgo::Sha256).then(|| "sha256".to_string()),
    };
    filter_attachments_to_snapshot(&mut snap, allowed_layers, &disallowed_ref_names);
    Ok(snap)
}

fn change_from_wire_row(r: &Row<'_>) -> SqlResult<ChangeRecord> {
    Ok(ChangeRecord {
        id: r.get(0)?,
        change_id: r.get(1)?,
        target_ref: r.get(2)?,
        head_oid: r.get(3)?,
        source_head_oid: r.get(4)?,
        expected_target_oid: r.get(5)?,
        paths: from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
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
    filter_attachments_to_snapshot_with_known(snap, allowed_layers, disallowed_ref_names, None);
}

pub(crate) fn filter_attachments_to_snapshot_with_known(
    snap: &mut ProjectMetaSnapshot,
    allowed_layers: Option<&BTreeSet<String>>,
    disallowed_ref_names: &HashSet<String>,
    known_commits: Option<&HashSet<String>>,
) {
    let allow_all = allowed_layers.is_none_or(|set| set.contains("*"));
    let layer_ok = |l: &str| allow_all || allowed_layers.is_some_and(|set| set.contains(l));
    let commit_ids: HashSet<_> = snap.commits.iter().map(|c| c.oid.as_str()).collect();
    let ref_names: HashSet<_> = snap.refs.iter().map(|r| r.name.as_str()).collect();
    let change_ids: HashSet<_> = snap.changes.iter().flat_map(|c| [c.id.as_str(), c.change_id.as_str()]).collect();
    snap.attachments.retain(|att| match att.target_kind.as_str() {
        "commit" => commit_ids.contains(att.target_id.as_str()) || known_commits.is_some_and(|k| k.contains(&att.target_id)),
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

type HttpResult<T> = std::result::Result<T, HttpError>;

#[derive(Debug)]
pub(crate) struct HttpError {
    pub status: StatusCode,
    pub message: String,
}

impl HttpError {
    fn write_err(err: AnyError) -> Self {
        use io::ErrorKind as K;
        let is_io_storage = err.chain().any(|c| {
            c.is::<rusqlite::Error>()
                || c.downcast_ref::<io::Error>()
                    .is_some_and(|io| !matches!(io.kind(), K::InvalidData | K::InvalidInput | K::UnexpectedEof))
        });
        if is_io_storage { storage_err(err) } else { bad_req(err) }
    }
}

fn http_err(status: StatusCode, msg: impl Into<String>) -> HttpError {
    HttpError { status, message: msg.into() }
}
fn bad_req(e: impl fmt::Display) -> HttpError {
    http_err(StatusCode::BAD_REQUEST, e.to_string())
}
fn unauthorized(m: impl Into<String>) -> HttpError {
    http_err(StatusCode::UNAUTHORIZED, m)
}
fn forbidden(m: impl Into<String>) -> HttpError {
    http_err(StatusCode::FORBIDDEN, m)
}
fn not_found(m: impl Into<String>) -> HttpError {
    http_err(StatusCode::NOT_FOUND, m)
}
fn internal_err(e: AnyError) -> HttpError {
    http_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}
fn storage_err(err: AnyError) -> HttpError {
    use io::ErrorKind as K;
    use rusqlite::{Error::SqliteFailure, ErrorCode as E};
    for c in err.chain() {
        let m = match (c.downcast_ref::<rusqlite::Error>(), c.downcast_ref::<io::Error>().map(io::Error::kind)) {
            (Some(SqliteFailure(f, _)), _) if f.code == E::ReadOnly => Some((StatusCode::SERVICE_UNAVAILABLE, "readonly_db")),
            (Some(SqliteFailure(f, _)), _) if f.code == E::DiskFull => Some((StatusCode::INSUFFICIENT_STORAGE, "storage_full")),
            (_, Some(K::PermissionDenied | K::ReadOnlyFilesystem)) => Some((StatusCode::SERVICE_UNAVAILABLE, "readonly_db")),
            (_, Some(K::StorageFull)) => Some((StatusCode::INSUFFICIENT_STORAGE, "storage_full")),
            _ => None,
        };
        if let Some((s, code)) = m {
            return http_err(s, format!("{code}: {err}"));
        }
    }
    let msg = err.to_string();
    if msg.contains("readonly database") {
        http_err(StatusCode::SERVICE_UNAVAILABLE, format!("readonly_db: {msg}"))
    } else {
        http_err(StatusCode::INTERNAL_SERVER_ERROR, msg)
    }
}

/// Insert an action cache row, or point an existing key at the new object without moving `last_used_at` back.
fn upsert_action_cache(tx: &Transaction<'_>, ac: &ActionCacheRecord) -> Result<()> {
    tx.execute(
        "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at) VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(key) DO UPDATE SET object_id = excluded.object_id, bytes = excluded.bytes,
           last_used_at = MAX(action_cache.last_used_at, excluded.last_used_at)",
        params![ac.key, ac.object_id, ac.bytes as i64, ac.created_at, ac.last_used_at],
    )?;
    Ok(())
}

fn next_queue_seq(tx: &Transaction<'_>) -> Result<i64> {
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
) -> HttpResult<ProjectPushResponse> {
    apply_project_meta_opts(repo, req, peer_opt, source, false, true)
}

pub(crate) struct ApplyMetaOutcome {
    pub resp: ProjectPushResponse,
    pub created_mirrors: Vec<(String, String, String)>,
    pub updated_mirrors: Vec<(String, String, String)>,
    pub rec: MirrorReconcile,
    pub sync_op: Option<(i64, String)>,
}

pub(crate) fn apply_project_meta_opts(
    repo: &Repo,
    req: &ProjectPushRequest,
    peer_opt: Option<&PeerRecord>,
    source: &str,
    allow_unhydrated: bool,
    hold_barrier: bool,
) -> HttpResult<ProjectPushResponse> {
    Ok(apply_project_meta_reconcile(repo, req, peer_opt, source, allow_unhydrated, hold_barrier, None)?.resp)
}

pub(crate) fn apply_project_meta_reconcile(
    repo: &Repo,
    req: &ProjectPushRequest,
    peer_opt: Option<&PeerRecord>,
    source: &str,
    allow_unhydrated: bool,
    hold_barrier: bool,
    pull_mirrors: Option<&BTreeMap<String, (String, i64, String)>>,
) -> HttpResult<ApplyMetaOutcome> {
    // 1. Validate capabilities & zero-leak invariants BEFORE taking any write transaction.
    let require_cap = |layer: &str| -> HttpResult<()> {
        if let Some(peer) = peer_opt
            && !has_layer_cap_for_project(peer, &repo.project, layer)
        {
            return Err(forbidden(format!("peer '{}' lacks capability 'layer:{layer}'", peer.peer_id)));
        }
        Ok(())
    };
    for layer in &req.layers {
        if layer.name == "main" {
            if layer.visibility != Public {
                return Err(bad_req("layer 'main' must be public"));
            }
        } else {
            validate_non_main_layer_name(&layer.name).map_err(bad_req)?;
            require_cap(&layer.name)?;
        }
        let has_nul = |ps: &[String]| ps.iter().any(|p| p.contains('\0'));
        if has_nul(&layer.paths) || layer.wrapped_keys.iter().any(|w| w.signed_paths.as_deref().is_some_and(has_nul)) {
            return Err(bad_req(format!("layer '{}' contains NUL in path pattern", layer.name)));
        }
        if layer.key_id.as_deref().is_some_and(|k| k.len() != 16 || !k.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Err(bad_req(format!("layer '{}' has invalid key_id", layer.name)));
        }
    }

    let existing_layers = repo.list_layers().map_err(internal_err)?;
    let mut layer_vis: BTreeMap<_, _> = existing_layers.iter().map(|l| (l.name.clone(), l.visibility.clone())).collect();
    let trusted_peers = load_merged_peers(repo);
    let existing_by_name: BTreeMap<_, _> = existing_layers.iter().map(|l| (l.name.clone(), l.clone())).collect();
    let local_peer_id = repo.global_cfg.peer.id.clone();
    let local_box_sec = repo.global_cfg.peer.box_secret_bytes().ok();
    let active_keys = repo.layer_keys().unwrap_or_default();
    let wk_signed_by_trusted = |wk: &WrappedLayerKey, lname: &str, kid: &str, fallback_paths: &[String]| -> Option<&PeerRecord> {
        let (spid, sig) = (wk.signer_peer_id.as_deref()?, wk.signature_b64.as_deref()?);
        let tp = trusted_peers.get(spid)?;
        let sp = wk.signed_paths.as_deref().unwrap_or(fallback_paths);
        let payload = wk.rotation_signature_payload(&repo.project, lname, kid, sp);
        verify_peer_signature(&tp.pub_sign, payload.as_bytes(), sig).unwrap_or(false).then_some(tp)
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
    let mut sanitized_layers = Vec::with_capacity(req.layers.len());
    let mut candidate_layers = existing_layers.clone();
    let mut seen_req_layers = HashSet::new();
    let mut routing_changed = false;
    for raw_layer in &req.layers {
        if !seen_req_layers.insert(raw_layer.name.as_str()) {
            return Err(bad_req(format!("duplicate layer '{}' in push request", raw_layer.name)));
        }
        let mut layer = raw_layer.clone();
        let ex_opt = existing_by_name.get(&layer.name);
        let sig_paths = if layer.paths.is_empty() { ex_opt.map(|e| e.paths.as_slice()).unwrap_or(&[]) } else { &layer.paths };
        let introducing_paths = !layer.paths.is_empty() && ex_opt.is_none_or(|e| e.paths.is_empty());
        let has_any_signed = layer.wrapped_keys.iter().any(WrappedLayerKey::is_signed);
        let trusted_covers_paths = !layer.paths.is_empty()
            && layer.key_id.as_deref().is_some_and(|kid| {
                layer.wrapped_keys.iter().any(|w| {
                    w.signed_paths.as_deref() == Some(layer.paths.as_slice())
                        && wk_signed_by_trusted(w, &layer.name, kid, sig_paths).is_some()
                })
            });
        let mut kept_wks = Vec::with_capacity(layer.wrapped_keys.len());
        let mut clamp_paths = vec![];
        let mut heal_legacy_kid = None;
        let bad_sig = |spid: &str| bad_req(format!("layer '{}' signature verification failed for peer '{spid}'", layer.name));
        for mut wk in layer.wrapped_keys.drain(..) {
            let mut wk_trusted_sig = false;
            if let Some(spid) = wk.signer_peer_id.as_deref()
                && trusted_peers.contains_key(spid)
            {
                if layer.key_id.as_deref().and_then(|kid| wk_signed_by_trusted(&wk, &layer.name, kid, sig_paths)).is_none() {
                    return Err(bad_sig(spid));
                }
                if introducing_paths
                    && let Some(sp) = wk.signed_paths.as_deref()
                    && sp != layer.paths.as_slice()
                {
                    if !sp.iter().all(|p| layer.paths.contains(p)) {
                        return Err(bad_sig(spid));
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
                let Ok(unwrapped) = unwrap_layer_key(&wk, &layer.name, sec) else {
                    continue;
                };
                let (ukid, lkid) = (unwrapped.key_id(), layer.key_id.as_deref());
                if let Some(ex) = ex_opt {
                    let ex_ep = ex.wrapped_keys.iter().filter(|w| w.is_signed()).map(|w| w.key_epoch).max().unwrap_or(0);
                    let ex_has_signed = ex.wrapped_keys.iter().any(WrappedLayerKey::is_signed);
                    let leg_heal = !ex_has_signed
                        && has_any_signed
                        && lkid == Some(ukid.as_str())
                        && active_keys.get(&layer.name).is_some_and(|k| k.key_id() == ukid);
                    let exp = if (wk_trusted_sig && wk.key_epoch > ex_ep) || leg_heal || ex.key_id.is_none() {
                        lkid
                    } else {
                        ex.key_id.as_deref()
                    };
                    if (ex.key_id.is_some() || has_any_signed) && exp.is_some_and(|kid| ukid != kid) {
                        continue;
                    }
                    if ex.key_id.is_none() && !has_any_signed && lkid.is_some_and(|kid| ukid != kid) {
                        heal_legacy_kid = Some(ukid);
                    }
                } else if lkid.is_some_and(|kid| ukid != kid) {
                    if has_any_signed {
                        continue;
                    }
                    heal_legacy_kid = Some(ukid);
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
                return Err(bad_req(format!(
                    "cannot change existing layer '{}' visibility from '{}' to '{}'",
                    layer.name,
                    ex_vis.as_str(),
                    layer.visibility.as_str()
                )));
            }
            if !layer.paths.is_empty()
                && let Some(cand) = candidate_layers.iter_mut().find(|l| l.name == layer.name)
            {
                let is_superset = !cand.paths.is_empty() && strictly_widens_paths(&layer.paths, &cand.paths);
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
        repo.verify_layer_routing_preserved(&existing_layers, &candidate_layers).map_err(bad_req)?;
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
        let mut verified_wks: Vec<_> = layer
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
    let mut resolved_layers: Vec<(LayerRecord, bool, bool, bool, Option<String>)> = Vec::with_capacity(sanitized_layers.len());
    for (layer, allow_widen) in &sanitized_layers {
        let obs_kid = existing_by_name.get(&layer.name).and_then(|ex| ex.key_id.clone());
        if let Some(rot_layer) = verified_rotation_layer(layer) {
            resolved_layers.push((rot_layer, true, true, *allow_widen, obs_kid));
        } else {
            let heal_kid = existing_by_name.get(&layer.name).is_some_and(|ex| {
                ex.key_id != layer.key_id
                    && !ex.wrapped_keys.iter().any(WrappedLayerKey::is_signed)
                    && layer.wrapped_keys.iter().any(WrappedLayerKey::is_signed)
                    && active_keys.get(&layer.name).is_some_and(|k| Some(k.key_id().as_str()) == layer.key_id.as_deref())
            });
            resolved_layers.push((layer.clone(), heal_kid, false, *allow_widen, obs_kid));
        }
    }

    let incoming_algo = crate::remote::infer_and_validate_git_algo(
        req.git_hash_algo.as_deref(),
        &layer_vis,
        &req.commits,
        &req.refs,
        req.expected_main_oid.as_deref(),
    )
    .map_err(bad_req)?;

    let mut incoming_commits: BTreeMap<String, (&WireCommitRecord, Vec<u8>, Option<Vec<u8>>)> = BTreeMap::new();
    for c in &req.commits {
        require_cap(&c.layer)?;
        let msg_blob = B64.decode(&c.message_blob_b64).map_err(|e| bad_req(format!("bad message_blob_b64: {e}")))?;
        let raw_git = match &c.raw_git_b64 {
            Some(s) => Some(B64.decode(s).map_err(|e| bad_req(format!("bad raw_git_b64: {e}")))?),
            None => None,
        };
        let vis = layer_vis.get(&c.layer).cloned().unwrap_or_else(|| if c.layer == MAIN_LAYER { Public } else { Private });
        if c.layer == MAIN_LAYER || vis == Git {
            if c.layer == MAIN_LAYER && c.on_base.is_some() {
                return Err(bad_req("zero-leak violation: public layer 'main' commit must not set on_base"));
            }
            if let Ok(goid) = parse_oid(&c.oid) {
                let raw_check = match raw_git {
                    Some(ref raw) if git_hash_with(goid.algo(), GitObjKind::Commit, raw) != goid => {
                        return Err(bad_req(format!("commit '{}' raw_git digest mismatch", c.oid)));
                    }
                    Some(ref raw) => Some(raw.clone()),
                    None => repo.pool.get_git_object(&goid).ok().and_then(|(k, b)| (k == GitObjKind::Commit).then_some(b)),
                };
                if let Some(raw) = raw_check {
                    let gc = decode_git_commit(&raw).map_err(bad_req)?;
                    if gc.tree.to_hex() != c.tree_id || gc.parents.iter().map(GitOid::to_hex).ne(c.parents.iter().cloned()) {
                        return Err(bad_req(format!("commit '{}' metadata mismatch", c.oid)));
                    }
                }
            }
        } else {
            if parse_obj(&c.oid).is_err() || parse_obj(&c.tree_id).is_err() {
                return Err(bad_req(format!("private layer '{}' commit '{}' must use 64-char BLAKE3 ObjectIds", c.layer, c.oid)));
            }
            if !layr_objects::is_encrypted_envelope(&msg_blob) {
                return Err(bad_req(format!(
                    "zero-leak violation: private layer '{}' commit '{}' message_blob is not AEAD encrypted (missing LYRE2/LYRE1 header)",
                    c.layer, c.oid
                )));
            }
        }
        incoming_commits.insert(c.oid.clone(), (c, msg_blob, raw_git));
    }

    for r in &req.refs {
        require_cap(&r.layer)?;
    }

    // 2. Apply all metadata in a single fast millisecond transaction (holding shared GC barrier).
    // Fail closed if `common.git` refs cannot be enumerated so we never falsely detach absent branches.
    let pre_common_git =
        if !allow_unhydrated && pull_mirrors.is_some() { Some(repo.common_git_refs().map_err(internal_err)?) } else { None };
    let gc_barrier = hold_barrier.then(|| repo.pool.lock_gc_shared().map_err(internal_err)).transpose()?;
    let mut resp = ProjectPushResponse::default();
    let res = repo.db.write(|tx| {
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
        if let Some(algo) = incoming_algo {
            repo.ensure_git_hash_algo_tx(tx, algo, true)?;
        }

        // Layers (shared trust-boundary merge: immutable visibility, preserve local remote_url & paths,
        // accept key rotation ONLY when cryptographically signed by a trusted peer!).
        // Re-check observed key_id inside the SQLite write transaction so concurrent rotations
        // cannot overwrite a newer accepted epoch or archive out of order.
        for (layer, allow_key_upd, replace_all, allow_widen, obs_kid) in &resolved_layers {
            let (mut upd, mut repl) = (*allow_key_upd, *replace_all);
            if upd && repl {
                let cur_kid: Option<String> = tx
                    .query_row("SELECT key_id FROM layers WHERE name = ?1", params![layer.name], |r| r.get(0))
                    .optional()?
                    .flatten();
                if cur_kid != *obs_kid {
                    // Another concurrent writer already rotated this layer; skip stale replacement.
                    upd = false;
                    repl = false;
                } else if let Some(old_key) = active_keys.get(&layer.name) {
                    repo.archive_layer_key(&layer.name, old_key)
                        .with_context(|| format!("archive layer '{}' key history", layer.name))?;
                }
            }
            Repo::merge_wire_layer_tx(tx, layer, upd, repl, *allow_widen)?;
            resp.accepted_layers += 1;
        }

        // Commits
        for (c, msg_blob, raw_git) in incoming_commits.values() {
            let changed = tx.execute(
                "INSERT OR IGNORE INTO commits(oid, layer, change_id, parents_json, tree_id, on_base, author, message_blob, has_conflicts, conflict_paths_json, timestamp, raw_git)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    c.oid, c.layer, c.change_id, to_string(&c.parents)?, c.tree_id, c.on_base,
                    c.author, msg_blob, i32::from(c.has_conflicts), to_string(&c.conflict_paths)?,
                    c.timestamp, raw_git,
                ],
            )?;
            if changed > 0 {
                resp.accepted_commits += 1;
            }
        }

        // Changes: validate target_ref, sanitize timestamps, and merge via the single CRDT join.
        let now_s = now_unix();
        let mut ordered_changes = Vec::with_capacity(req.changes.len());
        for ch in &req.changes {
            validate_git_ref_name(&ch.target_ref)?;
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
            let paths_json = to_string(&merged.paths)?;
            tx.execute(
                "INSERT OR REPLACE INTO changes(id, change_id, target_ref, head_oid, source_head_oid, expected_target_oid, paths_json, title, description, status, author_peer, created_at, updated_at, queued_at, updated_ms, expect_ms, queue_seq)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![merged.id, merged.change_id, merged.target_ref, merged.head_oid, merged.source_head_oid, merged.expected_target_oid, paths_json, merged.title, merged.description, merged.status, merged.author_peer, merged.created_at, merged.updated_at, merged.queued_at, merged.updated_ms, merged.expect_ms, next_seq],
            )?;
            resp.accepted_changes += 1;
        }

        // Attachments (immutable signed facts — reject malformed payloads and forged signatures)
        for att in &req.attachments {
            let Ok(payload_v) = from_str::<Value>(&att.payload_json) else { continue; };
            let author_known: bool = tx.query_row("SELECT 1 FROM peers WHERE peer_id = ?1", params![att.author_peer], |_| Ok(true)).optional()?.unwrap_or(false);
            if author_known && !Repo::verify_attachment_sig_conn(tx, &att.target_kind, &att.target_id, &att.kind, &att.author_peer, &att.signature, &payload_v, &att.blobs, att.created_at).unwrap_or(false) { continue; }
            if att.insert_ignore_tx(tx)? > 0 { resp.accepted_attachments += 1; }
        }

        // Refs: every write goes through `Repo::apply_synced_ref_tx` (fast-forward rules, #497),
        // full protection gates on peer push, and one `sync` op_log entry for what moved or pruned.
        let before_refs = Repo::synced_refs_before_tx(tx)?;
        let (native_git, pending_git) = if pull_mirrors.is_some() { Repo::load_git_ref_state_tx(tx)? } else { Default::default() };
        let (mut moved, mut created_mirrors, mut updated_mirrors, mut detached_git, mut main_old_oids) =
            (vec![], vec![], vec![], vec![], vec![]);
        let rec = if let Some(prev) = pull_mirrors {
            let r = Repo::reconcile_mirror_refs_tx(tx, prev, &req.refs)?;
            moved.extend(r.moved.iter().cloned());
            r
        } else {
            MirrorReconcile::default()
        };
        for r in &req.refs {
            validate_git_ref_name(&r.name)?;
            let gate = |existing: Option<&str>| -> Result<()> {
                if r.layer != MAIN_LAYER { return Ok(()); }
                if r.name == "refs/heads/main" && existing != Some(r.target_oid.as_str()) {
                    let has_obj = parse_oid(&r.target_oid).is_ok_and(|g| repo.pool.has_git(&g));
                    let is_lazy: bool = tx.query_row("SELECT mount_kind = 'lazy' FROM lines WHERE name = 'main'", [], |row| row.get(0)).optional()?.unwrap_or(false);
                    if has_obj || (!allow_unhydrated && !is_lazy && repo.has_encrypted_layers_conn(tx, existing)) {
                        repo.verify_main_commit_routing_and_sync_tx(tx, existing, &r.target_oid, true, false)?;
                    }
                }
                let prot_row: Option<(String, i64)> = tx.query_row("SELECT checks_json, require_approval FROM protections WHERE ref_name = ?1", params![&r.name], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
                let Some((checks_json, req_app)) = prot_row else { return Ok(()); };
                let target_row: Option<(String, i64)> = tx.query_row("SELECT layer, has_conflicts FROM commits WHERE oid = ?1", params![&r.target_oid], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
                let Some((c_layer, has_c)) = target_row else { bail!("protected ref '{}' target commit '{}' not found", r.name, r.target_oid); };
                if c_layer != MAIN_LAYER
                    || has_c != 0
                    || parse_oid(&r.target_oid)
                        .ok()
                        .and_then(|g| repo.pool.get_git_object(&g).ok())
                        .filter(|(k, _)| *k == GitObjKind::Commit)
                        .and_then(|(_, raw)| decode_git_commit(&raw).ok())
                        .map(|gc| repo.tree_has_conflict_markers(&gc.tree))
                        .transpose()?
                        .unwrap_or(false)
                {
                    bail!("protected ref '{}' refuses commit '{}' with unresolved conflicts", r.name, r.target_oid);
                }
                if peer_opt.is_some() && existing != Some(r.target_oid.as_str()) {
                    let checks: Vec<_> = from_str(&checks_json).unwrap_or_default();
                    if !checks.is_empty() {
                        let trusted_cfg = repo.load_effective_config_at_commit_conn(tx, existing)?;
                        let missing = Repo::missing_required_checks_conn(tx, &checks, &trusted_cfg, &r.target_oid)?;
                        if !missing.is_empty() { bail!("protected ref '{}' requires passing checks for {}: {}", r.name, short_oid(&r.target_oid), missing.join(", ")); }
                    }
                    if req_app != 0 && !Repo::has_commit_approval_conn(tx, &r.target_oid)? { bail!("protected ref '{}' requires review approval for {}", r.name, short_oid(&r.target_oid)); }
                }
                Ok(())
            };
            match Repo::apply_synced_ref_tx(tx, r, peer_opt.is_none(), gate)? {
                Unchanged => resp.accepted_refs += 1,
                Applied { old } => {
                    resp.accepted_refs += 1;
                    if r.layer == MAIN_LAYER && !main_old_oids.iter().any(|(n, _)| n == &r.name) {
                        main_old_oids.push((r.name.clone(), old.clone().unwrap_or_default()));
                    }
                    if pull_mirrors.is_some() {
                        let pre_native_main = r.layer == MAIN_LAYER
                            && old.is_none()
                            && !allow_unhydrated
                            && pre_common_git
                                .as_ref()
                                .is_some_and(|m| m.get(&r.name).is_some_and(|go| pending_git.get(&r.name) != Some(go)));
                        if pre_native_main {
                            detached_git.push(r.name.clone());
                        }
                        let is_native = pre_native_main || (r.layer == MAIN_LAYER && native_git.contains(&r.name));
                        if !r.immutable
                            && Repo::is_reconcilable_branch_ref(&r.layer, &r.name)
                            && !Repo::is_ref_owned_or_protected_tx(tx, &r.layer, &r.name)?
                        {
                            if old.is_none() && !is_native {
                                created_mirrors.push((r.layer.clone(), r.name.clone(), r.target_oid.clone()));
                            } else if old.is_some() && rec.still_owned.contains(&ref_key(&r.layer, &r.name)) {
                                updated_mirrors.push((r.layer.clone(), r.name.clone(), r.target_oid.clone()));
                            }
                        }
                    }
                    moved.push((r.name.clone(), old, Some(r.target_oid.clone())));
                }
                Skipped => resp.skipped_refs += 1,
                Refused(why) => resp.refused_refs.push(why),
            }
        }
        let sync_op = Repo::record_synced_refs_tx(tx, source, &before_refs, &moved)?;
        if pull_mirrors.is_some() {
            Repo::record_pull_git_ref_state_tx(tx, &rec, &main_old_oids, detached_git, allow_unhydrated)?;
        }

        for ce in &req.cache_entries {
            ce.warm_root().apply_synced_tx(tx, &ce.commit_oid, ce.created_at, ce.last_used_at)?;
            resp.accepted_caches += 1;
        }
        for ac in &req.action_cache {
            upsert_action_cache(tx, ac)?;
            resp.accepted_action_caches += 1;
        }
        Ok((main_old_oids, created_mirrors, updated_mirrors, rec, sync_op))
    });
    drop(gc_barrier);
    let (main_old_oids, created_mirrors, updated_mirrors, rec, sync_op) = res.map_err(|e| {
        let msg = e.to_string();
        if msg.contains("immutable") || msg.contains("protected ref") {
            forbidden(msg)
        } else if msg.contains("invalid Git ref name")
            || msg.contains("refusing ")
            || msg.contains("cannot switch project")
            || msg.contains("encrypted layer")
            || msg.contains("missing git object")
        {
            bad_req(msg)
        } else if msg.contains("push lease mismatch") {
            HttpError { status: StatusCode::CONFLICT, message: msg }
        } else {
            internal_err(e)
        }
    })?;
    if !allow_unhydrated && pull_mirrors.is_none() {
        repo.mirror_pushed_main_refs(&main_old_oids);
    }
    Ok(ApplyMetaOutcome { resp, created_mirrors, updated_mirrors, rec, sync_op })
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
    fn lock_stats(&self) -> MutexGuard<'_, Option<(Instant, u64, u64)>> {
        unpoison(self.pool_stats_cache.lock())
    }
    fn record_stored(&self, count: u64, bytes: u64) {
        if let Some((_, b, sz)) = self.lock_stats().as_mut() {
            *b += count;
            *sz += bytes;
        }
    }
    async fn pool_stats(&self, pool: ObjectPool) -> (u64, u64) {
        if let Some((at, blobs, bytes)) = *self.lock_stats()
            && at.elapsed() < POOL_STATS_CACHE_TTL
        {
            return (blobs, bytes);
        }
        let (blobs, bytes) = spawn_blocking(move || pool.disk_stats().unwrap_or((0, 0))).await.unwrap_or((0, 0));
        *self.lock_stats() = Some((Instant::now(), blobs, bytes));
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
    val.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

async fn render_prometheus_metrics(state: &ServerState) -> String {
    use fmt::Write as _;
    let m = &state.metrics;
    let (pool_blobs, pool_bytes) = m.pool_stats(state.pool.clone()).await;
    let count = |counter: &AtomicU64| counter.load(Relaxed);
    let projects_dir = state.home.join("projects");
    let project_stats = spawn_blocking(move || {
        let mut items = vec![];
        for entry in fs::read_dir(&projects_dir).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.is_dir()
                && let Some(name) = entry.file_name().to_str().map(str::to_string)
                && let Ok(raw) = fs::read_to_string(p.join("action_cache_stats.json"))
                && let Ok(c) = from_str::<ProjectActionCacheCounters>(&raw)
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
    for (n, help, ty, val) in [
        (
            "layr_peer_requests_total",
            "Total HTTP requests handled by this Layr peer server.",
            "counter",
            count(&m.requests_total),
        ),
        (
            "layr_peer_action_hits_total",
            "Total remote action cache hits served by this Layr peer server.",
            "counter",
            count(&m.action_hits_total),
        ),
        (
            "layr_peer_action_misses_total",
            "Total remote action cache misses on this Layr peer server.",
            "counter",
            count(&m.action_misses_total),
        ),
        (
            "layr_peer_meta_not_modified_total",
            "Project meta requests answered 304 Not Modified by this Layr peer server.",
            "counter",
            count(&m.meta_not_modified_total),
        ),
        (
            "layr_peer_bytes_sent_total",
            "Total HTTP response body bytes sent by this Layr peer server.",
            "counter",
            count(&m.bytes_sent_total),
        ),
        (
            "layr_peer_bytes_received_total",
            "Total HTTP request body bytes received by this Layr peer server.",
            "counter",
            count(&m.bytes_received_total),
        ),
        ("layr_object_pool_blobs", "Total objects stored in the local Layr object pool.", "gauge", pool_blobs),
        ("layr_object_pool_bytes", "Total bytes stored in the local Layr object pool.", "gauge", pool_bytes),
    ] {
        let _ = writeln!(out, "# HELP {n} {help}\n# TYPE {n} {ty}\n{n} {val}");
    }
    for (n, help, get) in [
        (
            "layr_action_cache_hits_total",
            "Total action cache hits per project.",
            (|s: &ProjectActionCacheCounters| s.hits) as fn(_) -> u64,
        ),
        ("layr_action_cache_direct_hits_total", "Total direct-mode action cache hits per project.", |s| s.direct_hits),
        ("layr_action_cache_remote_hits_total", "Total remote peer action cache hits per project.", |s| s.remote_hits),
        ("layr_action_cache_remote_errors_total", "Total remote action cache errors per project.", |s| s.remote_errors),
        ("layr_action_cache_misses_total", "Total action cache misses per project.", |s| s.misses),
    ] {
        let _ = writeln!(out, "# HELP {n} {help}\n# TYPE {n} counter");
        for (proj, stats) in &project_stats {
            let _ = writeln!(out, "{n}{{project=\"{}\"}} {}", escape_prom_label(proj), get(stats));
        }
    }
    out
}

struct ServerState {
    home: PathBuf,
    pool: ObjectPool,
    gc: Arc<GcCoordinator>,
    policy: Arc<StorePolicyState>,
    pair_state: Option<Arc<PeerPairState>>,
    remote_run_handler: Option<RemoteRunHandler>,
    peers_db: Mutex<Option<ProjectDb>>,
    metrics: ServerMetrics,
}

/// Live HTTP/1.1 + HTTP/2 Peer Server serving objects, metadata, pairing, and remote runs.
pub struct PeerServer {
    local_addr: SocketAddr,
    pool: ObjectPool,
    gc: Arc<GcCoordinator>,
    policy: Arc<StorePolicyState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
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
        let policy = Arc::new(StorePolicyState::new(store_policy));
        let listener = TcpListener::bind(listen_addr).await.with_context(|| format!("bind PeerServer on {listen_addr}"))?;
        let local_addr = listener.local_addr()?;
        let state = Arc::new(ServerState {
            home,
            pool: pool.clone(),
            gc: gc.clone(),
            policy: policy.clone(),
            pair_state,
            remote_run_handler,
            peers_db: Mutex::new(None),
            metrics: ServerMetrics::default(),
        });
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let task = spawn(async move {
            loop {
                select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue; };
                        let _ = stream.set_nodelay(true);
                        let state = state.clone();
                        spawn(async move {
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let state = state.clone();
                                async move { Ok::<_, !>(handle_http_request(state, req).await) }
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
    pub fn policy_state(&self) -> Arc<StorePolicyState> {
        self.policy.clone()
    }
    pub fn object_pool(&self) -> ObjectPool {
        self.pool.clone()
    }
    /// Gracefully stop accepting new connections.
    pub fn shutdown(self) {}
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

fn reply(status: StatusCode, content_type: &'static str, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    let mut resp = Response::new(Full::new(body.into()));
    *resp.status_mut() = status;
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp
}

fn ok_reply(content_type: &'static str, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    reply(StatusCode::OK, content_type, body)
}

fn ok_json<T: Serialize>(body: &T) -> Response<Full<Bytes>> {
    ok_reply("application/json", to_vec(body).unwrap_or_else(|_| b"{}".to_vec()))
}

fn ok_json_zstd<T: Serialize>(body: &T, headers: &http::HeaderMap) -> HttpResult<Response<Full<Bytes>>> {
    Ok(reply_maybe_zstd(StatusCode::OK, "application/json", to_vec(body).map_err(|e| internal_err(e.into()))?, headers, true))
}

fn error_response(err: HttpError) -> Response<Full<Bytes>> {
    reply(err.status, "application/json", to_vec(&json!({ "error": err.message })).unwrap_or_else(|_| b"{}".to_vec()))
}

async fn handle_http_request(state: Arc<ServerState>, req: Request<Incoming>) -> Response<Full<Bytes>> {
    state.metrics.requests_total.fetch_add(1, Relaxed);
    let mut resp = match dispatch_request(state.clone(), req).await {
        Ok(resp) => resp,
        Err(err) => error_response(err),
    };
    resp.headers_mut().insert(HEADER_PROTO, HeaderValue::from_static(PROTO_VERSION));
    if let Some(len) = resp.body().size_hint().exact() {
        state.metrics.bytes_sent_total.fetch_add(len, Relaxed);
    }
    resp
}

fn authenticate_request(
    peer: Option<&PeerRecord>,
    method: &Method,
    path_and_query: &str,
    headers: &http::HeaderMap,
    body: &[u8],
    required_cap: &str,
) -> HttpResult<PeerRecord> {
    let header_str = |name: &'static str| -> HttpResult<&str> {
        headers.get(name).and_then(|v| v.to_str().ok()).ok_or_else(|| unauthorized(format!("missing {name} header")))
    };
    let (peer, ts, sig) = (peer.ok_or_else(|| unauthorized("unknown peer"))?, header_str(HEADER_TS)?, header_str(HEADER_SIG)?);
    verify_request_sig(peer, method.as_str(), path_and_query, ts, body, sig).map_err(|e| unauthorized(e.to_string()))?;
    if !has_cap(peer, required_cap) {
        return Err(forbidden(format!("peer '{}' lacks required capability '{required_cap}'", peer.peer_id)));
    }
    Ok(peer.clone())
}

fn parse_body_json<T: for<'de> Deserialize<'de>>(body: &[u8], label: &str) -> HttpResult<T> {
    from_slice(body).map_err(|e| bad_req(format!("invalid {label} JSON: {e}")))
}

async fn spawn_http<T: Send + 'static>(f: impl FnOnce() -> HttpResult<T> + Send + 'static) -> HttpResult<T> {
    spawn_blocking(f).await.map_err(|e| internal_err(anyhow!("server task panicked: {e}")))?
}

async fn dispatch_request(state: Arc<ServerState>, req: Request<Incoming>) -> HttpResult<Response<Full<Bytes>>> {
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

    let is_public =
        (method == Method::GET && (path == "/v2/health" || path == "/metrics")) || (method == Method::POST && path == "/v2/pair");
    let auth_target = if is_public {
        None
    } else {
        let hdr = |n: &'static str| {
            headers.get(n).and_then(|v| v.to_str().ok()).ok_or_else(|| unauthorized(format!("missing {n} header")))
        };
        let (peer_id, ts, sig) = (hdr(HEADER_PEER)?, hdr(HEADER_TS)?, hdr(HEADER_SIG)?);
        crate::peer::precheck_request_headers(ts, sig).map_err(|e| unauthorized(e.to_string()))?;
        let project_opt = path
            .strip_prefix("/v2/projects/")
            .and_then(|r| r.split('/').next())
            .filter(|s| !s.is_empty() && Repo::validate_open_project_name(s).is_ok());
        let peer = find_peer_cached(&state.home, project_opt, peer_id, Some(&state.peers_db))
            .map_err(internal_err)?
            .ok_or_else(|| unauthorized(format!("unknown peer '{peer_id}'")))?;
        crate::peer::precheck_method_cap(&peer, method.as_str(), &path).map_err(|e| forbidden(e.to_string()))?;
        Some((peer_id.to_owned(), project_opt.map(str::to_owned)))
    };
    let body_cap = if method == Method::GET && is_public {
        0
    } else if path == "/v2/pair" {
        MAX_PAIR_BODY_BYTES
    } else if method == Method::PUT && path.starts_with("/v2/objects/git/") {
        MAX_SINGLE_GIT_BODY_BYTES
    } else if method == Method::POST && path.starts_with("/v2/projects/") && path.ends_with("/push") {
        MAX_PUSH_BODY_BYTES
    } else {
        MAX_REQUEST_BODY_BYTES
    };
    let body_bytes = http_body_util::Limited::new(req.into_body(), body_cap)
        .collect()
        .await
        .map_err(|e| {
            if e.is::<http_body_util::LengthLimitError>() {
                http_err(StatusCode::PAYLOAD_TOO_LARGE, format!("request body exceeds {body_cap} bytes"))
            } else {
                bad_req(format!("read request body: {e}"))
            }
        })?
        .to_bytes();
    state.metrics.bytes_received_total.fetch_add(body_bytes.len() as u64, Relaxed);

    // 1. GET /v2/health
    if method == Method::GET && path == "/v2/health" {
        let cfg = GlobalConfig::load_or_init(&state.home).map_err(internal_err)?;
        return Ok(ok_json(&HealthResponse {
            peer_id: cfg.peer.id,
            name: cfg.peer.name,
            pub_sign: cfg.peer.sign_public_b64,
            pub_box: cfg.peer.box_public_b64,
            version: "2".into(),
            push_expect_cas: true,
        }));
    }
    if method == Method::GET && path == "/metrics" {
        return Ok(ok_reply(PROMETHEUS_CONTENT_TYPE, render_prometheus_metrics(&state).await));
    }
    if method == Method::POST && path == "/v2/pair" {
        let Some(ps) = &state.pair_state else {
            return Err(forbidden("pairing is not enabled on this server"));
        };
        let pair_req: PairRequest = parse_body_json(&body_bytes, "PairRequest")?;
        let resp = handle_pair_request(&state.home, ps, pair_req).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("pairing code") { unauthorized(msg) } else { bad_req(msg) }
        })?;
        return Ok(ok_json(&resp));
    }

    let auth = |scope: &str| -> HttpResult<PeerRecord> {
        let peer = match &auth_target {
            Some((peer_id, proj)) => {
                find_peer_cached(&state.home, proj.as_deref(), peer_id, Some(&state.peers_db)).map_err(internal_err)?
            }
            None => None,
        };
        authenticate_request(peer.as_ref(), &method, &path_and_query, &headers, &body_bytes, scope)
    };
    let open_existing_repo = |project: &str| -> HttpResult<Repo> {
        if !project_db_path(&state.home, project).is_file() {
            return Err(not_found(format!("project '{project}' not found")));
        }
        Repo::open(&state.home, project).map_err(storage_err)
    };
    let open_or_init_repo = |project: &str, peer: &PeerRecord| -> HttpResult<Repo> {
        if project_db_path(&state.home, project).is_file() {
            Repo::open(&state.home, project).map_err(storage_err)
        } else {
            let r = Repo::init(&state.home, project).map_err(storage_err)?;
            let _ = register_peer(&r.db, peer);
            Ok(r)
        }
    };

    if let Some(sub) = path.strip_prefix("/v2/admin/") {
        let peer = auth(if method == Method::GET { "read" } else { "write" })?;
        let raw_body = maybe_decompress_body(&headers, &body_bytes, MAX_REQUEST_BODY_BYTES).map_err(bad_req)?;
        let body = crate::policy::handle_admin_endpoint(
            &method,
            sub,
            &raw_body,
            &state.home,
            &state.pool,
            &state.gc,
            &state.policy,
            &peer.caps,
        )
        .await
        .map_err(|(s, m)| http_err(s, m))?;
        return Ok(ok_reply("application/json", body));
    }

    // 3. POST /v2/objects/has (JSON or v2.2 LID1 -> bitmask)
    if method == Method::POST && path == "/v2/objects/has" {
        let _peer = auth("read")?;
        let (is_lid1, blobs, git) = parse_ids_request(&headers, &body_bytes, MAX_HAS_IDS).map_err(bad_req)?;
        let (pool, gc, _g) = (state.pool.clone(), state.gc.clone(), state.gc.read_owned().await);
        let (blobs, git, bh, gh) = spawn_http(move || {
            let _g = _g;
            check_has_objects(&pool, &gc, blobs, git).map_err(internal_err)
        })
        .await?;
        if is_lid1 {
            return Ok(ok_reply("application/octet-stream", encode_bitmask(&[bh, gh].concat())));
        }
        fn split_hex<T>(ids: Vec<T>, hits: Vec<bool>, hex: fn(T) -> String) -> (Vec<String>, Vec<String>) {
            let (mut have, mut miss) = (vec![], vec![]);
            for (id, h) in ids.into_iter().zip(hits) {
                (if h { &mut have } else { &mut miss }).push(hex(id));
            }
            (have, miss)
        }
        let (have_blobs, missing_blobs) = split_hex(blobs, bh, |id| id.to_hex());
        let (have_git, missing_git) = split_hex(git, gh, |o| o.to_hex());
        return ok_json_zstd(&ObjectsHasResponse { have_blobs, missing_blobs, have_git, missing_git }, &headers);
    }

    // 3b. POST /v2/objects/batch-put (LBP1 Kinds 1/2/3, optional zstd)
    if method == Method::POST && path == "/v2/objects/batch-put" {
        let _peer = auth("write")?;
        let wire_len = body_bytes.len() as u64;
        let decoded = maybe_decompress_body(&headers, &body_bytes, MAX_REQUEST_BODY_BYTES).map_err(bad_req)?.into_owned();
        let (pool, gc, _g) = (state.pool.clone(), state.gc.clone(), state.gc.read_owned().await);
        let (nb, ng) = spawn_http(move || {
            let _g = _g;
            let frames = decode_batch_frames(&decoded).map_err(bad_req)?;
            let (pb, pg) = store_batch_frames(&pool, frames).map_err(HttpError::write_err)?;
            gc.pin_objects(&pb, &pg);
            Ok((pb.len(), pg.len()))
        })
        .await?;
        state.metrics.record_stored((nb + ng) as u64, wire_len);
        return Ok(ok_json(&json!({ "stored_blobs": nb, "stored_git": ng, "skipped": 0 })));
    }

    // 3c. POST /v2/objects/batch-get (JSON -> Kind 1/2, or LID1 -> Kind 1/3 + zstd for Kind 3)
    if method == Method::POST && path == "/v2/objects/batch-get" {
        let _peer = auth("read")?;
        let (is_lid1, req_b, req_g) = parse_ids_request(&headers, &body_bytes, MAX_BATCH_GET_IDS).map_err(bad_req)?;
        let pool = state.pool.clone();
        let (encoded, has_raw) = spawn_http(move || Ok(read_batch_get_frames(&pool, &req_b, &req_g, is_lid1))).await?;
        return Ok(reply_maybe_zstd(StatusCode::OK, BATCH_MEDIA_TYPE, encoded, &headers, has_raw));
    }

    // 4 & 5. GET/PUT /v2/objects/{blob,git}/{id}
    if let Some((is_blob, id_hex)) = path
        .strip_prefix("/v2/objects/blob/")
        .map(|s| (true, s))
        .or_else(|| path.strip_prefix("/v2/objects/git/").map(|s| (false, s)))
    {
        if id_hex.contains('/') || id_hex.is_empty() {
            return Err(bad_req("invalid object id path"));
        }
        let pool = &state.pool;
        match method {
            Method::GET => {
                let _peer = auth("read")?;
                let bytes = if is_blob {
                    let oid = parse_obj(id_hex).map_err(bad_req)?;
                    if !pool.has_blob(&oid) {
                        return Err(not_found(format!("blob {oid} not found")));
                    }
                    pool.get_blob_raw_frame(&oid).map_err(internal_err)?
                } else {
                    let oid = parse_oid(id_hex).map_err(bad_req)?;
                    if !pool.has_git(&oid) {
                        return Err(not_found(format!("git object {oid} not found")));
                    }
                    pool.get_git_raw(&oid).map_err(internal_err)?
                };
                return Ok(ok_reply("application/octet-stream", bytes));
            }
            Method::PUT => {
                let (_peer, _g) = (auth("write")?, state.gc.read_owned().await);
                let (key, val) = if is_blob {
                    let oid = parse_obj(id_hex).map_err(bad_req)?;
                    validate_raw_blob_frame(&body_bytes).map_err(bad_req)?;
                    pool.put_blob_raw_frame(&oid, &body_bytes, query.get("private").is_some_and(|v| v == "1" || v == "true"))
                        .map_err(HttpError::write_err)?;
                    state.gc.pin_objects(&[oid], &[]);
                    ("id", oid.to_hex())
                } else {
                    let oid = parse_oid(id_hex).map_err(bad_req)?;
                    pool.put_git_raw(&oid, &body_bytes).map_err(HttpError::write_err)?;
                    state.gc.pin_objects(&[], &[oid]);
                    ("oid", oid.to_hex())
                };
                state.metrics.record_stored(1, body_bytes.len() as u64);
                return Ok(ok_json(&json!({ "stored": true, key: val })));
            }
            _ => return Err(method_not_allowed()),
        }
    }

    // 6. /v2/projects/{project}/{meta|push|run} and /v2/projects/{project}/action/{key}
    if let Some(rest) = path.strip_prefix("/v2/projects/") {
        let parts: Vec<_> = rest.split('/').collect();
        if parts.first().is_some_and(|p| Repo::validate_open_project_name(p).is_err()) {
            return Err(bad_req("invalid project name"));
        }
        if parts.len() == 3 && !parts[0].is_empty() && parts[1] == "action" {
            let (project, key) = (parts[0], parts[2]);
            if key.is_empty()
                || key.len() > 256
                || !key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.'))
            {
                return Err(bad_req("invalid action cache key"));
            }
            match method {
                Method::GET => {
                    let _peer = auth("read")?;
                    let repo = open_existing_repo(project)?;
                    let miss = |msg: String| {
                        state.metrics.action_misses_total.fetch_add(1, Relaxed);
                        not_found(msg)
                    };
                    let (oid_hex, prev_used) = repo
                        .db
                        .query_opt("SELECT object_id, last_used_at FROM action_cache WHERE key = ?1", params![key], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                        })
                        .map_err(internal_err)?
                        .ok_or_else(|| miss(format!("action key '{key}' not found")))?;
                    let oid = parse_obj(&oid_hex).map_err(|_| miss(format!("action blob {oid_hex} invalid")))?;
                    let (ct, body) = if has_header_token(&headers, header::ACCEPT, BATCH_MEDIA_TYPE) {
                        (
                            BATCH_MEDIA_TYPE,
                            read_action_bundle(&state.pool, &oid).map_err(|_| miss(format!("action blob {oid} not found")))?,
                        )
                    } else {
                        (
                            "application/octet-stream",
                            state.pool.get_blob(&oid).map_err(|_| miss(format!("action blob {oid} not found")))?,
                        )
                    };
                    state.metrics.action_hits_total.fetch_add(1, Relaxed);
                    let now = now_unix();
                    if now.saturating_sub(prev_used) >= ACTION_LAST_USED_MIN_UPDATE_SECS {
                        let _ = repo.db.write(|tx| {
                            tx.execute("UPDATE action_cache SET last_used_at = ?1 WHERE key = ?2", params![now, key])?;
                            Ok(())
                        });
                    }
                    let mut resp = ok_reply(ct, body);
                    resp.headers_mut().insert(HEADER_OBJECT_ID, HeaderValue::from_str(&oid.to_hex()).expect("hex"));
                    return Ok(resp);
                }
                Method::PUT => {
                    let peer = auth("write")?;
                    let expected_oid = headers
                        .get(HEADER_OBJECT_ID)
                        .and_then(|v| v.to_str().ok())
                        .ok_or_else(|| bad_req(format!("missing {HEADER_OBJECT_ID} header")))
                        .and_then(|h| parse_obj(h).map_err(bad_req))?;
                    let repo = open_or_init_repo(project, &peer)?;
                    repo.db.ensure_writable().map_err(storage_err)?;
                    let (_g, _b, now) =
                        (state.gc.read_owned().await, state.pool.lock_gc_shared().map_err(storage_err)?, now_unix());
                    let is_bundle = has_header_token(&headers, header::CONTENT_TYPE, BATCH_MEDIA_TYPE);
                    let (parsed, logical_bytes) = if is_bundle {
                        let (len, _, p) = parse_action_bundle(&expected_oid, &body_bytes, false).map_err(bad_req)?;
                        (Some(p), len)
                    } else {
                        let computed = ObjectPool::blob_object_id(&body_bytes).map_err(internal_err)?;
                        if computed != expected_oid {
                            return Err(bad_req(format!(
                                "action payload digest mismatch: header={expected_oid} computed={computed}"
                            )));
                        }
                        (None, body_bytes.len() as u64)
                    };
                    let row = ActionCacheRecord {
                        key: key.into(),
                        object_id: expected_oid.to_hex(),
                        bytes: logical_bytes,
                        created_at: now,
                        last_used_at: now,
                    };
                    let pin_ids = repo
                        .db
                        .write(|tx| {
                            upsert_action_cache(tx, &row)?;
                            match parsed {
                                Some(p) => {
                                    for (id, d) in &p {
                                        state.pool.put_blob_raw_frame(id, d, false)?;
                                    }
                                    Ok(p.into_iter().map(|(id, _)| id).collect())
                                }
                                None => Ok(vec![state.pool.put_blob(&body_bytes)?]),
                            }
                        })
                        .map_err(storage_err)?;
                    state.gc.pin_objects(&pin_ids, &[]);
                    state.metrics.record_stored(pin_ids.len() as u64, body_bytes.len() as u64);
                    state.gc.note_metadata_commit();
                    return Ok(ok_json(
                        &json!({ "stored": true, "key": key, "object_id": expected_oid.to_hex(), "bytes": logical_bytes }),
                    ));
                }
                _ => return Err(method_not_allowed()),
            }
        }
        if parts.len() == 2 && !parts[0].is_empty() {
            let (project, action) = (parts[0], parts[1]);
            match (method.clone(), action) {
                (Method::GET, "meta") => {
                    let peer = auth("read")?;
                    let repo = open_existing_repo(project)?;
                    let include_caches = query.get("include_caches").is_none_or(|v| v != "0" && v != "false");
                    let req_layers: BTreeSet<_> = csv_param(&query, "layers").collect();
                    let effective: BTreeSet<_> = repo
                        .list_layers()
                        .map_err(internal_err)?
                        .into_iter()
                        .map(|l| l.name)
                        .filter(|l| {
                            (req_layers.is_empty() || req_layers.contains("*") || req_layers.contains(l.as_str()))
                                && has_layer_cap_for_project(&peer, project, l)
                        })
                        .collect();
                    let mut snap = read_project_meta_snapshot(&repo, Some(&effective), include_caches).map_err(internal_err)?;
                    let have: Vec<_> = csv_param(&query, "have").take(MAX_HAVE_OIDS).map(str::to_owned).collect();
                    let since_ts = if have.is_empty() { query.get("since_ts").and_then(|v| v.parse::<i64>().ok()) } else { None };
                    if let Some(ts) = since_ts {
                        snap.commits.retain(|c| c.timestamp >= ts);
                        snap.cache_entries.retain(|c| c.last_used_at >= ts);
                        snap.changes.retain(|c| c.updated_at >= ts);
                        snap.attachments.retain(|a| a.created_at >= ts);
                    }
                    let etag = canonical_meta_etag(&snap).map_err(internal_err)?;
                    if if_none_match(&headers, &etag) {
                        state.metrics.meta_not_modified_total.fetch_add(1, Relaxed);
                        return Ok(Response::builder()
                            .header(header::ETAG, &etag)
                            .status(StatusCode::NOT_MODIFIED)
                            .body(Full::new(Bytes::new()))
                            .expect("304"));
                    }
                    if !have.is_empty() {
                        filter_snapshot_for_have(&repo, &mut snap, &have);
                    }
                    let mut resp = ok_json_zstd(&snap, &headers)?;
                    resp.headers_mut().insert(header::ETAG, HeaderValue::from_str(&etag).expect("etag"));
                    return Ok(resp);
                }
                (Method::POST, "push") => {
                    let peer = auth("write")?;
                    let raw_body = maybe_decompress_body(&headers, &body_bytes, MAX_PUSH_BODY_BYTES).map_err(bad_req)?;
                    let push_req: ProjectPushRequest = parse_body_json(&raw_body, "ProjectPushRequest")?;
                    let _gc_guard = state.gc.read_owned().await;
                    if let Err(msg) = state.policy.policy.validate_push_entries(&push_req.cache_entries) {
                        return Err(http_err(StatusCode::PAYLOAD_TOO_LARGE, msg));
                    }
                    let repo = open_or_init_repo(project, &peer)?;
                    if push_req.delta
                        && let Err(msg) = check_push_parents_reachable(&repo, &push_req)
                    {
                        return Err(http_err(StatusCode::CONFLICT, msg));
                    }
                    let source = format!("peer {} ({})", peer.name, short_oid(&peer.peer_id));
                    let (peer_c, source_c) = (peer.clone(), source.clone());
                    let has_caches = !push_req.cache_entries.is_empty();
                    let resp = spawn_http(move || apply_project_meta_checked(&repo, &push_req, Some(&peer_c), &source_c)).await?;
                    state.gc.note_metadata_commit();
                    for why in &resp.refused_refs {
                        eprintln!("layr peer: refused ref from {source} for '{project}': {why}");
                    }
                    if has_caches && state.policy.policy.max_pool_bytes > 0 {
                        let st = state.clone();
                        spawn(async move {
                            st.policy.maybe_signal_watermark(st.metrics.pool_stats(st.pool.clone()).await.1);
                        });
                    }
                    return Ok(ok_json(&resp));
                }
                (Method::POST, "run") => {
                    let peer = auth("run")?;
                    let Some(handler) = state.remote_run_handler.clone() else {
                        return Err(http_err(StatusCode::NOT_IMPLEMENTED, "remote run execution is not enabled on this peer"));
                    };
                    let raw_body = maybe_decompress_body(&headers, &body_bytes, MAX_REQUEST_BODY_BYTES).map_err(bad_req)?;
                    let mut run_req: RemoteRunRequest = parse_body_json(&raw_body, "RemoteRunRequest")?;
                    crate::peer::check_remote_run_caps(
                        &peer,
                        project,
                        run_req.save_caches,
                        run_req.layers.keys().map(String::as_str),
                    )
                    .map_err(|e| forbidden(e.to_string()))?;
                    run_req.project = project.to_string();
                    run_req.requester_peer_id = Some(peer.peer_id);
                    let run_resp = spawn_http(move || handler(run_req).map_err(internal_err)).await?;
                    return Ok(ok_json(&run_resp));
                }
                _ => {}
            }
        }
    }

    Err(not_found(format!("unknown endpoint: {method} {path}")))
}

// =============================================================================
// PeerClient (Async + Blocking wrappers with Ed25519 request signing)
// =============================================================================

/// Signed HTTP client for talking to any `peer://` or `layr://` server (protocol v2.0–v2.2).
#[derive(Clone)]
pub struct PeerClient {
    base_url: String,
    local_peer: LocalPeerConfig,
    client: MeteredHttpClient,
    bearer_token: Option<String>,
    /// Negotiated protocol version: `0` unknown, `1` v2.0, `2` v2.2, `3` sticky downgrade.
    proto: Arc<AtomicU8>,
}

fn resolve_bearer_token(explicit: Option<&str>) -> Option<String> {
    let read_val = |raw: &str| -> Option<String> {
        let t = raw.trim();
        if t.is_empty() {
            return None;
        }
        if let Some(p) = t.strip_prefix("file:").or_else(|| t.strip_prefix('@')) {
            let tok = fs::read_to_string(p.trim()).ok()?.trim().to_string();
            return (!tok.is_empty()).then_some(tok);
        }
        Some(t.to_string())
    };
    explicit
        .and_then(read_val)
        .or_else(|| env::var("LAYR_GATEWAY_TOKEN").ok().and_then(|v| read_val(&v)))
        .or_else(|| env::var("LAYR_GATEWAY_TOKEN_FILE").ok().and_then(|p| read_val(&format!("file:{}", p.trim()))))
}

impl fmt::Debug for PeerClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
            client: MeteredHttpClient::new(timeout, Some(Duration::from_secs(2)))?,
            bearer_token: resolve_bearer_token(None),
            proto: Arc::new(AtomicU8::new(0)),
        })
    }

    pub fn is_v22(&self) -> bool {
        self.proto.load(Relaxed) == 2
    }

    fn note_proto(&self, resp: &MeteredResponse) {
        let next = if resp.header(HEADER_PROTO).is_some_and(|v| v.starts_with("2.") && v != "2.0") { 2 } else { 1 };
        let _ = self.proto.compare_exchange(0, next, Relaxed, Relaxed);
    }

    fn rejected_v22(&self, s: StatusCode) -> bool {
        let hit = matches!(s, StatusCode::BAD_REQUEST | StatusCode::UNSUPPORTED_MEDIA_TYPE);
        if hit {
            self.proto.store(3, Relaxed);
        }
        hit
    }

    /// Attach an explicit Bearer token (inline token or `@/path/to/file` / `file:/path/to/file`),
    /// falling back to `LAYR_GATEWAY_TOKEN` / `LAYR_GATEWAY_TOKEN_FILE` if `None`.
    pub fn with_bearer_token(mut self, token: Option<String>) -> Self {
        self.bearer_token = resolve_bearer_token(token.as_deref());
        self
    }

    pub fn without_bearer_token(mut self) -> Self {
        self.bearer_token = None;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn send_signed_extra(
        &self,
        op: NetOp,
        method: Method,
        path_and_query: &str,
        body: Vec<u8>,
        content_type: Option<&str>,
        extra_headers: &[(&str, &str)],
    ) -> Result<MeteredResponse> {
        let auth = sign_request(&self.local_peer, method.as_str(), path_and_query, &body)?;
        let url = format!("{}{path_and_query}", self.base_url);
        let bearer = self.bearer_token.as_ref().map(|t| format!("Bearer {t}"));
        let mut hdrs = Vec::with_capacity(5 + extra_headers.len());
        hdrs.extend([(HEADER_PEER, auth.peer_id.as_str()), (HEADER_TS, auth.ts.as_str()), (HEADER_SIG, auth.sig.as_str())]);
        if let Some(ref b) = bearer {
            hdrs.push(("authorization", b.as_str()));
        }
        if let Some(ct) = content_type {
            hdrs.push(("content-type", ct));
        }
        hdrs.extend_from_slice(extra_headers);
        let resp = self.client.send(op, method, &url, &hdrs, body).await?;
        self.note_proto(&resp);
        Ok(resp)
    }

    pub(crate) async fn send_signed(
        &self,
        op: NetOp,
        method: Method,
        path_and_query: &str,
        body: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<MeteredResponse> {
        self.send_signed_extra(op, method, path_and_query, body, content_type, &[]).await
    }
    async fn ok_bytes(resp: MeteredResponse, label: &str) -> Result<Vec<u8>> {
        resp.ensure_ok(label).await?.bytes_decoded(MAX_REQUEST_BODY_BYTES).await
    }
    async fn get_opt_extra(&self, op: NetOp, path: &str, extra: &[(&str, &str)]) -> Result<Option<MeteredResponse>> {
        let resp = self.send_signed_extra(op, Method::GET, path, vec![], None, extra).await?;
        if resp.status() == StatusCode::NOT_FOUND {
            resp.drain_body().await;
            return Ok(None);
        }
        resp.ensure_ok(&format!("GET {path}")).await.map(Some)
    }
    pub(crate) async fn post_signed_json<Req: Serialize + ?Sized, Resp: for<'de> Deserialize<'de>>(
        &self,
        op: NetOp,
        path: &str,
        req: &Req,
        label: &'static str,
    ) -> Result<Resp> {
        let json = to_vec(req)?;
        let (wire, zstd) = maybe_compress_request(json.clone(), self.is_v22());
        let extra = if zstd {
            &[("accept-encoding", "zstd"), ("content-encoding", "zstd")][..]
        } else {
            &[("accept-encoding", "zstd")][..]
        };
        let mut resp = self.send_signed_extra(op, Method::POST, path, wire, Some("application/json"), extra).await?;
        if zstd && self.rejected_v22(resp.status()) {
            resp.drain_body().await;
            resp = self.send_signed(op, Method::POST, path, json, Some("application/json")).await?;
        }
        from_slice(&Self::ok_bytes(resp, &format!("POST {path}")).await?).context(label)
    }
    fn project_meta_path(project: &str, layers: Option<&[String]>, include_caches: bool, have: &[String]) -> String {
        let mut params = Vec::with_capacity(3);
        if let Some(ls) = layers.filter(|l| !l.is_empty()) {
            params.push(format!("layers={}", ls.join(",")));
        }
        params.push(format!("include_caches={}", usize::from(include_caches)));
        if !have.is_empty() {
            params.push(format!("have={}", have.join(",")));
        }
        format!("/v2/projects/{project}/meta?{}", params.join("&"))
    }
    async fn put_signed_bytes(&self, op: NetOp, path: &str, body: &[u8], extra: &[(&str, &str)]) -> Result<()> {
        let resp = self
            .send_signed_extra(op, Method::PUT, path, body.to_vec(), Some("application/octet-stream"), extra)
            .await?
            .ensure_ok(&format!("PUT {path}"))
            .await?;
        resp.drain_body().await;
        Ok(())
    }

    pub async fn health(&self) -> Result<HealthResponse> {
        let resp = self.client.send(peer::HEALTH, Method::GET, &format!("{}/v2/health", self.base_url), &[], vec![]).await?;
        self.note_proto(&resp);
        let raw = resp.ensure_ok("GET /v2/health").await?.bytes_bounded(64 * 1024).await?;
        from_slice(&raw).context("decode HealthResponse")
    }
    #[cfg(test)]
    pub async fn metrics(&self) -> Result<String> {
        let url = format!("{}/metrics", self.base_url);
        self.client
            .send_test(Method::GET, &url, &[], vec![])
            .await?
            .ensure_ok("GET /metrics")
            .await?
            .text()
            .await
            .context("decode Prometheus metrics body")
    }
    fn ids_req(blobs: &[ObjectId], git: &[GitOid]) -> ObjectsHasRequest {
        ObjectsHasRequest { blobs: blobs.iter().map(ObjectId::to_hex).collect(), git: git.iter().map(GitOid::to_hex).collect() }
    }
    pub async fn has_objects(&self, blobs: &[ObjectId], git: &[GitOid]) -> Result<ObjectsHasResponse> {
        self.post_signed_json(peer::HAS, "/v2/objects/has", &Self::ids_req(blobs, git), "decode ObjectsHasResponse").await
    }
    pub async fn has_objects_missing(&self, blobs: &[ObjectId], git: &[GitOid]) -> Result<(Vec<ObjectId>, Vec<GitOid>, usize)> {
        let (miss_blobs, miss_git): (Vec<_>, Vec<_>) = if self.is_v22()
            && let resp = self
                .send_signed(peer::HAS, Method::POST, "/v2/objects/has", encode_lid1(blobs, git), Some(IDS_MEDIA_TYPE))
                .await?
            && !self.rejected_v22(resp.status())
        {
            let bits = decode_bitmask(&Self::ok_bytes(resp, "POST /v2/objects/has").await?, blobs.len() + git.len())?;
            (
                blobs.iter().zip(&bits).filter_map(|(&id, &h)| (!h).then_some(id)).collect(),
                git.iter().zip(&bits[blobs.len()..]).filter_map(|(&o, &h)| (!h).then_some(o)).collect(),
            )
        } else {
            let r = self.has_objects(blobs, git).await?;
            let have_blobs: HashSet<_> = r.have_blobs.iter().filter_map(|h| parse_obj(h).ok()).collect();
            let have_git: HashSet<_> = r.have_git.iter().filter_map(|h| parse_oid(h).ok()).collect();
            (
                blobs.iter().copied().filter(|id| !have_blobs.contains(id)).collect(),
                git.iter().copied().filter(|o| !have_git.contains(o)).collect(),
            )
        };
        let held = blobs.len() + git.len() - miss_blobs.len() - miss_git.len();
        Ok((miss_blobs, miss_git, held))
    }
    async fn get_opt_bytes(&self, op: NetOp, path: &str, max_len: usize) -> Result<Option<Vec<u8>>> {
        match self.get_opt_extra(op, path, &[]).await? {
            Some(r) => Ok(Some(r.bytes_decoded(max_len).await?)),
            None => Ok(None),
        }
    }
    pub async fn get_blob(&self, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        self.get_opt_bytes(peer::BLOB_GET, &format!("/v2/objects/blob/{id}"), MAX_REQUEST_BODY_BYTES).await
    }
    pub async fn put_blob(&self, id: &ObjectId, frame: &[u8], is_private: bool) -> Result<()> {
        self.put_signed_bytes(
            peer::BLOB_PUT,
            &format!("/v2/objects/blob/{id}{}", if is_private { "?private=1" } else { "" }),
            frame,
            &[],
        )
        .await
    }
    pub async fn get_git(&self, oid: &GitOid) -> Result<Option<Vec<u8>>> {
        self.get_opt_bytes(peer::GIT_GET, &format!("/v2/objects/git/{oid}"), MAX_SINGLE_GIT_BODY_BYTES).await
    }
    pub async fn put_git(&self, oid: &GitOid, raw: &[u8]) -> Result<()> {
        self.put_signed_bytes(peer::GIT_PUT, &format!("/v2/objects/git/{oid}"), raw, &[]).await
    }

    pub async fn batch_put(&self, items: &[BatchFrame]) -> Result<bool> {
        if items.is_empty() {
            return Ok(true);
        }
        let has_raw = items.iter().any(|(k, ..)| *k == BATCH_KIND_GIT_RAW);
        let (wire, zstd) = maybe_compress_request(encode_batch_frames(items), has_raw && self.is_v22());
        let extra = if zstd { &[("content-encoding", "zstd")][..] } else { &[] };
        let resp = self
            .send_signed_extra(peer::BATCH_PUT, Method::POST, "/v2/objects/batch-put", wire, Some(BATCH_MEDIA_TYPE), extra)
            .await?;
        if matches!(resp.status(), StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED)
            || ((has_raw || zstd) && self.rejected_v22(resp.status()))
        {
            resp.drain_body().await;
            return Ok(false);
        }
        let resp = resp.ensure_ok("POST /v2/objects/batch-put").await?;
        resp.drain_body().await;
        Ok(true)
    }

    /// Batch-download blobs & git objects (`LID1` + zstd on v2.2 peers, JSON fallback on v2.0).
    /// Returns `(present_frames, absent_hex_ids)`, or `None` if peer returns 404/405.
    pub async fn batch_get(&self, blobs: &[ObjectId], git: &[GitOid]) -> Result<Option<(Vec<BatchFrame>, HashSet<String>)>> {
        if blobs.is_empty() && git.is_empty() {
            return Ok(Some((vec![], HashSet::new())));
        }
        let is_missing = |s| matches!(s, StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED);
        if self.is_v22() {
            let resp = self
                .send_signed_extra(
                    peer::BATCH_GET,
                    Method::POST,
                    "/v2/objects/batch-get",
                    encode_lid1(blobs, git),
                    Some(IDS_MEDIA_TYPE),
                    &[("accept-encoding", "zstd")],
                )
                .await?;
            if is_missing(resp.status()) {
                resp.drain_body().await;
                return Ok(None);
            }
            if !self.rejected_v22(resp.status()) {
                let (mut present, mut absent) = (vec![], HashSet::new());
                for (kind, hex, data) in decode_batch_frames(&Self::ok_bytes(resp, "POST /v2/objects/batch-get").await?)? {
                    if data.is_empty() {
                        absent.insert(hex);
                    } else {
                        present.push((kind, hex, data));
                    }
                }
                return Ok(Some((present, absent)));
            }
            resp.drain_body().await;
        }
        let body = to_vec(&Self::ids_req(blobs, git))?;
        let resp =
            self.send_signed(peer::BATCH_GET, Method::POST, "/v2/objects/batch-get", body, Some("application/json")).await?;
        if is_missing(resp.status()) {
            resp.drain_body().await;
            return Ok(None);
        }
        Ok(Some((decode_batch_frames(&Self::ok_bytes(resp, "POST /v2/objects/batch-get").await?)?, HashSet::new())))
    }

    async fn fetch_meta_raw(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
        etag: Option<&str>,
        have: &[String],
        allow_404: bool,
    ) -> Result<Option<MetaFetch>> {
        Repo::validate_open_project_name(project)?;
        let path = Self::project_meta_path(project, layers, include_caches, have);
        let extra = match etag {
            Some(e) => vec![("accept-encoding", "zstd"), ("if-none-match", e)],
            None => vec![("accept-encoding", "zstd")],
        };
        let resp = self.send_signed_extra(peer::META, Method::GET, &path, vec![], None, &extra).await?;
        if allow_404 && resp.status() == StatusCode::NOT_FOUND {
            resp.drain_body().await;
            return Ok(None);
        }
        if etag.is_some() && resp.status() == StatusCode::NOT_MODIFIED {
            resp.drain_body().await;
            return Ok(Some(MetaFetch::NotModified));
        }
        let resp = resp.ensure_ok(&format!("GET {path}")).await?;
        let etag = resp.header("etag").map(str::to_string);
        let snapshot = from_slice(&resp.bytes_decoded(MAX_META_BODY_BYTES).await?).context("decode ProjectMetaSnapshot")?;
        Ok(Some(MetaFetch::Changed { snapshot: Box::new(snapshot), etag }))
    }
    pub async fn get_project_meta(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
    ) -> Result<ProjectMetaSnapshot> {
        match self.fetch_meta_raw(project, layers, include_caches, None, &[], false).await? {
            Some(MetaFetch::Changed { snapshot, .. }) => Ok(*snapshot),
            _ => bail!("unexpected GET /meta response"),
        }
    }
    pub async fn get_project_meta_with_have(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
        etag: Option<&str>,
        have: &[String],
    ) -> Result<MetaFetch> {
        Ok(self.fetch_meta_raw(project, layers, include_caches, etag, have, false).await?.unwrap())
    }
    pub async fn get_project_meta_opt_with_have(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
        have: &[String],
    ) -> Result<Option<ProjectMetaSnapshot>> {
        match self.fetch_meta_raw(project, layers, include_caches, None, have, true).await? {
            Some(MetaFetch::Changed { snapshot, .. }) => Ok(Some(*snapshot)),
            _ => Ok(None),
        }
    }
    fn project_path(project: &str, suffix: &str) -> Result<String> {
        Repo::validate_open_project_name(project)?;
        Ok(format!("/v2/projects/{project}/{suffix}"))
    }
    pub async fn push_project_meta(&self, project: &str, req: &ProjectPushRequest) -> Result<ProjectPushResponse> {
        self.post_signed_json(peer::PUSH, &Self::project_path(project, "push")?, req, "decode ProjectPushResponse").await
    }
    pub async fn remote_run(&self, project: &str, req: &RemoteRunRequest) -> Result<RemoteRunResponse> {
        self.post_signed_json(peer::RUN, &Self::project_path(project, "run")?, req, "decode RemoteRunResponse").await
    }
    pub async fn get_action(&self, project: &str, key: &str) -> Result<Option<(ObjectId, Vec<u8>)>> {
        let Some(resp) = self
            .get_opt_extra(
                peer::ACTION_GET,
                &Self::project_path(project, &format!("action/{key}"))?,
                &[("accept", BATCH_MEDIA_TYPE)],
            )
            .await?
        else {
            return Ok(None);
        };
        let oid = parse_obj(resp.header(HEADER_OBJECT_ID).context("missing action object id")?)?;
        let bundle = resp.header("content-type").is_some_and(|v| v.contains(BATCH_MEDIA_TYPE));
        let raw = resp.bytes_decoded(MAX_REQUEST_BODY_BYTES).await?;
        inc(Cost::NetObjectsReceived);
        Ok(Some((oid, if bundle { decode_action_bundle(&oid, &raw)? } else { raw })))
    }
    pub async fn put_action(&self, project: &str, key: &str, object_id: &ObjectId, payload: &[u8]) -> Result<()> {
        let (path, hex) = (Self::project_path(project, &format!("action/{key}"))?, object_id.to_hex());
        if self.is_v22() {
            let resp = self
                .send_signed_extra(
                    peer::ACTION_PUT,
                    Method::PUT,
                    &path,
                    encode_action_bundle(object_id, payload)?,
                    Some(BATCH_MEDIA_TYPE),
                    &[(HEADER_OBJECT_ID, &hex)],
                )
                .await?;
            if !self.rejected_v22(resp.status()) {
                let resp = resp.ensure_ok(&format!("PUT {path}")).await?;
                resp.drain_body().await;
                inc(Cost::NetObjectsSent);
                return Ok(());
            }
            resp.drain_body().await;
        }
        self.put_signed_bytes(peer::ACTION_PUT, &path, payload, &[(HEADER_OBJECT_ID, &hex)]).await?;
        inc(Cost::NetObjectsSent);
        Ok(())
    }

    pub fn get_project_meta_blocking(
        &self,
        project: &str,
        layers: Option<&[String]>,
        include_caches: bool,
    ) -> Result<ProjectMetaSnapshot> {
        let (me, project, layers) = (self.clone(), project.to_owned(), layers.map(<[String]>::to_vec));
        block_on_net(async move { me.get_project_meta(&project, layers.as_deref(), include_caches).await })
    }
    pub fn get_project_meta_opt_blocking(&self, project: &str, include_caches: bool) -> Result<Option<ProjectMetaSnapshot>> {
        let (me, project) = (self.clone(), project.to_owned());
        block_on_net(async move { me.get_project_meta_opt_with_have(&project, None, include_caches, &[]).await })
    }
    pub fn push_project_meta_blocking(&self, project: &str, req: &ProjectPushRequest) -> Result<ProjectPushResponse> {
        let (me, project, req) = (self.clone(), project.to_owned(), req.clone());
        block_on_net(async move { me.push_project_meta(&project, &req).await })
    }
    pub fn get_action_blocking(&self, project: &str, key: &str) -> Result<Option<(ObjectId, Vec<u8>)>> {
        let (me, project, key) = (self.clone(), project.to_owned(), key.to_owned());
        block_on_net(async move { me.get_action(&project, &key).await })
    }
    pub fn put_action_blocking(&self, project: &str, key: &str, object_id: &ObjectId, payload: &[u8]) -> Result<()> {
        let (me, project, key, object_id, payload) =
            (self.clone(), project.to_owned(), key.to_owned(), *object_id, payload.to_vec());
        block_on_net(async move { me.put_action(&project, &key, &object_id, &payload).await })
    }
    pub fn remote_run_blocking(&self, project: &str, req: &RemoteRunRequest) -> Result<RemoteRunResponse> {
        let (me, project, req) = (self.clone(), project.to_owned(), req.clone());
        block_on_net(async move { me.remote_run(&project, &req).await })
    }
}
