//! Local-first Actor Collaboration: `Change`, unified signed immutable `Attachment`,
//! and automated `MergeQueue` with Atomic Merge-with-Warm-Cache (ADR-0006, ADR-0007).

pub mod why;
pub use why::explain_why;

use anyhow::{anyhow, bail, Result};
use layr_core::{now_unix, verify_peer_signature, CommitRecord, Repo};
use layr_objects::ObjectId;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ChangeStatus {
    Open,
    Queued,
    Merged,
    Closed,
}

impl ChangeStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Queued => "queued",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "queued" => Self::Queued,
            "merged" => Self::Merged,
            "closed" => Self::Closed,
            _ => Self::Open,
        }
    }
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
    pub title: String,
    pub description: String,
    pub status: ChangeStatus,
    pub author_peer: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AttachmentKind {
    Check,
    Review,
    Artifact,
    Screenshot,
    Note,
}

impl AttachmentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Review => "review",
            Self::Artifact => "artifact",
            Self::Screenshot => "screenshot",
            Self::Note => "note",
        }
    }

    pub fn from_str(s: &str) -> Result<Self> {
        match s {
            "check" => Ok(Self::Check),
            "review" => Ok(Self::Review),
            "artifact" => Ok(Self::Artifact),
            "screenshot" => Ok(Self::Screenshot),
            "note" => Ok(Self::Note),
            other => bail!("unknown attachment kind '{other}'"),
        }
    }
}

/// Unified signed immutable fact/artifact attached to a Commit, Change, or Ref (ADR-0007).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttachmentRecord {
    pub id: String,
    pub target_kind: String, // "commit" | "change" | "ref"
    pub target_id: String,
    pub kind: AttachmentKind,
    pub author_peer: String,
    pub signature: String,
    pub payload: serde_json::Value,
    pub blobs: Vec<ObjectId>,
    pub created_at: i64,
}

fn canonical_sign_bytes(
    target_kind: &str,
    target_id: &str,
    kind: &AttachmentKind,
    author_peer: &str,
    payload: &serde_json::Value,
    blobs: &[ObjectId],
    created_at: i64,
) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&serde_json::json!({
        "v": 2,
        "target_kind": target_kind,
        "target_id": target_id,
        "kind": kind.as_str(),
        "author_peer": author_peer,
        "payload": payload,
        "blobs": blobs,
        "created_at": created_at,
    }))?)
}

/// Create and cryptographically sign an immutable `Attachment` with the local Peer's Ed25519 key.
pub fn attach(
    repo: &Repo,
    target_kind: &str,
    target_id: &str,
    kind: AttachmentKind,
    payload: serde_json::Value,
    blob_paths: &[&Path],
) -> Result<AttachmentRecord> {
    let mut blobs = Vec::new();
    for p in blob_paths {
        let bytes = std::fs::read(p)?;
        let id = repo.pool.put_blob(&bytes)?;
        blobs.push(id);
    }
    attach_with_blobs(repo, target_kind, target_id, kind, payload, blobs)
}

pub fn attach_with_blobs(
    repo: &Repo,
    target_kind: &str,
    target_id: &str,
    kind: AttachmentKind,
    payload: serde_json::Value,
    blobs: Vec<ObjectId>,
) -> Result<AttachmentRecord> {
    let created_at = now_unix();
    let author_peer = repo.global_cfg.peer.id.clone();
    let sign_msg = canonical_sign_bytes(target_kind, target_id, &kind, &author_peer, &payload, &blobs, created_at)?;
    let id = hex::encode(blake3::hash(&sign_msg).as_bytes());
    let signature = repo.global_cfg.peer.sign_bytes(&sign_msg)?;
    let rec = AttachmentRecord {
        id: id.clone(),
        target_kind: target_kind.to_string(),
        target_id: target_id.to_string(),
        kind,
        author_peer,
        signature,
        payload,
        blobs,
        created_at,
    };
    repo.db.write(|tx| {
        tx.execute(
            "INSERT OR IGNORE INTO attachments(id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                rec.id,
                rec.target_kind,
                rec.target_id,
                rec.kind.as_str(),
                rec.author_peer,
                rec.signature,
                serde_json::to_string(&rec.payload)?,
                serde_json::to_string(&rec.blobs)?,
                rec.created_at
            ],
        )?;
        Ok(())
    })?;
    Ok(rec)
}

pub fn verify_attachment(repo: &Repo, att: &AttachmentRecord) -> Result<bool> {
    let pub_sign: Option<String> = repo.db.read(|conn| {
        Ok(conn
            .query_row("SELECT pub_sign FROM peers WHERE peer_id = ?1", params![att.author_peer], |r| r.get(0))
            .ok())
    })?;
    let Some(pub_sign) = pub_sign else {
        return Ok(false);
    };
    let sign_msg = canonical_sign_bytes(
        &att.target_kind,
        &att.target_id,
        &att.kind,
        &att.author_peer,
        &att.payload,
        &att.blobs,
        att.created_at,
    )?;
    verify_peer_signature(&pub_sign, &sign_msg, &att.signature)
}

