//! Provenance and evidence query (`layr why <path> [--rev <rev>] [-L A,B]`, #460).
//!
//! Answers "who changed these lines, why, under which change/review, with what check evidence,
//! and what prior approaches were rejected/decided on this path" strictly over existing Layr v2
//! metadata (`commits`, `changes`, `attachments`) with explicit [`WhyBasis`] provenance tags.

use crate::{parse_attachment_row, AttachmentKind, AttachmentRecord, ChangeRecord, ChangeStatus};
use anyhow::{bail, Result};
use layr_api::{
    WhyBasis, WhyChangeLink, WhyCheckEvidence, WhyNoteEvidence, WhyOrigin, WhyReport,
    WhyReviewEvidence, WhySpan, API_MAJOR,
};
use layr_core::Repo;
use rusqlite::params;
use std::collections::{BTreeMap, HashSet};

/// Explain a file (or 1-based inclusive line range) at an exact commit OID.
pub fn explain_why(
    repo: &Repo,
    oid: &str,
    rel_path: &str,
    range: Option<(usize, usize)>,
) -> Result<WhyReport> {
    let blame = repo.blame_at(oid, rel_path, range)?;

    // Group line numbers into contiguous spans per distinct origin OID, keeping unresolved
    // lines separated so truncated blame never attaches bogus reviews/checks.
    let mut order: Vec<String> = Vec::new();
    let mut lines_by_origin: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut unresolved_lines: Vec<usize> = Vec::new();
    for row in &blame.rows {
        if row.unresolved {
            unresolved_lines.push(row.line);
            continue;
        }
        if !lines_by_origin.contains_key(&row.oid) {
            order.push(row.oid.clone());
        }
        lines_by_origin.entry(row.oid.clone()).or_default().push(row.line);
    }

    let mut seen_note_ids = HashSet::new();
    let mut origins = Vec::with_capacity(order.len() + usize::from(!unresolved_lines.is_empty()));
    for origin_oid in order {
        let line_nums = lines_by_origin.remove(&origin_oid).unwrap_or_default();
        let spans = collapse_spans(&line_nums);
        let origin = build_origin_evidence(repo, &blame.layer, &origin_oid, &blame.path, spans, &mut seen_note_ids)?;
        origins.push(origin);
    }
    if !unresolved_lines.is_empty() {
        origins.push(WhyOrigin {
            merge: false,
            oid: "unknown".to_string(),
            change_id: String::new(),
            author: "unknown".to_string(),
            subject: blame
                .truncated_reason
                .clone()
                .unwrap_or_else(|| "blame history incomplete".to_string()),
            timestamp: 0,
            spans: collapse_spans(&unresolved_lines),
            unresolved: true,
            source_head_unrecorded: false,
            changes: Vec::new(),
            related_commits: Vec::new(),
            reviews: Vec::new(),
            checks: Vec::new(),
            notes: Vec::new(),
        });
    }

    // Surface path-scoped decision/rejected notes matching this layer; when querying a historical
    // revision (not `refs/heads/main` and not any active line's current tip), exclude notes
    // recorded strictly after that commit so future rejections never explain yesterday's code.
    let target_commit = repo.get_commit(&blame.oid)?;
    let main_tip = repo
        .get_ref(&blame.layer, "refs/heads/main")
        .ok()
        .flatten()
        .map(|r| r.target_oid);
    let is_active_line_tip = repo
        .list_lines()
        .unwrap_or_default()
        .iter()
        .any(|l| l.layer_heads.get(&blame.layer).map(String::as_str) == Some(blame.oid.as_str()));
    let is_current_tip =
        main_tip.as_deref() == Some(blame.oid.as_str()) || main_tip.is_none() || is_active_line_tip;
    let cutoff_ts = if is_current_tip {
        None
    } else {
        target_commit.as_ref().map(|c| c.timestamp)
    };
    let path_notes = collect_path_notes(repo, &blame.path, &blame.layer, cutoff_ts, &seen_note_ids)?;

    Ok(WhyReport {
        api_major: API_MAJOR,
        attribution_mode: "first_parent".into(),
        oid: blame.oid,
        layer: blame.layer,
        path: blame.path,
        range: range.map(|(start_line, end_line)| WhySpan { start_line, end_line }),
        origins,
        path_notes,
        siblings: Vec::new(),
        uncovered_siblings: Vec::new(),
        truncated_reason: blame.truncated_reason,
    })
}

fn collapse_spans(lines: &[usize]) -> Vec<WhySpan> {
    let mut spans: Vec<WhySpan> = Vec::new();
    for &ln in lines {
        match spans.last_mut() {
            Some(last) if ln == last.end_line + 1 => last.end_line = ln,
            _ => spans.push(WhySpan {
                start_line: ln,
                end_line: ln,
            }),
        }
    }
    spans
}

/// Collect recorded path-scoped notes (e.g. `rejected` / `decision`) for `norm_path` on `layer`.
pub fn notes_for_path(repo: &Repo, norm_path: &str, layer: &str) -> Result<Vec<WhyNoteEvidence>> {
    collect_path_notes(repo, norm_path, layer, None, &HashSet::new())
}

