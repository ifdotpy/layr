//! Native Model Context Protocol (`MCP`) stdio JSON-RPC 2.0 server (`layr mcp serve`).
//!
//! Gives AI coding agents direct structured access to Layr's core state & compute primitives
//! (`layr_status`, `layr_fork`, `layr_close`, `layr_snap`, `layr_undo`, `layr_diff`,
//! `layr_log`, `layr_run`, `layr_land`, `layr_sys_stats`) without fragile shell parsing.

use crate::context::CliCtx;
use anyhow::Result;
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

fn tool_definitions() -> Value {
    json!({
        "tools": [
            {
                "name": "layr_status",
                "description": "Show working copy status, stacked layers, and live overlap radar across parallel workspaces.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "cwd": { "type": "string", "description": "Optional workspace directory path" }
                    }
                }
            },
            {
                "name": "layr_fork",
                "description": "Open an instant CoW workspace (or list all workspaces when `name` is omitted).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "New workspace name (omit to list)" },
                        "from": { "type": "string", "description": "Optional starting rev, branch, or crash:<state_id>" },
                        "mount": { "type": "array", "items": { "type": "string" }, "description": "Warm named caches (e.g. [\"target\"])" },
                        "no_private": { "type": "boolean", "description": "Hide E2EE private layers for isolated agents" },
                        "read_only": { "type": "boolean", "description": "Mount workspace read-only" },
                        "cwd": { "type": "string" }
                    }
                }
            },
            {
                "name": "layr_close",
                "description": "Close and remove a local CoW workspace (undoable via layr_undo).",
                "inputSchema": {
                    "type": "object",
                    "required": ["name"],
                    "properties": {
                        "name": { "type": "string" },
                        "force": { "type": "boolean" },
                        "cwd": { "type": "string" }
                    }
                }
            },
            {
                "name": "layr_snap",
                "description": "Snapshot code (advances HEAD), save a 1ms checkpoint (`checkpoint: true`), or snapshot a binary artifact (`artifact`) without moving HEAD.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "message": { "type": "string", "description": "Snapshot message" },
                        "layer": { "type": "string", "description": "Target layer (main, internal, private)" },
                        "checkpoint": { "type": "boolean", "description": "Save a 1ms working-copy checkpoint without moving HEAD" },
                        "artifact": { "type": "string", "description": "Artifact/cache name or path (never advances HEAD)" },
                        "format": { "type": "string", "description": "Artifact format: tree, erofs, ext4, or crash" },
                        "cwd": { "type": "string" }
                    }
                }
            },
            {
                "name": "layr_undo",
                "description": "Atomically undo the last Layr operation, inspect the op-log (`log: true`), or rollback a checkpoint epoch.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "log": { "type": "boolean", "description": "List op-log entries instead of undoing" },
                        "checkpoint": { "type": "integer", "description": "Checkpoint epoch number to roll back to" },
                        "cwd": { "type": "string" }
                    }
                }
            },
            {
                "name": "layr_diff",
                "description": "Show unified diff of the working copy or between two revisions.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "rev1": { "type": "string" },
                        "rev2": { "type": "string" },
                        "layer": { "type": "string" },
                        "cwd": { "type": "string" }
                    }
                }
            },
            {
                "name": "layr_log",
                "description": "Show commit graph (supports revsets like `@`, `main..@`).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "revset": { "type": "string" },
                        "limit": { "type": "integer" },
                        "cwd": { "type": "string" }
                    }
                }
            },
            {
                "name": "layr_run",
                "description": "Run a declared check, memoized command (`memo`), or arbitrary command with optional `--freeze-on-fail` and `--sandbox`.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "check": { "type": "string", "description": "Named check from layr.toml" },
                        "memo": { "type": "string", "description": "Memoization cache name" },
                        "on_peer": { "type": "string", "description": "Run remotely on a paired peer" },
                        "freeze_on_fail": { "type": "boolean" },
                        "sandbox": { "type": "boolean" },
                        "command": { "type": "array", "items": { "type": "string" } },
                        "cwd": { "type": "string" }
                    }
                }
            },
            {
                "name": "layr_land",
                "description": "Land a workspace/revision into a target branch with optional `--expect` CAS or `--queue`.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "rev": { "type": "string" },
                        "target": { "type": "string" },
                        "expect": { "type": "string" },
                        "queue": { "type": "boolean" },
                        "speculative": { "type": "boolean" },
                        "cwd": { "type": "string" }
                    }
                }
            },
            {
                "name": "layr_sys_stats",
                "description": "Show build-cache and `layr-cc` action-cache statistics (including Direct Mode and peer remote hits).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "cwd": { "type": "string" }
                    }
                }
            }
        ]
    })
}

fn invoke_self_cli(ctx: &CliCtx, cwd_override: Option<&str>, args: &[String]) -> (bool, String) {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return (false, format!("failed to locate layr executable: {e}")),
    };
    let mut cmd = Command::new(exe);
    cmd.arg("--home").arg(&ctx.home);
    if let Some(ref p) = ctx.project {
        cmd.arg("--project").arg(p);
    }
    if let Some(ref l) = ctx.line {
        cmd.arg("--line").arg(l);
    }
    cmd.args(args);
    let workdir = cwd_override
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.cwd.clone());
    if workdir.is_dir() {
        cmd.current_dir(&workdir);
    }
    match cmd.output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let combined = if stderr.trim().is_empty() {
                stdout.to_string()
            } else if stdout.trim().is_empty() {
                stderr.to_string()
            } else {
                format!("{stdout}\n{stderr}")
            };
            (out.status.success(), combined)
        }
        Err(e) => (false, format!("failed executing layr {:?}: {e}", args)),
    }
}