pub(crate) fn parse_attachment_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AttachmentRecord> {
    let ks: String = r.get(3)?;
    let ps: String = r.get(6)?;
    let bs: String = r.get(7)?;
    Ok(AttachmentRecord {
        id: r.get(0)?,
        target_kind: r.get(1)?,
        target_id: r.get(2)?,
        kind: AttachmentKind::from_str(&ks).unwrap_or(AttachmentKind::Check),
        author_peer: r.get(4)?,
        signature: r.get(5)?,
        payload: serde_json::from_str(&ps).unwrap_or(serde_json::Value::Null),
        blobs: serde_json::from_str(&bs).unwrap_or_default(),
        created_at: r.get(8)?,
    })
}

pub fn list_attachments(
    repo: &Repo,
    target_kind: Option<&str>,
    target_id: Option<&str>,
    kind_filter: Option<AttachmentKind>,
) -> Result<Vec<AttachmentRecord>> {
    repo.db.read(|conn| {
        let mut clauses: Vec<&str> = Vec::new();
        let mut dyn_params: Vec<String> = Vec::new();
        if let Some(tk) = target_kind {
            dyn_params.push(tk.to_string());
            clauses.push("target_kind = ?");
        }
        if let Some(tid) = target_id {
            dyn_params.push(tid.to_string());
            clauses.push("target_id = ?");
        }
        if let Some(ref kf) = kind_filter {
            dyn_params.push(kf.as_str().to_string());
            clauses.push("kind = ?");
        }
        let sql = if clauses.is_empty() {
            "SELECT id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at
             FROM attachments ORDER BY created_at ASC"
                .to_string()
        } else {
            format!(
                "SELECT id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at
                 FROM attachments WHERE {} ORDER BY created_at ASC",
                clauses.join(" AND ")
            )
        };
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(dyn_params.iter()), parse_attachment_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    })
}

// -----------------------------------------------------------------------------
// Change Lifecycle (`open -> queued -> merged / closed`)
// -----------------------------------------------------------------------------

pub fn open_change(
    repo: &Repo,
    head_oid: &str,
    target_ref: &str,
    title: &str,
    description: &str,
) -> Result<ChangeRecord> {
    open_change_with_expect(repo, head_oid, target_ref, None, title, description)
}

pub fn open_change_with_expect(
    repo: &Repo,
    head_oid: &str,
    target_ref: &str,
    expected_target_oid: Option<&str>,
    title: &str,
    description: &str,
) -> Result<ChangeRecord> {
    let commit = repo
        .get_commit(head_oid)?
        .ok_or_else(|| anyhow!("commit '{head_oid}' not found"))?;
    let expected_resolved = match expected_target_oid {
        Some(exp) => Some(
            repo.resolve_single_rev(None, "main", exp)?
                .ok_or_else(|| anyhow!("cannot resolve expected target '{exp}'"))?,
        ),
        None => None,
    };
    let now = now_unix();
    let id = format!("ch-{}", uuid::Uuid::now_v7().simple());
    let rec = ChangeRecord {
        id: id.clone(),
        change_id: commit.change_id,
        target_ref: target_ref.to_string(),
        head_oid: commit.oid.clone(),
        source_head_oid: None,
        expected_target_oid: expected_resolved,
        title: title.to_string(),
        description: description.to_string(),
        status: ChangeStatus::Open,
        author_peer: repo.global_cfg.peer.id.clone(),
        created_at: now,
        updated_at: now,
    };
    let touched_paths = repo.unlanded_paths_against_ref(target_ref, &rec.head_oid);
    let paths_json = serde_json::to_string(&touched_paths)?;
    repo.db.write(|tx| {
        tx.execute(
            "INSERT INTO changes(id, change_id, target_ref, head_oid, source_head_oid, expected_target_oid, paths_json, title, description, status, author_peer, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                rec.id,
                rec.change_id,
                rec.target_ref,
                rec.head_oid,
                rec.source_head_oid,
                rec.expected_target_oid,
                paths_json,
                rec.title,
                rec.description,
                rec.status.as_str(),
                rec.author_peer,
                rec.created_at,
                rec.updated_at
            ],
        )?;
        Ok(())
    })?;
    Ok(rec)
}

pub fn get_change(repo: &Repo, id: &str) -> Result<Option<ChangeRecord>> {
    repo.db.read(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, change_id, target_ref, head_oid, source_head_oid, expected_target_oid, title, description, status, author_peer, created_at, updated_at
             FROM changes WHERE id = ?1 OR change_id = ?1 LIMIT 1",
        )?;
        let mut rows = stmt.query(params![id])?;
        if let Some(r) = rows.next()? {
            let st: String = r.get(8)?;
            Ok(Some(ChangeRecord {
                id: r.get(0)?,
                change_id: r.get(1)?,
                target_ref: r.get(2)?,
                head_oid: r.get(3)?,
                source_head_oid: r.get(4)?,
                expected_target_oid: r.get(5)?,
                title: r.get(6)?,
                description: r.get(7)?,
                status: ChangeStatus::from_str(&st),
                author_peer: r.get(9)?,
                created_at: r.get(10)?,
                updated_at: r.get(11)?,
            }))
        } else {
            Ok(None)
        }
    })
}

