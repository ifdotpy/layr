//! Detached attempts survive their client, but never outlive a cancellation request.
// # ci: macos overlayfs
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

#[test]
fn reconnect_wait_stream_and_cancel() {
    let home = std::env::temp_dir().join(format!("jobs-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo").unwrap();
    let root = home.join("projects/demo/lines/main");
    let cmd = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_layr"));
        c.current_dir(&root).arg("--home").arg(&home).args(args);
        c
    };
    let run = |args: &[&str]| -> Value {
        let out = cmd(&["--json", "run"]).args(args).output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
    };
    let mcp = |mut args: Value| -> Value {
        args["cwd"] = json!(root);
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"layr_run","arguments":args}});
        let mut child = cmd(&["mcp", "serve"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        writeln!(child.stdin.take().unwrap(), "{req}").unwrap();
        let reply: Value = serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    fs::write(root.join("input"), "base").unwrap();
    assert!(cmd(&["snap", "-m", "base"]).status().unwrap().success());
    let first = mcp(json!({"bg":true,"command":["sh","-c","echo ready; (sleep 3; touch \"$1\") & wait","sh",home.join("leak")]}));
    let id = first["id"].as_str().unwrap();
    for _ in 0..200 {
        if run(&["--id", id, "--cursor", "0"])["log"] == "ready\n" { break; }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(mcp(json!({"id":id, "cursor":0}))["log"], "ready\n");
    fs::write(root.join("input"), "second").unwrap();
    let pending = run(&["--work", "--bg", "--", "cat", "input"]);
    fs::write(root.join("input"), "third").unwrap();
    let next = pending["id"].as_str().unwrap();
    assert_eq!(run(&["--id", next])["state"], "queued");
    let cancel = run(&["--bg", "--", "false"]);
    assert_eq!(run(&["--id", cancel["id"].as_str().unwrap(), "--cancel"])["state"], "cancelled");
    assert!(cmd(&["sys", "gc", "--grace-secs", "0"]).status().unwrap().success());
    let stopped = mcp(json!({"id":id,"cancel":true,"cursor":2}));
    assert_eq!(stopped["state"], "cancelled", "{stopped}");
    assert_eq!(stopped["log"], "ady\n");
    let got = run(&["--id", next, "--wait", "--cursor", "0"]);
    assert_eq!(got["run"]["freshness"], "stale", "{got}");
    assert_eq!(got["run"]["tree"], pending["tree"]);
    assert_eq!(got["log"], "second");
    let big = run(&["--bg","--","sh","-c","printf 'error: early\\n'; yes abc | head -n 262150; exit 7"]);
    let id = big["id"].as_str().unwrap();
    let result = run(&["--id", id, "--wait"]);
    assert_eq!(result["exit_code"], 7);
    assert_eq!(result["signal_lines"][0], "error: early");
    assert!(cmd(&["sys", "gc", "--grace-secs", "0"]).status().unwrap().success());
    let mut buffer = String::new();
    loop {
        let reply = run(&["--id", id, "--cursor", &buffer.len().to_string()]);
        let s = reply["log"].as_str().unwrap();
        if s.is_empty() { break; }
        buffer.push_str(s);
        assert_eq!(reply["cursor"], buffer.len());
    }
    assert_eq!(buffer, format!("error: early\n{}", "abc\n".repeat(262150)));
    let late = run(&["--", "sh", "-c", "(sleep 0.1; echo late) &"]);
    assert_eq!(late["tail"][0], "late");
    repo.db.write(|tx| Ok(tx.execute_batch(
        "CREATE TRIGGER reject_log BEFORE INSERT ON run_logs BEGIN SELECT RAISE(FAIL, 'test'); END;"
    )?)).unwrap();
    let fail = run(&["--bg", "--", "sh", "-c", "echo failed; exit 43"]);
    let failed = run(&["--id", fail["id"].as_str().unwrap(), "--wait", "--cursor", "0"]);
    assert_eq!(failed["exit_code"], 43, "{failed}");
    assert!(failed["log_error"].is_string());
    assert_eq!(failed["log"], "failed\n");
    let lost = "run-0123456789abcdef0123456789abcdef";
    fs::write(repo.project_dir.join(format!("runs/.{lost}.log")), "partial").unwrap();
    assert_eq!(run(&["--id", lost, "--wait"])["state"], "lost");
    assert!(!cmd(&["run","--id","../bad","--cancel"]).output().unwrap().status.success());
    std::thread::sleep(Duration::from_secs(3));
    assert!(!home.join("leak").exists());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn failed_attempts_keep_only_public_outputs_and_compare_matched_measurements() {
    let home = std::env::temp_dir().join(format!("compare-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo").unwrap();
    let root = home.join("projects/demo/lines/main");
    let cli = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_layr"))
        .current_dir(&root).arg("--home").arg(&home).args(args).output().unwrap();
    let run = |args: &[&str]| -> Value {
        let out = cli(&[&["--json", "run"][..], args].concat());
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
    };
    fs::write(root.join("layr.toml"), r#"
[checks.bench]
command = "cp input report; ln -s /etc/passwd escape; echo failure; exit 9"
inputs = ["input"]
tools = []
artifacts = ["missing", "escape", "../outside"]
metrics = "report"
"#).unwrap();
    fs::write(root.join("input"), r#"{"p50":{"value":9,"unit":"ms"},"x":{"value":5,"unit":"s"},"old":{"value":1,"unit":"B"}}"#).unwrap();
    assert!(cli(&["snap", "-m", "bench"]).status.success());
    let first = run(&["--work", "--check", "bench"]);
    assert_eq!(first["exit_code"], 9, "{first}");
    assert_eq!(first["artifacts"].as_object().unwrap().len(), 1);
    assert_eq!(first["output_errors"].as_object().unwrap().len(), 3);
    let baseline = first["run"]["id"].as_str().unwrap();
    let input = r#"{"p50":{"value":5,"unit":"ms"},"x":{"value":7,"unit":"ms"}}"#;
    fs::write(root.join("input"), input).unwrap();
    let second = run(&["--bg", "--work", "--check", "bench"]);
    let id = second["id"].as_str().unwrap();
    let report = run(&["--id", id, "--wait", "--compare", baseline]);
    assert_ne!(first["run"]["snapshot"], report["run"]["snapshot"]);
    assert_eq!(report["comparison"]["metrics"]["p50"]["delta"], -4.0, "{report}");
    assert_eq!(report["comparison"]["metrics"]["x"], "incompatible");
    assert_eq!(report["comparison"]["metrics"]["old"], "missing");
    assert!(cli(&["sys", "gc", "--grace-secs", "0"]).status.success());
    let blob = run(&["--id", id, "--artifact", "report"]);
    assert_eq!(blob["log"], input);
    let changed = run(&["--work", "--slots", "8", "--check", "bench"]);
    let other = changed["run"]["id"].as_str().unwrap();
    let bad = run(&["--id", other, "--compare", id]);
    assert_eq!(bad["comparison"]["status"], "different_conditions");
    assert!(repo.project_dir.join("runs").read_dir().unwrap().next().is_none());
    fs::remove_dir_all(&home).unwrap();
}