fn build_tool_args(name: &str, args: &Value) -> Result<Vec<String>, String> {
    let str_opt = |k: &str| args.get(k).and_then(Value::as_str).map(ToOwned::to_owned);
    let bool_opt = |k: &str| args.get(k).and_then(Value::as_bool).unwrap_or(false);

    match name {
        "layr_status" => Ok(vec!["--json".into(), "status".into()]),
        "layr_sys_stats" => Ok(vec!["--json".into(), "sys".into(), "stats".into()]),
        "layr_fork" => {
            let mut v = vec!["fork".into()];
            if let Some(n) = str_opt("name") {
                v.push(n);
            } else {
                v.push("--list".into());
                v.insert(0, "--json".into());
            }
            if let Some(f) = str_opt("from") {
                v.push("--from".into());
                v.push(f);
            }
            if let Some(arr) = args.get("mount").and_then(Value::as_array) {
                let names: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
                if !names.is_empty() {
                    v.push("--mount".into());
                    v.push(names.join(","));
                }
            }
            if bool_opt("no_private") {
                v.push("--no-private".into());
            }
            if bool_opt("read_only") {
                v.push("--read-only".into());
            }
            Ok(v)
        }
        "layr_close" => {
            let target = str_opt("name").ok_or_else(|| "missing required parameter `name`".to_string())?;
            let mut v = vec!["close".into(), target];
            if bool_opt("force") {
                v.push("--force".into());
            }
            Ok(v)
        }
        "layr_snap" => {
            let mut v = vec!["snap".into()];
            if let Some(art) = str_opt("artifact") {
                v.push("--artifact".into());
                v.push(art);
                if let Some(fmt) = str_opt("format") {
                    v.push("--format".into());
                    v.push(fmt);
                }
            } else {
                if bool_opt("checkpoint") {
                    v.push("--checkpoint".into());
                }
                if let Some(msg) = str_opt("message") {
                    v.push("-m".into());
                    v.push(msg);
                }
                if let Some(layer) = str_opt("layer") {
                    v.push("--layer".into());
                    v.push(layer);
                }
            }
            Ok(v)
        }
        "layr_undo" => {
            let mut v = vec!["undo".into()];
            if bool_opt("log") {
                v.push("--log".into());
            }
            if let Some(cp) = args.get("checkpoint").and_then(Value::as_u64) {
                v.push("--checkpoint".into());
                v.push(cp.to_string());
            }
            Ok(v)
        }
        "layr_diff" => {
            let mut v = vec!["diff".into()];
            if let Some(r1) = str_opt("rev1") {
                v.push(r1);
            }
            if let Some(r2) = str_opt("rev2") {
                v.push(r2);
            }
            if let Some(l) = str_opt("layer") {
                v.push("--layer".into());
                v.push(l);
            }
            Ok(v)
        }
        "layr_log" => {
            let mut v = vec!["--json".into(), "log".into()];
            if let Some(rs) = str_opt("revset") {
                v.push(rs);
            }
            if let Some(lim) = args.get("limit").and_then(Value::as_u64) {
                v.push("-n".into());
                v.push(lim.to_string());
            }
            Ok(v)
        }
        "layr_run" => {
            let mut v = vec!["run".into()];
            if let Some(chk) = str_opt("check") {
                v.push("--check".into());
                v.push(chk);
            }
            if let Some(memo) = str_opt("memo") {
                v.push("--memo".into());
                v.push(memo);
            }
            if let Some(peer) = str_opt("on_peer") {
                v.push("--on".into());
                v.push(peer);
            }
            if bool_opt("freeze_on_fail") {
                v.push("--freeze-on-fail".into());
            }
            if bool_opt("sandbox") {
                v.push("--sandbox".into());
            }
            if let Some(arr) = args.get("command").and_then(Value::as_array) {
                let parts: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect();
                if !parts.is_empty() {
                    v.push("--".into());
                    v.extend(parts);
                }
            }
            Ok(v)
        }
        "layr_land" => {
            let mut v = vec!["land".into()];
            if let Some(r) = str_opt("rev") {
                v.push(r);
            }
            if let Some(t) = str_opt("target") {
                v.push("--target".into());
                v.push(t);
            }
            if let Some(exp) = str_opt("expect") {
                v.push("--expect".into());
                v.push(exp);
            }
            if bool_opt("queue") {
                v.push("--queue".into());
            }
            if bool_opt("speculative") {
                v.push("--speculative".into());
            }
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
                }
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
            let cwd_override = arguments.get("cwd").and_then(Value::as_str);
            match build_tool_args(name, &arguments) {
                Ok(cli_args) => {
                    let (ok, output) = invoke_self_cli(ctx, cwd_override, &cli_args);
                    JsonRpcResp {
                        jsonrpc: "2.0",
                        id: req.id,
                        result: Some(json!({
                            "content": [{ "type": "text", "text": output }],
                            "isError": !ok,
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

    fn test_ctx() -> CliCtx {
        CliCtx {
            home: PathBuf::from("/tmp/layr-mcp-test"),
            project: Some("demo".into()),
            line: Some("main".into()),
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

        let list_raw = handle_mcp_line(
            &ctx,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        )
        .unwrap();
        let list: Value = serde_json::from_str(&list_raw).unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for required in [
            "layr_status",
            "layr_fork",
            "layr_close",
            "layr_snap",
            "layr_undo",
            "layr_run",
            "layr_land",
            "layr_sys_stats",
        ] {
            assert!(names.contains(&required), "missing MCP tool {required}");
        }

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
            build_tool_args("layr_run", &json!({"memo": "unit", "freeze_on_fail": true, "command": ["cargo", "test"]})).unwrap(),
            vec!["run", "--memo", "unit", "--freeze-on-fail", "--", "cargo", "test"]
        );
    }
}
