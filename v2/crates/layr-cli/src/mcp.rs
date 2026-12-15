//! Native Model Context Protocol (`MCP`) stdio JSON-RPC 2.0 server (`layr mcp serve`).
//!
//! All requests are dispatched in process. Only a detached background attempt
//! outlives the session and gets its own worker.

use crate::cmd_surface;
use crate::cmd_vcs;
use crate::context::CliCtx;
use anyhow::{anyhow, Result};
use layr_cache::{ActionCache, CacheManager, RustcActionCache};
use layr_collab::{get_change, list_attachments, list_changes, ChangeStatus};
use layr_core::CommitOptions;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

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

const MCP_INSTRUCTIONS: &str = "Start with layr_status and follow next[]. Use layr_why for history and overlaps. Check edits with layr_run(work=true). Preview before landing.";

static TOOLS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    json!({
        "tools": [
            { "name": "layr_status", "description": "Status, next steps and overlaps.",
              "inputSchema": { "type": "object", "properties": { "path": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_why", "description": "Line origins, reviews, checks and sibling edits.",
              "inputSchema": { "type": "object", "required": ["path"], "properties": {
                "path": { "type": "string" }, "rev": { "type": "string" }, "start_line": { "type": "integer" },
                "end_line": { "type": "integer" }, "layer": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_blame", "description": "Compact deduplicated line blame (use start_line/end_line).",
              "inputSchema": { "type": "object", "required": ["path"], "properties": {
                "path": { "type": "string" }, "rev": { "type": "string" }, "start_line": { "type": "integer" },
                "end_line": { "type": "integer" }, "layer": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_show", "description": "Read a file, log_ref or commit.",
              "inputSchema": { "type": "object", "properties": {
                "rev": { "type": "string" }, "path": { "type": "string" }, "log_ref": { "type": "string" },
                "start_line": { "type": "integer" }, "end_line": { "type": "integer" }, "max_bytes": { "type": "integer" },
                "layer": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_review", "description": "List changes or inspect one by id.",
              "inputSchema": { "type": "object", "properties": { "id": { "type": "string" }, "status": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_fork", "description": "Fork from a revision, run:<id> or live from_line. Omit name to list.",
              "inputSchema": { "type": "object", "properties": {
                "name": { "type": "string" }, "from": { "type": "string" }, "from_line": { "type": "string" }, "mount": { "type": "array", "items": { "type": "string" } },
                "no_private": { "type": "boolean" }, "read_only": { "type": "boolean" }, "cwd": { "type": "string" } } } },
            { "name": "layr_close", "description": "Drop workspace. force discards edits, reason records why.",
              "inputSchema": { "type": "object", "required": ["name"], "properties": {
                "name": { "type": "string" }, "force": { "type": "boolean" }, "reason": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_snap", "description": "Commit with message (amend to rewrite tip), checkpoint without, or save artifact.",
              "inputSchema": { "type": "object", "properties": {
                "message": { "type": "string" }, "layer": { "type": "string" }, "paths": { "type": "array", "items": { "type": "string" } },
                "amend": { "type": "boolean" }, "checkpoint": { "type": "boolean" }, "artifact": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_undo", "description": "Undo with expected_op_id, list log or restore checkpoint.",
              "inputSchema": { "type": "object", "properties": {
                "log": { "type": "boolean" }, "checkpoint": { "type": "integer" }, "expected_op_id": { "type": "string" },
                "reason": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_diff", "description": "Use path or start with stat. Expand compact ranges via hunk ID.N with the same filters.",
              "inputSchema": { "type": "object", "properties": {
                "rev1": { "type": "string" }, "rev2": { "type": "string" }, "path": { "type": "string" },
                "compact": { "type": "boolean" }, "hunk": { "type": "string" }, "full": { "type": "boolean" }, "stat": { "type": "boolean" },
                "layer": { "type": "string" }, "cwd": { "type": "string" } } } },
            { "name": "layr_log", "description": "Filtered commit log (supports pickaxe substring).",
              "inputSchema": { "type": "object", "properties": {
                "revset": { "type": "string" }, "author": { "type": "string" }, "since": { "type": "string" },
                "until": { "type": "string" }, "grep": { "type": "string" }, "pickaxe": { "type": "string" }, "path": { "type": "string" },
                "layer": { "type": "string" }, "limit": { "type": "integer" }, "cwd": { "type": "string" } } } },
            { "name": "layr_run", "description": "Check edits with work. bg returns id. Read by id and cursor. compare REV/id. minimize substr. bisect GOOD..BAD.",
              "inputSchema": { "type": "object", "properties": {
                "bg": { "type": "boolean" }, "id": { "type": "string" }, "wait": { "type": "boolean" },
                "cursor": { "type": "integer" }, "cancel": { "type": "boolean" },
                "artifact": { "type": "string" }, "compare": { "type": "string" },
                "minimize": { "type": "string" }, "bisect": { "type": "string" }, "no_private": { "type": "boolean" },
                "rev": { "type": "string" }, "work": { "type": "boolean" }, "check": { "type": "string" }, "memo": { "type": "string" }, "on_peer": { "type": "string" },
                "sandbox": { "type": "boolean" }, "exclusive": { "type": "boolean" },
                "slots": { "type": "integer" }, "no_lease": { "type": "boolean" },
                "command": { "type": "array", "items": { "type": "string" } }, "cwd": { "type": "string" } } } },
            { "name": "layr_land", "description": "Land with expect CAS. message snaps, rebase rebases, close drops source.",
              "inputSchema": { "type": "object", "properties": {
                "rev": { "type": "string" }, "target": { "type": "string" }, "message": { "type": "string" },
                "preview": { "type": "boolean" }, "rebase": { "type": "boolean" }, "close": { "type": "boolean" }, "expect": { "type": "string" },
                "queue": { "type": "boolean" }, "cwd": { "type": "string" } } } },
            { "name": "layr_sys_stats", "description": "Cache and action-cache storage stats.",
              "inputSchema": { "type": "object", "properties": { "cwd": { "type": "string" } } } }
        ]
    })
});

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

fn de_args<T: for<'de> Deserialize<'de>>(args: &Value) -> Result<T> {
    T::deserialize(args)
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
    pickaxe: Option<String>,
    path: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SnapArgs {
    artifact: Option<String>,
    message: Option<String>,
    layer: Option<String>,
    paths: Option<Vec<String>>,
    amend: bool,
    checkpoint: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct UndoArgs {
    reason: Option<String>,
    checkpoint: Option<u32>,
    log: bool,
    expected_op_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct LandArgs {
    preview: bool,
    rev: Option<String>,
    target: Option<String>,
    message: Option<String>,
    expect: Option<String>,
    queue: bool,
    rebase: bool,
    close: bool,
}

#[derive(Deserialize)]
struct CloseArgs {
    name: String,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    reason: Option<String>,
}

/// Dispatch all MCP tools in-process (zero subprocess fork/exec, typed `layr-api` JSON).
enum InProcessDispatch {
    Handled(Result<String>),
    InvalidParams(String),
}

fn dispatch_in_process(ctx: &CliCtx, name: &str, mut arguments: Value) -> InProcessDispatch {
    let Some(fields) = arguments.as_object_mut() else {
        return InProcessDispatch::InvalidParams("tool arguments must be a JSON object".into());
    };
    // Only the advertised subset reaches the shared CLI types, including flattened fields.
    let Some(tool) = TOOLS["tools"].as_array().unwrap().iter().find(|t| t["name"] == name) else {
        return InProcessDispatch::InvalidParams(format!("unknown MCP tool '{name}'"));
    };
    for key in fields.keys() {
        if key != "cwd" && tool["inputSchema"]["properties"].get(key).is_none() {
            return InProcessDispatch::InvalidParams(format!("unknown parameter `{key}` for {name}"));
        }
    }
    // Older MCP clients send null for omitted optional booleans and mounts.
    fields.retain(|key, value| !value.is_null() || !(key == "mount" ||
        tool["inputSchema"]["properties"][key]["type"] == "boolean"));
    let args = &arguments;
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
                    let mut commits = serde_json::Map::new();
                    let lines: Vec<Value> = rep.rows.into_iter().map(|r| {
                        let short = if r.oid == "unknown" { r.oid.clone() } else { layr_core::short_oid(&r.oid).to_string() };
                        let key = if commits.get(&short).is_some_and(|v| v["oid"] != r.oid) { r.oid.clone() } else { short };
                        commits.entry(key.clone()).or_insert_with(|| json!({ "oid": r.oid, "author": r.author }));
                        let mut row = json!({ "line": r.line, "oid": key, "text": r.text });
                        if r.unresolved { row["unresolved"] = Value::Bool(true); }
                        row
                    }).collect();
                    let mut out = json!({ "oid": rep.oid, "layer": rep.layer, "path": rep.path, "commits": commits, "lines": lines });
                    if let Some(reason) = rep.truncated_reason { out["truncated_reason"] = Value::String(reason); }
                    Ok(serde_json::to_string(&out)?)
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
                    pickaxe: non_empty(a.pickaxe),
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
            "layr_diff" => de_args::<cmd_vcs::DiffArgs>(args)?.render(&req_ctx, true),
            "layr_fork" => {
                let a: cmd_surface::ForkOptions = de_args(args)?;
                a.validate()?;
                let repo = req_ctx.open_repo()?;
                if a.name.is_none() {
                    if a.from.is_some() || !a.mount.is_empty() || a.read_only || a.no_private {
                        anyhow::bail!("fork options require a workspace name");
                    }
                    let lines: Vec<Value> = repo
                        .line_summaries()?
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
                let created = a.create(&repo)?;
                let line = created.line;
                let mut summary = json!({
                    "name": line.name, "path": line.path, "mount_kind": line.mount_kind, "layer_heads": line.layer_heads,
                });
                if !created.caches.is_empty() { summary["caches"] = json!(created.caches); }
                Ok(serde_json::to_string(&summary)?)
            }
            "layr_snap" => {
                require_explicit_cwd_in_line(cwd_override, &req_ctx)?;
                let a: SnapArgs = de_args(args)?;
                let repo = req_ctx.open_repo()?;
                let line = req_ctx.active_line();
                if let Some(artifact) = non_empty(a.artifact) {
                    if a.amend { anyhow::bail!("cannot combine `amend` with `artifact`"); }
                    let line_rec = repo.get_line(&line)?.ok_or_else(|| anyhow!("line '{line}' not found"))?;
                    let head = line_rec.layer_heads.get("main").ok_or_else(|| anyhow!("line '{line}' has no commits"))?;
                    let cfg = repo.load_effective_config(Some(std::path::Path::new(&line_rec.path)))?;
                    let decl = cfg.caches.get(&artifact).ok_or_else(|| anyhow!("cache '{artifact}' not declared in layr.toml"))?;
                    let root = std::path::Path::new(&line_rec.path);
                    crate::cmd_collab::check_cache_source(&repo, root, Some(&line), &cfg, Some(&artifact))?;
                    let platform = layr_cache::PlatformKey::for_workspace(&decl.adapter, root);
                    let entry = CacheManager::save_declared(&repo, root, Some(&line), head, &artifact, decl, &platform)?;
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
                if a.checkpoint || (!a.amend && message.is_none() && layer.is_none() && paths.is_empty()) {
                    if a.amend { anyhow::bail!("cannot combine `amend` with `checkpoint`"); }
                    return Ok(serde_json::to_string(&cmd_vcs::execute_checkpoint_save(&req_ctx, message)?)?);
                }
                let msg = match message {
                    Some(m) => m,
                    None if a.amend => {
                        let lname = layer.as_deref().unwrap_or("main");
                        let head = repo.resolve_single_rev(Some(&line), lname, "@")?
                            .ok_or_else(|| anyhow!("cannot amend: line '{line}' has no commit on layer '{lname}'"))?;
                        repo.get_commit(&head)?.map(|c| c.message)
                            .ok_or_else(|| anyhow!("cannot amend: commit {head} not found"))?
                    }
                    None => anyhow::bail!("missing `message` for snapshot"),
                };
                let commits = cmd_vcs::execute_commit_and_sync(
                    &req_ctx,
                    &repo,
                    &line,
                    CommitOptions { message: msg, layer, paths, amend: a.amend, ..Default::default() },
                )?;
                Ok(serde_json::to_string(&commits)?)
            }
            "layr_undo" => {
                require_explicit_cwd_in_line(cwd_override, &req_ctx)?;
                let a: UndoArgs = de_args(args)?;
                let repo = req_ctx.open_repo()?;
                let reason = non_empty(a.reason);
                if let Some(ep) = a.checkpoint {
                    let (val, _) = cmd_vcs::discard(&repo, &req_ctx.active_line(), reason.as_deref(), || {
                        cmd_vcs::execute_checkpoint_rollback(&req_ctx, &repo, Some(ep))
                    })?;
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
                let (undone, _) = cmd_vcs::undo_with_fuse_sync(&req_ctx, &repo, expected_op.as_deref(), reason.as_deref())?;
                Ok(serde_json::to_string(&undone)?)
            }
            "layr_run" => {
                require_explicit_cwd_in_line(cwd_override, &req_ctx)?;
                let mut opts: cmd_surface::UnifiedRunOptions = de_args(args)?;
                opts.validate()?;
                if let Some(range) = opts.bisect {
                    let res = crate::cmd_collab::execute_bisect_range(&req_ctx, &range, opts.on_peer, opts.command)?;
                    return Ok(serde_json::to_string(&res)?);
                }
                if let Some(name) = opts.memo {
                    let lease = layr_run::resolve_lease_mode(opts.exclusive, opts.slots, opts.no_lease)?;
                    opts.memo_options.workspace = req_ctx.cwd.clone();
                    let project = req_ctx.project.clone().unwrap_or_else(|| "default".to_string());
                    let result = opts.memo_options.execute(&req_ctx, project, name, opts.command, None, lease)?;
                    return Ok(serde_json::to_string(&result)?);
                }
                Ok(crate::jobs::dispatch(&req_ctx, opts)?.to_string())
            }
            "layr_land" => {
                require_explicit_cwd_in_line(cwd_override, &req_ctx)?;
                let a: LandArgs = de_args(args)?;
                let extra = cmd_vcs::LandExtra { preview: a.preview, message: non_empty(a.message), rebase: a.rebase, close: a.close, allow_conflicts: false };
                match cmd_vcs::execute_land(&req_ctx, non_empty(a.rev), a.queue, non_empty(a.target), None, a.expect, extra)? {
                    cmd_vcs::LandOutcome::Preview(report, _) => Ok(report.to_string()),
                    cmd_vcs::LandOutcome::Queued(ch) => Ok(serde_json::to_string(&ch)?),
                    cmd_vcs::LandOutcome::Merged { result, closed_line, kept_open_reason } => {
                        Ok(cmd_vcs::land_merged_json(&result, closed_line, kept_open_reason)?.to_string())
                    }
                }
            }
            "layr_close" => {
                let a: CloseArgs = de_args(args)?;
                if a.name.is_empty() {
                    anyhow::bail!("missing required parameter `name`");
                }
                let reason = non_empty(a.reason);
                let repo = req_ctx.open_repo()?;
                let (_, warning) = cmd_vcs::discard(&repo, &a.name, reason.as_deref(), || {
                    cmd_vcs::close_line_checked(&req_ctx, &repo, &a.name, a.force)
                })?;
                let note_warning = warning.map(|e| format!("line closed, but failed to record reason note: {e}"));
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
    let mut req: JsonRpcReq = match serde_json::from_str(trimmed) {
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
            result: Some(TOOLS.clone()),
            error: None,
        },
        "tools/call" => {
            let arguments = req.params.get_mut("arguments").map(Value::take).unwrap_or_else(|| json!({}));
            let name = req.params.get("name").and_then(Value::as_str).unwrap_or("");
            match dispatch_in_process(ctx, name, arguments) {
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
    use std::path::PathBuf;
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
            list_raw.len() < 5_000,
            "tools/list schema must stay compact (<5.0 KB), got {} bytes",
            list_raw.len()
        );
        let list: Value = serde_json::from_str(&list_raw).unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for required in [
            "layr_status",
            "layr_why",
            "layr_blame",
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
            "layr_sys_stats",
        ] {
            assert!(names.contains(&required), "missing MCP tool {required}");
        }
        assert!(!names.contains(&"layr_who_else"), "who-else is folded into layr_status(path)");

        insta::assert_json_snapshot!("mcp_tools_list", list["result"]);

        // Notifications must produce no reply.
        assert!(handle_mcp_line(
            &ctx,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        )
        .is_none());
    }

    #[test]
    fn selectors_are_checked_before_side_effects() {
        let home = std::env::temp_dir().join(format!("selectors-{}", uuid::Uuid::now_v7()));
        let repo = Repo::init(&home, "demo").unwrap();
        let cwd = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        let ctx = CliCtx { home: home.clone(), project: Some("demo".into()), line: Some("main".into()),
            explicit_project: None, explicit_line: None, json: true, cwd: cwd.clone() };
        let call = |name, args| match dispatch_in_process(&ctx, name, args) {
            InProcessDispatch::Handled(Ok(text)) => Some(serde_json::from_str::<Value>(&text).unwrap()),
            _ => None,
        };
        let commit = |value: &str| {
            std::fs::write(cwd.join("input"), value).unwrap();
            repo.commit("main", CommitOptions { message: value.into(), ..Default::default() }).unwrap();
            repo.get_line("main").unwrap().unwrap().layer_heads["main"].clone()
        };
        let old = commit("before");
        std::fs::write(cwd.join("layr.toml"), "[checks.unit]\ncommand = \"grep -q good input\"\n").unwrap();
        commit("good");
        std::fs::write(cwd.join("input"), "broken").unwrap();
        let count = || repo.db.read(|db| Ok(db.query_row(
            "SELECT (SELECT count(*) FROM run_logs), (SELECT count(*) FROM op_log)", [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?)).unwrap();
        let before = count();
        for args in [json!({"reV":old}), json!({"rev":"check:undefined"}), json!({"worker":true}), json!({"work":true,"rev":"@"}),
                     json!({"slots":0,"exclusive":true}), json!({"slots":0,"no_lease":true}),
                     json!({"rev":" "}), json!({"control":{"bg":true}}), json!({"bg":true,"on_peer":"peer"})] {
            let mut args = args;
            args["command"] = json!(["true"]);
            assert!(call("layr_run", args.clone()).is_none(), "{args}");
        }
        for args in [json!({"name":"bad","from":"main","from_line":"main"}),
                     json!({"name":"bad","from_lien":"main"}), json!({"name":"bad","from_line":""})] {
            assert!(call("layr_fork", args.clone()).is_none(), "{args}");
        }
        assert!(repo.get_line("bad").unwrap().is_none());
        assert_eq!(count(), before);
        let run = call("layr_run", json!({"rev":old, "work":null, "command":["cat","input"]})).unwrap();
        assert_eq!(run["commit_oid"], old);
        assert_eq!(run["tail"][0], "before");
        let status = call("layr_status", json!({})).unwrap();
        assert_eq!(status["next"][0], "layr run --work --check unit");
        let fork = call("layr_fork", json!({"name":"copy","from_line":"main","mount":null,"no_private":null})).unwrap();
        let dirty = call("layr_run", json!({"cwd":fork["path"],"work":true,"check":"unit"})).unwrap();
        assert_eq!(dirty["exit_code"], 1);
        assert_eq!(dirty["run"]["freshness"], "current");
        std::fs::remove_dir_all(&home).unwrap();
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

        let mcp_call = |id: u64, params: Value| -> Value {
            let req = json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params });
            serde_json::from_str(&handle_mcp_line(&ctx, &req.to_string()).unwrap()).unwrap()
        };
        let mcp_ok_text = |id: u64, params: Value| -> String {
            let resp = mcp_call(id, params);
            assert_eq!(resp["result"]["isError"], false, "MCP call {id} failed: {resp}");
            resp["result"]["content"][0]["text"].as_str().unwrap().to_string()
        };

        // 1. layr_show at exact earlier rev c1
        let file_dto: layr_api::FileAtRev = serde_json::from_str(&mcp_ok_text(
            10,
            json!({ "name": "layr_show", "arguments": { "rev": &c1_oid, "path": "lib.rs" } }),
        ))
        .unwrap();
        assert_eq!(file_dto.oid, c1_oid);
        assert_eq!(file_dto.content, "fn alpha() {}\nfn beta() {}\n");

        // 2. layr_why at c2 covers lines 1-2 (c1) and line 3 (c2) in one call
        let why_all_dto: layr_api::WhyReport = serde_json::from_str(&mcp_ok_text(
            11,
            json!({ "name": "layr_why", "arguments": { "rev": &c2_oid, "path": "lib.rs" } }),
        ))
        .unwrap();
        assert_eq!(why_all_dto.origins.len(), 2);
        assert_eq!(why_all_dto.origins[0].oid, c1_oid);
        assert_eq!(why_all_dto.origins[1].oid, c2_oid);

        // 3. layr_status(path) on main sees agent-2's live working tree edit BEFORE main edits!
        let who_dto: layr_api::WhoElseReport = serde_json::from_str(&mcp_ok_text(
            12,
            json!({ "name": "layr_status", "arguments": { "path": "lib.rs" } }),
        ))
        .unwrap();
        assert_eq!(who_dto.matches.len(), 1);
        assert_eq!(who_dto.matches[0].line, "agent-2");

        // 3a. layr_why ALSO embeds active sibling edits in one call!
        let why_live_dto: layr_api::WhyReport = serde_json::from_str(&mcp_ok_text(
            120,
            json!({ "name": "layr_why", "arguments": { "path": "lib.rs", "start_line": 3, "end_line": 3 } }),
        ))
        .unwrap();
        assert!(
            why_live_dto.siblings.iter().any(|s| s.line == "agent-2"),
            "expected layr_why to include active sibling agent-2, got {:?}",
            why_live_dto.siblings
        );

        // 3a-2. layr_status on agent-2 returns 1-call handoff with next[] and checks_at_head!
        let st_dto: layr_api::StatusReport = serde_json::from_str(&mcp_ok_text(
            122,
            json!({ "name": "layr_status", "arguments": { "cwd": &sib.path } }),
        ))
        .unwrap();
        assert!(st_dto.checks_at_head.iter().any(|c| c.name == "unit" && c.exit_code == Some(0)));
        assert!(st_dto.next.iter().any(|n| n.contains("layr snap")));

        // 3a-3. layr_log returns compact entries without tree_id bloat.
        let log_arr: Vec<Value> = serde_json::from_str(&mcp_ok_text(
            123,
            json!({ "name": "layr_log", "arguments": { "limit": 5 } }),
        ))
        .unwrap();
        assert!(!log_arr.is_empty());
        assert!(log_arr[0].get("subject").is_some());
        assert!(log_arr[0].get("tree_id").is_none());

        // 3b. Close agent-2 with a `--reason` and verify `layr_why` surfaces the rejected note automatically!
        mcp_ok_text(
            121,
            json!({
                "name": "layr_close",
                "arguments": {
                    "name": "agent-2",
                    "force": true,
                    "reason": "gamma_wip broke thread safety; do not retry"
                }
            }),
        );

        // 4. layr_why on line 3 returns c2 + change + review + check + rejected note!
        let why_dto: layr_api::WhyReport = serde_json::from_str(&mcp_ok_text(
            13,
            json!({ "name": "layr_why", "arguments": { "path": "lib.rs", "start_line": 3, "end_line": 3 } }),
        ))
        .unwrap();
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
        let rev_text = mcp_ok_text(
            14,
            json!({ "name": "layr_review", "arguments": { "id": &ch.id } }),
        );
        assert!(rev_text.contains("LGTM, clean helper"));

        // 6. Array arguments are rejected with JSON-RPC InvalidParams (-32602) without mutating state,
        //    and explicit `null` for optional booleans is treated as false.
        let arr_resp = mcp_call(15, json!({ "name": "layr_fork", "arguments": ["should-not-create"] }));
        assert_eq!(arr_resp["error"]["code"], -32602);
        assert!(repo.get_line("should-not-create").unwrap().is_none());

        let null_bool_resp = mcp_call(
            16,
            json!({ "name": "layr_undo", "arguments": { "log": null, "checkpoint": null } }),
        );
        assert!(null_bool_resp.get("error").is_none());

        // 7. Explicit `arguments: null`, non-string `cwd`, and wrong parameter types return -32602.
        for (id, params) in [
            (17, json!({ "name": "layr_undo", "arguments": null })),
            (18, json!({ "name": "layr_status", "arguments": { "cwd": 123 } })),
            (19, json!({ "name": "layr_log", "arguments": { "limit": "not-a-number" } })),
        ] {
            let resp = mcp_call(id, params.clone());
            assert_eq!(resp["error"]["code"], -32602, "expected -32602 for {params}: {resp}");
        }

        // 8. layr_run rejects `memo` combined with `sandbox: true`.
        let memo_sb_resp = mcp_call(
            20,
            json!({ "name": "layr_run", "arguments": { "cwd": main_dir.to_string_lossy(), "memo": "build", "sandbox": true, "command": ["true"] } }),
        );
        assert_eq!(memo_sb_resp["result"]["isError"], true);
        assert!(memo_sb_resp["result"]["content"][0]["text"].as_str().unwrap().contains("sandbox"));

        // 9. layr_snap commits a change via MCP and advances the main head revision.
        let head_before = repo.get_line("main").unwrap().unwrap().layer_heads["main"].clone();
        std::fs::write(main_dir.join("notes.txt"), "hello mcp snap\n").unwrap();
        mcp_ok_text(
            21,
            json!({ "name": "layr_snap", "arguments": { "cwd": main_dir.to_string_lossy(), "message": "mcp snap test" } }),
        );
        let head_after = repo.get_line("main").unwrap().unwrap().layer_heads["main"].clone();
        assert_ne!(head_after, head_before, "layr_snap did not advance main head revision");

        // 10. layr_undo inspects the undo log via MCP and restores the previous head revision.
        let undo_val: Value = serde_json::from_str(&mcp_ok_text(
            22,
            json!({ "name": "layr_undo", "arguments": { "cwd": main_dir.to_string_lossy(), "log": true } }),
        ))
        .unwrap();
        let op = undo_val["ops"][0]["op_id"]
            .as_str()
            .or_else(|| undo_val["entries"][0]["op_id"].as_str())
            .or_else(|| undo_val[0]["op_id"].as_str())
            .or_else(|| undo_val["ops"][0]["id"].as_str())
            .or_else(|| undo_val[0]["id"].as_str())
            .unwrap_or_else(|| panic!("layr_undo(log=true) returned no op id: {undo_val}"));
        mcp_ok_text(
            23,
            json!({ "name": "layr_undo", "arguments": { "cwd": main_dir.to_string_lossy(), "expected_op_id": op } }),
        );
        let head_undone = repo.get_line("main").unwrap().unwrap().layer_heads["main"].clone();
        assert_eq!(head_undone, head_before, "layr_undo did not restore head_before");

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn every_declared_mcp_tool_is_exercised_by_tests() {
        use std::collections::BTreeSet;
        use syn::visit::{self, Visit};
        use syn::{ExprLit, ExprMacro, Lit};

        /// Collects tool names ONLY when paired inside a real JSON object (`{ ... }`)
        /// representing an MCP `tools/call` invocation (`"method": "tools/call"` + `"name": "layr_..."`,
        /// or a params object with `"name": "layr_..."` AND `"arguments": ...`).
        /// Rejects arrays (`json!(["name", "layr_snap"])`), `tools/list` schemas (`inputSchema`),
        /// and stray literals (`let _ = "layr_snap";`).
        struct ToolCallCollector {
            dispatched: BTreeSet<String>,
        }
        impl ToolCallCollector {
            fn scan_one_token(input: syn::parse::ParseStream<'_>, out: &mut BTreeSet<String>) -> syn::Result<()> {
                if input.peek(syn::token::Brace) {
                    let inner;
                    syn::braced!(inner in input);
                    Self::scan_object(&inner, out)
                } else if input.peek(syn::token::Bracket) {
                    let inner;
                    syn::bracketed!(inner in input);
                    Self::scan_nested_objects(&inner, out)
                } else if input.peek(syn::token::Paren) {
                    let inner;
                    syn::parenthesized!(inner in input);
                    Self::scan_nested_objects(&inner, out)
                } else {
                    input.step(|c| c.token_tree().map(|(_, n)| ((), n)).ok_or_else(|| c.error("eof")))
                }
            }

            fn scan_object(input: syn::parse::ParseStream<'_>, out: &mut BTreeSet<String>) -> syn::Result<()> {
                let mut pairs: Vec<(String, Option<String>)> = Vec::new();
                while !input.is_empty() {
                    if input.peek(syn::LitStr) {
                        let key: syn::LitStr = input.parse()?;
                        if input.peek(syn::Token![:]) {
                            let _: syn::Token![:] = input.parse()?;
                            let val_str = if input.peek(syn::LitStr) {
                                Some(input.parse::<syn::LitStr>()?.value())
                            } else {
                                while !input.is_empty() && !input.peek(syn::Token![,]) {
                                    Self::scan_one_token(input, out)?;
                                }
                                None
                            };
                            pairs.push((key.value(), val_str));
                            let _ = input.parse::<syn::Token![,]>();
                            continue;
                        }
                    }
                    Self::scan_one_token(input, out)?;
                }
                let has_arguments = pairs.iter().any(|(k, _)| k == "arguments");
                let is_schema = pairs.iter().any(|(k, _)| k == "inputSchema");
                if has_arguments && !is_schema {
                    for (k, v) in &pairs {
                        if k == "name"
                            && let Some(tool) = v
                            && tool.starts_with("layr_")
                        {
                            out.insert(tool.clone());
                        }
                    }
                }
                Ok(())
            }

            fn scan_nested_objects(input: syn::parse::ParseStream<'_>, out: &mut BTreeSet<String>) -> syn::Result<()> {
                while !input.is_empty() {
                    Self::scan_one_token(input, out)?;
                }
                Ok(())
            }

            fn record_json_str(&mut self, s: &str) {
                if let Ok(val) = serde_json::from_str::<Value>(s)
                    && val.get("method").and_then(Value::as_str) == Some("tools/call")
                    && let Some(params) = val.get("params")
                    && params.get("arguments").is_some()
                    && params.get("inputSchema").is_none()
                    && let Some(name) = params.get("name").and_then(Value::as_str)
                    && name.starts_with("layr_")
                {
                    self.dispatched.insert(name.to_string());
                }
            }
        }
        impl<'ast> Visit<'ast> for ToolCallCollector {
            fn visit_expr_lit(&mut self, node: &'ast ExprLit) {
                if let Lit::Str(s) = &node.lit {
                    self.record_json_str(&s.value());
                }
                visit::visit_expr_lit(self, node);
            }
            fn visit_expr_macro(&mut self, node: &'ast ExprMacro) {
                if node.mac.path.is_ident("json") {
                    let _ = syn::parse::Parser::parse2(
                        |input: syn::parse::ParseStream<'_>| {
                            Self::scan_nested_objects(input, &mut self.dispatched)
                        },
                        node.mac.tokens.clone(),
                    );
                }
                visit::visit_expr_macro(self, node);
            }
        }

        let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));

        let mut collector = ToolCallCollector { dispatched: BTreeSet::new() };
        let mcp_src = std::fs::read_to_string(manifest_dir.join("src/mcp.rs")).unwrap();
        let mcp_ast = syn::parse_file(&mcp_src).unwrap();
        for item in &mcp_ast.items {
            if let syn::Item::Mod(m) = item
                && m.ident == "tests"
                && let Some((_, items)) = &m.content
            {
                for sub in items {
                    if let syn::Item::Fn(f) = sub {
                        let name = f.sig.ident.to_string();
                        if name != "mcp_initialize_and_tools_list_return_valid_schema"
                            && name != "every_declared_mcp_tool_is_exercised_by_tests"
                        {
                            collector.visit_item_fn(f);
                        }
                    }
                }
            }
        }

        fn walk_rs(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            for e in rd.flatten() {
                let p = e.path();
                if p.file_name().and_then(|n| n.to_str()) == Some("_template") {
                    continue;
                }
                if p.is_dir() {
                    walk_rs(&p, out);
                } else if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("rs") {
                    out.push(p);
                }
            }
        }
        let mut scenario_files = Vec::new();
        walk_rs(&manifest_dir.join("tests/it/scenarios"), &mut scenario_files);
        for f in scenario_files {
            let src = std::fs::read_to_string(&f).unwrap();
            let ast = syn::parse_file(&src).unwrap();
            collector.visit_file(&ast);
        }

        let tools = TOOLS["tools"].as_array().expect("TOOLS.tools array");
        let mut missing = Vec::new();
        for tool in tools {
            let name = tool["name"].as_str().expect("tool name");
            if !collector.dispatched.contains(name) {
                missing.push(name.to_string());
            }
        }
        assert!(
            missing.is_empty(),
            "MCP tools declared in TOOLS have no `tools/call` test exercising them: {missing:?}"
        );
    }

    #[test]
    fn mcp_blame_sys_stats_amend_bisect_and_pickaxe() {
        let home = std::env::temp_dir().join(format!("mcp-parity-{}", uuid::Uuid::now_v7()));
        let repo = Repo::init(&home, "demo").unwrap();
        let cwd = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        let ctx = CliCtx {
            home: home.clone(), project: Some("demo".into()), line: Some("main".into()),
            explicit_project: None, explicit_line: None, json: true, cwd: cwd.clone(),
        };
        let send = |req: Value| -> Value {
            let raw = handle_mcp_line(&ctx, &req.to_string()).unwrap();
            let resp: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(resp["result"]["isError"], false, "MCP call failed: {resp}");
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
        };

        std::fs::write(cwd.join("a.txt"), "line1\nMAGIC_NEEDLE\nline3\n").unwrap();
        let c1 = send(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"layr_snap","arguments":{"message":"initial"}}}))[0]["oid"]
            .as_str().unwrap().to_string();

        // Amend tip commit via MCP `layr_snap(amend=true)` (first with new message, then reusing message).
        std::fs::write(cwd.join("a.txt"), "line1\nMAGIC_NEEDLE\nline3 amended\n").unwrap();
        let c1_amended = send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"layr_snap","arguments":{"message":"initial amended","amend":true}}}))[0]["oid"]
            .as_str().unwrap().to_string();
        assert_ne!(c1_amended, c1);
        assert!(repo.get_commit(&c1_amended).unwrap().unwrap().parents.is_empty());
        std::fs::write(cwd.join("a.txt"), "line1\nMAGIC_NEEDLE\nline3 amended 2\n").unwrap();
        let c1_reused = send(json!({"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"layr_snap","arguments":{"amend":true}}}))[0]["oid"]
            .as_str().unwrap().to_string();
        assert_eq!(repo.get_commit(&c1_reused).unwrap().unwrap().message, "initial amended");
        let c1_amended = c1_reused;

        // Add a broken commit for bisect and a third commit that does not change MAGIC_NEEDLE count.
        std::fs::write(cwd.join("flag.txt"), "bad\n").unwrap();
        let c2 = send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"layr_snap","arguments":{"message":"introduce bad"}}}))[0]["oid"]
            .as_str().unwrap().to_string();
        std::fs::write(cwd.join("other.txt"), "noise\n").unwrap();
        let c3 = send(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"layr_snap","arguments":{"message":"noise"}}}))[0]["oid"]
            .as_str().unwrap().to_string();

        // `layr_blame`: compact deduplicated commits map + line range.
        let blame = send(json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"layr_blame","arguments":{"path":"a.txt","start_line":2,"end_line":3}}}));
        assert_eq!(blame["lines"].as_array().unwrap().len(), 2, "{blame}");
        assert_eq!(blame["commits"].as_object().unwrap().len(), 1, "expected deduplicated commits map: {blame}");

        // `layr_sys_stats`: returns cache stats object.
        let stats = send(json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"layr_sys_stats","arguments":{}}}));
        assert!(stats.get("caches").is_some() && stats.get("action_cache").is_some(), "{stats}");

        // `layr_log(pickaxe=...)`: returns only the commit changing MAGIC_NEEDLE count.
        let picked = send(json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"layr_log","arguments":{"pickaxe":"MAGIC_NEEDLE"}}}));
        let picked_arr = picked.as_array().unwrap();
        assert_eq!(picked_arr.len(), 1, "{picked}");
        assert_eq!(picked_arr[0]["oid"], c1_amended);

        // `layr_run(bisect=...)`: locates c2 as first bad commit, and rejects incompatible `rev`.
        let bis = send(json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"layr_run","arguments":{
            "bisect": format!("{c1_amended}..{c3}"),
            "command": ["sh", "-c", "test ! -f flag.txt"]
        }}}));
        assert_eq!(bis["first_bad_oid"], c2, "{bis}");
        let bad_bis_raw = handle_mcp_line(&ctx, &json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"layr_run","arguments":{
            "bisect": format!("{c1_amended}..{c3}"), "rev": "@", "command": ["true"]
        }}}).to_string()).unwrap();
        let bad_bis: Value = serde_json::from_str(&bad_bis_raw).unwrap();
        assert_eq!(bad_bis["result"]["isError"], true, "bisect+rev must fail: {bad_bis}");

        let _ = std::fs::remove_dir_all(&home);
    }
}