fn collect_path_notes(
    repo: &Repo,
    norm_path: &str,
    layer: &str,
    max_created_at: Option<i64>,
    already_seen: &HashSet<String>,
) -> Result<Vec<WhyNoteEvidence>> {
    repo.db.read(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at
             FROM attachments
             WHERE kind = 'note'
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], parse_attachment_row)?;
        let mut out = Vec::new();
        for r in rows {
            let att = r?;
            if already_seen.contains(&att.id) {
                continue;
            }
            if let Some(cutoff) = max_created_at {
                if att.created_at > cutoff {
                    continue;
                }
            }
            let note_layer = att
                .payload
                .get("layer")
                .and_then(|v| v.as_str())
                .unwrap_or("main");
            if note_layer != layer {
                continue;
            }
            let paths = extract_note_paths(&att.payload);
            if paths.iter().any(|p| p == norm_path) {
                out.push(note_from_attachment(att, WhyBasis::PathMatch));
                if out.len() >= 20 {
                    break;
                }
            }
        }
        Ok(out)
    })
}

fn build_origin_evidence(
    repo: &Repo,
    layer: &str,
    origin_oid: &str,
    norm_path: &str,
    spans: Vec<WhySpan>,
    seen_note_ids: &mut HashSet<String>,
) -> Result<WhyOrigin> {
    // Only the distinct, resolved origins returned by blame can reach this fallback.
    let (author, message, timestamp, change_id, merge) = match repo.get_commit(origin_oid)? {
        Some(c) => (c.author, c.message, c.timestamp, c.change_id, c.parents.len() > 1),
        None if repo.layer_uses_git_objects(layer) => {
            let id = layr_objects::GitOid::from_hex(origin_oid)?;
            let c = repo.pool.get_git_commit(&id)?;
            (format!("{} <{}>", c.author_name, c.author_email), c.message, c.timestamp,
                c.change_id.unwrap_or_else(|| format!("git-{}", id.short())), c.parents.len() > 1)
        }
        None => bail!("attributed commit '{origin_oid}' not found"),
    };
    let subject = message.lines().next().unwrap_or("").trim().to_string();

    // Perform a single short SQLite read snapshot per distinct origin OID.
    let (linked_changes, related_commits, raw_attachments) = repo.db.read(|conn| -> Result<_> {
        // 1. Changes whose `head_oid` or `source_head_oid` equals this commit, OR whose `change_id` matches.
        let mut ch_stmt = conn.prepare(
            "SELECT id, change_id, target_ref, head_oid, source_head_oid, expected_target_oid, title, description, status, author_peer, created_at, updated_at
             FROM changes
             WHERE head_oid = ?1 OR source_head_oid = ?1 OR change_id = ?2
             ORDER BY created_at ASC",
        )?;
        let ch_rows = ch_stmt.query_map(params![origin_oid, &change_id], |r| {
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
                queue_seq: None,
                created_at: r.get(10)?,
                updated_at: r.get(11)?,
            })
        })?;
        let mut changes = Vec::new();
        for r in ch_rows {
            changes.push(r?);
        }

        // 2. Sibling commits sharing the same `change_id` in this layer (e.g. pre-rebase revisions).
        let mut sib_stmt = conn.prepare(
            "SELECT oid FROM commits WHERE layer = ?1 AND change_id = ?2 AND oid != ?3 ORDER BY timestamp ASC",
        )?;
        let sib_rows = sib_stmt.query_map(params![layer, &change_id, origin_oid], |r| {
            r.get::<_, String>(0)
        })?;
        let mut siblings = Vec::new();
        for r in sib_rows {
            siblings.push(r?);
        }

        // 3. Collect all relevant target IDs for attachment lookup.
        let mut commit_targets: Vec<(String, WhyBasis)> = vec![(origin_oid.to_owned(), WhyBasis::ExactCommit)];
        let mut seen_commit_targets: HashSet<String> = HashSet::from([origin_oid.to_owned()]);
        // Recorded pre-landing source heads get explicit `QueueLanding` basis ONLY when the
        // queried commit itself is that change's merged landing commit.
        for ch in &changes {
            if classify_change_basis(ch, origin_oid) == WhyBasis::QueueLanding {
                if let Some(ref src) = ch.source_head_oid {
                    if seen_commit_targets.insert(src.clone()) {
                        commit_targets.push((src.clone(), WhyBasis::QueueLanding));
                    }
                }
            }
        }
        for s in &siblings {
            if seen_commit_targets.insert(s.clone()) {
                commit_targets.push((s.clone(), WhyBasis::ChangeIdLink));
            }
        }

        let mut change_targets: Vec<(String, WhyBasis)> = Vec::new();
        let mut seen_ch_targets = HashSet::new();
        for ch in &changes {
            let basis = classify_change_basis(ch, origin_oid);
            if seen_ch_targets.insert(ch.id.clone()) {
                change_targets.push((ch.id.clone(), basis));
            }
            if seen_ch_targets.insert(ch.change_id.clone()) {
                change_targets.push((ch.change_id.clone(), WhyBasis::ChangeIdLink));
            }
        }
        if seen_ch_targets.insert(change_id.clone()) {
            change_targets.push((change_id.clone(), WhyBasis::ChangeIdLink));
        }

        let mut att_stmt = conn.prepare(
            "SELECT id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at
             FROM attachments
             WHERE target_kind = ?1 AND target_id = ?2
             ORDER BY created_at ASC",
        )?;

        let mut atts: Vec<(AttachmentRecord, WhyBasis)> = Vec::new();
        let mut seen_att_ids = HashSet::new();
        for (kind_str, targets) in [("commit", &commit_targets), ("change", &change_targets)] {
            for (tid, basis) in targets {
                for r in att_stmt.query_map(params![kind_str, tid], parse_attachment_row)? {
                    let rec = r?;
                    if seen_att_ids.insert(rec.id.clone()) {
                        atts.push((rec, *basis));
                    }
                }
            }
        }

        Ok((changes, siblings, atts))
    })?;

    let mut source_head_unrecorded = false;
    let mut change_links = Vec::with_capacity(linked_changes.len());
    for ch in &linked_changes {
        let basis = classify_change_basis(ch, origin_oid);
        if basis == WhyBasis::QueueLanding && ch.source_head_oid.is_none() {
            // Legacy merged change row written before `source_head_oid` was preserved.
            source_head_unrecorded = true;
        }
        change_links.push(WhyChangeLink {
            id: ch.id.clone(),
            change_id: ch.change_id.clone(),
            title: ch.title.clone(),
            description: ch.description.clone(),
            status: ch.status.as_str().to_string(),
            target_ref: ch.target_ref.clone(),
            head_oid: ch.head_oid.clone(),
            source_head_oid: ch.source_head_oid.clone(),
            author_peer: ch.author_peer.clone(),
            basis,
        });
    }

    let mut reviews = Vec::new();
    let mut checks = Vec::new();
    let mut notes = Vec::new();
    for (att, basis) in raw_attachments {
        match att.kind {
            AttachmentKind::Review => {
                let verdict = att
                    .payload
                    .get("action")
                    .or_else(|| att.payload.get("verdict"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("comment")
                    .to_string();
                let body = att
                    .payload
                    .get("body")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                reviews.push(WhyReviewEvidence {
                    attachment_id: att.id,
                    target_kind: att.target_kind,
                    target_id: att.target_id,
                    author_peer: att.author_peer,
                    verdict,
                    body,
                    created_at: att.created_at,
                    basis,
                });
            }
            AttachmentKind::Check => {
                let name = att
                    .payload
                    .get("check")
                    .or_else(|| att.payload.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                let exit_code = att.payload.get("exit_code").and_then(|v| v.as_i64());
                let runner_peer = att
                    .payload
                    .get("runner_peer")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let reused_from_commit = att
                    .payload
                    .get("reused_from_commit")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                checks.push(WhyCheckEvidence {
                    attachment_id: att.id,
                    tested_oid: att.target_id,
                    name,
                    exit_code,
                    runner_peer,
                    reused_from_commit,
                    created_at: att.created_at,
                    basis,
                });
            }
            AttachmentKind::Note => {
                let paths = extract_note_paths(&att.payload);
                // Path-scoped notes (e.g. from `layr close --reason` on a shared base commit)
                // must only surface when querying one of their declared paths.
                if !paths.is_empty() && !paths.iter().any(|p| p == norm_path) {
                    continue;
                }
                seen_note_ids.insert(att.id.clone());
                notes.push(note_from_attachment(att, basis));
            }
            AttachmentKind::Artifact | AttachmentKind::Screenshot => {}
        }
    }

    Ok(WhyOrigin {
        merge,
        oid: origin_oid.to_owned(),
        change_id,
        author,
        subject,
        timestamp,
        spans,
        unresolved: false,
        source_head_unrecorded,
        changes: change_links,
        related_commits,
        reviews,
        checks,
        notes,
    })
}

fn extract_note_paths(payload: &serde_json::Value) -> Vec<String> {
    payload
        .get("paths")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn note_from_attachment(att: AttachmentRecord, basis: WhyBasis) -> WhyNoteEvidence {
    let tag = att
        .payload
        .get("tag")
        .and_then(|v| v.as_str())
        .unwrap_or("note")
        .to_string();
    let body = att
        .payload
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let paths = extract_note_paths(&att.payload);
    WhyNoteEvidence {
        attachment_id: att.id,
        tag,
        body,
        paths,
        target_kind: Some(att.target_kind),
        target_id: Some(att.target_id),
        author_peer: att.author_peer,
        created_at: att.created_at,
        basis,
    }
}

fn classify_change_basis(ch: &ChangeRecord, commit_oid: &str) -> WhyBasis {
    if ch.head_oid == commit_oid {
        if ch.status == ChangeStatus::Merged {
            WhyBasis::QueueLanding
        } else {
            WhyBasis::ExactCommit
        }
    } else if ch.source_head_oid.as_deref() == Some(commit_oid) {
        WhyBasis::ExactCommit
    } else {
        WhyBasis::ChangeIdLink
    }
}
