//! Native Model Context Protocol (`MCP`) stdio JSON-RPC 2.0 server (`layr mcp serve`).
//!
//! All requests are dispatched in process. Only a detached background attempt
//! outlives the session and gets its own worker.

use crate::cmd_collab::{check_cache_source, execute_bisect_range};
use crate::cmd_surface;
use crate::cmd_vcs::{
    DiffArgs, LandExtra, LandOutcome, LogFilter, close_line_checked, compact_attachments_json, discard,
    execute_checkpoint_rollback, execute_checkpoint_save, execute_commit_and_sync, execute_land, land_merged_json,
    query_blame_at, query_log, query_show_commit, query_show_file, query_status, query_who_else, query_why,
    refuse_close_if_cwd_inside, resolve_cli_paths, resolve_cli_repo_path, undo_with_fuse_sync,
};
use crate::context::CliCtx;
use crate::jobs;
use anyhow::{Error as AnyError, Result, anyhow, bail};
use layr_api::{API_MAJOR, FileEncoding, RELEASE};
use layr_cache::{ActionCache, CacheManager, PlatformKey, SaveOutcome, nothing_to_save};
use layr_collab::{ChangeStatus, get_change, list_attachments, list_changes};
use layr_core::{CommitOptions, short_oid};
use layr_objects::ObjectId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, from_str, json, to_string};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::LazyLock;
use std::{env, error, fmt};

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

fn mcp_tool((name, description, required, props): (&str, &str, &str, &[&str])) -> Value {
    let mut map = Map::new();
    for spec in props.iter().copied().chain(["cwd"]) {
        let (k, ty) = spec.split_once(':').unwrap_or((spec, "string"));
        map.insert(
            k.into(),
            if ty == "array" { json!({ "type": "array", "items": { "type": "string" } }) } else { json!({ "type": ty }) },
        );
    }
    let mut schema = json!({ "type": "object", "properties": map });
    if !required.is_empty() {
        schema["required"] = json!([required]);
    }
    json!({ "name": name, "description": description, "inputSchema": schema })
}

static TOOLS: LazyLock<Value> = LazyLock::new(|| {
    const LINE_PROPS: &[&str] = &["path", "rev", "start_line:integer", "end_line:integer", "layer"];
    let specs: &[(&str, &str, &str, &[&str])] = &[
        ("layr_status", "Status, next steps and overlaps.", "", &["path", "all_overlaps:boolean"]),
        ("layr_why", "Line origins, reviews, checks and sibling edits.", "path", LINE_PROPS),
        ("layr_blame", "Compact deduplicated line blame (use start_line/end_line).", "path", LINE_PROPS),
        (
            "layr_show",
            "Read a file, log_ref or commit.",
            "",
            &["rev", "path", "log_ref", "start_line:integer", "end_line:integer", "max_bytes:integer", "layer"],
        ),
        ("layr_review", "List changes or inspect one by id.", "", &["id", "status"]),
        (
            "layr_fork",
            "Fork from a revision, run:<id> or live from_line. Omit name to list.",
            "",
            &["name", "from", "from_line", "mount:array", "no_private:boolean", "read_only:boolean"],
        ),
        ("layr_close", "Drop workspace. force discards edits, reason records why.", "name", &["name", "force:boolean", "reason"]),
        (
            "layr_snap",
            "Commit with message (amend to rewrite tip), save checkpoint (`checkpoint: true`), or save artifact.",
            "",
            &["message", "layer", "paths:array", "amend:boolean", "checkpoint:boolean", "artifact"],
        ),
        (
            "layr_undo",
            "Undo with expected_op_id, list log or restore checkpoint.",
            "",
            &["log:boolean", "checkpoint:integer", "expected_op_id", "reason"],
        ),
        (
            "layr_diff",
            "Use path or start with stat. Expand compact ranges via hunk ID.N with the same filters.",
            "",
            &["rev1", "rev2", "path", "compact:boolean", "hunk", "full:boolean", "stat:boolean", "layer"],
        ),
        (
            "layr_log",
            "Filtered commit log (supports pickaxe substring).",
            "",
            &["revset", "author", "since", "until", "grep", "pickaxe", "path", "layer", "limit:integer"],
        ),
        (
            "layr_run",
            "Check edits with work. bg returns id. Read by id and cursor; id+wait blocks until done (timeout secs caps it, then timed_out). compare REV/id. minimize substr. bisect GOOD..BAD.",
            "",
            &[
                "bg:boolean",
                "id",
                "wait:boolean",
                "timeout:number",
                "cursor:integer",
                "cancel:boolean",
                "artifact",
                "compare",
                "minimize",
                "bisect",
                "no_private:boolean",
                "rev",
                "work:boolean",
                "check",
                "memo",
                "on_peer",
                "sandbox:boolean",
                "exclusive:boolean",
                "slots:integer",
                "no_lease:boolean",
                "command:array",
            ],
        ),
        (
            "layr_land",
            "Land with expect CAS. message snaps, rebase rebases, close drops source.",
            "",
            &["rev", "target", "message", "preview:boolean", "rebase:boolean", "close:boolean", "expect", "queue:boolean"],
        ),
        ("layr_sys_stats", "Cache and action-cache storage stats.", "", &[]),
    ];
    json!({ "tools": specs.iter().copied().map(mcp_tool).collect::<Vec<_>>() })
});

