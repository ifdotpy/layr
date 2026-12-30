use crate::support::{layr_bin, layr_ok, run_layr, tmp_dir};
use std::fs;
use std::process::Command;

#[test]
fn e2e_v23_unified_cli_surface_and_legacy_aliases() {
    let home = tmp_dir("v23-surface");

    // 1. `--help` exposes ONLY the clean unified v2.3 commands and hides legacy v2 aliases.
    let help = layr_ok(&home, None, &["--help"]);
    for expected in [
        "  new ",
        "  fork ",
        "  close ",
        "  snap ",
        "  status ",
        "  diff ",
        "  log ",
        "  undo ",
        "  run ",
        "  layer ",
        "  review ",
        "  land ",
        "  release ",
        "  pull ",
        "  push ",
        "  trust ",
        "  daemon ",
        "  sys ",
        "  git ",
        "  cache ",
        "  mcp ",
    ] {
        assert!(help.contains(expected), "missing v2.3 command `{expected}` in --help:\n{help}");
    }
    for hidden in
        ["  commit ", "  line ", "  merge ", "  peer ", "  host ", "  node ", "  debug ", "  change ", "  queue ", "  protect "]
    {
        assert!(!help.contains(hidden), "legacy command `{hidden}` should be hidden from --help:\n{help}");
    }

    // 2. Project init (`layr new`), code snapshot (`layr snap "msg"`), and workspace lifecycle (`fork` / `close`).
    layr_ok(&home, None, &["new", "surface"]);
    let main_dir = home.join("projects/surface/lines/main");
    fs::write(
        main_dir.join("layr.toml"),
        "[caches.target]\npath = \"target\"\nadapter = \"cargo\"\n\n[checks.ok]\ncommand = \"true\"\n",
    )
    .unwrap();
    fs::write(main_dir.join("hello.txt"), "v1\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "initial v2.3 snap"]);

    let head_before_artifact = layr_ok(&home, Some(&main_dir), &["git", "rev-parse", "@"]).trim().to_string();

    // 3. Artifact snapshot (`layr snap --artifact target`) MUST NOT move HEAD. The build starts
    //    from an empty directory Layr recorded.
    layr_ok(&home, Some(&main_dir), &["cache", "warm", "target"]);
    fs::create_dir_all(main_dir.join("target/debug")).unwrap();
    fs::write(main_dir.join("target/debug/out.rlib"), "fake-rlib").unwrap();
    let art_out = layr_ok(&home, Some(&main_dir), &["snap", "--artifact", "target", "--format", "tree"]);
    assert!(art_out.contains("Saved cache 'target'"), "unexpected artifact snap output: {art_out}");
    let head_after_artifact = layr_ok(&home, Some(&main_dir), &["git", "rev-parse", "@"]).trim().to_string();
    assert_eq!(head_before_artifact, head_after_artifact, "--artifact must never advance HEAD");

    // 4. `layr fork` (create + list), `layr run check:ok`, `layr review`, `layr land`, `layr close`.
    layr_ok(&home, Some(&main_dir), &["fork", "agent-1"]);
    let fork_list = layr_ok(&home, Some(&main_dir), &["fork"]);
    assert!(fork_list.contains("agent-1") && fork_list.contains("main"), "fork list: {fork_list}");

    let a1_dir = home.join("projects/surface/lines/agent-1");
    fs::write(a1_dir.join("feature.txt"), "from agent-1\n").unwrap();
    layr_ok(&home, Some(&a1_dir), &["snap", "--checkpoint", "-m", "wip"]);
    let cps = layr_ok(&home, Some(&a1_dir), &["undo", "--checkpoints"]);
    assert!(cps.contains("wip"), "checkpoints output: {cps}");

    layr_ok(&home, Some(&a1_dir), &["snap", "-m", "add feature"]);
    layr_ok(&home, Some(&a1_dir), &["run", "check:ok"]);

    let rev_open = layr_ok(&home, Some(&a1_dir), &["review", "open", "@", "--title", "Agent 1 change"]);
    let change_id = rev_open
        .split_whitespace()
        .find(|w| w.starts_with("chg-") || (w.len() >= 8 && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')))
        .unwrap_or("")
        .to_string();
    let rev_ls = layr_ok(&home, Some(&a1_dir), &["review", "ls"]);
    assert!(rev_ls.contains("Agent 1 change"), "review ls: {rev_ls}");
    if !change_id.is_empty() && rev_ls.contains(&change_id) {
        layr_ok(&home, Some(&a1_dir), &["review", "approve", &change_id]);
    }

    let a1_oid = layr_ok(&home, Some(&a1_dir), &["git", "rev-parse", "@"]).trim().to_string();
    layr_ok(&home, Some(&main_dir), &["land", &a1_oid, "--expect", &head_after_artifact]);
    assert_eq!(fs::read_to_string(main_dir.join("feature.txt")).unwrap(), "from agent-1\n");

    layr_ok(&home, Some(&main_dir), &["close", "agent-1", "--force"]);
    let op_log = layr_ok(&home, Some(&main_dir), &["undo", "--log"]);
    assert!(!op_log.trim().is_empty(), "undo --log should list operations");

    // 5. `layer`, `trust`, `daemon`, and `sys` surfaces.
    let layers_out = layr_ok(&home, Some(&main_dir), &["layer", "ls"]);
    assert!(layers_out.contains("main"), "layer ls: {layers_out}");
    let id_out = layr_ok(&home, Some(&main_dir), &["trust", "id"]);
    assert!(id_out.contains("Peer ID:"), "trust id: {id_out}");
    layr_ok(&home, Some(&main_dir), &["trust", "gate", "main", "--require", "ok"]);
    let d_stat = layr_ok(&home, Some(&main_dir), &["daemon", "status"]);
    assert!(d_stat.contains("layr-host:"), "daemon status: {d_stat}");
    let h_stat_json: serde_json::Value = serde_json::from_str(&layr_ok(&home, Some(&main_dir), &["host", "status", "--json"]))
        .expect("stopped host status --json must be valid JSON");
    assert_eq!(h_stat_json["running"], false);
    assert!(h_stat_json["state"].is_null() && h_stat_json["live"].is_null());
    let ver = layr_ok(&home, Some(&main_dir), &["sys", "version"]);
    assert!(ver.contains(&format!("layr version {}", env!("CARGO_PKG_VERSION"))), "sys version: {ver}");
    let node_missing = run_layr(
        &home,
        Some(&main_dir),
        &["daemon", "status", "--role", "node", "--socket", "/tmp/layr-nonexistent-node-e2e.sock"],
    );
    assert!(!node_missing.status.success(), "daemon status --role node should fail when socket is absent");
    let stats = layr_ok(&home, Some(&main_dir), &["sys", "stats"]);
    assert!(stats.contains("Action cache (layr-cc):"), "sys stats: {stats}");
    layr_ok(&home, Some(&main_dir), &["sys", "doctor"]);

    // 6. Native MCP stdio server (`layr mcp serve`) end-to-end tool call.
    use std::io::Write as _;
    let mut mcp_child = Command::new(layr_bin())
        .current_dir(&main_dir)
        .env("LAYR_HOME", &home)
        .args(["mcp", "serve"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = mcp_child.stdin.take().unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#).unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{}}}}"#).unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"layr_status","arguments":{{}}}}}}"#)
            .unwrap();
    }
    let mcp_out = mcp_child.wait_with_output().unwrap();
    assert!(mcp_out.status.success(), "layr mcp serve failed: {}", String::from_utf8_lossy(&mcp_out.stderr));
    let mcp_stdout = String::from_utf8_lossy(&mcp_out.stdout);
    assert!(mcp_stdout.contains("layr_status") && mcp_stdout.contains("layr_fork"), "mcp tools/list: {mcp_stdout}");
    assert!(mcp_stdout.contains("layer_heads"), "mcp layr_status call: {mcp_stdout}");

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn ls_lines_aliases_and_snap_prints_line_name() {
    let home = tmp_dir("ls-snap-scope");
    layr_ok(&home, None, &["init", "app"]);
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("a.txt"), "v1\n").unwrap();
    let main_snap = layr_ok(&home, Some(&main_dir), &["snap", "-m", "main commit"]);
    assert!(main_snap.starts_with("[main "), "expected [main <sha>], got: {main_snap}");

    layr_ok(&home, Some(&main_dir), &["fork", "feat-ui"]);
    let feat_dir = home.join("projects/app/lines/feat-ui");
    fs::write(feat_dir.join("a.txt"), "v2\n").unwrap();
    let feat_snap = layr_ok(&home, Some(&feat_dir), &["snap", "-m", "feat commit"]);
    assert!(feat_snap.starts_with("[feat-ui "), "expected [feat-ui <sha>], got: {feat_snap}");

    let fork_list = layr_ok(&home, Some(&main_dir), &["fork", "--list"]);
    let ls_out = layr_ok(&home, Some(&main_dir), &["ls"]);
    let lines_out = layr_ok(&home, Some(&main_dir), &["lines"]);
    assert_eq!(ls_out, fork_list);
    assert_eq!(lines_out, fork_list);
    assert!(ls_out.contains("feat-ui"));

    // `layr ls extra` must fail rather than creating a new line named `extra`.
    let bad = run_layr(&home, Some(&main_dir), &["ls", "extra"]);
    assert!(!bad.status.success(), "layr ls extra should fail");
    assert!(!home.join("projects/app/lines/extra").exists());

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn json_flag_never_emits_non_json_across_cli_surface() {
    let home = tmp_dir("json-contract");
    layr_ok(&home, None, &["init", "app"]);
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("a.txt"), "v1\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "base"]);

    let assert_json = |args: &[&str], expect_ok: bool| {
        let mut full = Vec::with_capacity(args.len() + 1);
        full.push("--json");
        full.extend_from_slice(args);
        let out = run_layr(&home, Some(&main_dir), &full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if expect_ok {
            assert!(out.status.success(), "`layr --json {}` failed:\nstdout={stdout}\nstderr={stderr}", args.join(" "));
            let _: serde_json::Value = serde_json::from_str(stdout.trim())
                .unwrap_or_else(|e| panic!("`layr --json {}` emitted non-JSON stdout ({e}): {stdout:?}", args.join(" ")));
        } else {
            assert!(!out.status.success(), "`layr --json {}` unexpectedly succeeded: {stdout}", args.join(" "));
            assert!(stdout.trim().is_empty(), "`layr --json {}` leaked non-empty stdout on error: {stdout:?}", args.join(" "));
            let err: serde_json::Value = serde_json::from_str(stderr.trim())
                .unwrap_or_else(|e| panic!("`layr --json {}` emitted non-JSON stderr ({e}): {stderr:?}", args.join(" ")));
            assert_eq!(err["ok"], false, "`layr --json {}` error JSON missing ok=false: {err}", args.join(" "));
            assert!(err["error"].is_string(), "`layr --json {}` error JSON missing error string: {err}", args.join(" "));
        }
        stderr.into_owned()
    };

    for ok_cmd in [
        &["host", "status"][..],
        &["host", "stop"],
        &["daemon", "status"],
        &["sys", "version"],
        &["sys", "stats"],
        &["sys", "gc", "--stats"],
        &["sys", "config", "list"],
        &["sys", "doctor"],
        &["status"],
        &["ls"],
        &["log"],
        &["diff"],
        &["why", "a.txt"],
        &["git", "rev-parse", "@"],
        &["git", "show", "@"],
        &["git", "ref", "list"],
        &["git", "stash", "list"],
        &["layer", "ls"],
        &["remote", "ls"],
        &["peer", "id"],
        &["peer", "list"],
        &["cache", "stats"],
        &["cache", "clean"],
        &["cache", "gc"],
        &["cache", "sweep", "--dry-run"],
        &["queue", "list"],
        &["review", "ls"],
        &["checkpoint", "list"],
        &["undo", "--log"],
        &["trust", "revoke", "nonexistent-peer"],
    ] {
        assert_json(ok_cmd, true);
    }

    for err_cmd in [
        &["undo", "--op", "op-nonexistent"][..],
        &["close", "nonexistent-line"],
        &["remote", "remove", "nonexistent-remote"],
        &["comment", "ch-nope", "--body", "hi"],
        &["screenshot", "ch-nope", "--file", "a.txt", "--caption", "hi"],
        &["peer", "join", "http://127.0.0.1:1", "000000", "--layer", "private"],
        &["peer", "grant", "nonexistent-peer", "read,write"],
        // Protocol / raw-passthrough subcommands must never leak plain stdout under --json.
        &["git", "fsmonitor", "2", ""],
        &["cache", "cc", "--", "/bin/echo", "plain"],
    ] {
        assert_json(err_cmd, false);
    }

    // `cache save` keeps the JSON contract on success and on errors.
    fs::write(main_dir.join("layr.toml"), "version = 1\n[caches.out]\nadapter = \"exec\"\npath = \"out\"\n").unwrap();
    fs::write(main_dir.join(".gitignore"), "out/\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "declare exec cache"]);
    fs::create_dir_all(main_dir.join("out")).unwrap();
    fs::write(main_dir.join("out/artifact.bin"), "ok\n").unwrap();
    assert_json(&["cache", "save"], true);
    for args in [&["cache", "save", "--workspace", "missing"][..], &["snap", "--artifact", "out", "--format", "unknown"]] {
        assert_json(args, false);
    }

    // `run --memo <name> --freeze-on-fail --json` with non-zero exit + freeze must emit ONE valid JSON doc.
    let memo_fail = run_layr(
        &home,
        Some(&main_dir),
        &[
            "--json",
            "run",
            "--memo",
            "m-fail",
            "--freeze-on-fail",
            "--workspace",
            main_dir.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            "echo fail-out; exit 7",
        ],
    );
    assert_eq!(memo_fail.status.code(), Some(7), "memo failure exit code: {}", String::from_utf8_lossy(&memo_fail.stderr));
    let memo_json: serde_json::Value = serde_json::from_str(String::from_utf8_lossy(&memo_fail.stdout).trim())
        .expect("run --memo --freeze-on-fail --json must emit ONE valid JSON doc");
    assert_eq!(memo_json["exit_code"], 7);
    assert!(memo_json["freeze"]["state_id"].is_string(), "freeze report should be embedded: {memo_json}");

    // `land <rev> --queue --speculative --json` must emit ONE valid JSON doc with queued + outcomes.
    layr_ok(&home, Some(&main_dir), &["fork", "qspec"]);
    let qdir = home.join("projects/app/lines/qspec");
    fs::write(qdir.join("q.txt"), "q\n").unwrap();
    layr_ok(&home, Some(&qdir), &["snap", "-m", "qspec work"]);
    let q_out = layr_ok(&home, Some(&main_dir), &["--json", "land", "qspec", "--queue", "--speculative"]);
    let q_json: serde_json::Value =
        serde_json::from_str(q_out.trim()).expect("land --queue --speculative --json must emit ONE valid JSON doc");
    assert!(q_json["queued"]["id"].is_string() && q_json["outcomes"].is_array(), "unexpected queue json: {q_json}");

    // `peer serve --json` must persist host.json BEFORE emitting startup JSON:
    // 1) unwritable host.json fails with empty stdout and JSON error on stderr;
    let bad_home = tmp_dir("peer-bad-host-json");
    fs::create_dir_all(bad_home.join("host.json")).unwrap();
    let bad_peer = run_layr(&bad_home, None, &["--json", "peer", "serve", "--listen", "127.0.0.1:0"]);
    assert!(!bad_peer.status.success(), "peer serve with dir at host.json must fail");
    assert!(
        String::from_utf8_lossy(&bad_peer.stdout).trim().is_empty(),
        "failed peer serve must not emit startup JSON: {}",
        String::from_utf8_lossy(&bad_peer.stdout)
    );
    let bad_peer_err: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&bad_peer.stderr).trim()).expect("peer serve error JSON");
    assert_eq!(bad_peer_err["ok"], false);
    let _ = fs::remove_dir_all(&bad_home);

    // 2) healthy peer serve emits startup JSON only after host.json is persisted, so immediate `host status --json` sees running=true.
    let peer_home = tmp_dir("peer-json-startup");
    let mut peer_child = Command::new(layr_bin())
        .env("LAYR_HOME", &peer_home)
        .args(["--json", "peer", "serve", "--listen", "127.0.0.1:0"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(peer_child.stdout.take().unwrap()), &mut line).unwrap();
    let started: serde_json::Value = serde_json::from_str(line.trim()).expect("peer serve startup JSON");
    assert!(started["listen_addr"].is_string() && started["peer_id"].is_string(), "startup JSON: {started}");
    let peer_st: serde_json::Value =
        serde_json::from_str(layr_ok(&peer_home, None, &["--json", "host", "status"]).trim()).unwrap();
    assert_eq!(peer_st["running"], true, "immediate host status --json after peer startup must report running=true: {peer_st}");
    let peer_stop: serde_json::Value =
        serde_json::from_str(layr_ok(&peer_home, None, &["--json", "host", "stop"]).trim()).unwrap();
    assert_eq!(peer_stop["stopped"], true, "host stop --json: {peer_stop}");
    assert!(peer_child.wait().unwrap().success(), "peer serve should exit cleanly on stop");
    let _ = fs::remove_dir_all(&peer_home);

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn stress_remediation_cli_contracts() {
    let home = tmp_dir("stress-contracts");
    layr_ok(&home, None, &["new", "app"]);
    let main_dir = home.join("projects/app/lines/main");
    let empty_st = layr_ok(&home, Some(&main_dir), &["status"]);
    assert!(
        empty_st.contains("Project: app  Line: main\n") && !empty_st.contains("Head:") && !empty_st.contains("Heads:"),
        "empty repo status must omit Head: {empty_st}"
    );
    fs::write(main_dir.join("a.txt"), "1\n").unwrap();
    fs::write(main_dir.join("b.txt"), "1\n").unwrap();

    // 1. Bare `snap` and `snap <path>` without `-m` fail; `snap -m <msg> <path>` commits ONLY that path.
    assert!(!run_layr(&home, Some(&main_dir), &["snap"]).status.success());
    assert!(!run_layr(&home, Some(&main_dir), &["snap", "a.txt"]).status.success());
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "only-a", "a.txt"]);
    let st = layr_ok(&home, Some(&main_dir), &["status"]);
    let main_head = layr_ok(&home, Some(&main_dir), &["git", "rev-parse", "@"]);
    let main_short = &main_head.trim()[..10];
    assert!(st.contains("b.txt") && !st.contains("a.txt"), "positional snap must scope to a.txt: {st}");
    assert!(
        st.contains(&format!("Line: main  Head: {main_short}")) && !st.contains("main@") && !st.contains("[main]"),
        "status must show exact main Head without main layer label: {st}"
    );
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "add-b"]);

    // 2. `log <rev> -n 5` walks ancestors (not just 1 commit).
    for i in 2..=4 {
        fs::write(main_dir.join("a.txt"), format!("{i}\n")).unwrap();
        layr_ok(&home, Some(&main_dir), &["snap", "-m", &format!("c{i}")]);
    }
    let log_json: serde_json::Value =
        serde_json::from_str(&layr_ok(&home, Some(&main_dir), &["--json", "log", "@", "-n", "5"])).unwrap();
    assert_eq!(log_json.as_array().unwrap().len(), 5, "log @ -n 5 must walk history: {log_json}");

    // 3. `land` refuses a source line with uncommitted main-layer edits.
    layr_ok(&home, Some(&main_dir), &["fork", "dirty"]);
    let dirty_dir = home.join("projects/app/lines/dirty");
    fs::write(dirty_dir.join("d.txt"), "committed\n").unwrap();
    layr_ok(&home, Some(&dirty_dir), &["snap", "-m", "commit d"]);
    fs::write(dirty_dir.join("d.txt"), "uncommitted\n").unwrap();
    let dirty_head = layr_ok(&home, Some(&dirty_dir), &["git", "rev-parse", "@"]);
    let dirty_short = &dirty_head.trim()[..10];
    let feat_st = layr_ok(&home, Some(&dirty_dir), &["status"]);
    assert!(
        feat_st.contains(&format!("Line: dirty  Head: {dirty_short}"))
            && feat_st.contains("vs main: 1 ahead, 0 behind")
            && feat_st.contains("  M d.txt")
            && !feat_st.contains("Heads:")
            && !feat_st.contains("main@")
            && !feat_st.contains("[main]"),
        "feature line status must display exact feature Head unambiguously without main layer prefix: {feat_st}"
    );
    let land_dirty = run_layr(&home, Some(&dirty_dir), &["land"]);
    assert!(!land_dirty.status.success(), "land on dirty source line must fail");
    assert!(String::from_utf8_lossy(&land_dirty.stderr).contains("uncommitted"));

    // 4. Review strictness: unknown IDs & bogus `--status` fail; `--target-kind` is removed.
    for args in [
        &["review", "approve", "ch-nope"][..],
        &["review", "comment", "ch-nope", "--body", "hi"],
        &["review", "close", "ch-nope"],
        &["review", "ls", "--status", "bogus"],
        &["review", "comment", "ch-nope", "--target-kind", "path", "--body", "hi"],
    ] {
        assert!(!run_layr(&home, Some(&main_dir), args).status.success(), "expected failure for {args:?}");
    }

    // 5. Strict names: unknown cache warm fails.
    assert!(!run_layr(&home, Some(&main_dir), &["cache", "warm", "ghost"]).status.success());

    // 6. Damaged checkpoint metadata prints warning on list and errors on rollback.
    layr_ok(&home, Some(&main_dir), &["snap", "--checkpoint", "-m", "good"]);
    let ckpt_dir = fs::read_dir(home.join("projects/app/checkpoints")).unwrap().next().unwrap().unwrap().path();
    fs::write(ckpt_dir.join("e_99.meta.json"), "{broken").unwrap();
    let list_out = run_layr(&home, Some(&main_dir), &["undo", "--checkpoints"]);
    assert!(list_out.status.success());
    assert!(
        String::from_utf8_lossy(&list_out.stderr).contains("damaged checkpoint"),
        "stderr={}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let rb_out = run_layr(&home, Some(&main_dir), &["undo", "--checkpoint", "99"]);
    assert!(!rb_out.status.success());
    assert!(String::from_utf8_lossy(&rb_out.stderr).contains("corrupt"));

    // 7. `daemon status` reports stale dead PID honestly as NOT RUNNING.
    fs::write(home.join("host.json"), r#"{"pid":999999,"listen_addr":"127.0.0.1:17999","control_addr":"","vfs_backend":"peer-only","uring_available":false,"started_at":1}"#).unwrap();
    let st_out = layr_ok(&home, Some(&main_dir), &["daemon", "status"]);
    assert!(st_out.contains("NOT RUNNING"), "stale peer pid must print NOT RUNNING: {st_out}");

    // 8. CLI flag ergonomics: `fork -l`, `close -l` (and conflict rejection), `land --into main`,
    //    plus `LAYR_LINE` never silently selects a line for `close` or `fork`.
    layr_ok(&home, Some(&main_dir), &["fork", "-l", "via-flag", "--from", "main"]);
    let flag_dir = home.join("projects/app/lines/via-flag");
    assert!(flag_dir.is_dir());
    fs::write(flag_dir.join("f.txt"), "flag-edit\n").unwrap();
    layr_ok(&home, Some(&flag_dir), &["snap", "-m", "flag commit"]);
    layr_ok(&home, Some(&flag_dir), &["land", "--into", "main"]);
    assert!(
        !run_layr(&home, Some(&main_dir), &["close", "via-flag", "-l", "other"]).status.success(),
        "conflicting positional and -l on close must fail"
    );
    let env_close = Command::new(crate::support::layr_bin())
        .current_dir(&main_dir)
        .env("LAYR_HOME", &home)
        .env("LAYR_LINE", "via-flag")
        .arg("close")
        .output()
        .unwrap();
    assert!(!env_close.status.success(), "LAYR_LINE must not close a line implicitly");

    // 9. `close` refuses when caller cwd is inside the line (root, subdir, symlink, `-C`, `--force`);
    //    `land --close` from inside succeeds and prints a `cd` hint.
    let sub = flag_dir.join("nested");
    fs::create_dir_all(&sub).unwrap();
    let sym = home.join("sym-via-flag");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&flag_dir, &sym).unwrap();
    for (dir, args) in [
        (&flag_dir, &["close", "via-flag"][..]),
        (&sub, &["close", "via-flag", "--force"][..]),
        (&flag_dir, &["-C", main_dir.to_str().unwrap(), "close", "via-flag"][..]),
        #[cfg(unix)]
        (&sym, &["close", "-l", "via-flag"][..]),
    ] {
        let out = run_layr(&home, Some(dir), args);
        assert!(!out.status.success(), "close from inside cwd must refuse: {args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("cd ") && err.contains("layr close via-flag"), "missing cd hint: {err}");
        assert!(flag_dir.is_dir(), "refused close must leave line intact");
    }
    layr_ok(&home, Some(&main_dir), &["close", "-l", "via-flag", "--force"]);
    assert!(!flag_dir.exists());

    // Closing an attached native line from inside keeps the external directory intact, so it succeeds.
    let ext_attach = tmp_dir("attached-close-inside");
    layr_ok(&home, Some(&main_dir), &["fork", "attached-line", "--attach", ext_attach.to_str().unwrap()]);
    layr_ok(&home, Some(&ext_attach), &["close", "attached-line"]);
    assert!(ext_attach.is_dir(), "closing attached native line must keep external dir");
    let _ = fs::remove_dir_all(&ext_attach);

    layr_ok(&home, Some(&main_dir), &["fork", "land-inside", "--from", "main"]);
    let li_dir = home.join("projects/app/lines/land-inside");
    fs::write(li_dir.join("li.txt"), "ok\n").unwrap();
    layr_ok(&home, Some(&li_dir), &["snap", "-m", "li"]);
    let land_close = run_layr(&home, Some(&li_dir), &["land", "--into", "main", "--close"]);
    assert!(land_close.status.success(), "land --close from inside must succeed: {land_close:?}");
    assert!(
        String::from_utf8_lossy(&land_close.stderr).contains("previous directory no longer exists; run `cd "),
        "expected orphaned-cwd note: {}",
        String::from_utf8_lossy(&land_close.stderr)
    );

    // 10. `new --from-git` reports ignored `target/` in `skipped_gitignored` and mounts declared caches on `main`;
    //     broken `layr.toml` warns without failing the committed import.
    let src_git = tmp_dir("from-git-target-cache");
    fs::create_dir_all(src_git.join("target/debug")).unwrap();
    fs::write(src_git.join(".gitignore"), "/target/\n").unwrap();
    fs::write(src_git.join("layr.toml"), "[caches.target]\npath = \"target\"\nadapter = \"none\"\n").unwrap();
    fs::write(src_git.join("target/debug/bin"), "local-build").unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t@layr.local"],
        &["config", "user.name", "T"],
        &["add", ".gitignore", "layr.toml"],
        &["commit", "-qm", "init"],
    ] {
        assert!(Command::new("git").arg("-C").arg(&src_git).args(args).status().unwrap().success());
    }
    let imp: serde_json::Value =
        serde_json::from_str(&layr_ok(&home, None, &["new", "imported", "--from-git", src_git.to_str().unwrap(), "--json"]))
            .unwrap();
    assert!(
        imp["skipped_gitignored"].as_array().unwrap().iter().any(|v| v == "target/"),
        "target/ must appear in skipped_gitignored: {imp}"
    );
    assert!(imp["caches"]["target"].is_string(), "declared cache must be warmed on main: {imp}");
    let imp_main = std::path::PathBuf::from(imp["path"].as_str().unwrap());
    assert!(
        fs::symlink_metadata(imp_main.join("target")).unwrap().file_type().is_symlink(),
        "main line must mount managed target symlink on --from-git"
    );
    // Malformed `layr.toml` must not fail an already-committed import.
    fs::write(src_git.join("layr.toml"), "[caches.broken\nnot valid toml").unwrap();
    for args in [&["add", "layr.toml"][..], &["commit", "-qm", "bad-toml"]] {
        assert!(Command::new("git").arg("-C").arg(&src_git).args(args).status().unwrap().success());
    }
    let bad_imp: serde_json::Value =
        serde_json::from_str(&layr_ok(&home, None, &["new", "imported-bad", "--from-git", src_git.to_str().unwrap(), "--json"]))
            .unwrap();
    assert!(bad_imp["cache_warning"].is_string(), "broken layr.toml must emit cache_warning: {bad_imp}");
    let _ = fs::remove_dir_all(&src_git);

    // 11. Multi-layer `status` lists non-main layers under `Layers:`, orders main files first,
    //     tags only non-main dirty files, and disambiguates public files starting with `[`.
    layr_ok(&home, Some(&main_dir), &["layer", "create", "secrets", "--visibility", "private", "--paths", ".env*"]);
    fs::write(main_dir.join(".env"), "TOKEN=1\n").unwrap();
    fs::write(main_dir.join("[secrets] .env"), "public-lookalike\n").unwrap();
    let priv_dirty = layr_ok(&home, Some(&main_dir), &["status"]);
    let pub_idx =
        priv_dirty.find("  A ./[secrets] .env").unwrap_or_else(|| panic!("bracketed public path needs ./: {priv_dirty}"));
    let sec_idx =
        priv_dirty.find("  A [secrets] .env").unwrap_or_else(|| panic!("private file needs [secrets] tag: {priv_dirty}"));
    assert!(pub_idx < sec_idx && !priv_dirty.contains("[main]"), "main changes must precede non-main layers: {priv_dirty}");
    fs::remove_file(main_dir.join("[secrets] .env")).unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "--layer", "secrets", "-m", "add secret"]);
    let st_json: serde_json::Value = serde_json::from_str(&layr_ok(&home, Some(&main_dir), &["--json", "status"])).unwrap();
    let expected_main = &st_json["layer_heads"]["main"].as_str().unwrap()[..10];
    let expected_sec = &st_json["layer_heads"]["secrets"].as_str().unwrap()[..10];
    let priv_status = layr_ok(&home, Some(&main_dir), &["status"]);
    assert!(
        priv_status.contains(&format!("Line: main  Head: {expected_main}"))
            && priv_status.contains(&format!("Layers:  secrets@{expected_sec}"))
            && !priv_status.contains("main@"),
        "multi-layer status must show exact main Head and Layers: secrets@ without main@: {priv_status}"
    );

    let _ = fs::remove_dir_all(&home);
}