pub fn list_changes(repo: &Repo, status_filter: Option<ChangeStatus>) -> Result<Vec<ChangeRecord>> {
    repo.db.read(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, change_id, target_ref, head_oid, source_head_oid, expected_target_oid, title, description, status, author_peer, created_at, updated_at
             FROM changes ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let st: String = r.get(8)?;
            Ok(ChangeRecord {
                id: r.get(0)?,
                change_id: r.get(1)?,
                target_ref: r.get(2)?,
                head_oid: r.get(3)?,
                source_head_oid: r.get(4)?,
                expected_target_oid: r.get(5)?,
                title: r.get(6)?,
                description: r.get(7)?,
                status: ChangeStatus::from_str(&st),
                author_peer: r.get(9)?,
                created_at: r.get(10)?,
                updated_at: r.get(11)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            let rec = r?;
            if let Some(ref sf) = status_filter {
                if &rec.status != sf {
                    continue;
                }
            }
            out.push(rec);
        }
        Ok(out)
    })
}

pub fn set_change_status(repo: &Repo, id: &str, status: ChangeStatus, new_head: Option<&str>) -> Result<()> {
    let now = now_unix();
    repo.db.write(|tx| {
        if let Some(h) = new_head {
            tx.execute(
                "UPDATE changes SET status = ?1, head_oid = ?2, updated_at = ?3 WHERE id = ?4 OR change_id = ?4",
                params![status.as_str(), h, now, id],
            )?;
        } else {
            tx.execute(
                "UPDATE changes SET status = ?1, updated_at = ?2 WHERE id = ?3 OR change_id = ?3",
                params![status.as_str(), now, id],
            )?;
        }
        Ok(())
    })
}

pub fn queue_change(repo: &Repo, id: &str) -> Result<ChangeRecord> {
    queue_change_with_expect(repo, id, None)
}

pub fn queue_change_with_expect(
    repo: &Repo,
    id: &str,
    expected_target_oid: Option<&str>,
) -> Result<ChangeRecord> {
    let ch = get_change(repo, id)?.ok_or_else(|| anyhow!("change '{id}' not found"))?;
    if ch.status == ChangeStatus::Merged {
        bail!("change '{}' is already merged", ch.id);
    }
    if let Some(exp) = expected_target_oid {
        let exp_oid = repo
            .resolve_single_rev(None, "main", exp)?
            .ok_or_else(|| anyhow!("cannot resolve expected target '{exp}'"))?;
        let now = now_unix();
        repo.db.write(|tx| {
            tx.execute(
                "UPDATE changes SET status = ?1, expected_target_oid = ?2, updated_at = ?3 WHERE id = ?4",
                params![ChangeStatus::Queued.as_str(), exp_oid, now, ch.id],
            )?;
            Ok(())
        })?;
    } else {
        set_change_status(repo, &ch.id, ChangeStatus::Queued, None)?;
    }
    Ok(get_change(repo, &ch.id)?.unwrap())
}

// -----------------------------------------------------------------------------
// Ergonomic Domain Helpers over `Attachment` (Review, Comment, Release, Screenshot)
// -----------------------------------------------------------------------------

pub fn add_comment(
    repo: &Repo,
    change_id: &str,
    body: &str,
    file: Option<&str>,
    line: Option<u32>,
) -> Result<AttachmentRecord> {
    attach_with_blobs(
        repo,
        "change",
        change_id,
        AttachmentKind::Review,
        serde_json::json!({
            "action": "comment",
            "body": body,
            "file": file,
            "line": line,
        }),
        Vec::new(),
    )
}

pub fn add_review(repo: &Repo, change_id: &str, verdict: &str, body: &str) -> Result<AttachmentRecord> {
    if !matches!(verdict, "approve" | "request-changes" | "comment") {
        bail!("invalid review verdict '{verdict}' (expected approve | request-changes | comment)");
    }
    attach_with_blobs(
        repo,
        "change",
        change_id,
        AttachmentKind::Review,
        serde_json::json!({
            "action": verdict,
            "body": body,
        }),
        Vec::new(),
    )
}

pub fn add_note(
    repo: &Repo,
    target_kind: &str,
    target_id: &str,
    tag: &str,
    body: &str,
    paths: &[String],
) -> Result<AttachmentRecord> {
    if !matches!(tag, "decision" | "rejected" | "note") {
        bail!("invalid note tag '{tag}' (expected decision | rejected | note)");
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        bail!("note body cannot be empty");
    }
    let mut norm_paths: Vec<String> = paths
        .iter()
        .map(|p| {
            let s = p.replace('\\', "/");
            s.trim_start_matches("./").trim_start_matches('/').to_string()
        })
        .filter(|p| !p.is_empty())
        .collect();
    norm_paths.sort();
    norm_paths.dedup();
    attach_with_blobs(
        repo,
        target_kind,
        target_id,
        AttachmentKind::Note,
        serde_json::json!({
            "tag": tag,
            "body": trimmed,
            "paths": norm_paths,
        }),
        Vec::new(),
    )
}

