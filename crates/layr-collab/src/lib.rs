//! Local-first Actor Collaboration: `Change`, unified signed immutable `Attachment`,
//! and automated `MergeQueue` with Atomic Merge-with-Warm-Cache (ADR-0006, ADR-0007).

pub mod why;
pub use why::{explain_why, notes_for_path};

use AttachmentKind::*;
use ChangeStatus::*;
use anyhow::{Context, Result, anyhow, bail};
use layr_core::{
    CommitRecord, LineRecord, MAIN_LAYER, Repo, UnionMerge,
    db::{ATTACHMENT_SELECT_COLS, insert_attachment_ignore_tx},
    git::validate_git_ref_name,
    now_unix, short_oid,
};
use layr_objects::ObjectId;
use rusqlite::{OptionalExtension, Row, Transaction, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_str, json, to_string};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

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

    pub fn parse_strict(s: &str) -> Result<Self> {
        match s {
            "open" => Ok(Self::Open),
            "queued" => Ok(Self::Queued),
            "merged" => Ok(Self::Merged),
            "closed" => Ok(Self::Closed),
            other => bail!("invalid change status '{other}' (expected open, queued, merged, or closed)"),
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        Self::parse_strict(s).unwrap_or(Self::Open)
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_seq: Option<i64>,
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

    #[allow(clippy::should_implement_trait)]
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
    pub payload: Value,
    pub blobs: Vec<ObjectId>,
    pub created_at: i64,
}

fn canonical_sign_bytes(
    target_kind: &str,
    target_id: &str,
    kind: &AttachmentKind,
    author_peer: &str,
    payload: &Value,
    blobs: &[ObjectId],
    created_at: i64,
) -> Result<Vec<u8>> {
    let hex_blobs: Vec<_> = blobs.iter().map(ObjectId::to_hex).collect();
    Repo::canonical_attachment_sign_bytes(target_kind, target_id, kind.as_str(), author_peer, payload, &hex_blobs, created_at)
}

/// Create and cryptographically sign an immutable `Attachment` with the local Peer's Ed25519 key.
pub fn attach(
    repo: &Repo,
    target_kind: &str,
    target_id: &str,
    kind: AttachmentKind,
    payload: Value,
    blob_paths: &[&Path],
) -> Result<AttachmentRecord> {
    let _gc_barrier = repo.pool.lock_gc_shared()?;
    let mut blobs = vec![];
    for p in blob_paths {
        let bytes = fs::read(p).with_context(|| format!("read attachment file {}", p.display()))?;
        blobs.push(repo.pool.put_blob(&bytes)?);
    }
    attach_with_blobs(repo, target_kind, target_id, kind, payload, blobs)
}

pub fn attach_with_blobs(
    repo: &Repo,
    target_kind: &str,
    target_id: &str,
    kind: AttachmentKind,
    payload: Value,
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
        insert_attachment_ignore_tx(
            tx,
            &rec.id,
            &rec.target_kind,
            &rec.target_id,
            rec.kind.as_str(),
            &rec.author_peer,
            &rec.signature,
            &to_string(&rec.payload)?,
            &to_string(&rec.blobs)?,
            rec.created_at,
        )?;
        Ok(())
    })?;
    Ok(rec)
}

pub fn verify_attachment(repo: &Repo, att: &AttachmentRecord) -> Result<bool> {
    let hex_blobs: Vec<_> = att.blobs.iter().map(ObjectId::to_hex).collect();
    repo.verify_attachment_sig(
        &att.target_kind,
        &att.target_id,
        att.kind.as_str(),
        &att.author_peer,
        &att.signature,
        &att.payload,
        &hex_blobs,
        att.created_at,
    )
}

pub(crate) fn parse_attachment_row(r: &Row<'_>) -> rusqlite::Result<AttachmentRecord> {
    let ks: String = r.get(3)?;
    let ps: String = r.get(6)?;
    let bs: String = r.get(7)?;
    Ok(AttachmentRecord {
        id: r.get(0)?,
        target_kind: r.get(1)?,
        target_id: r.get(2)?,
        kind: AttachmentKind::from_str(&ks).unwrap_or(Check),
        author_peer: r.get(4)?,
        signature: r.get(5)?,
        payload: from_str(&ps).unwrap_or(Value::Null),
        blobs: from_str(&bs).unwrap_or_default(),
        created_at: r.get(8)?,
    })
}

pub fn list_attachments(
    repo: &Repo,
    target_kind: Option<&str>,
    target_id: Option<&str>,
    kind_filter: Option<AttachmentKind>,
) -> Result<Vec<AttachmentRecord>> {
    let mut filters = vec![];
    let mut values = vec![];
    for (column, value) in
        [("target_kind", target_kind), ("target_id", target_id), ("kind", kind_filter.as_ref().map(AttachmentKind::as_str))]
    {
        if let Some(value) = value {
            filters.push(format!("{column} = ?"));
            values.push(value);
        }
    }
    let mut sql = format!("SELECT {ATTACHMENT_SELECT_COLS} FROM attachments");
    if !filters.is_empty() {
        sql.push_str(&format!(" WHERE {}", filters.join(" AND ")));
    }
    sql.push_str(" ORDER BY created_at ASC");
    repo.db.query_vec(&sql, params_from_iter(values), parse_attachment_row)
}

// -----------------------------------------------------------------------------
// Change Lifecycle (`open -> queued -> merged / closed`)
// -----------------------------------------------------------------------------

