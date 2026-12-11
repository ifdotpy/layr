//! Native Model Context Protocol (`MCP`) stdio JSON-RPC 2.0 server (`layr mcp serve`).
//!
//! Gives AI coding agents direct structured access to Layr's core state, provenance, overlap,
//! and compute primitives. Read and metadata tools execute **in-process** against `layr-core`,
//! `layr-collab`, and `layr-cache` (~1 ms, zero subprocess spawn) using typed `layr-api` DTOs,
//! while workload-executing commands (`layr_run`, `layr_land`, workspace `layr_fork` creation,
//! `layr_snap`) delegate cleanly to an isolated CLI subprocess so server stdout stays reserved
//! strictly for JSON-RPC 2.0 frames.

use crate::cmd_surface;
use crate::cmd_vcs;
use crate::context::CliCtx;
use crate::host_vfs::host_try_unmount_line;
use anyhow::{anyhow, Result};
use layr_cache::{ActionCache, CacheManager, RustcActionCache};
use layr_collab::{get_change, list_attachments, list_changes, ChangeStatus};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::Command;

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Deserialize)]
struct JsonRpcReq {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResp {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

const MCP_INSTRUCTIONS: &str = "Start with layr_status and follow next[]. Before editing a file, call layr_why (returns provenance, rejected notes, and sibling overlaps in one call). Omit message in layr_snap for a 1ms checkpoint; layr_run returns compact RunDigest + log_ref; layr_land merges into target.";

fn tool_definitions() -> Value {
    json!({
        "tools": [
            { "name": "layr_status", "description": "Line status, ahead/behind, checkpoint, checks, overlaps, next[]. Pass `path` for sibling overlap.",
              "inputSchema": { "type": "object", "properties": { "path": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_why", "description": "File/line provenance, review/check evidence, rejected notes, and active sibling edits in one call.",
              "inputSchema": { "type": "object", "required": ["path"], "properties": {
                "path": { "type": "string" }, "rev": { "type": "string" }, "start_line": { "type": "integer" },
                "end_line": { "type": "integer" }, "layer": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_show", "description": "Read exact file (`path`), saved run log (`log_ref`), or commit changed_files/attachments.",
              "inputSchema": { "type": "object", "properties": {
                "rev": { "type": "string" }, "path": { "type": "string" }, "log_ref": { "type": "string" },
                "start_line": { "type": "integer" }, "end_line": { "type": "integer" }, "max_bytes": { "type": "integer" },
                "layer": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_review", "description": "List changes (omit `id`) or inspect one change with reviews and attachments.",
              "inputSchema": { "type": "object", "properties": { "id": { "type": "string" }, "status": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_fork", "description": "Create an instant CoW workspace (omit `name` to list).",
              "inputSchema": { "type": "object", "properties": {
                "name": { "type": "string" }, "from": { "type": "string" }, "mount": { "type": "array", "items": { "type": "string" } },
                "no_private": { "type": "boolean" }, "read_only": { "type": "boolean" }, "cwd": { "type": "string" } } } },
            { "name": "layr_close", "description": "Remove workspace (`force` discards dirty). Pass `reason` to log why an approach failed.",
              "inputSchema": { "type": "object", "required": ["name"], "properties": {
                "name": { "type": "string" }, "force": { "type": "boolean" }, "reason": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_snap", "description": "Commit (`message`), checkpoint (omit `message`), or save artifact (`artifact`).",
              "inputSchema": { "type": "object", "properties": {
                "message": { "type": "string" }, "layer": { "type": "string" }, "checkpoint": { "type": "boolean" },
                "artifact": { "type": "string" }, "format": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_undo", "description": "Undo last op (`expected_op_id` for CAS), op-log (`log`), or rollback `checkpoint`. Optional `reason`.",
              "inputSchema": { "type": "object", "properties": {
                "log": { "type": "boolean" }, "checkpoint": { "type": "integer" }, "expected_op_id": { "type": "string" },
                "reason": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_diff", "description": "Unified diff of working copy or between two revisions (optional `path` filter).",
              "inputSchema": { "type": "object", "properties": {
                "rev1": { "type": "string" }, "rev2": { "type": "string" }, "path": { "type": "string" },
                "layer": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_log", "description": "Compact commit log (revsets + optional `author`, `since`, `until`, `grep`, `path` filters).",
              "inputSchema": { "type": "object", "properties": {
                "revset": { "type": "string" }, "author": { "type": "string" }, "since": { "type": "string" },
                "until": { "type": "string" }, "grep": { "type": "string" }, "path": { "type": "string" },
                "layer": { "type": "string" }, "limit": { "type": "integer" }, "cwd": { "type": "string" } } } },
            { "name": "layr_run", "description": "Run declared check or command (returns compact RunDigest + `log_ref`), or memoized command (`memo`).",
              "inputSchema": { "type": "object", "properties": {
                "check": { "type": "string" }, "memo": { "type": "string" }, "on_peer": { "type": "string" },
                "freeze_on_fail": { "type": "boolean" }, "sandbox": { "type": "boolean" }, "exclusive": { "type": "boolean" },
                "slots": { "type": "integer" }, "no_lease": { "type": "boolean" },
                "command": { "type": "array", "items": { "type": "string" } }, "cwd": { "type": "string" } } } },
            { "name": "layr_land", "description": "Land into target branch (auto-resolves disjoint additions; refuses to poison target with conflicts).",
              "inputSchema": { "type": "object", "properties": {
                "rev": { "type": "string" }, "target": { "type": "string" }, "expect": { "type": "string" },
                "queue": { "type": "boolean" }, "speculative": { "type": "boolean" }, "cwd": { "type": "string" } } } }
        ]
    })
}

fn str_opt<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn bool_opt(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn parse_positive_line_arg(args: &Value, key: &str) -> Result<Option<usize>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| anyhow!("parameter `{key}` must be a positive integer >= 1"))?;
            if n == 0 {
                anyhow::bail!("parameter `{key}` must be >= 1");
            }
            Ok(Some(n as usize))
        }
    }
}

fn parse_optional_range(args: &Value) -> Result<Option<(usize, usize)>> {
    let start = parse_positive_line_arg(args, "start_line")?;
    let end = parse_positive_line_arg(args, "end_line")?;
    match (start, end) {
        (None, None) => Ok(None),
        (Some(s), Some(e)) => Ok(Some((s, e))),
        (Some(s), None) => Ok(Some((s, s))),
        (None, Some(e)) => Ok(Some((1, e))),
    }
}

/// Dispatch tools that run cleanly in-process (zero subprocess fork/exec, typed `layr-api` JSON).
/// Returns `Ok(Some(text))` when handled in-process, `Ok(None)` when the tool should fall back
/// to the isolated self-CLI subprocess runner, or `Err(...)` for invalid params / runtime errors.
enum InProcessDispatch {
    Handled(Result<String>),
    UseSubprocess,
    InvalidParams(String),
}

fn dispatch_in_process(ctx: &CliCtx, name: &str, args: &Value) -> InProcessDispatch {
    let cwd_override = str_opt(args, "cwd");
    let req_ctx = match ctx.for_cwd(cwd_override, true) {
        Ok(c) => c,
        Err(e) => return InProcessDispatch::Handled(Err(e)),
    };

    match name {
        "layr_status" => InProcessDispatch::Handled((|| {
            if let Some(path) = str_opt(args, "path") {
                let repo = req_ctx.open_repo()?;
                let line = req_ctx.active_line();
                if let Some(norm) = cmd_vcs::resolve_cli_repo_path(&req_ctx, &repo, &line, path)? {
                    let rep = cmd_vcs::query_who_else(&req_ctx, &norm)?;
                    return Ok(serde_json::to_string(&rep)?);
                }
            }
            let (_project, st) = cmd_vcs::query_status(&req_ctx)?;
            Ok(serde_json::to_string(&st)?)
        })()),
        "layr_why" => {
            let Some(path) = str_opt(args, "path") else {
                return InProcessDispatch::InvalidParams("missing required parameter `path`".into());
            };
            let rev = str_opt(args, "rev").unwrap_or("@");
            let layer = str_opt(args, "layer");
            InProcessDispatch::Handled((|| {
                let range = parse_optional_range(args)?;
                let rep = cmd_vcs::query_why(&req_ctx, rev, path, layer, range)?;
                Ok(serde_json::to_string(&rep)?)
            })())
        }
        "layr_show" => {
            let rev = str_opt(args, "rev").unwrap_or("@");
            let path = str_opt(args, "path");
            let log_ref = str_opt(args, "log_ref");
            let layer = str_opt(args, "layer");
            let max_bytes = args
                .get("max_bytes")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(65_536);
            InProcessDispatch::Handled((|| {
                let range = parse_optional_range(args)?;
                if let Some(blob_hex) = log_ref {
                    let repo = req_ctx.open_repo()?;
                    let oid = layr_objects::ObjectId::from_hex(blob_hex)?;
                    let bytes = repo.pool.get_blob(&oid)?;
                    let text = String::from_utf8_lossy(&bytes);
                    let (sliced, total_lines, truncated) = slice_text_lines(&text, range, max_bytes);
                    return Ok(serde_json::to_string(&json!({
                        "log_ref": blob_hex,
                        "total_lines": total_lines,
                        "truncated": truncated,
                        "content": sliced,
                    }))?);
                }
                let file_target = if let Some(p) = path {
                    Some((rev, p))
                } else if let Some((r, p)) = rev.split_once(':') {
                    Some((if r.is_empty() { "@" } else { r }, p))
                } else {
                    None
                };
                if let Some((rev_expr, p)) = file_target {
                    let f = cmd_vcs::query_show_file(&req_ctx, rev_expr, p, layer)?;
                    let mut dto = f.into_dto();
                    if matches!(dto.encoding, layr_api::FileEncoding::Utf8) {
                        if range.is_some() || dto.content.len() > max_bytes {
                            let (sliced, _total, trunc) = slice_text_lines(&dto.content, range, max_bytes);
                            dto.content = sliced;
                            dto.truncated = trunc || range.is_some();
                        }
                    } else if dto.content.len() > max_bytes {
                        // Align Base64 truncation to a 4-char quartet boundary so output stays valid Base64.
                        let aligned = (max_bytes / 4) * 4;
                        dto.content.truncate(aligned);
                        dto.truncated = true;
                    }
                    return Ok(serde_json::to_string(&dto)?);
                }
                let repo = req_ctx.open_repo()?;
                let line = req_ctx.active_line();
                let lname = layer.unwrap_or("main");
                let oid = repo.resolve_exact_rev(Some(&line), lname, rev)?;
                let c = repo.get_commit(&oid)?.ok_or_else(|| anyhow!("commit {oid} not found"))?;
                let changed_files = match repo.commit_changed_paths(&c)? {
                    Some(paths) => paths,
                    None => repo
                        .read_commit_files(&c)
                        .map(|m| m.into_keys().collect())
                        .unwrap_or_default(),
                };
                let atts = list_attachments(&repo, Some("commit"), Some(&c.oid), None).unwrap_or_default();
                Ok(serde_json::to_string(&json!({
                    "commit": c,
                    "changed_files": changed_files,
                    "attachments": cmd_vcs::compact_attachments_json(&atts),
                }))?)
            })())
        }
        // Backward-compat hidden handlers (not advertised in `tools/list`; folded into `layr_why` / CLI).
        "layr_blame" => {
            let Some(path) = str_opt(args, "path") else {
                return InProcessDispatch::InvalidParams("missing required parameter `path`".into());
            };
            InProcessDispatch::Handled((|| {
                let range = parse_optional_range(args)?;
                let rep = cmd_vcs::query_blame_at(&req_ctx, str_opt(args, "rev"), path, str_opt(args, "layer"), range)?;
                Ok(serde_json::to_string(&rep)?)
            })())
        }
        "layr_sys_stats" => InProcessDispatch::Handled((|| {
            let repo = req_ctx.open_repo()?;
            Ok(serde_json::to_string(&json!({
                "api_major": layr_api::API_MAJOR,
                "release": layr_api::RELEASE,
                "caches": CacheManager::stats(&repo)?,
                "action_cache": ActionCache::stats(&repo.db)?,
                "rustc_cache": RustcActionCache::stats(&repo.db)?,
            }))?)
        })()),
        "layr_review" => {
            let id = str_opt(args, "id");
            let status_filter = str_opt(args, "status");
            InProcessDispatch::Handled((|| {
                let repo = req_ctx.open_repo()?;
                if let Some(cid) = id {
                    let ch = get_change(&repo, cid)?
                        .ok_or_else(|| anyhow!("change '{cid}' not found"))?;
                    let mut atts = list_attachments(&repo, Some("change"), Some(&ch.id), None)?;
                    if ch.change_id != ch.id {
                        let extra = list_attachments(&repo, Some("change"), Some(&ch.change_id), None)?;
                        for a in extra {
                            if !atts.iter().any(|x| x.id == a.id) {
                                atts.push(a);
                            }
                        }
                    }
                    let commit_atts = list_attachments(&repo, Some("commit"), Some(&ch.head_oid), None)?;
                    return Ok(serde_json::to_string(&json!({
                        "change": ch,
                        "attachments": cmd_vcs::compact_attachments_json(&atts),
                        "head_attachments": cmd_vcs::compact_attachments_json(&commit_atts),
                    }))?);
                }
                let st = status_filter.map(ChangeStatus::from_str);
                let changes = list_changes(&repo, st)?;
                Ok(serde_json::to_string(&changes)?)
            })())
        }
        "layr_log" => {
            let revset = str_opt(args, "revset");
            let layer = str_opt(args, "layer").unwrap_or("main");
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(15) as usize;
            let filter = cmd_vcs::LogFilter {
                author: str_opt(args, "author").map(ToOwned::to_owned),
                since: str_opt(args, "since").map(ToOwned::to_owned),
                until: str_opt(args, "until").map(ToOwned::to_owned),
                grep: str_opt(args, "grep").map(ToOwned::to_owned),
                paths: str_opt(args, "path").map(|p| vec![p.to_string()]).unwrap_or_default(),
            };
            InProcessDispatch::Handled((|| {
                let commits = cmd_vcs::query_log(&req_ctx, revset, layer, limit, &filter)?;
                let compact: Vec<Value> = commits
                    .into_iter()
                    .map(|c| {
                        let subj = c.message.lines().next().unwrap_or("").trim().to_string();
                        if c.has_conflicts {
                            json!({
                                "oid": c.oid,
                                "subject": subj,
                                "author": c.author,
                                "timestamp": c.timestamp,
                                "has_conflicts": true,
                            })
                        } else {
                            json!({
                                "oid": c.oid,
                                "subject": subj,
                                "author": c.author,
                                "timestamp": c.timestamp,
                            })
                        }
                    })
                    .collect();
                Ok(serde_json::to_string(&compact)?)
            })())
        }
        "layr_diff" => {
            let rev1 = str_opt(args, "rev1");
            let rev2 = str_opt(args, "rev2");
            let layer = str_opt(args, "layer");
            let paths: Vec<String> = str_opt(args, "path").map(|p| vec![p.to_string()]).unwrap_or_default();
            InProcessDispatch::Handled(cmd_vcs::query_diff(&req_ctx, rev1, rev2, layer, &paths))
        }
        "layr_fork" if str_opt(args, "name").is_none() => InProcessDispatch::Handled((|| {
            let repo = req_ctx.open_repo()?;
            let lines: Vec<Value> = repo
                .list_lines()?
                .into_iter()
                .map(|l| {
                    json!({
                        "name": l.name,
                        "head": l.layer_heads.get("main").map(|h| layr_core::short_oid(h)),
                        "mount_kind": l.mount_kind,
                        "dirty_count": l.dirty_paths.len(),
                        "unlanded_count": l.unlanded_paths.len(),
                        "path": l.path,
                    })
                })
                .collect();
            Ok(serde_json::to_string(&lines)?)
        })()),
        "layr_undo" if args.get("checkpoint").is_none() => InProcessDispatch::Handled((|| {
            let repo = req_ctx.open_repo()?;
            if bool_opt(args, "log") {
                let entries = repo.op_log(50)?;
                Ok(serde_json::to_string(&entries)?)
            } else {
                let expected_op = str_opt(args, "expected_op_id");
                let reason = str_opt(args, "reason").map(ToOwned::to_owned);
                let pre_all_heads = if reason.is_some() {
                    Some(cmd_surface::snapshot_all_line_main_heads(&repo))
                } else {
                    None
                };
                let undone = repo.undo_expected(expected_op)?;
                if let (Some(r), Some(pre_heads)) = (&reason, &pre_all_heads) {
                    let (target_oid, paths) = cmd_surface::diff_undone_line_heads(&repo, pre_heads);
                    let fallback = if target_oid.is_none() {
                        repo.get_line(&req_ctx.active_line())
                            .ok()
                            .flatten()
                            .and_then(|l| l.layer_heads.get("main").cloned())
                    } else {
                        None
                    };
                    let target = target_oid.as_deref().or(fallback.as_deref());
                    // Best-effort after successful undo so a note error never causes double-undo on retry.
                    let _ = cmd_surface::record_rejected_note(&repo, target, r, &paths);
                }
                Ok(serde_json::to_string(&undone)?)
            }
        })()),
        "layr_close" => {
            let Some(target) = str_opt(args, "name") else {
                return InProcessDispatch::InvalidParams("missing required parameter `name`".into());
            };
            let force = bool_opt(args, "force");
            let reason = str_opt(args, "reason").map(ToOwned::to_owned);
            InProcessDispatch::Handled((|| {
                let repo = req_ctx.open_repo()?;
                let note_ctx = if let Some(ref r) = reason {
                    let paths = cmd_surface::collect_line_touched_paths(&repo, target);
                    let head_oid = repo
                        .get_line(target)?
                        .and_then(|l| l.layer_heads.get("main").cloned());
                    Some((head_oid, paths, r.clone()))
                } else {
                    None
                };
                let _ = host_try_unmount_line(&req_ctx.home, &repo.project, target);
                repo.line_delete(target, force)?;
                let mut note_warning: Option<String> = None;
                if let Some((head_oid, paths, r)) = note_ctx {
                    if !paths.is_empty() {
                        if let Err(e) = cmd_surface::record_rejected_note(&repo, head_oid.as_deref(), &r, &paths) {
                            note_warning = Some(format!("line closed, but failed to record reason note: {e}"));
                        }
                    }
                }
                Ok(serde_json::to_string(&json!({
                    "closed": target,
                    "force": force,
                    "reason": reason,
                    "warning": note_warning,
                }))?)
            })())
        }
        "layr_fork" | "layr_snap" | "layr_undo" | "layr_run" | "layr_land" => {
            InProcessDispatch::UseSubprocess
        }
        other => InProcessDispatch::InvalidParams(format!("unknown MCP tool '{other}'")),
    }
}

fn slice_text_lines(
    text: &str,
    range: Option<(usize, usize)>,
    max_bytes: usize,
) -> (String, usize, bool) {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let slice = match range {
        Some((s, e)) => {
            let start = s.saturating_sub(1).min(total);
            let end = e.min(total);
            if start >= end {
                String::new()
            } else {
                lines[start..end].join("\n")
            }
        }
        None => text.to_string(),
    };
    if slice.len() <= max_bytes {
        return (slice, total, false);
    }
    let end = slice.floor_char_boundary(max_bytes);
    (slice[..end].to_string(), total, true)
}

/// Execute a Layr subcommand via the current `layr` executable and return `(ok, output)`.
/// Always forwards `--json` so subprocess MCP tools return the same compact JSON format as
/// in-process tools. Only forwards explicit startup `--project`/`--line` overrides.
fn invoke_self_cli(ctx: &CliCtx, cwd_override: Option<&str>, args: &[String]) -> (bool, String) {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("layr"));
    let mut cmd = Command::new(exe);
    cmd.arg("--home").arg(&ctx.home).arg("--json");
    if let Some(ref p) = ctx.explicit_project {
        cmd.arg("--project").arg(p);
    }
    if let Some(ref l) = ctx.explicit_line {
        cmd.arg("--line").arg(l);
    }
    cmd.args(args);
    let target_cwd = match cwd_override {
        Some(raw) if !raw.trim().is_empty() => {
            let p = PathBuf::from(raw);
            let resolved = if p.is_absolute() { p } else { ctx.cwd.join(p) };
            if !resolved.is_dir() {
                return (
                    false,
                    format!("requested cwd '{}' is not an existing directory", resolved.display()),
                );
            }
            resolved
        }
        _ => ctx.cwd.clone(),
    };
    cmd.current_dir(target_cwd);
    match cmd.output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            // Prefer structured JSON on stdout whenever present (e.g. `layr --json run` emits a
            // valid RunDigest JSON on stdout even when the tested command exited non-zero!).
            let payload = if !stdout.is_empty() {
                stdout
            } else {
                stderr
            };
            (out.status.success(), payload)
        }
        Err(e) => (false, format!("failed executing layr {:?}: {e}", args)),
    }
}

fn build_tool_args(name: &str, args: &Value) -> Result<Vec<String>, String> {
    // Preserve explicitly provided empty strings (e.g. `expect: ""`) so validation rejects them.
    let push_s = |v: &mut Vec<String>, flag: &str, key: &str| {
        if let Some(s) = args.get(key).and_then(Value::as_str) {
            v.extend([flag.into(), s.into()]);
        }
    };
    let push_b = |v: &mut Vec<String>, flag: &str, key: &str| {
        if bool_opt(args, key) {
            v.push(flag.into());
        }
    };
    let push_u = |v: &mut Vec<String>, flag: &str, key: &str| {
        if let Some(n) = args.get(key).and_then(Value::as_u64) {
            v.extend([flag.into(), n.to_string()]);
        }
    };

    match name {
        "layr_fork" => {
            let mut v = vec!["fork".into()];
            if let Some(n) = str_opt(args, "name") {
                v.push(n.into());
            }
            push_s(&mut v, "--from", "from");
            if let Some(arr) = args.get("mount").and_then(Value::as_array) {
                let names: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
                if !names.is_empty() {
                    v.extend(["--mount".into(), names.join(",")]);
                }
            }
            push_b(&mut v, "--no-private", "no_private");
            push_b(&mut v, "--read-only", "read_only");
            Ok(v)
        }
        "layr_snap" => {
            let mut v = vec!["snap".into()];
            if str_opt(args, "artifact").is_some() {
                push_s(&mut v, "--artifact", "artifact");
                push_s(&mut v, "--format", "format");
            } else {
                push_b(&mut v, "--checkpoint", "checkpoint");
                push_s(&mut v, "-m", "message");
                push_s(&mut v, "--layer", "layer");
            }
            Ok(v)
        }
        "layr_undo" => {
            let mut v = vec!["undo".into()];
            push_u(&mut v, "--checkpoint", "checkpoint");
            push_s(&mut v, "--reason", "reason");
            Ok(v)
        }
        "layr_run" => {
            let mut v = vec!["run".into()];
            push_s(&mut v, "--check", "check");
            push_s(&mut v, "--memo", "memo");
            push_s(&mut v, "--on", "on_peer");
            push_b(&mut v, "--freeze-on-fail", "freeze_on_fail");
            push_b(&mut v, "--sandbox", "sandbox");
            push_b(&mut v, "--exclusive", "exclusive");
            push_u(&mut v, "--slots", "slots");
            push_b(&mut v, "--no-lease", "no_lease");
            if let Some(arr) = args.get("command").and_then(Value::as_array) {
                let parts: Vec<String> = arr.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect();
                if !parts.is_empty() {
                    v.push("--".into());
                    v.extend(parts);
                }
            }
            Ok(v)
        }
        "layr_land" => {
            let mut v = vec!["land".into()];
            if let Some(r) = str_opt(args, "rev") {
                v.push(r.into());
            }
            push_s(&mut v, "--target", "target");
            push_s(&mut v, "--expect", "expect");
            push_b(&mut v, "--queue", "queue");
            push_b(&mut v, "--speculative", "speculative");
            Ok(v)
        }
        other => Err(format!("unknown MCP tool '{other}'")),
    }
}

pub fn handle_mcp_line(ctx: &CliCtx, raw_line: &str) -> Option<String> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let req: JsonRpcReq = match serde_json::from_str(trimmed) {
        Ok(r) => r,
        Err(e) => {
            let resp = JsonRpcResp {
                jsonrpc: "2.0",
                id: None,
                result: None,
                error: Some(json!({ "code": -32700, "message": format!("parse error: {e}") })),
            };
            return serde_json::to_string(&resp).ok();
        }
    };

    // Notifications (no `id`) receive no response per JSON-RPC 2.0.
    if req.id.is_none() && req.method.starts_with("notifications/") {
        return None;
    }

    let resp = match req.method.as_str() {
        "initialize" => JsonRpcResp {
            jsonrpc: "2.0",
            id: req.id,
            result: Some(json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": {
                    "name": "layr",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": MCP_INSTRUCTIONS,
            })),
            error: None,
        },
        "ping" => JsonRpcResp {
            jsonrpc: "2.0",
            id: req.id,
            result: Some(json!({})),
            error: None,
        },
        "tools/list" => JsonRpcResp {
            jsonrpc: "2.0",
            id: req.id,
            result: Some(tool_definitions()),
            error: None,
        },
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let arguments = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            match dispatch_in_process(ctx, name, &arguments) {
                InProcessDispatch::Handled(Ok(output)) => JsonRpcResp {
                    jsonrpc: "2.0",
                    id: req.id,
                    result: Some(json!({
                        "content": [{ "type": "text", "text": output }],
                        "isError": false,
                    })),
                    error: None,
                },
                InProcessDispatch::Handled(Err(e)) => JsonRpcResp {
                    jsonrpc: "2.0",
                    id: req.id,
                    result: Some(json!({
                        "content": [{ "type": "text", "text": e.to_string() }],
                        "isError": true,
                    })),
                    error: None,
                },
                InProcessDispatch::InvalidParams(msg) => JsonRpcResp {
                    jsonrpc: "2.0",
                    id: req.id,
                    result: None,
                    error: Some(json!({ "code": -32602, "message": msg })),
                },
                InProcessDispatch::UseSubprocess => {
                    let cwd_override = str_opt(&arguments, "cwd");
                    match build_tool_args(name, &arguments) {
                        Ok(cli_args) => {
                            let (ok, output) = invoke_self_cli(ctx, cwd_override, &cli_args);
                            // A non-zero test exit in `layr_run` that returned a valid structured
                            // `RunDigest` JSON is a normal tool result (`exit_code != 0`), NOT an
                            // MCP protocol/transport failure.
                            let is_error = if !ok && name == "layr_run" {
                                serde_json::from_str::<layr_api::RunDigest>(&output).is_err()
                            } else {
                                !ok
                            };
                            JsonRpcResp {
                                jsonrpc: "2.0",
                                id: req.id,
                                result: Some(json!({
                                    "content": [{ "type": "text", "text": output }],
                                    "isError": is_error,
                                })),
                                error: None,
                            }
                        }
                        Err(msg) => JsonRpcResp {
                            jsonrpc: "2.0",
                            id: req.id,
                            result: None,
                            error: Some(json!({ "code": -32602, "message": msg })),
                        },
                    }
                }
            }
        }
        other => JsonRpcResp {
            jsonrpc: "2.0",
            id: req.id,
            result: None,
            error: Some(json!({ "code": -32601, "message": format!("method not found: {other}") })),
        },
    };
    serde_json::to_string(&resp).ok()
}

/// Run the newline-delimited JSON-RPC 2.0 MCP server on stdin/stdout.
pub fn cmd_mcp_serve(ctx: &CliCtx) -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    for line_res in stdin.lock().lines() {
        let line = line_res?;
        if let Some(reply) = handle_mcp_line(ctx, &line) {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use layr_collab::{add_review, attach_with_blobs, open_change, AttachmentKind};
    use layr_core::{CommitOptions, Repo};

    fn test_ctx() -> CliCtx {
        CliCtx {
            home: PathBuf::from("/tmp/layr-mcp-test"),
            project: Some("demo".into()),
            line: Some("main".into()),
            explicit_project: Some("demo".into()),
            explicit_line: Some("main".into()),
            json: false,
            cwd: PathBuf::from("."),
        }
    }

    #[test]
    fn mcp_initialize_and_tools_list_return_valid_schema() {
        let ctx = test_ctx();
        let init_raw = handle_mcp_line(
            &ctx,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        )
        .unwrap();
        let init: Value = serde_json::from_str(&init_raw).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "layr");
        assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert!(init["result"]["instructions"].as_str().unwrap().contains("layr_status"));

        let list_raw = handle_mcp_line(
            &ctx,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        )
        .unwrap();
        assert!(
            list_raw.len() < 4_200,
            "tools/list schema must stay compact (<4.2 KB), got {} bytes",
            list_raw.len()
        );
        let list: Value = serde_json::from_str(&list_raw).unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for required in [
            "layr_status",
            "layr_why",
            "layr_show",
            "layr_review",
            "layr_fork",
            "layr_close",
            "layr_snap",
            "layr_undo",
            "layr_diff",
            "layr_log",
            "layr_run",
            "layr_land",
        ] {
            assert!(names.contains(&required), "missing MCP tool {required}");
        }
        assert!(!names.contains(&"layr_who_else"), "who-else is folded into layr_status(path)");
        assert!(!names.contains(&"layr_blame"), "layr_blame is folded into layr_why");
        assert!(!names.contains(&"layr_sys_stats"), "layr_sys_stats is CLI-only");

        // Notifications must produce no reply.
        assert!(handle_mcp_line(
            &ctx,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        )
        .is_none());
    }

    #[test]
    fn mcp_build_tool_args_maps_v23_commands_cleanly() {
        assert_eq!(
            build_tool_args("layr_fork", &json!({"name": "a1", "mount": ["target"], "no_private": true})).unwrap(),
            vec!["fork", "a1", "--mount", "target", "--no-private"]
        );
        assert_eq!(
            build_tool_args("layr_snap", &json!({"artifact": "target", "format": "erofs"})).unwrap(),
            vec!["snap", "--artifact", "target", "--format", "erofs"]
        );
        assert_eq!(
            build_tool_args(
                "layr_run",
                &json!({"memo": "unit", "freeze_on_fail": true, "exclusive": true, "command": ["cargo", "test"]})
            )
            .unwrap(),
            vec!["run", "--memo", "unit", "--freeze-on-fail", "--exclusive", "--", "cargo", "test"]
        );
    }

    #[test]
    fn mcp_in_process_tools_serve_show_blame_who_else_why_and_review() {
        let home = std::env::temp_dir().join(format!(
            "layr2-mcp-inproc-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let repo = Repo::init(&home, "agentproj").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

        std::fs::write(main_dir.join("lib.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        let c1 = repo
            .commit(
                "main",
                CommitOptions {
                    message: "init lib".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let c1_oid = c1[0].oid.clone();

        std::fs::write(
            main_dir.join("lib.rs"),
            "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n",
        )
        .unwrap();
        let c2 = repo
            .commit(
                "main",
                CommitOptions {
                    message: "add gamma".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let c2_oid = c2[0].oid.clone();

        // Attach a change, review, and check attestation to c2
        let ch = open_change(&repo, &c2_oid, "refs/heads/main", "Add gamma helper", "Needed for agent").unwrap();
        add_review(&repo, &ch.id, "approve", "LGTM, clean helper").unwrap();
        attach_with_blobs(
            &repo,
            "commit",
            &c2_oid,
            AttachmentKind::Check,
            json!({ "name": "unit", "exit_code": 0, "runner_peer": "local" }),
            vec![],
        )
        .unwrap();

        // Fork a sibling line and edit `lib.rs` there (without committing)
        let sib = repo.line_new("agent-2", Some(&c2_oid), None).unwrap();
        std::fs::write(
            PathBuf::from(&sib.path).join("lib.rs"),
            "fn alpha() {}\nfn beta() {}\nfn gamma_wip() {}\n",
        )
        .unwrap();

        // Build an MCP context started at repo root (no explicit line), then pass `cwd`
        let ctx = CliCtx::resolve_at(Some(home.clone()), None, None, false, main_dir.clone()).unwrap();

        // 1. layr_show at exact earlier rev c1
        let show_req = json!({
            "jsonrpc": "2.0", "id": 10, "method": "tools/call",
            "params": { "name": "layr_show", "arguments": { "rev": &c1_oid, "path": "lib.rs" } }
        });
        let show_resp: Value = serde_json::from_str(&handle_mcp_line(&ctx, &show_req.to_string()).unwrap()).unwrap();
        assert_eq!(show_resp["result"]["isError"], false);
        let file_dto: layr_api::FileAtRev =
            serde_json::from_str(show_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(file_dto.oid, c1_oid);
        assert_eq!(file_dto.content, "fn alpha() {}\nfn beta() {}\n");

        // 2. layr_why at c2 covers lines 1-2 (c1) and line 3 (c2) in one call
        let why_all_req = json!({
            "jsonrpc": "2.0", "id": 11, "method": "tools/call",
            "params": { "name": "layr_why", "arguments": { "rev": &c2_oid, "path": "lib.rs" } }
        });
        let why_all_resp: Value = serde_json::from_str(&handle_mcp_line(&ctx, &why_all_req.to_string()).unwrap()).unwrap();
        assert_eq!(why_all_resp["result"]["isError"], false);
        let why_all_dto: layr_api::WhyReport =
            serde_json::from_str(why_all_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(why_all_dto.origins.len(), 2);
        assert_eq!(why_all_dto.origins[0].oid, c1_oid);
        assert_eq!(why_all_dto.origins[1].oid, c2_oid);

        // 3. layr_status(path) on main sees agent-2's live working tree edit BEFORE main edits!
        let who_req = json!({
            "jsonrpc": "2.0", "id": 12, "method": "tools/call",
            "params": { "name": "layr_status", "arguments": { "path": "lib.rs" } }
        });
        let who_resp: Value = serde_json::from_str(&handle_mcp_line(&ctx, &who_req.to_string()).unwrap()).unwrap();
        assert_eq!(who_resp["result"]["isError"], false);
        let who_dto: layr_api::WhoElseReport =
            serde_json::from_str(who_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(who_dto.matches.len(), 1);
        assert_eq!(who_dto.matches[0].line, "agent-2");

        // 3a. layr_why ALSO embeds active sibling edits in one call!
        let why_live_req = json!({
            "jsonrpc": "2.0", "id": 120, "method": "tools/call",
            "params": { "name": "layr_why", "arguments": { "path": "lib.rs", "start_line": 3, "end_line": 3 } }
        });
        let why_live_resp: Value =
            serde_json::from_str(&handle_mcp_line(&ctx, &why_live_req.to_string()).unwrap()).unwrap();
        let why_live_dto: layr_api::WhyReport =
            serde_json::from_str(why_live_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(
            why_live_dto.siblings.iter().any(|s| s.line == "agent-2"),
            "expected layr_why to include active sibling agent-2, got {:?}",
            why_live_dto.siblings
        );

        // 3a-2. layr_status on agent-2 returns 1-call handoff with next[] and checks_at_head!
        let st_req = json!({
            "jsonrpc": "2.0", "id": 122, "method": "tools/call",
            "params": { "name": "layr_status", "arguments": { "cwd": &sib.path } }
        });
        let st_resp: Value = serde_json::from_str(&handle_mcp_line(&ctx, &st_req.to_string()).unwrap()).unwrap();
        let st_dto: layr_api::StatusReport =
            serde_json::from_str(st_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(st_dto.checks_at_head.iter().any(|c| c.name == "unit" && c.exit_code == Some(0)));
        assert!(st_dto.next.iter().any(|n| n.contains("layr snap")));

        // 3a-3. layr_log returns compact entries without tree_id bloat.
        let log_req = json!({
            "jsonrpc": "2.0", "id": 123, "method": "tools/call",
            "params": { "name": "layr_log", "arguments": { "limit": 5 } }
        });
        let log_resp: Value = serde_json::from_str(&handle_mcp_line(&ctx, &log_req.to_string()).unwrap()).unwrap();
        let log_arr: Vec<Value> =
            serde_json::from_str(log_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(!log_arr.is_empty());
        assert!(log_arr[0].get("subject").is_some());
        assert!(log_arr[0].get("tree_id").is_none());

        // 3b. Close agent-2 with a `--reason` and verify `layr_why` surfaces the rejected note automatically!
        let close_req = json!({
            "jsonrpc": "2.0", "id": 121, "method": "tools/call",
            "params": {
                "name": "layr_close",
                "arguments": {
                    "name": "agent-2",
                    "force": true,
                    "reason": "gamma_wip broke thread safety; do not retry"
                }
            }
        });
        let close_resp: Value = serde_json::from_str(&handle_mcp_line(&ctx, &close_req.to_string()).unwrap()).unwrap();
        assert_eq!(close_resp["result"]["isError"], false);

        // 4. layr_why on line 3 returns c2 + change + review + check + rejected note!
        let why_req = json!({
            "jsonrpc": "2.0", "id": 13, "method": "tools/call",
            "params": { "name": "layr_why", "arguments": { "path": "lib.rs", "start_line": 3, "end_line": 3 } }
        });
        let why_resp: Value = serde_json::from_str(&handle_mcp_line(&ctx, &why_req.to_string()).unwrap()).unwrap();
        assert_eq!(why_resp["result"]["isError"], false);
        let why_dto: layr_api::WhyReport =
            serde_json::from_str(why_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(why_dto.origins.len(), 1);
        assert_eq!(why_dto.origins[0].oid, c2_oid);
        assert_eq!(why_dto.origins[0].changes[0].title, "Add gamma helper");
        assert_eq!(why_dto.origins[0].changes[0].basis, layr_api::WhyBasis::ExactCommit);
        assert_eq!(why_dto.origins[0].reviews[0].verdict, "approve");
        assert_eq!(why_dto.origins[0].checks[0].name, "unit");
        assert_eq!(why_dto.origins[0].checks[0].exit_code, Some(0));
        let all_notes: Vec<_> = why_dto
            .origins
            .iter()
            .flat_map(|o| o.notes.iter())
            .chain(why_dto.path_notes.iter())
            .collect();
        assert!(
            all_notes.iter().any(|n| n.tag == "rejected" && n.body.contains("gamma_wip")),
            "expected rejected note from layr_close(reason) in layr_why, got {why_dto:?}"
        );

        // 5. layr_review lists and shows the change
        let rev_req = json!({
            "jsonrpc": "2.0", "id": 14, "method": "tools/call",
            "params": { "name": "layr_review", "arguments": { "id": &ch.id } }
        });
        let rev_resp: Value = serde_json::from_str(&handle_mcp_line(&ctx, &rev_req.to_string()).unwrap()).unwrap();
        assert_eq!(rev_resp["result"]["isError"], false);
        assert!(rev_resp["result"]["content"][0]["text"].as_str().unwrap().contains("LGTM, clean helper"));

        let _ = std::fs::remove_dir_all(&home);
    }
}