pub fn attach_release_files(repo: &Repo, tag_ref: &str, files: &[&Path]) -> Result<AttachmentRecord> {
    let mut file_meta = Vec::new();
    let mut blobs = Vec::new();
    for p in files {
        let bytes = std::fs::read(p)?;
        let sha256 = hex::encode(blake3::hash(&bytes).as_bytes());
        let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
        let oid = repo.pool.put_blob(&bytes)?;
        blobs.push(oid);
        file_meta.push(serde_json::json!({
            "name": name,
            "bytes": bytes.len(),
            "blob_id": oid.to_hex(),
            "blake3": sha256,
        }));
    }
    attach_with_blobs(
        repo,
        "ref",
        tag_ref,
        AttachmentKind::Artifact,
        serde_json::json!({ "files": file_meta }),
        blobs,
    )
}

pub fn attach_screenshot(repo: &Repo, target_kind: &str, target_id: &str, image_path: &Path, caption: &str) -> Result<AttachmentRecord> {
    attach(
        repo,
        target_kind,
        target_id,
        AttachmentKind::Screenshot,
        serde_json::json!({
            "caption": caption,
            "filename": image_path.file_name().unwrap_or_default().to_string_lossy(),
        }),
        &[image_path],
    )
}

/// Evaluate non-check protection requirements (e.g. `require_approval`) before running expensive
/// merge-queue checks so unapproved changes don't burn compute on every drain.
pub fn check_non_check_gate(repo: &Repo, target_ref: &str, change_id: Option<&str>) -> Result<Vec<String>> {
    let Some(prot) = repo.get_protection(target_ref)? else {
        return Ok(Vec::new());
    };
    let mut missing = Vec::new();
    if prot.require_approval {
        let mut approved = false;
        if let Some(cid) = change_id {
            for a in list_attachments(repo, Some("change"), Some(cid), Some(AttachmentKind::Review))? {
                if a.payload.get("action").and_then(|v| v.as_str()) == Some("approve") {
                    approved = true;
                    break;
                }
            }
        }
        if !approved {
            missing.push("review:approve".to_string());
        }
    }
    Ok(missing)
}

/// Evaluate whether `commit_oid` (and optional `change_id`) satisfies all `protect` rules on `target_ref`.
///
/// For protected checks:
/// - Evaluates the **latest** authoritative execution per check name (so a newer failure after an
///   older pass blocks landing).
/// - Refuses partial glob-only skipped attestations (`reused_from_commit` without `exact_tree_reuse: true`)
///   so a protected branch never accepts an unverified skip as a green gate.
pub fn check_merge_gate(repo: &Repo, target_ref: &str, commit_oid: &str, change_id: Option<&str>) -> Result<Vec<String>> {
    let Some(commit) = repo.get_commit(commit_oid)? else {
        bail!("commit '{commit_oid}' not found");
    };
    let Some(prot) = repo.get_protection(target_ref)? else {
        return Ok(Vec::new());
    };
    if commit.has_conflicts {
        bail!(
            "ref '{target_ref}' is protected and refuses commit {} with unresolved conflicts",
            layr_core::short_oid(commit_oid)
        );
    }
    let mut missing = Vec::new();
    if !prot.checks.is_empty() {
        let check_atts = list_attachments(repo, Some("commit"), Some(commit_oid), Some(AttachmentKind::Check))?;
        // Track (max_created_at, any_fail_at_max, any_pass_at_max) per check name so same-second
        // pass+fail ties fail closed deterministically regardless of import/row order.
        let mut latest: std::collections::HashMap<String, (i64, bool, bool)> = std::collections::HashMap::new();
        for a in check_atts {
            let Some(name) = a
                .payload
                .get("check")
                .or_else(|| a.payload.get("name"))
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            let is_reused = a.payload.get("reused_from_commit").is_some();
            let exact_tree = a
                .payload
                .get("exact_tree_reuse")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if is_reused && !exact_tree {
                continue;
            }
            if !verify_attachment(repo, &a).unwrap_or(false) {
                continue;
            }
            let is_pass = a.payload.get("exit_code").and_then(|v| v.as_i64()) == Some(0);
            let entry = latest.entry(name.to_string()).or_insert((i64::MIN, false, false));
            if a.created_at > entry.0 {
                *entry = (a.created_at, !is_pass, is_pass);
            } else if a.created_at == entry.0 {
                entry.1 |= !is_pass;
                entry.2 |= is_pass;
            }
        }
        for req in &prot.checks {
            let ok = latest
                .get(req)
                .map(|(_, any_fail, any_pass)| *any_pass && !*any_fail)
                .unwrap_or(false);
            if !ok {
                missing.push(format!("check:{req}"));
            }
        }
    }
    missing.extend(check_non_check_gate(repo, target_ref, change_id)?);
    Ok(missing)
}