pub fn open_change(repo: &Repo, head_oid: &str, target_ref: &str, title: &str, description: &str) -> Result<ChangeRecord> {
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
    validate_git_ref_name(target_ref)?;
    let commit = repo.get_commit(head_oid)?.ok_or_else(|| anyhow!("commit '{head_oid}' not found"))?;
    let expected_resolved = match expected_target_oid {
        Some(exp) => Some(
            repo.resolve_single_rev(None, MAIN_LAYER, exp)?.ok_or_else(|| anyhow!("cannot resolve expected target '{exp}'"))?,
        ),
        None => None,
    };
    let now = now_unix();
    let now_ms = now_unix_ms(now);
    let exp_ms = if expected_resolved.is_some() { now_ms } else { 0 };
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
        status: Open,
        author_peer: repo.global_cfg.peer.id.clone(),
        queue_seq: None,
        created_at: now,
        updated_at: now,
    };
    let touched_paths = repo.unlanded_paths_against_ref(target_ref, &rec.head_oid);
    let paths_json = to_string(&touched_paths)?;
    repo.db.write(|tx| {
        tx.execute(
            "INSERT INTO changes(id, change_id, target_ref, head_oid, source_head_oid, expected_target_oid, paths_json, title, description, status, author_peer, created_at, updated_at, updated_ms, expect_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![rec.id, rec.change_id, rec.target_ref, rec.head_oid, rec.source_head_oid, rec.expected_target_oid, paths_json, rec.title, rec.description, rec.status.as_str(), rec.author_peer, rec.created_at, rec.updated_at, now_ms, exp_ms],
        )?;
        Ok(())
    })?;
    Ok(rec)
}

pub(crate) const CHANGE_COLS: &str = "id, change_id, target_ref, head_oid, source_head_oid, expected_target_oid, title, description, status, author_peer, queue_seq, created_at, updated_at";

pub(crate) fn change_from_row(r: &Row<'_>) -> rusqlite::Result<ChangeRecord> {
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
        queue_seq: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
    })
}

pub fn get_change(repo: &Repo, id: &str) -> Result<Option<ChangeRecord>> {
    repo.db.query_opt(
        &format!("SELECT {CHANGE_COLS} FROM changes WHERE id = ?1 OR change_id = ?1 LIMIT 1"),
        params![id],
        change_from_row,
    )
}

pub fn list_changes(repo: &Repo, status_filter: Option<ChangeStatus>) -> Result<Vec<ChangeRecord>> {
    let order = if status_filter == Some(Queued) {
        "CASE WHEN COALESCE(queued_at, updated_at, created_at) < 1000000000000 THEN COALESCE(queued_at, updated_at, created_at) * 1000 ELSE COALESCE(queued_at, updated_at, created_at) END ASC, created_at ASC, id ASC"
    } else {
        "created_at ASC"
    };
    let all = repo.db.query_vec(&format!("SELECT {CHANGE_COLS} FROM changes ORDER BY {order}"), [], change_from_row)?;
    Ok(match status_filter {
        Some(sf) => all.into_iter().filter(|rec| rec.status == sf).collect(),
        None => all,
    })
}

fn now_unix_ms(fallback_s: i64) -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(fallback_s.saturating_mul(1000), |d| d.as_millis() as i64)
}

pub fn set_change_status(repo: &Repo, id: &str, status: ChangeStatus, new_head: Option<&str>) -> Result<()> {
    let now = now_unix();
    let now_ms = now_unix_ms(now);
    repo.db.write(|tx| {
        let (cur_max, cur_eff, merged_n, active_n): (i64, i64, i64, i64) = tx.query_row(
            "SELECT COALESCE(MAX(CASE WHEN status != 'merged' THEN updated_at END), 0), COALESCE(MAX(CASE WHEN status = 'merged' THEN NULL WHEN updated_ms > 0 THEN updated_ms WHEN status = 'closed' THEN updated_at * 1000 + 999 ELSE updated_at * 1000 END), 0), COALESCE(SUM(CASE WHEN status = 'merged' THEN 1 ELSE 0 END), 0), COALESCE(SUM(CASE WHEN status != 'merged' THEN 1 ELSE 0 END), 0) FROM changes WHERE id = ?1 OR change_id = ?1",
            params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).unwrap_or((0, 0, 0, 0));
        if merged_n == 0 && active_n == 0 {
            bail!("change '{id}' not found");
        }
        if status != Merged && merged_n > 0 && active_n == 0 {
            bail!("change '{id}' is already merged");
        }
        let (next_ts, next_ms) = (now.max(cur_max), now_ms.max(cur_eff.saturating_add(1)));
        if let Some(h) = new_head {
            tx.execute("UPDATE changes SET status = ?1, head_oid = ?2, updated_at = ?3, updated_ms = ?4 WHERE (id = ?5 OR change_id = ?5) AND status != 'merged'", params![status.as_str(), h, next_ts, next_ms, id])?;
        } else {
            tx.execute("UPDATE changes SET status = ?1, updated_at = ?2, updated_ms = ?3 WHERE (id = ?4 OR change_id = ?4) AND status != 'merged'", params![status.as_str(), next_ts, next_ms, id])?;
        }
        Ok(())
    })
}

