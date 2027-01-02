use super::*;
use layr_collab::{AttachmentKind, add_review, attach_with_blobs, open_change};
use layr_core::{CommitOptions, Repo};
use std::path::PathBuf;

fn test_ctx() -> CliCtx {
    CliCtx {
        home: PathBuf::from("/tmp/layr-mcp-test"),
        project: Some("demo".into()),
        line: Some("main".into()),
        explicit_project: Some("demo".into()),
        explicit_line: Some("main".into()),
        json: false,
        cwd: PathBuf::from("."),
        ..Default::default()
    }
}

#[test]
fn mcp_initialize_and_tools_list_return_valid_schema() {
    let ctx = test_ctx();
    let init_raw = handle_mcp_line(&ctx, r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#).unwrap();
    let init: Value = serde_json::from_str(&init_raw).unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "layr");
    assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
    assert!(init["result"]["instructions"].as_str().unwrap().contains("layr_status"));

    let list_raw = handle_mcp_line(&ctx, r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#).unwrap();
    assert!(list_raw.len() < 5_000, "tools/list schema must stay compact (<5.0 KB), got {} bytes", list_raw.len());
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
    assert!(handle_mcp_line(&ctx, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,).is_none());
}

#[test]
fn selectors_are_checked_before_side_effects() {
    let home = std::env::temp_dir().join(format!("selectors-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "demo").unwrap();
    let cwd = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    let ctx = CliCtx {
        home: home.clone(),
        project: Some("demo".into()),
        line: Some("main".into()),
        explicit_project: None,
        explicit_line: None,
        json: true,
        cwd: cwd.clone(),
        ..Default::default()
    };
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
    let count = || {
        repo.db
            .read(|db| {
                Ok(db.query_row("SELECT (SELECT count(*) FROM run_logs), (SELECT count(*) FROM op_log)", [], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                })?)
            })
            .unwrap()
    };
    let before = count();
    for args in [
        json!({"reV":old}),
        json!({"rev":"check:undefined"}),
        json!({"worker":true}),
        json!({"work":true,"rev":"@"}),
        json!({"slots":0,"exclusive":true}),
        json!({"slots":0,"no_lease":true}),
        json!({"rev":" "}),
        json!({"control":{"bg":true}}),
        json!({"bg":true,"on_peer":"peer"}),
    ] {
        let mut args = args;
        args["command"] = json!(["true"]);
        assert!(call("layr_run", args.clone()).is_none(), "{args}");
    }
    for args in [
        json!({"name":"bad","from":"main","from_line":"main"}),
        json!({"name":"bad","from_lien":"main"}),
        json!({"name":"bad","from_line":""}),
    ] {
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
    let home = std::env::temp_dir().join(format!("layr2-mcp-write-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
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
        ..Default::default()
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
    let home = std::env::temp_dir().join(format!("layr2-mcp-inproc-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
    let _ = std::fs::remove_dir_all(&home);
    let repo = Repo::init(&home, "agentproj").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

    std::fs::write(main_dir.join("lib.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
    let c1 = repo.commit("main", CommitOptions { message: "init lib".into(), ..Default::default() }).unwrap();
    let c1_oid = c1[0].oid.clone();

    std::fs::write(main_dir.join("lib.rs"), "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n").unwrap();
    let c2 = repo.commit("main", CommitOptions { message: "add gamma".into(), ..Default::default() }).unwrap();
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
    std::fs::write(PathBuf::from(&sib.path).join("lib.rs"), "fn alpha() {}\nfn beta() {}\nfn gamma_wip() {}\n").unwrap();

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
    let file_dto: layr_api::FileAtRev =
        serde_json::from_str(&mcp_ok_text(10, json!({ "name": "layr_show", "arguments": { "rev": &c1_oid, "path": "lib.rs" } })))
            .unwrap();
    assert_eq!(file_dto.oid, c1_oid);
    assert_eq!(file_dto.content, "fn alpha() {}\nfn beta() {}\n");

    // 2. layr_why at c2 covers lines 1-2 (c1) and line 3 (c2) in one call
    let why_all_dto: layr_api::WhyReport =
        serde_json::from_str(&mcp_ok_text(11, json!({ "name": "layr_why", "arguments": { "rev": &c2_oid, "path": "lib.rs" } })))
            .unwrap();
    assert_eq!(why_all_dto.origins.len(), 2);
    assert_eq!(why_all_dto.origins[0].oid, c1_oid);
    assert_eq!(why_all_dto.origins[1].oid, c2_oid);

    // 3. layr_status(path) on main sees agent-2's live working tree edit BEFORE main edits!
    let who_dto: layr_api::WhoElseReport =
        serde_json::from_str(&mcp_ok_text(12, json!({ "name": "layr_status", "arguments": { "path": "lib.rs" } }))).unwrap();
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
    let st_dto: layr_api::StatusReport =
        serde_json::from_str(&mcp_ok_text(122, json!({ "name": "layr_status", "arguments": { "cwd": &sib.path } }))).unwrap();
    assert!(st_dto.checks_at_head.iter().any(|c| c.name == "unit" && c.exit_code == Some(0)));
    assert!(st_dto.next.iter().any(|n| n.contains("layr snap")));

    // 3a-3. layr_log returns compact entries without tree_id bloat.
    let log_arr: Vec<Value> =
        serde_json::from_str(&mcp_ok_text(123, json!({ "name": "layr_log", "arguments": { "limit": 5 } }))).unwrap();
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
    let all_notes: Vec<_> = why_dto.origins.iter().flat_map(|o| o.notes.iter()).chain(why_dto.path_notes.iter()).collect();
    assert!(
        all_notes.iter().any(|n| n.tag == "rejected" && n.body.contains("gamma_wip")),
        "expected rejected note from layr_close(reason) in layr_why, got {why_dto:?}"
    );

    // 5. layr_review lists and shows the change
    let rev_text = mcp_ok_text(14, json!({ "name": "layr_review", "arguments": { "id": &ch.id } }));
    assert!(rev_text.contains("LGTM, clean helper"));

    // 6. Array arguments are rejected with JSON-RPC InvalidParams (-32602) without mutating state,
    //    and explicit `null` for optional booleans is treated as false.
    let arr_resp = mcp_call(15, json!({ "name": "layr_fork", "arguments": ["should-not-create"] }));
    assert_eq!(arr_resp["error"]["code"], -32602);
    assert!(repo.get_line("should-not-create").unwrap().is_none());

    let null_bool_resp = mcp_call(16, json!({ "name": "layr_undo", "arguments": { "log": null, "checkpoint": null } }));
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
    mcp_ok_text(23, json!({ "name": "layr_undo", "arguments": { "cwd": main_dir.to_string_lossy(), "expected_op_id": op } }));
    let head_undone = repo.get_line("main").unwrap().unwrap().layer_heads["main"].clone();
    assert_eq!(head_undone, head_before, "layr_undo did not restore head_before");

    // 11. Bare layr_snap (no message, no checkpoint, no artifact) returns an explicit error,
    //     empty/missing artifact dirs are refused, and explicit `cwd` overrides server `-l` line (N2).
    let bare_snap = mcp_call(24, json!({ "name": "layr_snap", "arguments": { "cwd": main_dir.to_string_lossy() } }));
    assert_eq!(bare_snap["result"]["isError"], true);
    assert!(bare_snap["result"]["content"][0]["text"].as_str().unwrap().contains("checkpoint"));

    std::fs::write(main_dir.join("layr.toml"), "[caches.sdk]\npath = \"sdk\"\nadapter = \"none\"\n").unwrap();
    std::fs::create_dir_all(main_dir.join("sdk")).unwrap();
    let empty_art =
        mcp_call(26, json!({ "name": "layr_snap", "arguments": { "cwd": main_dir.to_string_lossy(), "artifact": "sdk" } }));
    assert_eq!(empty_art["result"]["isError"], true, "empty non-history artifact dir must be refused: {empty_art}");
    assert!(empty_art["result"]["content"][0]["text"].as_str().unwrap().contains("missing or empty"));
    let _ = std::fs::remove_dir_all(main_dir.join("sdk"));
    let _ = std::fs::remove_file(main_dir.join("layr.toml"));

    let tmp_outside = std::env::temp_dir().join(format!("layr-mcp-outside-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&tmp_outside).unwrap();
    let pinned_ctx =
        CliCtx::resolve_at(Some(home.clone()), Some("demo".into()), Some("main".into()), false, main_dir.clone()).unwrap();
    std::fs::write(main_dir.join("dirty.txt"), "must not commit via outside cwd\n").unwrap();
    let outside_snap_raw = handle_mcp_line(
        &pinned_ctx,
        &json!({ "jsonrpc": "2.0", "id": 25, "method": "tools/call", "params": { "name": "layr_snap", "arguments": { "cwd": tmp_outside.to_string_lossy(), "message": "oops" } } }).to_string(),
    ).unwrap();
    let outside_snap: Value = serde_json::from_str(&outside_snap_raw).unwrap();
    assert_eq!(outside_snap["result"]["isError"], true, "outside cwd must not inherit server -l line: {outside_snap}");
    assert_eq!(repo.get_line("main").unwrap().unwrap().layer_heads["main"], head_before);
    let _ = std::fs::remove_dir_all(&tmp_outside);

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn every_declared_mcp_tool_is_exercised_by_tests() {
    use std::collections::BTreeSet;
    use syn::{
        ExprLit, ExprMacro, Lit,
        visit::{self, Visit},
    };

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
                    |input: syn::parse::ParseStream<'_>| Self::scan_nested_objects(input, &mut self.dispatched),
                    node.mac.tokens.clone(),
                );
            }
            visit::visit_expr_macro(self, node);
        }
    }

    let manifest_dir =
        std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));

    let mut collector = ToolCallCollector { dispatched: BTreeSet::new() };
    let mcp_src = std::fs::read_to_string(manifest_dir.join("src/mcp_tests.rs")).unwrap();
    let mcp_ast = syn::parse_file(&mcp_src).unwrap();
    for item in &mcp_ast.items {
        if let syn::Item::Fn(f) = item {
            let name = f.sig.ident.to_string();
            if name != "mcp_initialize_and_tools_list_return_valid_schema"
                && name != "every_declared_mcp_tool_is_exercised_by_tests"
            {
                collector.visit_item_fn(f);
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
    assert!(missing.is_empty(), "MCP tools declared in TOOLS have no `tools/call` test exercising them: {missing:?}");
}

#[test]
fn mcp_blame_sys_stats_amend_bisect_and_pickaxe() {
    let home = std::env::temp_dir().join(format!("mcp-parity-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "demo").unwrap();
    let cwd = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    let ctx = CliCtx {
        home: home.clone(),
        project: Some("demo".into()),
        line: Some("main".into()),
        explicit_project: None,
        explicit_line: None,
        json: true,
        cwd: cwd.clone(),
        ..Default::default()
    };
    let send = |req: Value| -> Value {
        let raw = handle_mcp_line(&ctx, &req.to_string()).unwrap();
        let resp: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(resp["result"]["isError"], false, "MCP call failed: {resp}");
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    std::fs::write(cwd.join("a.txt"), "line1\nMAGIC_NEEDLE\nline3\n").unwrap();
    let c1 = send(
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"layr_snap","arguments":{"message":"initial"}}}),
    )[0]["oid"]
        .as_str()
        .unwrap()
        .to_string();

    // Amend tip commit via MCP `layr_snap(amend=true)` (first with new message, then reusing message).
    std::fs::write(cwd.join("a.txt"), "line1\nMAGIC_NEEDLE\nline3 amended\n").unwrap();
    let c1_amended = send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"layr_snap","arguments":{"message":"initial amended","amend":true}}}))[0]["oid"]
        .as_str().unwrap().to_string();
    assert_ne!(c1_amended, c1);
    assert!(repo.get_commit(&c1_amended).unwrap().unwrap().parents.is_empty());
    std::fs::write(cwd.join("a.txt"), "line1\nMAGIC_NEEDLE\nline3 amended 2\n").unwrap();
    let c1_reused =
        send(json!({"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"layr_snap","arguments":{"amend":true}}}))[0]
            ["oid"]
            .as_str()
            .unwrap()
            .to_string();
    assert_eq!(repo.get_commit(&c1_reused).unwrap().unwrap().message, "initial amended");
    let c1_amended = c1_reused;

    // Add a broken commit for bisect and a third commit that does not change MAGIC_NEEDLE count.
    std::fs::write(cwd.join("flag.txt"), "bad\n").unwrap();
    let c2 = send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"layr_snap","arguments":{"message":"introduce bad"}}}))[0]["oid"]
        .as_str().unwrap().to_string();
    std::fs::write(cwd.join("other.txt"), "noise\n").unwrap();
    let c3 =
        send(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"layr_snap","arguments":{"message":"noise"}}}))
            [0]["oid"]
            .as_str()
            .unwrap()
            .to_string();

    // `layr_blame`: compact deduplicated commits map + line range.
    let blame = send(
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"layr_blame","arguments":{"path":"a.txt","start_line":2,"end_line":3}}}),
    );
    assert_eq!(blame["lines"].as_array().unwrap().len(), 2, "{blame}");
    assert_eq!(blame["commits"].as_object().unwrap().len(), 1, "expected deduplicated commits map: {blame}");

    // `layr_sys_stats`: returns cache stats object.
    let stats = send(json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"layr_sys_stats","arguments":{}}}));
    assert!(stats.get("caches").is_some() && stats.get("action_cache").is_some(), "{stats}");

    // `layr_log(pickaxe=...)`: returns only the commit changing MAGIC_NEEDLE count.
    let picked = send(
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"layr_log","arguments":{"pickaxe":"MAGIC_NEEDLE"}}}),
    );
    let picked_arr = picked.as_array().unwrap();
    assert_eq!(picked_arr.len(), 1, "{picked}");
    assert_eq!(picked_arr[0]["oid"], c1_amended);

    // `layr_run(bisect=...)`: locates c2 as first bad commit, and rejects incompatible `rev`.
    let bis = send(json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"layr_run","arguments":{
        "bisect": format!("{c1_amended}..{c3}"),
        "command": ["sh", "-c", "test ! -f flag.txt"]
    }}}));
    assert_eq!(bis["first_bad_oid"], c2, "{bis}");
    let bad_bis_raw = handle_mcp_line(
        &ctx,
        &json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"layr_run","arguments":{
            "bisect": format!("{c1_amended}..{c3}"), "rev": "@", "command": ["true"]
        }}})
        .to_string(),
    )
    .unwrap();
    let bad_bis: Value = serde_json::from_str(&bad_bis_raw).unwrap();
    assert_eq!(bad_bis["result"]["isError"], true, "bisect+rev must fail: {bad_bis}");

    // `layr_close`: refuse when requested `cwd` is inside the line, succeed when outside.
    let feat = repo.line_new("mcp-guard", Some(&c3), None).unwrap();
    let inside_raw = handle_mcp_line(
        &ctx,
        &json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"layr_close","arguments":{
            "name": "mcp-guard", "cwd": feat.path
        }}})
        .to_string(),
    )
    .unwrap();
    let inside: Value = serde_json::from_str(&inside_raw).unwrap();
    assert_eq!(inside["result"]["isError"], true, "layr_close with cwd inside line must refuse: {inside}");
    assert!(repo.get_line("mcp-guard").unwrap().is_some(), "mcp-guard must remain open after refusal");
    let closed = send(json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"layr_close","arguments":{
        "name": "mcp-guard", "cwd": cwd.to_string_lossy()
    }}}));
    assert_eq!(closed["closed"], "mcp-guard");
    assert!(repo.get_line("mcp-guard").unwrap().is_none(), "mcp-guard must close when cwd is outside");

    let _ = std::fs::remove_dir_all(&home);
}
