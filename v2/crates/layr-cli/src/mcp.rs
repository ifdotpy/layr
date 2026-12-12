//! Native Model Context Protocol (`MCP`) stdio JSON-RPC 2.0 server (`layr mcp serve`).
//!
//! All 12 advertised tools (plus hidden backward-compat handlers) execute **100% in-process**
//! against `layr-core`, `layr-collab`, `layr-cache`, `layr-run`, and `layr-node` (zero subprocess
//! self-exec overhead; server stdout stays strictly reserved for JSON-RPC 2.0 frames).

use crate::cmd_surface;
use crate::cmd_vcs;
use crate::context::CliCtx;
use anyhow::{anyhow, Result};
use layr_cache::{ActionCache, CacheManager, PlatformKey, RustcActionCache};
use layr_collab::{get_change, list_attachments, list_changes, ChangeStatus};
use layr_core::CommitOptions;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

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
            { "name": "layr_snap", "description": "Commit (`message`, optional `paths`), checkpoint (omit `message`), or save cache (`artifact`).",
              "inputSchema": { "type": "object", "properties": {
                "message": { "type": "string" }, "layer": { "type": "string" }, "paths": { "type": "array", "items": { "type": "string" } },
                "checkpoint": { "type": "boolean" }, "artifact": { "type": "string" }, "cwd": { "type": "string" } } } },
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
                "sandbox": { "type": "boolean" }, "exclusive": { "type": "boolean" },
                "slots": { "type": "integer" }, "no_lease": { "type": "boolean" },
                "command": { "type": "array", "items": { "type": "string" } }, "cwd": { "type": "string" } } } },
            { "name": "layr_land", "description": "Land into target (`message` auto-snaps, `rebase` auto-rebases, `close` removes feature line, `expect` CAS).",
              "inputSchema": { "type": "object", "properties": {
                "rev": { "type": "string" }, "target": { "type": "string" }, "message": { "type": "string" },
                "rebase": { "type": "boolean" }, "close": { "type": "boolean" }, "expect": { "type": "string" },
                "queue": { "type": "boolean" }, "cwd": { "type": "string" } } } }
        ]
    })
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|v| !v.is_empty())
}

fn require_explicit_cwd_in_line(cwd_override: Option<&str>, req_ctx: &CliCtx) -> Result<()> {
    if let Some(raw) = cwd_override {
        if !raw.trim().is_empty() && req_ctx.line.is_none() {
            anyhow::bail!("requested cwd '{raw}' is not inside an active Layr workspace line");
        }
    }
    Ok(())
}

fn parse_range(start_line: Option<usize>, end_line: Option<usize>) -> Result<Option<(usize, usize)>> {
    if start_line == Some(0) {
        anyhow::bail!("parameter `start_line` must be >= 1");
    }
    if end_line == Some(0) {
        anyhow::bail!("parameter `end_line` must be >= 1");
    }
    Ok(match (start_line, end_line) {
        (None, None) => None,
        (Some(s), Some(e)) => Some((s, e)),
        (Some(s), None) => Some((s, s)),
        (None, Some(e)) => Some((1, e)),
    })
}

#[derive(Debug)]
struct InvalidParamsError(String);

impl std::fmt::Display for InvalidParamsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidParamsError {}

fn de_opt_bool<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(d)?.unwrap_or(false))
}

