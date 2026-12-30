//! Native Model Context Protocol (`MCP`) stdio JSON-RPC 2.0 server (`layr mcp serve`).
//!
//! All requests are dispatched in process. Only a detached background attempt
//! outlives the session and gets its own worker.

use crate::cmd_surface;
use crate::cmd_vcs;
use crate::context::CliCtx;
use anyhow::{Result, anyhow};
use layr_cache::{ActionCache, CacheManager};
use layr_collab::{ChangeStatus, get_change, list_attachments, list_changes};
use layr_core::CommitOptions;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
              "inputSchema": { "type": "object", "properties": { "path": { "type": "string" }, "all_overlaps": { "type": "boolean" }, "cwd": { "type": "string" } } } },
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
            { "name": "layr_snap", "description": "Commit with message (amend to rewrite tip), save checkpoint (`checkpoint: true`), or save artifact.",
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
            { "name": "layr_run", "description": "Check edits with work. bg returns id. Read by id and cursor; id+wait blocks until done (timeout secs caps it, then timed_out). compare REV/id. minimize substr. bisect GOOD..BAD.",
              "inputSchema": { "type": "object", "properties": {
                "bg": { "type": "boolean" }, "id": { "type": "string" }, "wait": { "type": "boolean" }, "timeout": { "type": "number" },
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
    if let Some(raw) = cwd_override
        && !raw.trim().is_empty()
        && req_ctx.line.is_none()
    {
        anyhow::bail!("requested cwd '{raw}' is not inside an active Layr workspace line");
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
    T::deserialize(args).map_err(|e| anyhow::Error::new(InvalidParamsError(format!("invalid parameters: {e}"))))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct StatusArgs {
    path: Option<String>,
    all_overlaps: bool,
}

#[derive(Deserialize)]
struct WhyArgs {
    path: String,
    #[serde(default)]
    rev: Option<String>,
    #[serde(default)]
    layer: Option<String>,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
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
struct ReviewArgs {
    id: Option<String>,
    status: Option<String>,
}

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
    fields.retain(|key, value| {
        !value.is_null() || !(key == "mount" || tool["inputSchema"]["properties"][key]["type"] == "boolean")
    });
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
                        return Ok(serde_json::to_string(&cmd_vcs::query_who_else(&repo, &line, &norm)?)?);
                    }
                }
                Ok(serde_json::to_string(&cmd_vcs::query_status(&req_ctx, a.all_overlaps)?.1)?)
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
                    let lines: Vec<Value> = rep
                        .rows
                        .into_iter()
                        .map(|r| {
                            let short = if r.oid == "unknown" { r.oid.clone() } else { layr_core::short_oid(&r.oid).to_string() };
                            let key = if commits.get(&short).is_some_and(|v| v["oid"] != r.oid) { r.oid.clone() } else { short };
                            commits.entry(key.clone()).or_insert_with(|| json!({ "oid": r.oid, "author": r.author }));
                            let mut row = json!({ "line": r.line, "oid": key, "text": r.text });
                            if r.unresolved {
                                row["unresolved"] = Value::Bool(true);
                            }
                            row
                        })
                        .collect();
                    let mut out =
                        json!({ "oid": rep.oid, "layer": rep.layer, "path": rep.path, "commits": commits, "lines": lines });
                    if let Some(reason) = rep.truncated_reason {
                        out["truncated_reason"] = Value::String(reason);
                    }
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
                let (c, changed_files, atts) = cmd_vcs::query_show_commit(&req_ctx, &rev, layer.as_deref())?;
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
                let filter = non_empty(a.status).as_deref().map(ChangeStatus::parse_strict).transpose()?;
                Ok(serde_json::to_string(&list_changes(&repo, filter)?)?)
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
                if a.pod_id.is_some() || a.restores_crash() {
                    anyhow::bail!(
                        "layr_fork creates local workspaces only; run `layr fork --pod-id` or `layr fork --from crash:<id>` in a shell"
                    );
                }
                let repo = req_ctx.open_repo()?;
                if a.lists() {
                    let lines: Vec<Value> = repo
                        .line_summaries()?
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
                    return Ok(serde_json::to_string(&lines)?);
                }
                req_ctx.check_rev_in_active_line(&repo, a.from.as_deref())?;
                let created = a.create(&repo)?;
                let line = created.line;
                let mut summary = json!({
                    "name": line.name, "path": line.path, "mount_kind": line.mount_kind, "layer_heads": line.layer_heads,
                });
                if !created.caches.is_empty() {
                    summary["caches"] = json!(created.caches);
                }
                Ok(serde_json::to_string(&summary)?)
            }
            "layr_snap" => {
                require_explicit_cwd_in_line(cwd_override, &req_ctx)?;
                let a: SnapArgs = de_args(args)?;
                let repo = req_ctx.open_repo()?;
                let line = req_ctx.active_line();
                if let Some(artifact) = non_empty(a.artifact) {
                    if a.amend {
                        anyhow::bail!("cannot combine `amend` with `artifact`");
                    }
                    let line_rec = repo.require_line(&line)?;
                    let head = line_rec.layer_heads.get("main").ok_or_else(|| anyhow!("line '{line}' has no commits"))?;
                    let cfg = repo.load_effective_config(Some(std::path::Path::new(&line_rec.path)))?;
                    let decl =
                        cfg.caches.get(&artifact).ok_or_else(|| anyhow!("cache '{artifact}' not declared in layr.toml"))?;
                    let root = std::path::Path::new(&line_rec.path);
                    crate::cmd_collab::check_cache_source(&repo, root, Some(&line), &cfg, Some(&artifact))?;
                    let platform = layr_cache::PlatformKey::for_workspace(&decl.adapter, root);
                    let dir = CacheManager::declared_dir(&repo, root, Some(&line), &artifact, decl)?;
                    return Ok(
                        match CacheManager::save_declared(
                            &repo,
                            root,
                            &dir,
                            true,
                            head,
                            &artifact,
                            decl,
                            &platform,
                            &mut Default::default(),
                        )? {
                            layr_cache::SaveOutcome::Published(entry) => serde_json::to_string(&entry)?,
                            layr_cache::SaveOutcome::Skipped(skip) => {
                                serde_json::to_string(&serde_json::json!({ "skipped": skip }))?
                            }
                        },
                    );
                }
                if a.amend && a.message.as_deref().is_some_and(|m| m.trim().is_empty()) {
                    anyhow::bail!("commit message cannot be empty");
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
                if a.checkpoint {
                    if a.amend {
                        anyhow::bail!("cannot combine `amend` with `checkpoint`");
                    }
                    return Ok(serde_json::to_string(&cmd_vcs::execute_checkpoint_save(&req_ctx, message)?)?);
                }
                let msg = match message {
                    Some(m) => m,
                    None if a.amend => String::new(),
                    None => anyhow::bail!("pass `message` to commit, or `checkpoint: true` to save a working-copy checkpoint"),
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
                if a.expected_op_id.as_deref().is_some_and(|s| s.trim().is_empty()) {
                    anyhow::bail!("parameter `expected_op_id` cannot be empty");
                }
                let (undone, _) = cmd_vcs::undo_with_fuse_sync(&req_ctx, &repo, a.expected_op_id.as_deref(), reason.as_deref())?;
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
                let extra = cmd_vcs::LandExtra {
                    preview: a.preview,
                    message: non_empty(a.message),
                    rebase: a.rebase,
                    close: a.close,
                    allow_conflicts: false,
                };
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

fn slice_text_lines(text: &str, range: Option<(usize, usize)>, max_bytes: usize) -> (String, usize, bool) {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let slice = match range {
        Some((s, e)) => {
            let start = s.saturating_sub(1).min(total);
            let end = e.min(total);
            if start >= end { String::new() } else { lines[start..end].join("\n") }
        }
        None => text.to_string(),
    };
    if slice.len() <= max_bytes {
        return (slice, total, false);
    }
    let end = slice.floor_char_boundary(max_bytes);
    (slice[..end].to_string(), total, true)
}

impl JsonRpcResp {
    fn ok(id: Option<Value>, result: Value) -> Self {
        Self { jsonrpc: "2.0", id, result: Some(result), error: None }
    }
    fn err(id: Option<Value>, code: i32, message: impl Into<String>) -> Self {
        Self { jsonrpc: "2.0", id, result: None, error: Some(json!({ "code": code, "message": message.into() })) }
    }
}

pub fn handle_mcp_line(ctx: &CliCtx, raw_line: &str) -> Option<String> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut req: JsonRpcReq = match serde_json::from_str(trimmed) {
        Ok(r) => r,
        Err(e) => return serde_json::to_string(&JsonRpcResp::err(None, -32700, format!("parse error: {e}"))).ok(),
    };
    // Notifications (any JSON-RPC 2.0 request with no `id`) receive no response.
    req.id.as_ref()?;

    let resp = match req.method.as_str() {
        "initialize" => JsonRpcResp::ok(
            req.id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "layr", "version": env!("CARGO_PKG_VERSION") },
                "instructions": MCP_INSTRUCTIONS,
            }),
        ),
        "ping" => JsonRpcResp::ok(req.id, json!({})),
        "tools/list" => JsonRpcResp::ok(req.id, TOOLS.clone()),
        "tools/call" => {
            let arguments = req.params.get_mut("arguments").map(Value::take).unwrap_or_else(|| json!({}));
            let name = req.params.get("name").and_then(Value::as_str).unwrap_or("");
            match dispatch_in_process(ctx, name, arguments) {
                InProcessDispatch::Handled(Ok(output)) => JsonRpcResp::ok(
                    req.id,
                    json!({
                        "content": [{ "type": "text", "text": output }], "isError": false,
                    }),
                ),
                InProcessDispatch::Handled(Err(e)) => JsonRpcResp::ok(
                    req.id,
                    json!({
                        "content": [{ "type": "text", "text": e.to_string() }], "isError": true,
                    }),
                ),
                InProcessDispatch::InvalidParams(msg) => JsonRpcResp::err(req.id, -32602, msg),
            }
        }
        other => JsonRpcResp::err(req.id, -32601, format!("method not found: {other}")),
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
#[path = "mcp_tests.rs"]
mod tests;
