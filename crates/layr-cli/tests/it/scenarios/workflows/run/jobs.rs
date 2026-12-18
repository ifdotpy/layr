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
        let mut c = Command::new(crate::support::layr_bin());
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
    let cli = |args: &[&str]| Command::new(crate::support::layr_bin())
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
    assert!(report["comparison"].get("differences").is_none());
    assert_eq!(report["comparison"]["metrics"]["x"], "incompatible");
    assert_eq!(report["comparison"]["metrics"]["old"], "missing");
    assert!(cli(&["sys", "gc", "--grace-secs", "0"]).status.success());
    let blob = run(&["--id", id, "--artifact", "report"]);
    assert_eq!(blob["log"], input);
    let changed = run(&["--work", "--slots", "8", "--check", "bench"]);
    let other = changed["run"]["id"].as_str().unwrap();
    let bad = run(&["--id", other, "--compare", id]);
    assert_eq!(bad["comparison"]["status"], "different_conditions");
    assert_eq!(bad["comparison"]["differences"], serde_json::json!(["slots"]), "{bad}");
    let out = Command::new(crate::support::layr_bin()).current_dir(&root)
        .env("BENCH_SEED", "private-value").arg("--home").arg(&home)
        .args(["--json", "run", "--work", "--check", "bench"]).output().unwrap();
    let changed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let report = run(&["--id", changed["run"]["id"].as_str().unwrap(), "--compare", id]);
    assert_eq!(report["comparison"]["differences"], serde_json::json!(["fingerprint"]));
    assert!(report["comparison"]["metrics"].is_null());
    assert!(!report.to_string().contains("private-value"));
    // A check may overwrite its input, but an existing file is never a fresh output.
    fs::write(root.join("report"), input).unwrap();
    let collision = run(&["--work", "--check", "bench"]);
    assert_eq!(collision["exit_code"], 9);
    assert!(collision["output_errors"]["report"].is_string(), "{collision}");
    assert!(collision["metrics"].is_null() && collision["artifacts"]["report"].is_null());
    assert_eq!(fs::read_to_string(root.join("report")).unwrap(), input);
    assert!(repo.project_dir.join("runs").read_dir().unwrap().next().is_none());
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn check_identity_uses_the_selected_config_and_real_environment() {
    let home = std::env::temp_dir().join(format!("inputs-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo").unwrap();
    let root = home.join("projects/demo/lines/main");
    let cli = |args: &[&str]| {
        let mut c = Command::new(crate::support::layr_bin());
        c.current_dir(&root).arg("--home").arg(&home).args(args)
            .env_remove("FEATURE_OK").env("LAYR_RUN_ID", "outer").env("LAYR_COMMIT", "outer");
        c
    };
    fs::write(root.join("input"), "original").unwrap();
    assert!(cli(&["snap", "-m", "original"]).status().unwrap().success());
    let old = repo.get_line("main").unwrap().unwrap().layer_heads["main"].clone();
    fs::write(root.join("layr.toml"), r#"
[checks.unit]
command = 'test -z "${LAYR_COMMIT+x}${LAYR_RUN_ID+x}" && test "${FEATURE_OK-unset}" = unset'
inputs = ["input"]
tools = []
[checks.lease]
command = 'echo "${LAYR_LEASE_TICKET-unset}"'
inputs = ["input"]
tools = []
"#).unwrap();
    assert!(cli(&["snap", "-m", "declare check"]).status().unwrap().success());
    assert!(!cli(&["run", &old, "--check", "unit"]).status().unwrap().success());
    // A project overlay can amend a real command but cannot supply an empty one.
    fs::write(repo.project_dir.join("layr.toml"), "[checks.unit]\ninputs=['input']\ntools=[]\n").unwrap();
    let empty = cli(&["run", &old, "--check", "unit"]).output().unwrap();
    assert!(!empty.status.success() && String::from_utf8_lossy(&empty.stderr).contains("no command"), "{empty:?}");
    let check = |value: Option<&str>| -> Value {
        let mut c = cli(&["--json", "run", "--check", "unit"]);
        if let Some(v) = value { c.env("FEATURE_OK", v); }
        let out = c.output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
    };
    assert_eq!(check(None)["exit_code"], 0);
    fs::write(root.join("docs"), "unrelated").unwrap();
    assert!(cli(&["snap", "-m", "docs"]).status().unwrap().success());
    assert_eq!(check(None)["skipped"], true);
    let parent = layr_run::MachineLease::acquire(&home, layr_run::LeaseMode::Shared { slots: None }).unwrap();
    let ticket = parent.ticket_id().unwrap();
    let nested = |args: &[&str]| -> Value {
        let out = cli(&["--json", "run"]).args(args).env(layr_run::LEASE_TICKET_ENV, ticket).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    assert_eq!(nested(&["--check","unit"])["skipped"], true);
    assert_eq!(nested(&["--check","lease"])["tail"][0], ticket);
    assert_eq!(nested(&["--no-lease","--check","lease"])["tail"][0], "unset");
    drop(parent);
    assert_eq!(check(Some(""))["exit_code"], 1);
    assert!(cli(&["run", "--", "sh", "-c", r#"test -n "$LAYR_COMMIT" && test -n "$LAYR_RUN_ID""#])
        .status().unwrap().success());
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn empty_checks_cannot_approve_a_merge() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("check-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    fs::write(main.join("input"), "original")?;
    repo.commit("main", layr_core::CommitOptions { message: "base".into(), ..Default::default() })?;
    fs::write(repo.project_dir.join("layr.toml"), "[checks.unit]\ncommand='   '")?;
    let required = vec!["unit".to_string()];
    repo.protect_ref("refs/heads/main", required.clone(), false)?;
    let config = repo.load_trusted_gate_config("refs/heads/main")?;
    let old = json!({"check":"unit", "command":["sh","-c","   "], "exit_code":0});
    assert_eq!(layr_core::Repo::evaluate_required_checks(&required, &config, [(old, 1)], true), required);
    let topic = repo.line_new("topic", Some("main"), None)?;
    fs::write(std::path::Path::new(&topic.path).join("input"), "edited")?;
    repo.commit("topic", layr_core::CommitOptions { message: "edit".into(), ..Default::default() })?;
    let head = || repo.get_ref("main", "refs/heads/main");
    let before = head()?.unwrap().target_oid;
    for args in [vec!["land", "--preview"], vec!["land"]] {
        let out = Command::new(crate::support::layr_bin()).current_dir(&topic.path)
            .arg("--home").arg(&home).args(args).output()?;
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("no command"), "{out:?}");
        assert_eq!(head()?.unwrap().target_oid, before);
    }
    fs::remove_dir_all(&home)?;
    Ok(())
}

#[test]
fn metric_environment_is_opt_in_and_never_weakens_reuse() {
    let home = std::env::temp_dir().join(format!("compare-env-{}", uuid::Uuid::now_v7()));
    let _repo = layr_core::Repo::init(&home, "demo").unwrap();
    let root = home.join("projects/demo/lines/main");
    let cli = |args: &[&str], call: &str, seed: Option<&str>| -> Value {
        let mut cmd = Command::new(crate::support::layr_bin());
        cmd.current_dir(&root).arg("--home").arg(&home).arg("--json").args(args)
            .env("CODEX_TOOL_CALL_ID", call).env("PWD", call).env_remove("BENCH_SEED");
        if let Some(value) = seed { cmd.env("BENCH_SEED", value); }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    fs::write(root.join("layr.toml"), r#"
[checks.import]
command = "cp input report"
inputs = ["input"]
tools = []
metrics = "report"
compare_env = ["BENCH_SEED"]
[checks.test]
command = "true"
inputs = ["input"]
tools = []
compare_env = []
"#).unwrap();
    fs::write(root.join("input"), r#"{"p50":{"value":5,"unit":"ms"}}"#).unwrap();
    cli(&["snap", "-m", "bench"], "a", None);
    let measure = |call: &str, seed: Option<&str>| cli(&["run", "--check", "import"], call, seed);
    let first = measure("a", None);
    let compare = |other: &Value| cli(&["run", "--id", other["run"]["id"].as_str().unwrap(),
        "--compare", first["run"]["id"].as_str().unwrap()], "d", None)["comparison"].clone();
    let next = measure("b", None);
    assert_ne!(first["run"]["fingerprint"], next["run"]["fingerprint"]);
    assert_eq!(compare(&next)["metrics"]["p50"]["delta"], 0.0);
    for seed in ["", "private-value"] {
        let report = compare(&measure("c", Some(seed)));
        assert_eq!(report["status"], "different_conditions");
        assert!(!report.to_string().contains("private-value"));
    }
    let check = |call: &str| cli(&["run", "--check", "test"], call, None);
    check("a");
    fs::write(root.join("unrelated"), "x").unwrap();
    cli(&["snap", "-m", "next"], "a", None);
    assert_ne!(check("b")["skipped"], true);
    std::fs::remove_dir_all(&home).unwrap();
}