fn next_change_ts_tx(tx: &Transaction<'_>, change: &ChangeRecord, now: i64) -> (i64, i64) {
    let (cur_upd, cur_eff): (i64, i64) = tx.query_row(
        "SELECT updated_at, CASE WHEN updated_ms > 0 THEN updated_ms WHEN status = 'closed' THEN updated_at * 1000 + 999 ELSE updated_at * 1000 END FROM changes WHERE id = ?1",
        params![change.id], |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap_or((change.updated_at, change.updated_at.saturating_mul(1000)));
    (now.max(cur_upd), now_unix_ms(now).max(cur_eff.saturating_add(1)))
}

pub fn reopen_if_queued(repo: &Repo, change: &ChangeRecord) -> Result<bool> {
    let now = now_unix();
    repo.db.write(|tx| {
        let (next_ts, next_ms) = next_change_ts_tx(tx, change, now);
        let n = tx.execute(
            "UPDATE changes SET status = 'open', updated_at = ?1, updated_ms = ?2
             WHERE id = ?3 AND status = 'queued' AND head_oid = ?4
               AND COALESCE(expected_target_oid, '') = COALESCE(?5, '')
               AND COALESCE(queue_seq, -1) = COALESCE(?6, -1)",
            params![next_ts, next_ms, change.id, change.head_oid, change.expected_target_oid, change.queue_seq],
        )?;
        Ok(n > 0)
    })
}

pub fn queue_change(repo: &Repo, id: &str) -> Result<ChangeRecord> {
    queue_change_with_expect(repo, id, None)
}

pub fn queue_change_with_expect(repo: &Repo, id: &str, expected_target_oid: Option<&str>) -> Result<ChangeRecord> {
    let ch = get_change(repo, id)?.ok_or_else(|| anyhow!("change '{id}' not found"))?;
    if ch.status == Merged {
        bail!("change '{}' is already merged", ch.id);
    }
    let exp_oid = expected_target_oid
        .map(|exp| {
            repo.resolve_single_rev(None, MAIN_LAYER, exp)?.ok_or_else(|| anyhow!("cannot resolve expected target '{exp}'"))
        })
        .transpose()?;
    let now_s = now_unix();
    let now_ms = now_unix_ms(now_s);
    repo.db.write(|tx| {
        let (cur_st, cur_upd, cur_exp, cur_seq, cur_qat, cur_ms, cur_ems): (String, i64, Option<String>, Option<i64>, Option<i64>, i64, i64) = tx.query_row(
            "SELECT status, updated_at, expected_target_oid, queue_seq, queued_at, updated_ms, expect_ms FROM changes WHERE id = ?1",
            params![ch.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )?;
        if cur_st == Merged.as_str() {
            bail!("change '{}' is already merged", ch.id);
        }
        let already_q = cur_st == Queued.as_str();
        let cur_eff = if cur_ms > 0 { cur_ms } else if cur_st == Closed.as_str() { cur_upd.saturating_mul(1000).saturating_add(999) } else { cur_upd.saturating_mul(1000) };
        let next_exp = exp_oid.clone().or(cur_exp);
        let next_upd = now_s.max(cur_upd);
        let next_ms = if already_q { cur_eff } else { now_ms.max(cur_eff.saturating_add(1)) };
        let next_ems = if exp_oid.is_some() { now_ms.max(cur_ems.saturating_add(1)) } else { cur_ems };
        let next_seq = if already_q && let Some(s) = cur_seq { s }
            else { tx.query_row("SELECT COALESCE(MAX(queue_seq), 0) FROM changes", [], |r| r.get::<_, i64>(0))?.saturating_add(1) };
        let next_qat = if already_q && let Some(q) = cur_qat { q } else {
            let max_q: i64 = tx.query_row("SELECT COALESCE(MAX(CASE WHEN queued_at < 1000000000000 THEN queued_at * 1000 ELSE queued_at END), 0) FROM changes WHERE status = 'queued'", [], |r| r.get(0))?;
            now_ms.max(max_q.saturating_add(1))
        };
        tx.execute(
            "UPDATE changes SET status = ?1, expected_target_oid = ?2, queue_seq = ?3, queued_at = ?4, updated_at = ?5, updated_ms = ?6, expect_ms = ?7 WHERE id = ?8",
            params![Queued.as_str(), next_exp, next_seq, next_qat, next_upd, next_ms, next_ems, ch.id],
        )?;
        Ok(())
    })?;
    Ok(get_change(repo, &ch.id)?.unwrap())
}

// -----------------------------------------------------------------------------
// Ergonomic Domain Helpers over `Attachment` (Review, Comment, Release, Screenshot)
// -----------------------------------------------------------------------------

fn write_review_attachment(repo: &Repo, change_id: &str, verdict: &str, body: &str) -> Result<AttachmentRecord> {
    if !matches!(verdict, "approve" | "request-changes" | "comment") {
        bail!("invalid review verdict '{verdict}' (expected approve | request-changes | comment)");
    }
    let ch = get_change(repo, change_id)?.ok_or_else(|| anyhow!("change '{change_id}' not found"))?;
    let mut payload = json!({ "action": verdict, "body": body });
    if verdict != "comment" {
        payload["reviewed_head_oid"] = Value::String(ch.head_oid);
    }
    attach_with_blobs(repo, "change", &ch.id, Review, payload, vec![])
}

pub fn add_comment(repo: &Repo, change_id: &str, body: &str) -> Result<AttachmentRecord> {
    write_review_attachment(repo, change_id, "comment", body)
}

pub fn add_review(repo: &Repo, change_id: &str, verdict: &str, body: &str) -> Result<AttachmentRecord> {
    write_review_attachment(repo, change_id, verdict, body)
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
    let mut norm_paths: Vec<_> = paths
        .iter()
        .map(|p| {
            let s = if cfg!(windows) { p.replace('\\', "/") } else { p.clone() };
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
        Note,
        json!({
            "tag": tag,
            "body": trimmed,
            "paths": norm_paths,
        }),
        vec![],
    )
}

pub fn attach_release_files(repo: &Repo, tag_ref: &str, files: &[&Path]) -> Result<AttachmentRecord> {
    let _gc_barrier = repo.pool.lock_gc_shared()?;
    let mut file_meta = vec![];
    let mut blobs = vec![];
    for p in files {
        let bytes = fs::read(p).with_context(|| format!("read release file {}", p.display()))?;
        let sha256 = hex::encode(blake3::hash(&bytes).as_bytes());
        let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
        let oid = repo.pool.put_blob(&bytes)?;
        blobs.push(oid);
        file_meta.push(json!({
            "name": name,
            "bytes": bytes.len(),
            "blob_id": oid.to_hex(),
            "blake3": sha256,
        }));
    }
    attach_with_blobs(repo, "ref", tag_ref, Artifact, json!({ "files": file_meta }), blobs)
}

pub fn attach_screenshot(
    repo: &Repo,
    target_kind: &str,
    target_id: &str,
    image_path: &Path,
    caption: &str,
) -> Result<AttachmentRecord> {
    attach(
        repo,
        target_kind,
        target_id,
        Screenshot,
        json!({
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
        return Ok(vec![]);
    };
    if !prot.require_approval {
        return Ok(vec![]);
    }
    let approved = match change_id.and_then(|cid| get_change(repo, cid).transpose()).transpose()? {
        Some(ch) if ch.target_ref == target_ref && ch.status != ChangeStatus::Closed => repo.has_commit_approval(&ch.head_oid)?,
        _ => false,
    };
    Ok(if approved { vec![] } else { vec!["review:approve".to_string()] })
}

/// Evaluate whether `commit_oid` (and optional `change_id`) satisfies all `protect` rules on `target_ref`.
pub fn check_merge_gate(repo: &Repo, target_ref: &str, commit_oid: &str, change_id: Option<&str>) -> Result<Vec<String>> {
    let Some(commit) = repo.get_commit(commit_oid)? else {
        bail!("commit '{commit_oid}' not found");
    };
    let Some(prot) = repo.get_protection(target_ref)? else {
        return Ok(vec![]);
    };
    if commit.has_conflicts {
        bail!("ref '{target_ref}' is protected and refuses commit {} with unresolved conflicts", short_oid(commit_oid));
    }
    let mut missing = vec![];
    if !prot.checks.is_empty() {
        let trusted_cfg = repo.load_trusted_gate_config(target_ref)?;
        let verified = list_attachments(repo, Some("commit"), Some(commit_oid), Some(Check))?
            .into_iter()
            .filter(|a| verify_attachment(repo, a).unwrap_or(false))
            .map(|a| (a.payload, a.created_at));
        for req in Repo::evaluate_required_checks(&prot.checks, &trusted_cfg, verified, false) {
            missing.push(format!("check:{req}"));
        }
    }
    if prot.require_approval {
        if change_id.is_some() {
            missing.extend(check_non_check_gate(repo, target_ref, change_id)?);
        } else if !repo.has_commit_approval(commit_oid)? {
            missing.push("review:approve".to_string());
        }
    }
    Ok(missing)
}

pub use layr_core::db::WarmCacheAttach;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueDrainOutcome {
    pub change_id: String,
    pub merged: bool,
    pub result_oid: Option<String>,
    pub warm_caches_attached: usize,
    pub reason: String,
    /// Files the queue rebase resolved with `merge=union`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub union_merged: Vec<UnionMerge>,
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
    validate_git_ref_name(&change.target_ref)?;
    let mut all_lines = repo.list_lines()?;
    all_lines.sort_by(|a, b| a.name.cmp(&b.name));
    let mut _ws_locks = vec![];
    let mut attached_updates = vec![];
    for line in &all_lines {
        if line.attached_ref.as_deref() == Some(change.target_ref.as_str()) {
            _ws_locks.push(repo.lock_line_workspace(&line.name)?);
            repo.repair_pending_workspace_unlocked(&line.name)?;
            let live = repo.get_line(&line.name)?.unwrap_or_else(|| line.clone());
            repo.check_line_git_head_synced(&live)?;
            repo.verify_main_commit_routing_safe(live.layer_heads.get(MAIN_LAYER).map(String::as_str), &merged_commit.oid)?;
            let old_heads = live.layer_heads.clone();
            let mut new_line = live;
            new_line.layer_heads.insert(MAIN_LAYER.to_string(), merged_commit.oid.clone());
            repo.check_tree_transition_safe(&new_line, &old_heads, &new_line.layer_heads)?;
            attached_updates.push((new_line, old_heads));
        }
    }
    if attached_updates.is_empty() && repo.get_line(MAIN_LAYER)?.is_some() {
        let cur_target = repo.get_ref(MAIN_LAYER, &change.target_ref)?.map(|r| r.target_oid);
        repo.verify_main_commit_routing_safe(expected_old.flatten().or(cur_target.as_deref()), &merged_commit.oid)?;
    }

    // Atomically commit `refs`, `cache_entries`, `changes`, `lines.layer_heads_json`, AND
    // `lines.pending_from_heads_json` inside ONE SQLite IMMEDIATE CAS transaction. A losing CAS
    // rolls back completely (never touching pending repair state); a winning CAS makes the repair
    // state visible atomically in the same transaction as the new head, eliminating any torn
    // marker file or status-vs-CAS race.
    let now = now_unix();
    let synced_updates = repo.db.write(|tx| {
        let cur_row: Option<(String, i64)> = {
            let mut stmt = tx.prepare("SELECT target_oid, immutable FROM refs WHERE layer = 'main' AND name = ?1")?;
            let mut rows = stmt.query(params![change.target_ref])?;
            if let Some(r) = rows.next()? { Some((r.get(0)?, r.get(1)?)) } else { None }
        };
        if let Some((ref cur_oid, 1)) = cur_row && cur_oid != &merged_commit.oid {
            bail!("ref '{}' in layer 'main' is immutable", change.target_ref);
        }
        let cur_oid = cur_row.map(|(o, _)| o);
        if change.target_ref == "refs/heads/main" {
            repo.verify_main_commit_routing_and_sync_tx(tx, cur_oid.as_deref(), &merged_commit.oid, true, true)?;
        }
        if let Some((checks_json, req_app)) = tx
            .query_row(
                "SELECT checks_json, require_approval FROM protections WHERE ref_name = ?1",
                params![change.target_ref],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?
        {
            if merged_commit.has_conflicts {
                bail!("ref '{}' is protected and refuses commit with unresolved conflicts", change.target_ref);
            }
            let checks: Vec<String> = from_str(&checks_json).unwrap_or_default();
            if !checks.is_empty() {
                let trusted_cfg = repo.load_effective_config_at_commit_conn(tx, cur_oid.as_deref())?;
                let missing = Repo::missing_required_checks_conn(tx, &checks, &trusted_cfg, &merged_commit.oid)?;
                if !missing.is_empty() {
                    bail!("ref '{}' requires passing checks: {}", change.target_ref, missing.join(", "));
                }
            }
            if req_app != 0
                && !Repo::has_commit_approval_conn(tx, &change.head_oid)?
                && !Repo::has_commit_approval_conn(tx, &merged_commit.oid)?
            {
                bail!("ref '{}' requires review approval", change.target_ref);
            }
        }
        match expected_old {
            Some(Some(exp)) => {
                if cur_oid.as_deref() != Some(exp) {
                    bail!("target ref '{}' changed concurrently: expected {exp}, actual {}; target untouched",
                        change.target_ref, cur_oid.as_deref().unwrap_or("<missing>"));
                }
                let changed = tx.execute(
                    "UPDATE refs SET target_oid = ?1, updated_at = ?2 WHERE layer = 'main' AND name = ?3 AND target_oid = ?4 AND immutable = 0",
                    params![merged_commit.oid, now, change.target_ref, exp],
                )?;
                if changed != 1 {
                    bail!("atomic CAS failed for target ref '{}' (expected {exp}); target untouched", change.target_ref);
                }
            }
            Some(None) => {
                if let Some(actual) = cur_oid {
                    bail!("target ref '{}' changed concurrently: expected <missing>, actual {actual}; target untouched", change.target_ref);
                }
                Repo::upsert_ref_tx(tx, MAIN_LAYER, &change.target_ref, &merged_commit.oid, false, now)?;
            }
            None => Repo::upsert_ref_tx(tx, MAIN_LAYER, &change.target_ref, &merged_commit.oid, false, now)?,
        }
        for wc in warm_caches {
            wc.record_tx(tx, &merged_commit.oid, now, now)?;
        }
        let (next_merged_ts, next_merged_ms) = next_change_ts_tx(tx, change, now);
        let updated = tx.execute(
            "UPDATE changes
             SET status = 'merged',
                 source_head_oid = COALESCE(source_head_oid, head_oid),
                 head_oid = ?1,
                 updated_at = ?2,
                 updated_ms = ?3
             WHERE id = ?4 AND status = 'queued'
               AND head_oid = ?5
               AND COALESCE(expected_target_oid, '') = COALESCE(?6, '')
               AND COALESCE(queue_seq, -1) = COALESCE(?7, -1)",
            params![merged_commit.oid, next_merged_ts, next_merged_ms, change.id, change.head_oid, change.expected_target_oid, change.queue_seq],
        )?;
        if updated != 1 {
            bail!("change '{}' is no longer queued with matching head/expect; target untouched", change.id);
        }
        let mut synced_updates: Vec<(LineRecord, BTreeMap<String, String>)> = Vec::with_capacity(attached_updates.len());
        for (new_line, _) in &attached_updates {
            let Some((cur_heads_json, prev_pending_json)): Option<(String, Option<String>)> = tx.query_row(
                "SELECT layer_heads_json, pending_from_heads_json FROM lines WHERE name = ?1",
                params![new_line.name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()? else { continue; };
            let cur_heads: BTreeMap<String, String> = from_str(&cur_heads_json).unwrap_or_default();
            if let Some(cm) = cur_heads.get("main")
                && cm != &merged_commit.oid
                && !Repo::is_ancestor_conn(tx, cm, &merged_commit.oid)?
            {
                bail!(
                    "attached line '{}' is at non-ancestor {}; refusing to rewind during queue land",
                    new_line.name, cm
                );
            }
            let sync_from_heads: BTreeMap<String, String> = prev_pending_json
                .as_deref()
                .and_then(|s| from_str(s).ok())
                .unwrap_or_else(|| cur_heads.clone());
            let mut merged_heads = cur_heads.clone();
            merged_heads.insert("main".into(), merged_commit.oid.clone());
            let heads_json = to_string(&merged_heads)?;
            tx.execute(
                "UPDATE lines SET layer_heads_json = ?1, pending_from_heads_json = COALESCE(pending_from_heads_json, ?2), write_activity_gen = write_activity_gen + 1 WHERE name = ?3",
                params![heads_json, cur_heads_json, new_line.name],
            )?;
            let mut updated_line = new_line.clone();
            updated_line.layer_heads = merged_heads;
            synced_updates.push((updated_line, sync_from_heads));
        }
        Ok(synced_updates)
    })?;

    // Sync attached working trees and refresh native `.git` (fail-closed) under the ordered
    // workspace locks after CAS commit, clearing each line's pending flag only after both succeed.
    for (new_line, old_heads) in &synced_updates {
        repo.sync_line_workspace_from_trees(new_line, old_heads)?;
        repo.refresh_line_git_cas_unlocked(&new_line.name, Some(old_heads.get(MAIN_LAYER).map(String::as_str)))?;
        repo.clear_workspace_sync_pending(&new_line.name, &new_line.layer_heads)?;
    }
    drop(_ws_locks);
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
        atomic_merge_with_warm_cache_cas(
            &repo,
            &ch_q,
            &c2[0],
            ch_q.expected_target_oid.as_deref().map(Some),
            &[WarmCacheAttach {
                cache_name: "target".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                toolchain: "rustc 1.100.0".into(),
                format: layr_core::db::CACHE_FORMAT_TREE.into(),
                tree_id: cache_blob,
                baseline_mtime: 1_700_000_000,
                bytes: 4096,
            }],
        )
        .unwrap();

        assert_eq!(repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid, c2[0].oid);
        assert_eq!(
            fs::read_to_string(layr_core::resolve_line_git_dir(Path::new(&feat.path)).unwrap().join("../../refs/heads/main"))
                .unwrap()
                .trim(),
            c2[0].oid
        );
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

        // Protection TOCTOU: require_approval = true rejects check_merge_gate without approval
        // (even when change_id is None) and atomic_merge_with_warm_cache_cas inside the tx!
        repo.protect_ref("refs/heads/main", vec!["fast".into()], true).unwrap();
        fs::write(Path::new(&feat.path).join("a.txt"), "v3\n").unwrap();
        let c3 = repo.commit("feat", CommitOptions { message: "v3".into(), ..Default::default() }).unwrap();
        let ch3 = open_change(&repo, &c3[0].oid, "refs/heads/main", "Update v3", "v3 change").unwrap();
        assert!(check_merge_gate(&repo, "refs/heads/main", &c3[0].oid, None).unwrap().contains(&"review:approve".to_string()));
        assert!(
            check_merge_gate(&repo, "refs/heads/main", &c3[0].oid, Some(&ch3.id))
                .unwrap()
                .contains(&"review:approve".to_string())
        );
        // Queue after check passes, then revoke approval via request-changes -> atomic_merge must fail inside tx.
        attach_with_blobs(
            &repo,
            "commit",
            &c3[0].oid,
            AttachmentKind::Check,
            serde_json::json!({ "check": "fast", "exit_code": 0 }),
            Vec::new(),
        )
        .unwrap();
        add_review(&repo, &ch3.id, "approve", "ok").unwrap();
        let ch3_q = queue_change(&repo, &ch3.id).unwrap();
        add_review(&repo, &ch3.id, "request-changes", "revoked").unwrap();
        let err = atomic_merge_with_warm_cache_cas(&repo, &ch3_q, &c3[0], ch3_q.expected_target_oid.as_deref().map(Some), &[])
            .unwrap_err();
        assert!(err.to_string().contains("approval"), "expected approval gate failure inside tx: {err:#}");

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
        let c1 = repo.commit("main", CommitOptions { message: "base".into(), ..Default::default() }).unwrap();
        let c1_oid = c1[0].oid.clone();

        // Source commit on a feature line with a duplicate line "let x = 1;" added at line 3
        let feat = repo.line_new("feat", Some(&c1_oid), None).unwrap();
        fs::write(std::path::PathBuf::from(&feat.path).join("code.rs"), "let x = 1;\nlet y = 2;\nlet x = 1;\n").unwrap();
        let src_commits =
            repo.commit("feat", CommitOptions { message: "duplicate x intentionally".into(), ..Default::default() }).unwrap();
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
        atomic_merge_with_warm_cache_cas(&repo, &ch_q, &landed, ch_q.expected_target_oid.as_deref().map(Some), &[]).unwrap();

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
        add_note(&repo, "commit", &src_commit.oid, "rejected", "Tried bit-packing x; broke alignment", &["code.rs".to_string()])
            .unwrap();

        // Ask `why` about line 3 on the landed commit
        let rep = explain_why(&repo, &landed.oid, "code.rs", Some((3, 3))).unwrap();
        assert_eq!(rep.origins.len(), 1);
        let origin = &rep.origins[0];
        // Line 3 is the newly inserted duplicate -> attributed to `landed`, NOT `c1`!
        assert_eq!(origin.oid, landed.oid);
        assert!(!origin.source_head_unrecorded, "queue landing now preserves source_head_oid on changes");
        assert_eq!(origin.changes[0].source_head_oid.as_deref(), Some(src_commit.oid.as_str()));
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
        add_note(&repo, "ref", "refs/heads/main", "rejected", "Do not use mmap on code.rs", &["code.rs".to_string()]).unwrap();
        let rep2 = explain_why(&repo, &landed.oid, "code.rs", Some((3, 3))).unwrap();
        assert_eq!(rep2.path_notes.len(), 1);
        assert_eq!(rep2.path_notes[0].tag, "rejected");
        assert_eq!(rep2.path_notes[0].basis, layr_api::WhyBasis::PathMatch);
        assert!(rep2.path_notes[0].body.contains("mmap"));

        // Legacy merged change row (NULL source_head_oid) must still set `source_head_unrecorded = true`.
        repo.db
            .write(|tx| {
                tx.execute("UPDATE changes SET source_head_oid = NULL WHERE id = ?1", params![ch.id])?;
                Ok(())
            })
            .unwrap();
        let rep_legacy = explain_why(&repo, &landed.oid, "code.rs", Some((3, 3))).unwrap();
        assert!(rep_legacy.origins[0].source_head_unrecorded);
        let legacy_src_ck = rep_legacy.origins[0].checks.iter().find(|c| c.tested_oid == src_commit.oid).unwrap();
        assert_eq!(legacy_src_ck.basis, layr_api::WhyBasis::ChangeIdLink);

        // Path-scoped rejected note on `code.rs` attached to shared commit `c1` must NOT leak onto `other.rs`!
        add_note(&repo, "commit", &c1_oid, "rejected", "Code-only failed attempt", &["code.rs".to_string()]).unwrap();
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

        // Round 6: landing a change closed during checks MUST be refused atomically!
        let c_closed = open_change(&repo, &landed.oid, "refs/heads/main", "closed-mid-check", "desc").unwrap();
        let c_queued = queue_change(&repo, &c_closed.id).unwrap();
        set_change_status(&repo, &c_queued.id, ChangeStatus::Closed, None).unwrap();
        assert!(
            atomic_merge_with_warm_cache_cas(&repo, &c_queued, &landed, None, &[]).is_err(),
            "atomic landing must refuse a change closed during checks"
        );
        assert_eq!(get_change(&repo, &c_queued.id).unwrap().unwrap().status, ChangeStatus::Closed);
        // Round 7 & 8: `reopen_if_queued` leaves Closed changes Closed and ignores stale re-queued snapshots!
        assert!(!reopen_if_queued(&repo, &c_queued).unwrap());
        assert_eq!(get_change(&repo, &c_queued.id).unwrap().unwrap().status, ChangeStatus::Closed);
        let c_req = open_change(&repo, &landed.oid, "refs/heads/main", "requeue-expect", "desc").unwrap();
        let c_q1 = queue_change(&repo, &c_req.id).unwrap();
        let c_q2 = queue_change_with_expect(&repo, &c_req.id, Some(&landed.oid)).unwrap();
        assert!(!reopen_if_queued(&repo, &c_q1).unwrap(), "stale ChangeRecord must not dequeue newer re-queued request");
        assert_eq!(get_change(&repo, &c_q2.id).unwrap().unwrap().status, ChangeStatus::Queued);
        assert!(
            atomic_merge_with_warm_cache_cas(&repo, &c_q1, &landed, None, &[]).is_err(),
            "stale ChangeRecord without updated expected_target_oid must not land"
        );
        // Round 36: merge queue strictly preserves enqueue order (`queue_seq`), not `created_at`!
        let c_first_created = open_change(&repo, &landed.oid, "refs/heads/main", "fifo-first-created", "d").unwrap();
        let c_second_created = open_change(&repo, &landed.oid, "refs/heads/main", "fifo-second-created", "d").unwrap();
        let q_b = queue_change(&repo, &c_second_created.id).unwrap();
        let q_a = queue_change(&repo, &c_first_created.id).unwrap();
        let queued_ids: Vec<String> =
            list_changes(&repo, Some(ChangeStatus::Queued)).unwrap().into_iter().map(|c| c.id).collect();
        assert!(
            queued_ids.iter().position(|id| id == &q_b.id).unwrap() < queued_ids.iter().position(|id| id == &q_a.id).unwrap(),
            "enqueue order must win over created_at: {queued_ids:?}"
        );
        assert!(reopen_if_queued(&repo, &q_b).unwrap());
        let q_b2 = queue_change(&repo, &q_b.id).unwrap();
        let queued_ids2: Vec<String> =
            list_changes(&repo, Some(ChangeStatus::Queued)).unwrap().into_iter().map(|c| c.id).collect();
        assert!(
            queued_ids2.iter().position(|id| id == &q_a.id).unwrap() < queued_ids2.iter().position(|id| id == &q_b2.id).unwrap(),
            "reopened and re-queued change must move to queue tail: {queued_ids2:?}"
        );
        // Round 37 & 38: stale ChangeRecord from before close+requeue (different `queue_seq`) must NOT land or reopen,
        // even when closing and requeueing the ONLY queued review (`queue_seq` is strictly monotonic, never reused)!
        assert!(
            atomic_merge_with_warm_cache_cas(&repo, &q_b, &landed, None, &[]).is_err(),
            "stale ChangeRecord with outdated queue_seq must be rejected by CAS"
        );
        set_change_status(&repo, &q_a.id, ChangeStatus::Closed, None).unwrap();
        set_change_status(&repo, &q_b2.id, ChangeStatus::Closed, None).unwrap();
        let q_b3 = queue_change(&repo, &q_b2.id).unwrap();
        assert!(
            q_b3.queue_seq.unwrap() > q_b2.queue_seq.unwrap(),
            "queue_seq must strictly increase across close+requeue: {:?} vs {:?}",
            q_b2.queue_seq,
            q_b3.queue_seq
        );
        assert!(!reopen_if_queued(&repo, &q_b2).unwrap(), "stale ChangeRecord must not reopen requeued change");
        // Round 45 & 47:
        // (1) Same-second open -> queue does NOT outrun wall clock (so v2.6.4 close at T beats queued by status rank),
        //     and closing by shared `change_id` uses MAX(updated_at) across all matching rows!
        let c45_close = open_change(&repo, &landed.oid, "refs/heads/main", "r45-close", "d").unwrap();
        let c47_dup = open_change(&repo, &landed.oid, "refs/heads/other", "r47-dup", "d").unwrap();
        let q45_close = queue_change(&repo, &c45_close.id).unwrap();
        assert_eq!(
            q45_close.updated_at,
            c45_close.updated_at.max(now_unix()).min(q45_close.updated_at),
            "open->queue must not jump into future"
        );
        let q47_dup = queue_change(&repo, &c47_dup.id).unwrap();
        let q47_dup2 = queue_change_with_expect(&repo, &q47_dup.id, Some(&landed.oid)).unwrap();
        set_change_status(&repo, &c47_dup.change_id, ChangeStatus::Closed, None).unwrap();
        let closed47 = get_change(&repo, &q47_dup2.id).unwrap().unwrap();
        assert!(closed47.updated_at >= q47_dup2.updated_at, "closing by shared change_id must preserve MAX(updated_at)");
        // (2) Local FIFO: older open B, newer open A, queue A then queue B => [A, B]!
        let c45_b = open_change(&repo, &landed.oid, "refs/heads/main", "r45-b", "d").unwrap();
        repo.db
            .write(|tx| {
                tx.execute(
                    "UPDATE changes SET created_at = created_at - 10, updated_at = updated_at - 10 WHERE id = ?1",
                    params![c45_b.id],
                )?;
                Ok(())
            })
            .unwrap();
        let c45_a = open_change(&repo, &landed.oid, "refs/heads/main", "r45-a", "d").unwrap();
        let qa45 = queue_change(&repo, &c45_a.id).unwrap();
        let qb45 = queue_change(&repo, &c45_b.id).unwrap();
        let ord45: Vec<String> = list_changes(&repo, Some(ChangeStatus::Queued)).unwrap().into_iter().map(|c| c.id).collect();
        assert!(
            ord45.iter().position(|id| id == &qa45.id).unwrap() < ord45.iter().position(|id| id == &qb45.id).unwrap(),
            "local FIFO must preserve A before older-opened B: {ord45:?}"
        );
        // (3) Updating `--expect` advances `expect_ms` independently of `updated_ms`,
        //     rank-lowering transitions (`closed -> queued`, `queued -> open`) advance `updated_ms`
        //     without pushing wall-clock `updated_at` into the future, and short `main` works!
        let ems_before: i64 =
            repo.db.query_opt("SELECT expect_ms FROM changes WHERE id = ?1", params![qb45.id], |r| r.get(0)).unwrap().unwrap();
        let qb45_exp = queue_change_with_expect(&repo, &qb45.id, Some(&landed.oid)).unwrap();
        let ems_after: i64 = repo
            .db
            .query_opt("SELECT expect_ms FROM changes WHERE id = ?1", params![qb45_exp.id], |r| r.get(0))
            .unwrap()
            .unwrap();
        assert!(ems_after > ems_before, "updating --expect on queued change must advance expect_ms");
        set_change_status(&repo, &qb45_exp.id, ChangeStatus::Closed, None).unwrap();
        let closed50_ms: i64 = repo
            .db
            .query_opt("SELECT updated_ms FROM changes WHERE id = ?1", params![qb45_exp.id], |r| r.get(0))
            .unwrap()
            .unwrap();
        let requeued50 = queue_change(&repo, &qb45_exp.id).unwrap();
        let requeued50_ms: i64 = repo
            .db
            .query_opt("SELECT updated_ms FROM changes WHERE id = ?1", params![requeued50.id], |r| r.get(0))
            .unwrap()
            .unwrap();
        assert!(requeued50_ms > closed50_ms, "requeue after close must advance updated_ms");
        assert!(reopen_if_queued(&repo, &requeued50).unwrap());
        let reopened50_ms: i64 = repo
            .db
            .query_opt("SELECT updated_ms FROM changes WHERE id = ?1", params![requeued50.id], |r| r.get(0))
            .unwrap()
            .unwrap();
        assert!(reopened50_ms > requeued50_ms, "reopen_if_queued must advance updated_ms");
        assert!(
            open_change(&repo, &landed.oid, "main", "legacy-short", "d").is_ok(),
            "legacy short target_ref 'main' must remain supported"
        );
        assert!(
            open_change(&repo, &landed.oid, "refs/tags/../../victim", "bad", "d").is_err(),
            "open_change must reject traversal target_ref"
        );

        // Round 52:
        // (1) Bare requeue preserves legacy `expect_ms == 0`, while explicit `--expect` with the SAME OID advances `expect_ms`.
        let c52 = open_change_with_expect(&repo, &landed.oid, "refs/heads/main", Some(&landed.oid), "r52-expect", "d").unwrap();
        repo.db
            .write(|tx| {
                tx.execute("UPDATE changes SET expect_ms = 0, updated_ms = 0 WHERE id = ?1", params![c52.id])?;
                Ok(())
            })
            .unwrap();
        let _ = queue_change(&repo, &c52.id).unwrap();
        let ems_bare: i64 =
            repo.db.query_opt("SELECT expect_ms FROM changes WHERE id = ?1", params![c52.id], |r| r.get(0)).unwrap().unwrap();
        assert_eq!(ems_bare, 0, "bare requeue must not invent fresh expect_ms on inherited legacy --expect");
        let _ = queue_change_with_expect(&repo, &c52.id, Some(&landed.oid)).unwrap();
        let ems_explicit1: i64 =
            repo.db.query_opt("SELECT expect_ms FROM changes WHERE id = ?1", params![c52.id], |r| r.get(0)).unwrap().unwrap();
        let _ = queue_change_with_expect(&repo, &c52.id, Some(&landed.oid)).unwrap();
        let ems_explicit2: i64 =
            repo.db.query_opt("SELECT expect_ms FROM changes WHERE id = ?1", params![c52.id], |r| r.get(0)).unwrap().unwrap();
        assert!(
            ems_explicit1 > 0 && ems_explicit2 > ems_explicit1,
            "explicit --expect retry with same OID must advance expect_ms: {ems_explicit1} -> {ems_explicit2}"
        );
        // (2) Observed legacy v2.6.4 `closed` row (`updated_ms == 0`, including future clock skew) advances strictly past `updated_at*1000+999`.
        let skew_ts = now_unix() + 30;
        repo.db
            .write(|tx| {
                tx.execute(
                    "UPDATE changes SET status = 'closed', updated_at = ?1, updated_ms = 0 WHERE id = ?2",
                    params![skew_ts, c52.id],
                )?;
                Ok(())
            })
            .unwrap();
        let _ = queue_change(&repo, &c52.id).unwrap();
        let req52_ms: i64 =
            repo.db.query_opt("SELECT updated_ms FROM changes WHERE id = ?1", params![c52.id], |r| r.get(0)).unwrap().unwrap();
        assert!(req52_ms > skew_ts * 1000 + 999, "requeue after observed legacy closed must exceed eff_ms: {req52_ms}");
        repo.db
            .write(|tx| {
                tx.execute(
                    "UPDATE changes SET status = 'closed', updated_at = ?1, updated_ms = 0 WHERE id = ?2",
                    params![skew_ts, c52.id],
                )?;
                Ok(())
            })
            .unwrap();
        set_change_status(&repo, &c52.id, ChangeStatus::Open, None).unwrap();
        let open52_ms: i64 =
            repo.db.query_opt("SELECT updated_ms FROM changes WHERE id = ?1", params![c52.id], |r| r.get(0)).unwrap().unwrap();
        assert!(
            open52_ms > skew_ts * 1000 + 999,
            "set_change_status after observed legacy closed must exceed eff_ms: {open52_ms}"
        );
        // (3) Merged change is strictly terminal locally (refuses both `set_change_status` and `queue_change`).
        repo.db
            .write(|tx| {
                tx.execute("UPDATE changes SET status = 'merged' WHERE id = ?1", params![c52.id])?;
                Ok(())
            })
            .unwrap();
        assert!(
            set_change_status(&repo, &c52.id, ChangeStatus::Closed, None).is_err(),
            "close must reject already-merged change"
        );
        assert!(set_change_status(&repo, &c52.id, ChangeStatus::Open, None).is_err(), "reopen must reject already-merged change");
        assert!(queue_change(&repo, &c52.id).is_err(), "queue_change must reject already-merged change");

        let missing = home.join("does-not-exist-shot.png");
        let err = attach_screenshot(&repo, "commit", &landed.oid, &missing, "missing").unwrap_err().to_string();
        assert!(err.contains("does-not-exist-shot.png"), "missing attachment error must name file path, got: {err}");

        // Unknown change IDs and invalid statuses must be rejected strictly (K3, K4).
        assert!(add_review(&repo, "ch-does-not-exist", "approve", "ok").is_err());
        assert!(add_comment(&repo, "ch-does-not-exist", "hi").is_err());
        assert!(set_change_status(&repo, "ch-does-not-exist", ChangeStatus::Closed, None).is_err());
        assert!(ChangeStatus::parse_strict("bogus").is_err());
        assert_eq!(ChangeStatus::parse_strict("queued").unwrap(), ChangeStatus::Queued);

        let _ = fs::remove_dir_all(&home);
    }
}