fn to_json(v: impl Serialize) -> Result<String> {
    Ok(to_string(&v)?)
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|v| !v.is_empty())
}

fn opt_str(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|v| !v.is_empty())
}

fn parse_range(start_line: Option<usize>, end_line: Option<usize>) -> Result<Option<(usize, usize)>> {
    if start_line == Some(0) {
        bail!("parameter `start_line` must be >= 1");
    }
    if end_line == Some(0) {
        bail!("parameter `end_line` must be >= 1");
    }
    Ok(start_line.or(end_line).map(|_| (start_line.unwrap_or(1), end_line.or(start_line).unwrap())))
}

#[derive(Debug)]
struct InvalidParamsError(String);

impl fmt::Display for InvalidParamsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl error::Error for InvalidParamsError {}

fn de_args<T: DeserializeOwned>(args: &Value) -> Result<T> {
    T::deserialize(args).map_err(|e| AnyError::new(InvalidParamsError(format!("invalid parameters: {e}"))))
}

macro_rules! mcp_args {
    ($($name:ident { $($f:ident : $t:ty),* $(,)? })*) => {
        $(#[derive(Default, Deserialize)] #[serde(default)] struct $name { $($f: $t),* })*
    };
}

mcp_args! {
    StatusArgs { path: Option<String>, all_overlaps: bool }
    WhyArgs { path: String, rev: Option<String>, layer: Option<String>, start_line: Option<usize>, end_line: Option<usize> }
    ShowArgs {
        rev: Option<String>, path: Option<String>, log_ref: Option<String>, layer: Option<String>,
        start_line: Option<usize>, end_line: Option<usize>, max_bytes: Option<usize>,
    }
    ReviewArgs { id: Option<String>, status: Option<String> }
    LogArgs {
        revset: Option<String>, layer: Option<String>, limit: Option<usize>, author: Option<String>,
        since: Option<String>, until: Option<String>, grep: Option<String>, pickaxe: Option<String>, path: Option<String>,
    }
    SnapArgs {
        artifact: Option<String>, message: Option<String>, layer: Option<String>,
        paths: Option<Vec<String>>, amend: bool, checkpoint: bool,
    }
    UndoArgs { reason: Option<String>, checkpoint: Option<u32>, log: bool, expected_op_id: Option<String> }
    LandArgs {
        preview: bool, rev: Option<String>, target: Option<String>, message: Option<String>,
        expect: Option<String>, queue: bool, rebase: bool, close: bool,
    }
    CloseArgs { name: String, force: bool, reason: Option<String> }
}

/// Dispatch all MCP tools in-process (zero subprocess fork/exec, typed `layr-api` JSON).
enum InProcessDispatch {
    Handled(Result<String>),
    InvalidParams(String),
}

fn dispatch_in_process(ctx: &CliCtx, name: &str, mut arguments: Value) -> InProcessDispatch {
    use InProcessDispatch::*;
    let Some(fields) = arguments.as_object_mut() else {
        return InvalidParams("tool arguments must be a JSON object".into());
    };
    // Only the advertised subset reaches the shared CLI types, including flattened fields.
    let Some(tool) = TOOLS["tools"].as_array().unwrap().iter().find(|t| t["name"] == name) else {
        return InvalidParams(format!("unknown MCP tool '{name}'"));
    };
    for key in fields.keys() {
        if key != "cwd" && tool["inputSchema"]["properties"].get(key).is_none() {
            return InvalidParams(format!("unknown parameter `{key}` for {name}"));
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
        Some(_) => return InvalidParams("parameter `cwd` must be a string".into()),
    };
    let mut req_ctx = match ctx.for_cwd(cwd_override, true) {
        Ok(c) => c,
        Err(e) => return Handled(Err(e)),
    };

    let mut run = || -> Result<String> {
        if matches!(name, "layr_snap" | "layr_undo" | "layr_run" | "layr_land")
            && let Some(raw) = cwd_override.filter(|s| !s.trim().is_empty())
            && req_ctx.line.is_none()
        {
            bail!("requested cwd '{raw}' is not inside an active Layr workspace line");
        }
        match name {
            "layr_status" => {
                let a: StatusArgs = de_args(args)?;
                if let Some(path) = opt_str(&a.path) {
                    let (repo, line) = req_ctx.open_repo_line()?;
                    if let Some(norm) = resolve_cli_repo_path(&req_ctx, &repo, &line, path)? {
                        return to_json(query_who_else(&repo, &line, &norm)?);
                    }
                }
                to_json(query_status(&req_ctx, a.all_overlaps)?.1)
            }
            "layr_why" | "layr_blame" => {
                let a: WhyArgs = de_args(args)?;
                let range = parse_range(a.start_line, a.end_line)?;
                let (rev, layer) = (opt_str(&a.rev), opt_str(&a.layer));
                if name == "layr_why" {
                    to_json(query_why(&req_ctx, rev.unwrap_or("@"), &a.path, layer, range)?)
                } else {
                    let rep = query_blame_at(&req_ctx, rev, &a.path, layer, range)?;
                    let mut commits = Map::new();
                    let lines: Vec<_> = rep
                        .rows
                        .into_iter()
                        .map(|r| {
                            let short = if r.oid == "unknown" { r.oid.clone() } else { short_oid(&r.oid) };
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
                    to_json(out)
                }
            }
            "layr_show" => {
                let a: ShowArgs = de_args(args)?;
                let (rev, path, layer) = (opt_str(&a.rev).unwrap_or("@"), opt_str(&a.path), opt_str(&a.layer));
                let max_bytes = a.max_bytes.unwrap_or(65_536);
                let range = parse_range(a.start_line, a.end_line)?;
                if let Some(blob_hex) = opt_str(&a.log_ref) {
                    let bytes = req_ctx.open_repo()?.pool.get_blob(&ObjectId::from_hex(blob_hex)?)?;
                    let text = String::from_utf8_lossy(&bytes);
                    let (content, total_lines, truncated) = slice_text_lines(&text, range, max_bytes);
                    return to_json(json!({
                        "log_ref": blob_hex, "total_lines": total_lines, "truncated": truncated, "content": content,
                    }));
                }
                let file_target =
                    path.map(|p| (rev, p)).or_else(|| rev.split_once(':').map(|(r, p)| (if r.is_empty() { "@" } else { r }, p)));
                if let Some((rev_expr, p)) = file_target {
                    let mut dto = query_show_file(&req_ctx, rev_expr, p, layer)?.into_dto();
                    if matches!(dto.encoding, FileEncoding::Utf8) {
                        if range.is_some() || dto.content.len() > max_bytes {
                            let (sliced, _, trunc) = slice_text_lines(&dto.content, range, max_bytes);
                            dto.content = sliced;
                            dto.truncated = trunc || range.is_some();
                        }
                    } else if dto.content.len() > max_bytes {
                        dto.content.truncate((max_bytes / 4) * 4);
                        dto.truncated = true;
                    }
                    return to_json(dto);
                }
                let (c, changed_files, atts) = query_show_commit(&req_ctx, rev, layer)?;
                to_json(json!({
                    "commit": c, "changed_files": changed_files, "attachments": compact_attachments_json(&atts),
                }))
            }
            "layr_sys_stats" => {
                let repo = req_ctx.open_repo()?;
                to_json(json!({
                    "api_major": API_MAJOR, "release": RELEASE,
                    "caches": CacheManager::stats(&repo)?,
                    "action_cache": ActionCache::stats(&repo.db)?,
                }))
            }
            "layr_review" => {
                let a: ReviewArgs = de_args(args)?;
                let repo = req_ctx.open_repo()?;
                if let Some(cid) = opt_str(&a.id) {
                    let ch = get_change(&repo, cid)?.ok_or_else(|| anyhow!("change '{cid}' not found"))?;
                    let mut atts = list_attachments(&repo, Some("change"), Some(&ch.id), None)?;
                    if ch.change_id != ch.id {
                        for extra in list_attachments(&repo, Some("change"), Some(&ch.change_id), None)? {
                            if !atts.iter().any(|x| x.id == extra.id) {
                                atts.push(extra);
                            }
                        }
                    }
                    let commit_atts = list_attachments(&repo, Some("commit"), Some(&ch.head_oid), None)?;
                    return to_json(json!({
                        "change": ch,
                        "attachments": compact_attachments_json(&atts),
                        "head_attachments": compact_attachments_json(&commit_atts),
                    }));
                }
                let filter = opt_str(&a.status).map(ChangeStatus::parse_strict).transpose()?;
                to_json(list_changes(&repo, filter)?)
            }
            "layr_log" => {
                let a: LogArgs = de_args(args)?;
                let filter = LogFilter {
                    author: non_empty(a.author),
                    since: non_empty(a.since),
                    until: non_empty(a.until),
                    grep: non_empty(a.grep),
                    pickaxe: non_empty(a.pickaxe),
                    paths: non_empty(a.path).into_iter().collect(),
                };
                let commits =
                    query_log(&req_ctx, opt_str(&a.revset), opt_str(&a.layer).unwrap_or("main"), a.limit.unwrap_or(15), &filter)?;
                let compact: Vec<_> = commits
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
                to_json(compact)
            }
            "layr_diff" => de_args::<DiffArgs>(args)?.render(&req_ctx, true),
            "layr_fork" => {
                let a: cmd_surface::ForkOptions = de_args(args)?;
                a.validate()?;
                if a.pod_id.is_some() || a.restores_crash() {
                    bail!(
                        "layr_fork creates local workspaces only; run `layr fork --pod-id` or `layr fork --from crash:<id>` in a shell"
                    );
                }
                let repo = req_ctx.open_repo()?;
                if a.lists() {
                    let lines: Vec<_> = repo
                        .line_summaries()?
                        .into_iter()
                        .map(|l| {
                            json!({
                                "name": l.name,
                                "head": l.layer_heads.get("main").map(|h| short_oid(h)),
                                "mount_kind": l.mount_kind,
                                "dirty_count": l.dirty_paths.len(),
                                "unlanded_count": l.unlanded_paths.len(),
                                "path": l.path,
                            })
                        })
                        .collect();
                    return to_json(lines);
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
                to_json(summary)
            }
            "layr_snap" => {
                let a: SnapArgs = de_args(args)?;
                let (repo, line) = req_ctx.open_repo_line()?;
                if let Some(artifact) = opt_str(&a.artifact) {
                    if a.amend {
                        bail!("cannot combine `amend` with `artifact`");
                    }
                    let line_rec = repo.require_line(&line)?;
                    let head = line_rec.layer_heads.get("main").ok_or_else(|| anyhow!("line '{line}' has no commits"))?;
                    let root = Path::new(&line_rec.path);
                    let cfg = repo.load_effective_config(Some(root))?;
                    let decl = cfg.caches.get(artifact).ok_or_else(|| anyhow!("cache '{artifact}' not declared in layr.toml"))?;
                    check_cache_source(&repo, root, Some(&line), &cfg, Some(artifact))?;
                    let platform = PlatformKey::for_workspace(&decl.adapter, root);
                    let dir = CacheManager::declared_dir(&repo, root, Some(&line), artifact, decl)?;
                    if nothing_to_save(&decl.adapter, &dir)? {
                        bail!("cache '{artifact}' directory '{}' is missing or empty", decl.path);
                    }
                    return match CacheManager::save_declared(
                        &repo,
                        root,
                        &dir,
                        true,
                        head,
                        artifact,
                        decl,
                        &platform,
                        &mut Default::default(),
                    )? {
                        SaveOutcome::Published(entry) => to_json(entry),
                        SaveOutcome::Skipped(skip) => to_json(json!({ "skipped": skip })),
                    };
                }
                if a.amend && a.message.as_deref().is_some_and(|m| m.trim().is_empty()) {
                    bail!("commit message cannot be empty");
                }
                let (message, layer) = (non_empty(a.message), non_empty(a.layer));
                let paths = match a.paths {
                    Some(raw) if raw.is_empty() => {
                        bail!("parameter `paths` cannot be empty (omit `paths` to snapshot all changes)")
                    }
                    Some(raw) if raw.iter().any(|p| p.trim().is_empty()) => {
                        bail!("parameter `paths` cannot contain blank entries")
                    }
                    Some(raw) => resolve_cli_paths(&req_ctx, &repo, &line, &raw)?,
                    None => vec![],
                };
                if a.checkpoint {
                    if a.amend {
                        bail!("cannot combine `amend` with `checkpoint`");
                    }
                    return to_json(execute_checkpoint_save(&req_ctx, message)?);
                }
                let msg = match message {
                    Some(m) => m,
                    None if a.amend => String::new(),
                    None => bail!("pass `message` to commit, or `checkpoint: true` to save a working-copy checkpoint"),
                };
                to_json(execute_commit_and_sync(
                    &req_ctx,
                    &repo,
                    &line,
                    CommitOptions { message: msg, layer, paths, amend: a.amend, ..Default::default() },
                )?)
            }
            "layr_undo" => {
                let a: UndoArgs = de_args(args)?;
                let repo = req_ctx.open_repo()?;
                let reason = opt_str(&a.reason);
                if let Some(ep) = a.checkpoint {
                    let (val, _) = discard(&repo, &req_ctx.active_line(), reason, || {
                        execute_checkpoint_rollback(&req_ctx, &repo, Some(ep))
                    })?;
                    return to_json(val);
                }
                if a.log {
                    return to_json(repo.op_log(50)?);
                }
                if a.expected_op_id.as_deref().is_some_and(|s| s.trim().is_empty()) {
                    bail!("parameter `expected_op_id` cannot be empty");
                }
                to_json(undo_with_fuse_sync(&req_ctx, &repo, a.expected_op_id.as_deref(), reason)?.0)
            }
            "layr_run" => {
                let mut opts: cmd_surface::UnifiedRunOptions = de_args(args)?;
                opts.validate()?;
                if let Some(range) = opts.bisect {
                    return to_json(execute_bisect_range(&req_ctx, &range, opts.on_peer, opts.command)?);
                }
                if let Some(name) = opts.memo {
                    let lease = layr_run::resolve_lease_mode(opts.exclusive, opts.slots, opts.no_lease)?;
                    opts.memo_options.workspace = req_ctx.cwd.clone();
                    req_ctx.project.get_or_insert_with(|| "default".into());
                    return to_json(opts.memo_options.execute(&req_ctx, name, opts.command, None, lease)?);
                }
                Ok(jobs::dispatch(&req_ctx, opts)?.to_string())
            }
            "layr_land" => {
                let a: LandArgs = de_args(args)?;
                let extra = LandExtra {
                    preview: a.preview,
                    message: non_empty(a.message),
                    rebase: a.rebase,
                    close: a.close,
                    allow_conflicts: false,
                };
                use LandOutcome::*;
                match execute_land(&req_ctx, non_empty(a.rev), a.queue, non_empty(a.target), None, a.expect, extra)? {
                    Preview(report, _) => Ok(report.to_string()),
                    Queued(ch) => to_json(ch),
                    Merged { result, closed_line, kept_open_reason } => {
                        Ok(land_merged_json(&result, closed_line.as_deref(), kept_open_reason.as_deref())?.to_string())
                    }
                }
            }
            "layr_close" => {
                let a: CloseArgs = de_args(args)?;
                let reason = opt_str(&a.reason);
                let repo = req_ctx.open_repo()?;
                refuse_close_if_cwd_inside(&repo, env::current_dir().ok().as_deref(), &a.name)?;
                refuse_close_if_cwd_inside(&repo, Some(&req_ctx.cwd), &a.name)?;
                let (_, warning) = discard(&repo, &a.name, reason, || close_line_checked(&req_ctx, &repo, &a.name, a.force))?;
                let note_warning = warning.map(|e| format!("line closed, but failed to record reason note: {e}"));
                to_json(json!({ "closed": a.name, "force": a.force, "reason": reason, "warning": note_warning }))
            }
            other => bail!("unknown MCP tool '{other}'"),
        }
    };

    if let Some(req_keys) = tool["inputSchema"].get("required").and_then(Value::as_array) {
        for key in req_keys.iter().filter_map(Value::as_str) {
            if args.get(key).and_then(Value::as_str).is_none_or(str::is_empty) {
                return InvalidParams(format!("missing required parameter `{key}`"));
            }
        }
    }
    match run() {
        Ok(out) => Handled(Ok(out)),
        Err(e) => match e.downcast_ref::<InvalidParamsError>() {
            Some(ip) => InvalidParams(ip.0.clone()),
            None => Handled(Err(e)),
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
    let mut req: JsonRpcReq = match from_str(trimmed) {
        Ok(r) => r,
        Err(e) => return to_json(JsonRpcResp::err(None, -32700, format!("parse error: {e}"))).ok(),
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
                InProcessDispatch::Handled(res) => {
                    let (text, is_error) = match res {
                        Ok(o) => (o, false),
                        Err(e) => (e.to_string(), true),
                    };
                    JsonRpcResp::ok(req.id, json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }))
                }
                InProcessDispatch::InvalidParams(msg) => JsonRpcResp::err(req.id, -32602, msg),
            }
        }
        other => JsonRpcResp::err(req.id, -32601, format!("method not found: {other}")),
    };
    to_json(resp).ok()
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