/// Callback invoked by the merge queue to run checks and capture warm caches on the merge candidate.
pub struct WarmCacheAttach {
    pub cache_name: String,
    pub os: String,
    pub arch: String,
    pub toolchain: String,
    pub tree_id: ObjectId,
    pub baseline_mtime: i64,
    pub bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueDrainOutcome {
    pub change_id: String,
    pub merged: bool,
    pub result_oid: Option<String>,
    pub warm_caches_attached: usize,
    pub reason: String,
}

/// Atomically advance `target_ref` together with freshly built warm `Cache` entries
/// and mark the `Change` as `merged` in ONE SQLite WAL transaction (ADR-0006 Atomic Merge-with-Warm-Cache!).
pub fn atomic_merge_with_warm_cache(
    repo: &Repo,
    change: &ChangeRecord,
    merged_commit: &CommitRecord,
    warm_caches: &[WarmCacheAttach],
) -> Result<()> {
    let expected = change.expected_target_oid.as_deref().map(Some);
    atomic_merge_with_warm_cache_cas(repo, change, merged_commit, expected, warm_caches)
}

/// Atomically advance `target_ref` together with warm `Cache` entries, enforcing a compare-and-swap
/// on `target_ref`'s prior OID inside the SQLite `IMMEDIATE` transaction:
/// - `expected_old = None`: legacy unconstrained advance (when no base expectation was supplied)
/// - `expected_old = Some(Some(oid))`: `target_ref` MUST currently equal `oid` AND `oid` MUST be an
///   ancestor of `merged_commit.oid`; otherwise the ref and all attached lines remain untouched.
/// - `expected_old = Some(None)`: `target_ref` MUST NOT exist yet.
pub fn atomic_merge_with_warm_cache_cas(
    repo: &Repo,
    change: &ChangeRecord,
    merged_commit: &CommitRecord,
    expected_old: Option<Option<&str>>,
    warm_caches: &[WarmCacheAttach],
) -> Result<()> {
    // Pre-flight verify expected target OID & ancestry BEFORE mutating any attached working tree.
    if let Some(exp_opt) = expected_old {
        let cur_ref = repo.get_ref("main", &change.target_ref)?.map(|r| r.target_oid);
        match (exp_opt, cur_ref.as_deref()) {
            (Some(exp), Some(actual)) if actual == exp => {
                if exp != merged_commit.oid && !repo.is_ancestor(exp, &merged_commit.oid)? {
                    bail!(
                        "refusing non-fast-forward queue advance on '{}': expected base {exp} is not an ancestor of {}",
                        change.target_ref,
                        merged_commit.oid
                    );
                }
            }
            (Some(exp), Some(actual)) => {
                bail!(
                    "target ref '{}' changed before queue advance: expected {exp}, actual {actual}; target untouched",
                    change.target_ref
                );
            }
            (Some(exp), None) => {
                bail!(
                    "target ref '{}' changed before queue advance: expected {exp}, actual <missing>; target untouched",
                    change.target_ref
                );
            }
            (None, Some(actual)) => {
                bail!(
                    "target ref '{}' changed before queue advance: expected <missing>, actual {actual}; target untouched",
                    change.target_ref
                );
            }
            (None, None) => {}
        }
    }

    // Pre-flight check ALL local lines attached to `change.target_ref` BEFORE advancing refs or
    // marking the change merged: unrelated dirty files are preserved, while colliding dirty edits
    // or untracked files refuse cleanly without mutating state.
    let all_lines = repo.list_lines()?;
    let mut attached_updates = Vec::new();
    for line in &all_lines {
        if line.attached_ref.as_deref() == Some(change.target_ref.as_str()) {
            let old_heads = line.layer_heads.clone();
            let mut new_line = line.clone();
            new_line
                .layer_heads
                .insert("main".to_string(), merged_commit.oid.clone());
            repo.check_tree_transition_safe(&new_line, &old_heads, &new_line.layer_heads)?;
            attached_updates.push((new_line, old_heads));
        }
    }

    // Atomically commit `refs`, `cache_entries`, `changes`, `lines.layer_heads_json`, AND
    // `lines.pending_from_heads_json` inside ONE SQLite IMMEDIATE CAS transaction. A losing CAS
    // rolls back completely (never touching pending repair state); a winning CAS makes the repair
    // state visible atomically in the same transaction as the new head, eliminating any torn
    // marker file or status-vs-CAS race.
    let now = now_unix();
    repo.db.write(|tx| {
        match expected_old {
            Some(Some(exp)) => {
                let cur_oid: Option<String> = {
                    let mut stmt = tx.prepare(
                        "SELECT target_oid FROM refs WHERE layer = 'main' AND name = ?1",
                    )?;
                    let mut rows = stmt.query(params![change.target_ref])?;
                    if let Some(r) = rows.next()? {
                        Some(r.get(0)?)
                    } else {
                        None
                    }
                };
                if cur_oid.as_deref() != Some(exp) {
                    bail!(
                        "target ref '{}' changed concurrently: expected {exp}, actual {}; target untouched",
                        change.target_ref,
                        cur_oid.as_deref().unwrap_or("<missing>")
                    );
                }
                let changed = tx.execute(
                    "UPDATE refs SET target_oid = ?1, updated_at = ?2
                     WHERE layer = 'main' AND name = ?3 AND target_oid = ?4",
                    params![merged_commit.oid, now, change.target_ref, exp],
                )?;
                if changed != 1 {
                    bail!(
                        "atomic CAS failed for target ref '{}' (expected {exp}); target untouched",
                        change.target_ref
                    );
                }
            }
            Some(None) => {
                let cur_oid: Option<String> = {
                    let mut stmt = tx.prepare(
                        "SELECT target_oid FROM refs WHERE layer = 'main' AND name = ?1",
                    )?;
                    let mut rows = stmt.query(params![change.target_ref])?;
                    if let Some(r) = rows.next()? {
                        Some(r.get(0)?)
                    } else {
                        None
                    }
                };
                if let Some(actual) = cur_oid {
                    bail!(
                        "target ref '{}' changed concurrently: expected <missing>, actual {actual}; target untouched",
                        change.target_ref
                    );
                }
                tx.execute(
                    "INSERT INTO refs(layer, name, target_oid, immutable, updated_at) VALUES('main', ?1, ?2, 0, ?3)",
                    params![change.target_ref, merged_commit.oid, now],
                )?;
            }
            None => {
                tx.execute(
                    "INSERT INTO refs(layer, name, target_oid, immutable, updated_at) VALUES('main', ?1, ?2, 0, ?3)
                     ON CONFLICT(layer, name) DO UPDATE SET target_oid=excluded.target_oid, updated_at=excluded.updated_at",
                    params![change.target_ref, merged_commit.oid, now],
                )?;
            }
        }
        for wc in warm_caches {
            tx.execute(
                "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
                 ON CONFLICT(commit_oid, cache_name, os, arch, toolchain)
                 DO UPDATE SET tree_id=excluded.tree_id, baseline_mtime=excluded.baseline_mtime, bytes=excluded.bytes, last_used_at=excluded.last_used_at",
                params![
                    merged_commit.oid,
                    wc.cache_name,
                    wc.os,
                    wc.arch,
                    wc.toolchain,
                    wc.tree_id.to_hex(),
                    wc.baseline_mtime,
                    wc.bytes as i64,
                    now
                ],
            )?;
        }
        tx.execute(
            "UPDATE changes
             SET status = 'merged',
                 source_head_oid = COALESCE(source_head_oid, head_oid),
                 head_oid = ?1,
                 updated_at = ?2
             WHERE id = ?3",
            params![merged_commit.oid, now, change.id],
        )?;
        for (new_line, old_heads) in &attached_updates {
            let heads_json = serde_json::to_string(&new_line.layer_heads)?;
            let old_heads_json = serde_json::to_string(old_heads)?;
            let unlanded_json = if new_line.name == "main" || change.target_ref == "refs/heads/main" {
                "[]".to_string()
            } else {
                serde_json::to_string(&repo.unlanded_paths_against_ref("refs/heads/main", &merged_commit.oid))?
            };
            tx.execute(
                "UPDATE lines SET layer_heads_json = ?1, pending_from_heads_json = ?2, unlanded_paths_json = ?3 WHERE name = ?4",
                params![heads_json, old_heads_json, unlanded_json, new_line.name],
            )?;
        }
        // Clear stale `unlanded_paths` on any line whose head was just fast-forwarded into `main`.
        if change.target_ref == "refs/heads/main" {
            let landed_head = merged_commit.oid.as_str();
            let src_head = change.source_head_oid.as_deref().unwrap_or(change.head_oid.as_str());
            for l in &all_lines {
                if l.layer_heads.get("main").map(String::as_str) == Some(landed_head)
                    || l.layer_heads.get("main").map(String::as_str) == Some(src_head)
                {
                    tx.execute(
                        "UPDATE lines SET unlanded_paths_json = '[]' WHERE name = ?1",
                        params![l.name],
                    )?;
                }
            }
        }
        Ok(())
    })?;

    // Sync attached working trees and refresh native `.git` (fail-closed) after CAS commit,
    // clearing each line's pending flag via CAS only after both succeed.
    for (new_line, old_heads) in &attached_updates {
        repo.sync_line_workspace_from_trees(new_line, old_heads)?;
        repo.refresh_line_git(&new_line.name)?;
        repo.clear_workspace_sync_pending(&new_line.name, &new_line.layer_heads)?;
        let _ = repo.status(&new_line.name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use layr_core::CommitOptions;
    use std::fs;

    #[test]
    fn signed_attachments_and_atomic_warm_merge_and_gate() {
        let home = std::env::temp_dir().join(format!("layr2-collab-{}", uuid::Uuid::now_v7().simple()));
        let repo = Repo::init(&home, "proj").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("a.txt"), "v1\n").unwrap();
        let c1 = repo.commit("main", CommitOptions { message: "init".into(), ..Default::default() }).unwrap();

        // Protect main with check "fast", require_approval = false (ADR-0008 default!)
        repo.protect_ref("refs/heads/main", vec!["fast".into()], false).unwrap();

        let feat = repo.line_new("feat", Some(&c1[0].oid), None).unwrap();
        fs::write(Path::new(&feat.path).join("a.txt"), "v2\n").unwrap();
        let c2 = repo.commit("feat", CommitOptions { message: "v2".into(), ..Default::default() }).unwrap();

        let ch = open_change(&repo, &c2[0].oid, "refs/heads/main", "Update a.txt", "v2 change").unwrap();
        assert_eq!(ch.status, ChangeStatus::Open);

        // Gate fails before check passes
        let missing = check_merge_gate(&repo, "refs/heads/main", &c2[0].oid, Some(&ch.id)).unwrap();
        assert_eq!(missing, vec!["check:fast".to_string()]);

        // Signed check attachment passes + signature verifies!
        let att = attach_with_blobs(
            &repo,
            "commit",
            &c2[0].oid,
            AttachmentKind::Check,
            serde_json::json!({ "check": "fast", "exit_code": 0 }),
            Vec::new(),
        )
        .unwrap();
        assert!(verify_attachment(&repo, &att).unwrap());
        assert!(check_merge_gate(&repo, "refs/heads/main", &c2[0].oid, Some(&ch.id)).unwrap().is_empty());

        // Atomic merge with warm cache attaches cache & advances main in ONE tx!
        let ch_q = queue_change(&repo, &ch.id).unwrap();
        assert_eq!(ch_q.status, ChangeStatus::Queued);
        let cache_blob = repo.pool.put_blob(b"warm-cache-tree").unwrap();
        atomic_merge_with_warm_cache(
            &repo,
            &ch_q,
            &c2[0],
            &[WarmCacheAttach {
                cache_name: "target".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                toolchain: "rustc 1.100.0".into(),
                tree_id: cache_blob,
                baseline_mtime: 1_700_000_000,
                bytes: 4096,
            }],
        )
        .unwrap();

        assert_eq!(repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid, c2[0].oid);
        assert_eq!(get_change(&repo, &ch.id).unwrap().unwrap().status, ChangeStatus::Merged);
        let has_cache: i64 = repo
            .db
            .read(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM cache_entries WHERE commit_oid = ?1 AND cache_name = 'target'",
                    params![c2[0].oid],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(has_cache, 1);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn explain_why_tracks_rebased_landing_source_and_landing_checks_separately() {
        let home = std::env::temp_dir().join(format!("layr2-why-{}", uuid::Uuid::now_v7().simple()));
        let repo = Repo::init(&home, "whyproj").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

        // Initial commit with two files: `code.rs` (line will be duplicated) and `other.rs` (unrelated)
        fs::write(main_dir.join("code.rs"), "let x = 1;\nlet y = 2;\n").unwrap();
        fs::write(main_dir.join("other.rs"), "let unrelated = true;\n").unwrap();
        let c1 = repo
            .commit(
                "main",
                CommitOptions {
                    message: "base".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let c1_oid = c1[0].oid.clone();

        // Source commit on a feature line with a duplicate line "let x = 1;" added at line 3
        let feat = repo.line_new("feat", Some(&c1_oid), None).unwrap();
        fs::write(
            std::path::PathBuf::from(&feat.path).join("code.rs"),
            "let x = 1;\nlet y = 2;\nlet x = 1;\n",
        )
        .unwrap();
        let src_commits = repo
            .commit(
                "feat",
                CommitOptions {
                    message: "duplicate x intentionally".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let src_commit = &src_commits[0];

        // Open change, approve it, and record a PASSING check on the source commit
        let ch = open_change(&repo, &src_commit.oid, "refs/heads/main", "Duplicate x", "Intentional").unwrap();
        add_review(&repo, &ch.id, "approve", "Approved on source").unwrap();
        attach_with_blobs(
            &repo,
            "commit",
            &src_commit.oid,
            AttachmentKind::Check,
            serde_json::json!({ "name": "ci-unit", "exit_code": 0, "runner_peer": "local" }),
            vec![],
        )
        .unwrap();

        // Simulate a rebased landing commit on main that shares the same `change_id`
        let landed_files = repo.read_commit_files(src_commit).unwrap();
        let landed = repo
            .create_main_commit(
                &landed_files,
                vec![layr_objects::GitOid::from_hex(&c1_oid).unwrap()],
                "Duplicate x (landed)",
                "merger",
                "merger@layr.local",
                Some(src_commit.change_id.clone()),
                None,
            )
            .unwrap();
        assert_ne!(landed.oid, src_commit.oid);

        let ch_q = queue_change(&repo, &ch.id).unwrap();
        atomic_merge_with_warm_cache(&repo, &ch_q, &landed, &[]).unwrap();

        // Record a FAILING check with the same name on the landed commit
        attach_with_blobs(
            &repo,
            "commit",
            &landed.oid,
            AttachmentKind::Check,
            serde_json::json!({ "name": "ci-unit", "exit_code": 1, "runner_peer": "ci-node" }),
            vec![],
        )
        .unwrap();

        // Record a rejected-attempt note referencing `code.rs` (simulating `layr close --reason`)
        add_note(
            &repo,
            "commit",
            &src_commit.oid,
            "rejected",
            "Tried bit-packing x; broke alignment",
            &["code.rs".to_string()],
        )
        .unwrap();

        // Ask `why` about line 3 on the landed commit
        let rep = explain_why(&repo, &landed.oid, "code.rs", Some((3, 3))).unwrap();
        assert_eq!(rep.origins.len(), 1);
        let origin = &rep.origins[0];
        // Line 3 is the newly inserted duplicate -> attributed to `landed`, NOT `c1`!
        assert_eq!(origin.oid, landed.oid);
        assert!(
            !origin.source_head_unrecorded,
            "queue landing now preserves source_head_oid on changes"
        );
        assert_eq!(
            origin.changes[0].source_head_oid.as_deref(),
            Some(src_commit.oid.as_str())
        );
        assert!(origin.related_commits.contains(&src_commit.oid));
        assert_eq!(origin.changes[0].basis, layr_api::WhyBasis::QueueLanding);
        assert_eq!(origin.reviews.len(), 1);
        assert_eq!(origin.reviews[0].verdict, "approve");
        assert_eq!(origin.notes.len(), 1);
        assert_eq!(origin.notes[0].tag, "rejected");
        assert_eq!(origin.notes[0].body, "Tried bit-packing x; broke alignment");

        // Both source check (pass, queue_landing via source_head_oid) and landing check (fail, exact_commit) preserved!
        assert_eq!(origin.checks.len(), 2);
        let landing_ck = origin.checks.iter().find(|c| c.tested_oid == landed.oid).unwrap();
        assert_eq!(landing_ck.exit_code, Some(1));
        assert_eq!(landing_ck.basis, layr_api::WhyBasis::ExactCommit);

        let source_ck = origin.checks.iter().find(|c| c.tested_oid == src_commit.oid).unwrap();
        assert_eq!(source_ck.exit_code, Some(0));
        assert_eq!(source_ck.basis, layr_api::WhyBasis::QueueLanding);

        // And a standalone path-scoped note attached to main ref surfaces in `report.path_notes`!
        add_note(
            &repo,
            "ref",
            "refs/heads/main",
            "rejected",
            "Do not use mmap on code.rs",
            &["code.rs".to_string()],
        )
        .unwrap();
        let rep2 = explain_why(&repo, &landed.oid, "code.rs", Some((3, 3))).unwrap();
        assert_eq!(rep2.path_notes.len(), 1);
        assert_eq!(rep2.path_notes[0].tag, "rejected");
        assert_eq!(rep2.path_notes[0].basis, layr_api::WhyBasis::PathMatch);
        assert!(rep2.path_notes[0].body.contains("mmap"));

        // Legacy merged change row (NULL source_head_oid) must still set `source_head_unrecorded = true`.
        repo.db
            .write(|tx| {
                tx.execute(
                    "UPDATE changes SET source_head_oid = NULL WHERE id = ?1",
                    params![ch.id],
                )?;
                Ok(())
            })
            .unwrap();
        let rep_legacy = explain_why(&repo, &landed.oid, "code.rs", Some((3, 3))).unwrap();
        assert!(rep_legacy.origins[0].source_head_unrecorded);
        let legacy_src_ck = rep_legacy.origins[0]
            .checks
            .iter()
            .find(|c| c.tested_oid == src_commit.oid)
            .unwrap();
        assert_eq!(legacy_src_ck.basis, layr_api::WhyBasis::ChangeIdLink);

        // Path-scoped rejected note on `code.rs` attached to shared commit `c1` must NOT leak onto `other.rs`!
        add_note(
            &repo,
            "commit",
            &c1_oid,
            "rejected",
            "Code-only failed attempt",
            &["code.rs".to_string()],
        )
        .unwrap();
        let rep_other = explain_why(&repo, &landed.oid, "other.rs", None).unwrap();
        assert!(
            rep_other.origins.iter().all(|o| o.notes.is_empty()) && rep_other.path_notes.is_empty(),
            "path-scoped note for code.rs must not leak onto other.rs: {rep_other:?}"
        );

        // And line 1 must still be attributed to `c1`, proving diff-based blame separates duplicates
        let rep_l1 = explain_why(&repo, &landed.oid, "code.rs", Some((1, 1))).unwrap();
        assert_eq!(rep_l1.origins[0].oid, c1_oid);

        // Protected merge gate: partial glob-only reuse must NOT satisfy protected gate,
        // and a newer failure after an older pass MUST fail the gate (P0.5)!
        repo.protect_ref("refs/heads/main", vec!["strict".into()], false).unwrap();
        attach_with_blobs(
            &repo,
            "commit",
            &landed.oid,
            AttachmentKind::Check,
            serde_json::json!({
                "check": "strict",
                "exit_code": 0,
                "reused_from_commit": c1_oid,
                "exact_tree_reuse": false,
            }),
            vec![],
        )
        .unwrap();
        assert_eq!(
            check_merge_gate(&repo, "refs/heads/main", &landed.oid, None).unwrap(),
            vec!["check:strict".to_string()],
            "partial glob skip must not satisfy protected gate"
        );
        // Real pass satisfies gate...
        attach_with_blobs(
            &repo,
            "commit",
            &landed.oid,
            AttachmentKind::Check,
            serde_json::json!({ "check": "strict", "exit_code": 0 }),
            vec![],
        )
        .unwrap();
        assert!(check_merge_gate(&repo, "refs/heads/main", &landed.oid, None).unwrap().is_empty());
        // ...but a subsequent real failure overrides the older pass!
        std::thread::sleep(std::time::Duration::from_secs(1));
        attach_with_blobs(
            &repo,
            "commit",
            &landed.oid,
            AttachmentKind::Check,
            serde_json::json!({ "check": "strict", "exit_code": 1 }),
            vec![],
        )
        .unwrap();
        assert_eq!(
            check_merge_gate(&repo, "refs/heads/main", &landed.oid, None).unwrap(),
            vec!["check:strict".to_string()],
            "newer failing check must block protected gate even after earlier pass"
        );

        let _ = fs::remove_dir_all(&home);
    }
}