fn de_args<T: for<'de> Deserialize<'de>>(args: &Value) -> Result<T> {
    if !args.is_object() {
        return Err(anyhow::Error::new(InvalidParamsError(
            "tool arguments must be a JSON object".into(),
        )));
    }
    serde_json::from_value(args.clone())
        .map_err(|e| anyhow::Error::new(InvalidParamsError(format!("invalid parameters: {e}"))))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct StatusArgs { path: Option<String> }

#[derive(Deserialize)]
struct WhyArgs {
    path: String,
    #[serde(default)] rev: Option<String>,
    #[serde(default)] layer: Option<String>,
    #[serde(default)] start_line: Option<usize>,
    #[serde(default)] end_line: Option<usize>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ShowArgs {
    rev: Option<String>,
    path: Option<String>,
    log_ref: Option<String>,
    layer: Option<String>,
    start_line: Option<usize>,
    end_line: Option<usize>,
    max_bytes: Option<usize>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ReviewArgs { id: Option<String>, status: Option<String> }

#[derive(Default, Deserialize)]
#[serde(default)]
struct LogArgs {
    revset: Option<String>,
    layer: Option<String>,
    limit: Option<usize>,
    author: Option<String>,
    since: Option<String>,
    until: Option<String>,
    grep: Option<String>,
    path: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DiffArgs {
    rev1: Option<String>,
    rev2: Option<String>,
    layer: Option<String>,
    path: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ForkArgs {
    name: Option<String>,
    from: Option<String>,
    mount: Option<Vec<String>>,
    #[serde(deserialize_with = "de_opt_bool")]
    no_private: bool,
    #[serde(deserialize_with = "de_opt_bool")]
    read_only: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SnapArgs {
    artifact: Option<String>,
    message: Option<String>,
    layer: Option<String>,
    paths: Option<Vec<String>>,
    #[serde(deserialize_with = "de_opt_bool")]
    checkpoint: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct UndoArgs {
    reason: Option<String>,
    checkpoint: Option<u32>,
    #[serde(deserialize_with = "de_opt_bool")]
    log: bool,
    expected_op_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RunArgs {
    command: Vec<String>,
    #[serde(deserialize_with = "de_opt_bool")]
    exclusive: bool,
    #[serde(deserialize_with = "de_opt_bool")]
    no_lease: bool,
    #[serde(deserialize_with = "de_opt_bool")]
    sandbox: bool,
    slots: Option<usize>,
    memo: Option<String>,
    check: Option<String>,
    on_peer: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct LandArgs {
    rev: Option<String>,
    target: Option<String>,
    message: Option<String>,
    expect: Option<String>,
    #[serde(deserialize_with = "de_opt_bool")]
    queue: bool,
    #[serde(deserialize_with = "de_opt_bool")]
    rebase: bool,
    #[serde(deserialize_with = "de_opt_bool")]
    close: bool,
}

#[derive(Deserialize)]
struct CloseArgs {
    name: String,
    #[serde(default, deserialize_with = "de_opt_bool")]
    force: bool,
    #[serde(default)]
    reason: Option<String>,
}

/// Dispatch all MCP tools in-process (zero subprocess fork/exec, typed `layr-api` JSON).
enum InProcessDispatch {
    Handled(Result<String>),
    InvalidParams(String),
}

fn dispatch_in_process(ctx: &CliCtx, name: &str, args: &Value) -> InProcessDispatch {
    if !args.is_object() {
        return InProcessDispatch::InvalidParams("tool arguments must be a JSON object".into());
    }
    let cwd_override = match args.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => (!s.is_empty()).then_some(s.as_str()),
        Some(_) => {
            return InProcessDispatch::InvalidParams("parameter `cwd` must be a string".into());
        }
    };
    let req_ctx = match ctx.for_cwd(cwd_override, true) {
        Ok(c) => c,
        Err(e) => return InProcessDispatch::Handled(Err(e)),
    };

    let run = || -> Result<String> {
        match name {
            "layr_status" => {
                let a: StatusArgs = de_args(args)?;
                if let Some(path) = non_empty(a.path) {
                    let repo = req_ctx.open_repo()?;
                    let line = req_ctx.active_line();
                    if let Some(norm) = cmd_vcs::resolve_cli_repo_path(&req_ctx, &repo, &line, &path)? {
                        return Ok(serde_json::to_string(&cmd_vcs::query_who_else(&req_ctx, &norm)?)?);
                    }
                }
                Ok(serde_json::to_string(&cmd_vcs::query_status(&req_ctx)?.1)?)
            }
            "layr_why" | "layr_blame" => {
                let a: WhyArgs = de_args(args)?;
                if a.path.is_empty() {
                    anyhow::bail!("missing required parameter `path`");
                }
                let range = parse_range(a.start_line, a.end_line)?;
                let rev = non_empty(a.rev);
                let layer = non_empty(a.layer);
                if name == "layr_why" {
                    let rep = cmd_vcs::query_why(&req_ctx, rev.as_deref().unwrap_or("@"), &a.path, layer.as_deref(), range)?;
                    Ok(serde_json::to_string(&rep)?)
                } else {
                    let rep = cmd_vcs::query_blame_at(&req_ctx, rev.as_deref(), &a.path, layer.as_deref(), range)?;
                    Ok(serde_json::to_string(&rep)?)
                }
            }
            "layr_show" => {
                let a: ShowArgs = de_args(args)?;
                let rev = non_empty(a.rev).unwrap_or_else(|| "@".to_string());
                let path = non_empty(a.path);
                let layer = non_empty(a.layer);
                let max_bytes = a.max_bytes.unwrap_or(65_536);
                let range = parse_range(a.start_line, a.end_line)?;
                if let Some(blob_hex) = non_empty(a.log_ref) {
                    let repo = req_ctx.open_repo()?;
                    let bytes = repo.pool.get_blob(&layr_objects::ObjectId::from_hex(&blob_hex)?)?;
                    let text = String::from_utf8_lossy(&bytes);
                    let (content, total_lines, truncated) = slice_text_lines(&text, range, max_bytes);
                    return Ok(serde_json::to_string(&json!({
                        "log_ref": blob_hex, "total_lines": total_lines, "truncated": truncated, "content": content,
                    }))?);
                }
                let file_target = path
                    .as_deref()
                    .map(|p| (rev.as_str(), p))
                    .or_else(|| rev.split_once(':').map(|(r, p)| (if r.is_empty() { "@" } else { r }, p)));
                if let Some((rev_expr, p)) = file_target {
                    let mut dto = cmd_vcs::query_show_file(&req_ctx, rev_expr, p, layer.as_deref())?.into_dto();
                    if matches!(dto.encoding, layr_api::FileEncoding::Utf8) {
                        if range.is_some() || dto.content.len() > max_bytes {
                            let (sliced, _, trunc) = slice_text_lines(&dto.content, range, max_bytes);
                            dto.content = sliced;
                            dto.truncated = trunc || range.is_some();
                        }
                    } else if dto.content.len() > max_bytes {
                        dto.content.truncate((max_bytes / 4) * 4);
                        dto.truncated = true;
                    }
                    return Ok(serde_json::to_string(&dto)?);
                }
                let repo = req_ctx.open_repo()?;
                let line = req_ctx.active_line();
                let oid = repo.resolve_exact_rev(Some(&line), layer.as_deref().unwrap_or("main"), &rev)?;
                let c = repo.get_commit(&oid)?.ok_or_else(|| anyhow!("commit {oid} not found"))?;
                let changed_files = match repo.commit_changed_paths(&c)? {
                    Some(paths) => paths,
                    None => repo.read_commit_files(&c).map(|m| m.into_keys().collect()).unwrap_or_default(),
                };
                let atts = list_attachments(&repo, Some("commit"), Some(&c.oid), None).unwrap_or_default();
                Ok(serde_json::to_string(&json!({
                    "commit": c, "changed_files": changed_files, "attachments": cmd_vcs::compact_attachments_json(&atts),
                }))?)
            }
            "layr_sys_stats" => {
                let repo = req_ctx.open_repo()?;
                Ok(serde_json::to_string(&json!({
                    "api_major": layr_api::API_MAJOR, "release": layr_api::RELEASE,
                    "caches": CacheManager::stats(&repo)?,
                    "action_cache": ActionCache::stats(&repo.db)?,
                    "rustc_cache": RustcActionCache::stats(&repo.db)?,
                }))?)
            }
            "layr_review" => {
                let a: ReviewArgs = de_args(args)?;
                let repo = req_ctx.open_repo()?;
                if let Some(cid) = non_empty(a.id) {
                    let ch = get_change(&repo, &cid)?.ok_or_else(|| anyhow!("change '{cid}' not found"))?;
                    let mut atts = list_attachments(&repo, Some("change"), Some(&ch.id), None)?;
                    if ch.change_id != ch.id {
                        for extra in list_attachments(&repo, Some("change"), Some(&ch.change_id), None)? {
                            if !atts.iter().any(|x| x.id == extra.id) {
                                atts.push(extra);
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
                Ok(serde_json::to_string(&list_changes(&repo, non_empty(a.status).as_deref().map(ChangeStatus::from_str))?)?)
            }
            "layr_log" => {
                let a: LogArgs = de_args(args)?;
                let filter = cmd_vcs::LogFilter {
                    author: non_empty(a.author),
                    since: non_empty(a.since),
                    until: non_empty(a.until),
                    grep: non_empty(a.grep),
                    paths: non_empty(a.path).into_iter().collect(),
                };
                let commits = cmd_vcs::query_log(
                    &req_ctx,
                    non_empty(a.revset).as_deref(),
                    non_empty(a.layer).as_deref().unwrap_or("main"),
                    a.limit.unwrap_or(15),
                    &filter,
                )?;
                let compact: Vec<Value> = commits
                    .into_iter()
                    .map(|c| {
                        let subj = c.message.lines().next().unwrap_or("").trim().to_string();
                        let mut row = json!({ "oid": c.oid, "subject": subj, "author": c.author, "timestamp": c.timestamp });
                        if c.has_conflicts {
                            row["has_conflicts"] = Value::Bool(true);
                        }
                        row
                    })
                    .collect();
                Ok(serde_json::to_string(&compact)?)
            }
            "layr_diff" => {
                let a: DiffArgs = de_args(args)?;
                let paths: Vec<String> = non_empty(a.path).into_iter().collect();
                cmd_vcs::query_diff(
                    &req_ctx,
                    non_empty(a.rev1).as_deref(),
                    non_empty(a.rev2).as_deref(),
                    non_empty(a.layer).as_deref(),
                    &paths,
                )
            }
            "layr_fork" => {
                let a: ForkArgs = de_args(args)?;
                let repo = req_ctx.open_repo()?;
                let Some(line_name) = non_empty(a.name) else {
                    let lines: Vec<Value> = repo
                        .list_lines()?
                        .into_iter()
                        .map(|l| json!({
                            "name": l.name,
                            "head": l.layer_heads.get("main").map(|h| layr_core::short_oid(h)),
                            "mount_kind": l.mount_kind,
                            "dirty_count": l.dirty_paths.len(),
                            "unlanded_count": l.unlanded_paths.len(),
                            "path": l.path,
                        }))
                        .collect();
                    return Ok(serde_json::to_string(&lines)?);
                };
                let line = cmd_vcs::create_line_with_policy(
                    &req_ctx, line_name, non_empty(a.from), None, a.no_private, a.read_only, Vec::new(), Vec::new(),
                )?;
                if let Some(mounts) = a.mount {
                    let head = line.layer_heads.get("main").map(String::as_str).unwrap_or("");
                    let cfg = layr_core::RepoConfig::load(std::path::Path::new(&line.path)).unwrap_or_default();
                    for cname in mounts {
                        if cname == "all" {
                            for decl in cfg.caches.values() {
                                let _ = CacheManager::materialize_into_line(&repo, &line.name, decl, head);
                            }
                        } else if let Some(decl) = cfg.caches.get(&cname) {
                            let _ = CacheManager::materialize_into_line(&repo, &line.name, decl, head);
                        }
                    }
                }
                Ok(serde_json::to_string(&json!({
                    "name": line.name, "path": line.path, "mount_kind": line.mount_kind, "layer_heads": line.layer_heads,
                }))?)
            }
            "layr_snap" => {
                require_explicit_cwd_in_line(cwd_override, &req_ctx)?;
                let a: SnapArgs = de_args(args)?;
                let repo = req_ctx.open_repo()?;
                let line = req_ctx.active_line();
                if let Some(artifact) = non_empty(a.artifact) {
                    let line_rec = repo.get_line(&line)?.ok_or_else(|| anyhow!("line '{line}' not found"))?;
                    let head = line_rec.layer_heads.get("main").ok_or_else(|| anyhow!("line '{line}' has no commits"))?;
                    let cfg = layr_core::RepoConfig::load(std::path::Path::new(&line_rec.path)).unwrap_or_default();
                    let decl = cfg.caches.get(&artifact).ok_or_else(|| anyhow!("cache '{artifact}' not declared in layr.toml"))?;
                    let dir = PathBuf::from(&line_rec.path).join(&decl.path);
                    let entry = CacheManager::save_cache(&repo, head, &artifact, &dir, &decl.adapter, &PlatformKey::for_adapter(&decl.adapter))?;
                    return Ok(serde_json::to_string(&entry)?);
                }
                let message = non_empty(a.message);
                let layer = non_empty(a.layer);
                let mut paths = Vec::new();
                if let Some(raw_paths) = a.paths {
                    if raw_paths.is_empty() {
                        anyhow::bail!("parameter `paths` cannot be empty (omit `paths` to snapshot all changes)");
                    }
                    for p in raw_paths {
                        if p.trim().is_empty() {
                            anyhow::bail!("parameter `paths` cannot contain blank entries");
                        }
                        if let Some(norm) = cmd_vcs::resolve_cli_repo_path(&req_ctx, &repo, &line, &p)? {
                            paths.push(norm);
                        }
                    }
                }
                if a.checkpoint || (message.is_none() && layer.is_none() && paths.is_empty()) {
                    return Ok(serde_json::to_string(&cmd_vcs::execute_checkpoint_save(&req_ctx, message)?)?);
                }
                let msg = message.ok_or_else(|| anyhow!("missing `message` for snapshot"))?;
                let commits = cmd_vcs::execute_commit_and_sync(
                    &req_ctx,
                    &repo,
                    &line,
                    CommitOptions { message: msg, layer, paths, ..Default::default() },
                )?;
                Ok(serde_json::to_string(&commits)?)
            }
            "layr_undo" => {
                require_explicit_cwd_in_line(cwd_override, &req_ctx)?;
                let a: UndoArgs = de_args(args)?;
                let repo = req_ctx.open_repo()?;
                let reason = non_empty(a.reason);
                if let Some(ep) = a.checkpoint {
                    let active = req_ctx.active_line();
                    let note_ctx = reason.map(|r| {
                        let paths = cmd_surface::collect_line_touched_paths(&repo, &active);
                        let head = repo.get_line(&active).ok().flatten().and_then(|l| l.layer_heads.get("main").cloned());
                        (head, paths, r)
                    });
                    let val = cmd_vcs::execute_checkpoint_rollback(&req_ctx, Some(ep))?;
                    if let Some((head, paths, r)) = note_ctx && !paths.is_empty() {
                        let _ = cmd_surface::record_rejected_note(&repo, head.as_deref(), &r, &paths);
                    }
                    return Ok(serde_json::to_string(&val)?);
                }
                if a.log {
                    return Ok(serde_json::to_string(&repo.op_log(50)?)?);
                }
                let expected_op = match a.expected_op_id {
                    None => {
                        let active = req_ctx.active_line();
                        let Some((op_id, summary, sole_owner)) = repo.latest_op_sole_owner_line()? else {
                            anyhow::bail!("nothing to undo (op_log is empty)");
                        };
                        match sole_owner {
                            Some(owner) if owner == active => Some(op_id),
                            Some(owner) => anyhow::bail!(
                                "refusing unguarded undo from line '{active}': latest op '{op_id}' ({summary}) belongs to line '{owner}'; pass expected_op_id to confirm"
                            ),
                            None => anyhow::bail!(
                                "refusing unguarded undo from line '{active}': latest op '{op_id}' ({summary}) affects multiple lines or shared refs; pass expected_op_id to confirm"
                            ),
                        }
                    }
                    Some(s) if s.trim().is_empty() => anyhow::bail!("parameter `expected_op_id` cannot be empty"),
                    Some(s) => Some(s),
                };
                let pre_heads = reason.as_ref().map(|_| cmd_surface::snapshot_all_line_main_heads(&repo));
                let undone = cmd_vcs::undo_with_fuse_sync(&req_ctx, &repo, expected_op.as_deref())?;
                if let (Some(r), Some(pre)) = (&reason, &pre_heads) {
                    let (target_oid, paths) = cmd_surface::diff_undone_line_heads(&repo, pre);
                    let fallback = target_oid.is_none().then(|| {
                        repo.get_line(&req_ctx.active_line()).ok().flatten().and_then(|l| l.layer_heads.get("main").cloned())
                    }).flatten();
                    let _ = cmd_surface::record_rejected_note(&repo, target_oid.as_deref().or(fallback.as_deref()), r, &paths);
                }
                Ok(serde_json::to_string(&undone)?)
            }
            "layr_run" => {
                require_explicit_cwd_in_line(cwd_override, &req_ctx)?;
                let a: RunArgs = de_args(args)?;
                if a.slots == Some(0) {
                    anyhow::bail!("parameter `slots` must be >= 1");
                }
                let lease_mode = layr_run::resolve_lease_mode(a.exclusive, a.slots, a.no_lease)?;
                if let Some(memo_name) = non_empty(a.memo) {
                    if a.sandbox {
                        anyhow::bail!("`memo` cannot be combined with `sandbox: true`");
                    }
                    if non_empty(a.on_peer).is_some() {
                        anyhow::bail!("`memo` cannot be combined with `on_peer`");
                    }
                    if non_empty(a.check).is_some() {
                        anyhow::bail!("`memo` cannot be combined with `check`");
                    }
                    let lease = layr_run::MachineLease::acquire(&req_ctx.home, lease_mode)?;
                    let extra_env = lease.ticket_id().map(|t| (layr_run::LEASE_TICKET_ENV.to_string(), t.to_string())).into_iter().collect();
                    let rep = layr_node::run_memoized(&req_ctx.home, &layr_node::MemoRunSpec {
                        project: req_ctx.project.clone().unwrap_or_else(|| "default".to_string()),
                        name: memo_name, workspace: req_ctx.cwd.clone(), command: a.command,
                        env_keys: Vec::new(), exclude_prefixes: vec![".git".to_string()],
                        remote_url: None, cache_failures: false, no_cache: false, extra_inputs: Vec::new(), extra_env,
                    })?;
                    return Ok(serde_json::to_string(&rep)?);
                }
                let repo = req_ctx.open_repo()?;
                let res = layr_run::run_workspace(&repo, layr_run::RunSpec {
                    rev: "@".to_string(),
                    line_context: Some(req_ctx.active_line()),
                    check_name: non_empty(a.check),
                    command: a.command,
                    on_peer: non_empty(a.on_peer),
                    sandbox: layr_run::SandboxPolicy { enabled: a.sandbox, ..Default::default() },
                    lease: lease_mode,
                    ..Default::default()
                })?;
                Ok(serde_json::to_string(&cmd_surface::build_run_digest(
                    &repo, Some(res.commit_oid), res.exit_code, res.duration_ms,
                    res.skipped_unchanged, res.reused_from_commit, &res.stdout, &res.stderr,
                ))?)
            }
            "layr_land" => {
                require_explicit_cwd_in_line(cwd_override, &req_ctx)?;
                let a: LandArgs = de_args(args)?;
                let extra = cmd_vcs::LandExtra { message: non_empty(a.message), rebase: a.rebase, close: a.close };
                match cmd_vcs::execute_land(&req_ctx, non_empty(a.rev), a.queue, non_empty(a.target), None, a.expect, extra)? {
                    cmd_vcs::LandOutcome::Queued(ch) => Ok(serde_json::to_string(&ch)?),
                    cmd_vcs::LandOutcome::Merged { result, .. } => Ok(serde_json::to_string(&result)?),
                }
            }
            "layr_close" => {
                let a: CloseArgs = de_args(args)?;
                if a.name.is_empty() {
                    anyhow::bail!("missing required parameter `name`");
                }
                let reason = non_empty(a.reason);
                let repo = req_ctx.open_repo()?;
                let note_ctx = reason.as_ref().map(|r| {
                    let paths = cmd_surface::collect_line_touched_paths(&repo, &a.name);
                    let head = repo.get_line(&a.name).ok().flatten().and_then(|l| l.layer_heads.get("main").cloned());
                    (head, paths, r.clone())
                });
                cmd_vcs::close_line_checked(&req_ctx, &repo, &a.name, a.force)?;
                let note_warning = note_ctx
                    .filter(|(_, paths, _)| !paths.is_empty())
                    .and_then(|(head, paths, r)| {
                        cmd_surface::record_rejected_note(&repo, head.as_deref(), &r, &paths)
                            .err()
                            .map(|e| format!("line closed, but failed to record reason note: {e}"))
                    });
                Ok(serde_json::to_string(&json!({
                    "closed": a.name, "force": a.force, "reason": reason, "warning": note_warning,
                }))?)
            }
            other => anyhow::bail!("unknown MCP tool '{other}'"),
        }
    };

    if matches!(name, "layr_why" | "layr_blame") && args.get("path").and_then(Value::as_str).is_none_or(str::is_empty) {
        return InProcessDispatch::InvalidParams("missing required parameter `path`".into());
    }
    if name == "layr_close" && args.get("name").and_then(Value::as_str).is_none_or(str::is_empty) {
        return InProcessDispatch::InvalidParams("missing required parameter `name`".into());
    }
    if !matches!(
        name,
        "layr_status" | "layr_why" | "layr_blame" | "layr_show" | "layr_sys_stats"
            | "layr_review" | "layr_log" | "layr_diff" | "layr_fork" | "layr_snap"
            | "layr_undo" | "layr_run" | "layr_land" | "layr_close"
    ) {
        return InProcessDispatch::InvalidParams(format!("unknown MCP tool '{name}'"));
    }
    match run() {
        Ok(out) => InProcessDispatch::Handled(Ok(out)),
        Err(e) => match e.downcast_ref::<InvalidParamsError>() {
            Some(ip) => InProcessDispatch::InvalidParams(ip.0.clone()),
            None => InProcessDispatch::Handled(Err(e)),
        },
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

    // Notifications (any JSON-RPC 2.0 request with no `id`) receive no response.
    if req.id.is_none() {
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
            let arguments = match req.params.get("arguments") {
                None => json!({}),
                Some(v @ Value::Object(_)) => v.clone(),
                Some(_) => {
                    let resp = JsonRpcResp {
                        jsonrpc: "2.0",
                        id: req.id,
                        result: None,
                        error: Some(json!({
                            "code": -32602,
                            "message": "tool arguments must be a JSON object",
                        })),
                    };
                    return serde_json::to_string(&resp).ok();
                }
            };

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
    fn mcp_in_process_write_tools_fork_snap_run_land_and_undo() {
        let home = std::env::temp_dir().join(format!(
            "layr2-mcp-write-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let repo = Repo::init(&home, "wproj").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        std::fs::write(main_dir.join("a.txt"), "v1\n").unwrap();
        repo.commit("main", CommitOptions { message: "init".into(), ..Default::default() }).unwrap();

        let ctx = CliCtx {
            home: home.clone(),
            project: Some("wproj".into()),
            line: Some("main".into()),
            explicit_project: None,
            explicit_line: None,
            json: true,
            cwd: main_dir.clone(),
        };

        // 1. Fork in-process
        let fk: Value = serde_json::from_str(
            &handle_mcp_line(&ctx, r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"layr_fork","arguments":{"name":"f1","from":"main"}}}"#).unwrap()
        ).unwrap();
        assert_eq!(fk["result"]["isError"], false);
        let f1_dir = home.join("projects/wproj/lines/f1");
        assert!(f1_dir.is_dir());

        // 2. Reject empty `expect: ""` on `layr_land`
        let bad_land: Value = serde_json::from_str(
            &handle_mcp_line(&ctx, &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"layr_land","arguments":{"expect":"","cwd":f1_dir}}}).to_string()).unwrap()
        ).unwrap();
        assert_eq!(bad_land["result"]["isError"], true);

        // 3. Edit + composite `layr_land` with `message` + `rebase` + `close` in 1 call!
        std::fs::write(f1_dir.join("a.txt"), "v2\n").unwrap();
        let landed: Value = serde_json::from_str(
            &handle_mcp_line(&ctx, &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"layr_land","arguments":{"message":"feat: v2","rebase":true,"close":true,"cwd":f1_dir}}}).to_string()).unwrap()
        ).unwrap();
        assert_eq!(landed["result"]["isError"], false, "land failed: {landed}");
        assert_eq!(std::fs::read_to_string(main_dir.join("a.txt")).unwrap(), "v2\n");
        assert!(!f1_dir.exists(), "feature line f1 must be closed by layr_land(close=true)");

        // 4. `layr_run` non-zero command returns structured RunDigest with `isError: false`
        let run_resp: Value = serde_json::from_str(
            &handle_mcp_line(&ctx, &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"layr_run","arguments":{"command":["sh","-c","echo fail-msg; exit 7"],"cwd":main_dir}}}).to_string()).unwrap()
        ).unwrap();
        assert_eq!(run_resp["result"]["isError"], false);
        let digest: layr_api::RunDigest = serde_json::from_str(run_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(digest.exit_code, 7);

        let _ = std::fs::remove_dir_all(&home);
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

        // 6. Array arguments are rejected with JSON-RPC InvalidParams (-32602) without mutating state,
        //    and explicit `null` for optional booleans is treated as false.
        let arr_req = json!({
            "jsonrpc": "2.0", "id": 15, "method": "tools/call",
            "params": { "name": "layr_fork", "arguments": ["should-not-create"] }
        });
        let arr_resp: Value = serde_json::from_str(&handle_mcp_line(&ctx, &arr_req.to_string()).unwrap()).unwrap();
        assert_eq!(arr_resp["error"]["code"], -32602);
        assert!(repo.get_line("should-not-create").unwrap().is_none());

        let null_bool_req = json!({
            "jsonrpc": "2.0", "id": 16, "method": "tools/call",
            "params": { "name": "layr_undo", "arguments": { "log": null, "checkpoint": null } }
        });
        let null_bool_resp: Value = serde_json::from_str(&handle_mcp_line(&ctx, &null_bool_req.to_string()).unwrap()).unwrap();
        assert!(null_bool_resp.get("error").is_none());

        // 7. Explicit `arguments: null`, non-string `cwd`, and wrong parameter types return -32602.
        for (id, params) in [
            (17, json!({ "name": "layr_undo", "arguments": null })),
            (18, json!({ "name": "layr_status", "arguments": { "cwd": 123 } })),
            (19, json!({ "name": "layr_log", "arguments": { "limit": "not-a-number" } })),
        ] {
            let r = json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params });
            let resp: Value = serde_json::from_str(&handle_mcp_line(&ctx, &r.to_string()).unwrap()).unwrap();
            assert_eq!(resp["error"]["code"], -32602, "expected -32602 for {params}: {resp}");
        }

        // 8. layr_run rejects `memo` combined with `sandbox: true`.
        let memo_sb = json!({
            "jsonrpc": "2.0", "id": 20, "method": "tools/call",
            "params": { "name": "layr_run", "arguments": { "cwd": main_dir.to_string_lossy(), "memo": "build", "sandbox": true, "command": ["true"] } }
        });
        let memo_sb_resp: Value = serde_json::from_str(&handle_mcp_line(&ctx, &memo_sb.to_string()).unwrap()).unwrap();
        assert_eq!(memo_sb_resp["result"]["isError"], true);
        assert!(memo_sb_resp["result"]["content"][0]["text"].as_str().unwrap().contains("sandbox"));

        let _ = std::fs::remove_dir_all(&home);
    }
}
