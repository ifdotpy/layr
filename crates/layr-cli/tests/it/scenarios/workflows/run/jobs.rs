//! Detached attempts survive their client, but never outlive a cancellation request.
// # ci: macos overlayfs
use serde_json::{Value, json};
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
        if run(&["--id", id, "--cursor", "0"])["log"] == "ready\n" {
            break;
        }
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
    let big = run(&["--bg", "--", "sh", "-c", "printf 'error: early\\n'; yes abc | head -n 262150; exit 7"]);
    let id = big["id"].as_str().unwrap();
    let result = run(&["--id", id, "--wait"]);
    assert_eq!(result["exit_code"], 7);
    assert_eq!(result["signal_lines"][0], "error: early");
    assert!(cmd(&["sys", "gc", "--grace-secs", "0"]).status().unwrap().success());
    let mut buffer = String::new();
    loop {
        let reply = run(&["--id", id, "--cursor", &buffer.len().to_string()]);
        let s = reply["log"].as_str().unwrap();
        if s.is_empty() {
            break;
        }
        buffer.push_str(s);
        assert_eq!(reply["cursor"], buffer.len());
    }
    assert_eq!(buffer, format!("error: early\n{}", "abc\n".repeat(262150)));
    let late = run(&["--", "sh", "-c", "(sleep 0.1; echo late) &"]);
    assert_eq!(late["tail"][0], "late");
    repo.db
        .write(|tx| {
            Ok(tx.execute_batch("CREATE TRIGGER reject_log BEFORE INSERT ON run_logs BEGIN SELECT RAISE(FAIL, 'test'); END;")?)
        })
        .unwrap();
    let fail = run(&["--bg", "--", "sh", "-c", "echo failed; exit 43"]);
    let failed = run(&["--id", fail["id"].as_str().unwrap(), "--wait", "--cursor", "0"]);
    assert_eq!(failed["exit_code"], 43, "{failed}");
    assert!(failed["log_error"].is_string());
    assert_eq!(failed["log"], "failed\n");
    let lost = "run-0123456789abcdef0123456789abcdef";
    fs::write(repo.project_dir.join(format!("runs/.{lost}.log")), "partial").unwrap();
    assert_eq!(run(&["--id", lost, "--wait"])["state"], "lost");
    assert!(!cmd(&["run", "--id", "../bad", "--cancel"]).output().unwrap().status.success());
    std::thread::sleep(Duration::from_secs(3));
    assert!(!home.join("leak").exists());
    fs::remove_dir_all(home).unwrap();
}

/// A fake run whose worker lock the test holds, so completion happens exactly when the test says.
struct HeldRun {
    id: String,
    lock: fs::File,
}

impl HeldRun {
    fn new(repo: &layr_core::Repo, n: u8) -> Self {
        let id = format!("run-{:032x}", 0xfeed_0000_u128 + u128::from(n));
        let lock = fs::File::create_new(repo.project_dir.join(format!("runs/.{id}.log"))).unwrap();
        lock.lock().unwrap();
        Self { id, lock }
    }
    /// Commit a report the way the worker does: before it releases the lock.
    fn commit(&self, repo: &layr_core::Repo, report: Value) {
        repo.db
            .write(|tx| {
                Ok(tx.execute(
                    "INSERT INTO run_logs(commit_oid, object_id, run_id, report) VALUES ('', '', ?1, ?2)",
                    rusqlite::params![self.id, report.to_string()],
                )?)
            })
            .unwrap();
    }
}

fn exits_within(child: &mut std::process::Child, limit: Duration) -> bool {
    let started = std::time::Instant::now();
    while started.elapsed() < limit {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

#[test]
fn wait_returns_on_completion_and_timeout_keeps_the_run_alive() {
    let home = std::env::temp_dir().join(format!("wait-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo").unwrap();
    let root = home.join("projects/demo/lines/main");
    let layr = |args: &[&str]| {
        let mut c = Command::new(crate::support::layr_bin());
        c.current_dir(&root).arg("--home").arg(&home).args(["--json", "run"]).args(args);
        c
    };
    let cli = |args: &[&str]| -> (Option<i32>, Value) {
        let out = layr(args).output().unwrap();
        (out.status.code(), serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{args:?} {out:?}")))
    };
    let bg = |script: &str| -> String {
        let (code, ack) = cli(&["--bg", "--", "sh", "-c", script]);
        assert_eq!(code, Some(0), "{ack}");
        let id = ack["id"].as_str().unwrap().to_string();
        assert_eq!(ack["next"][0], format!("layr run --id {id} --timeout 300"));
        id
    };
    fs::write(root.join("input"), "base").unwrap();
    assert!(
        Command::new(crate::support::layr_bin())
            .current_dir(&root)
            .arg("--home")
            .arg(&home)
            .args(["snap", "-m", "base"])
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir_all(repo.project_dir.join("runs")).unwrap();

    // Race: a report committed under the worker's lock is terminal, never `timed_out`.
    let held = HeldRun::new(&repo, 1);
    held.commit(&repo, json!({"state":"passed","exit_code":0}));
    let (code, done) = cli(&["--id", &held.id, "--timeout", "0.05"]);
    assert_eq!((code, done["state"].as_str(), done.get("timed_out")), (Some(0), Some("passed"), None), "{done}");
    let fallback = HeldRun::new(&repo, 2);
    fs::write(repo.project_dir.join(format!("runs/.{}.result", fallback.id)), r#"{"state":"failed","exit_code":7}"#).unwrap();
    let (code, done) = cli(&["--id", &fallback.id, "--timeout", "0.05"]);
    assert_eq!((code, done.get("timed_out")), (Some(7), None), "{done}");
    // A fallback still being staged is not a result yet.
    let staging = HeldRun::new(&repo, 4);
    fs::write(repo.project_dir.join(format!("runs/.{}.result.tmp", staging.id)), r#"{"state":"fai"#).unwrap();
    let (code, live) = cli(&["--id", &staging.id, "--timeout", "0.05"]);
    assert_eq!((code, live["timed_out"].as_bool()), (Some(124), Some(true)), "{live}");
    let (code, live) = cli(&["--id", &staging.id]);
    assert_eq!((code, live["state"].as_str()), (Some(0), Some("queued")), "{live}");

    // Latency: both waiters are already blocked; release wakes them, with no polling interval.
    let pending = HeldRun::new(&repo, 3);
    let (code, live) = cli(&["--id", &pending.id, "--timeout", "0.05"]);
    assert_eq!((code, live["timed_out"].as_bool(), live["state"].as_str()), (Some(124), Some(true), Some("queued")), "{live}");
    let mut waiters: Vec<_> = [&["--timeout", "120"][..], &["--wait"]]
        .iter()
        .map(|w| layr(&[&["--id", pending.id.as_str()][..], w].concat()).stdout(Stdio::piped()).spawn().unwrap())
        .collect();
    // Under load a waiter may still be starting; it must be blocked, not finished.
    std::thread::sleep(Duration::from_secs(2));
    for w in &mut waiters {
        assert!(w.try_wait().unwrap().is_none(), "returned before completion");
    }
    pending.commit(&repo, json!({"state":"failed","exit_code":5}));
    pending.lock.unlock().unwrap();
    for w in &mut waiters {
        assert!(exits_within(w, Duration::from_secs(1)), "completion to return took over 1 s");
        assert_eq!(w.wait().unwrap().code(), Some(5));
    }

    // Real runs: success, the stored result when already finished, and failure codes.
    let ok = bg("sleep 1; exit 0");
    let (code, done) = cli(&["--id", &ok, "--timeout", "60"]);
    assert_eq!((code, done["state"].as_str(), done.get("timed_out")), (Some(0), Some("passed"), None), "{done}");
    for args in [
        &["--id", ok.as_str(), "--wait"][..],
        &["--id", ok.as_str(), "--timeout", "30"],
        &["--id", ok.as_str(), "--timeout", "0"],
    ] {
        let (code, again) = cli(args);
        assert_eq!((code, again["exit_code"].as_i64(), again.get("timed_out")), (Some(0), Some(0), None), "{again}");
    }
    let bad = bg("echo boom; exit 3");
    let (code, failed) = cli(&["--id", &bad, "--timeout", "60", "--cursor", "0"]);
    assert_eq!((code, failed["state"].as_str(), failed["log"].as_str()), (Some(3), Some("failed"), Some("boom\n")), "{failed}");
    let own = bg("exit 124");
    let (code, own) = cli(&["--id", &own, "--timeout", "60"]);
    assert_eq!((code, own["state"].as_str(), own.get("timed_out")), (Some(124), Some("failed"), None), "{own}");

    // Repeat after 124 until the run ends.
    let later = bg("sleep 2; exit 6");
    let mut expiries = 0;
    let last = loop {
        let (code, report) = cli(&["--id", &later, "--timeout", "0.4"]);
        if code != Some(124) {
            break (code, report);
        }
        assert_eq!(report["timed_out"], true);
        expiries += 1;
        assert!(expiries < 200, "never finished");
    };
    assert!(expiries > 0);
    assert_eq!((last.0, last.1["state"].as_str(), last.1.get("timed_out")), (Some(6), Some("failed"), None), "{}", last.1);

    // Timeout keeps the run alive and skips work that needs a finished run.
    let slow = bg("echo started; sleep 30");
    let started = std::time::Instant::now();
    let (code, pending) = cli(&["--id", &slow, "--timeout", "0.3"]);
    assert!(started.elapsed() < Duration::from_secs(20), "waited for the run instead of the timeout");
    assert_eq!((code, pending["timed_out"].as_bool()), (Some(124), Some(true)), "{pending}");
    assert!(matches!(pending["state"].as_str(), Some("queued" | "running")), "{pending}");
    assert!(pending.get("exit_code").is_none());
    let (code, partial) = cli(&["--id", &slow, "--timeout", "0.1", "--artifact", "report"]);
    assert_eq!((code, partial["timed_out"].as_bool(), partial.get("log")), (Some(124), Some(true), None), "{partial}");
    let (code, partial) = cli(&["--id", &slow, "--timeout", "0.1", "--compare", &ok]);
    assert_eq!((code, partial.get("comparison")), (Some(124), None), "{partial}");
    let (code, partial) = cli(&["--id", &slow, "--timeout", "0.1", "--cursor", "0"]);
    assert_eq!((code, partial["log"].is_string()), (Some(124), true), "{partial}");
    let (_, status) = cli(&["--id", &slow]);
    assert!(status.get("timed_out").is_none(), "{status}");

    // --cancel always waits for cleanup, so a timeout is rejected before any side effect.
    let out = layr(&["--id", &slow, "--cancel", "--timeout", "1"]).output().unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(matches!(cli(&["--id", &slow]).1["state"].as_str(), Some("queued" | "running")));
    assert_eq!(cli(&["--id", &slow, "--cancel"]).1["state"], "cancelled");
    let (code, cancelled) = cli(&["--id", &slow, "--timeout", "5"]);
    assert_eq!(
        (code, cancelled["state"].as_str(), cancelled.get("timed_out")),
        (Some(1), Some("cancelled"), None),
        "{cancelled}"
    );
    let lost = "run-0123456789abcdef0123456789abcdee";
    fs::write(repo.project_dir.join(format!("runs/.{lost}.log")), "partial").unwrap();
    let (code, gone) = cli(&["--id", lost, "--timeout", "5"]);
    assert_eq!((code, gone["state"].as_str(), gone.get("timed_out")), (Some(1), Some("lost"), None), "{gone}");

    for args in [
        &["--timeout", "1", "--", "true"][..],
        &["--id", &ok, "--timeout=-1"],
        &["--id", &ok, "--timeout=NaN"],
        &["--id", &ok, "--timeout=inf"],
        &["--id", &ok, "--timeout", "x"],
    ] {
        let out = layr(args).output().unwrap();
        assert!(!out.status.success(), "{args:?} {out:?}");
    }
    drop((held, fallback, staging));
    fs::remove_dir_all(home).unwrap();
}

/// Threads and descriptors of a live process.
fn usage(pid: u32) -> (usize, usize) {
    if cfg!(target_os = "linux") {
        let count = |d: &str| fs::read_dir(format!("/proc/{pid}/{d}")).unwrap().count();
        return (count("task"), count("fd"));
    }
    let lines = |cmd: &mut Command| String::from_utf8(cmd.output().unwrap().stdout).unwrap().lines().count();
    (
        lines(Command::new("ps").args(["-M", "-p", &pid.to_string()])),
        lines(Command::new("lsof").args(["-n", "-P", "-p", &pid.to_string()])),
    )
}

#[test]
fn mcp_timeouts_reuse_one_waiter_per_run() {
    use std::io::BufRead;
    let home = std::env::temp_dir().join(format!("mcp-wait-{}", uuid::Uuid::now_v7()));
    let _repo = layr_core::Repo::init(&home, "demo").unwrap();
    let root = home.join("projects/demo/lines/main");
    fs::write(root.join("input"), "base").unwrap();
    assert!(
        Command::new(crate::support::layr_bin())
            .current_dir(&root)
            .arg("--home")
            .arg(&home)
            .args(["snap", "-m", "base"])
            .status()
            .unwrap()
            .success()
    );
    let mut server = Command::new(crate::support::layr_bin())
        .current_dir(&root)
        .arg("--home")
        .arg(&home)
        .args(["mcp", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (mut input, mut output) = (server.stdin.take().unwrap(), std::io::BufReader::new(server.stdout.take().unwrap()));
    let mut call = |mut args: Value| -> Result<Value, String> {
        args["cwd"] = json!(root);
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"layr_run","arguments":args}})
        )
        .unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        let text = reply["result"]["content"][0]["text"].as_str().unwrap().to_string();
        if reply["result"]["isError"] == true { Err(text) } else { Ok(serde_json::from_str(&text).unwrap()) }
    };
    let slow = call(json!({"bg":true,"command":["sh","-c","sleep 30"]})).unwrap()["id"].as_str().unwrap().to_string();
    let expire = |call: &mut dyn FnMut(Value) -> Result<Value, String>, timeout: f64| {
        let report = call(json!({"id":slow,"timeout":timeout})).unwrap();
        assert_eq!(report["timed_out"], true, "{report}");
    };
    assert_eq!(call(json!({"id":slow})).unwrap().get("timed_out"), None);
    let base = usage(server.id());
    for _ in 0..4 {
        expire(&mut call, 0.0);
    }
    assert_eq!(usage(server.id()), base, "a zero timeout must not start a waiter");
    expire(&mut call, 0.05);
    let waiting = usage(server.id());
    assert_eq!(waiting, (base.0 + 1, base.1 + 1), "one waiter thread and descriptor per live run");
    for _ in 0..12 {
        expire(&mut call, 0.05);
    }
    assert_eq!(usage(server.id()), waiting, "repeated timeouts must reuse the waiter");
    assert!(call(json!({"id":slow,"timeout":-1})).is_err());
    assert!(call(json!({"id":slow,"cancel":true,"timeout":1})).is_err());
    assert_eq!(call(json!({"id":slow,"cancel":true})).unwrap()["state"], "cancelled");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let settled = |u: (usize, usize)| u.0 <= base.0 && u.1 <= base.1;
    while !settled(usage(server.id())) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(settled(usage(server.id())), "the waiter must exit with its run: {:?} vs {base:?}", usage(server.id()));
    // Runs share the FIFO lease, so this one starts only after the cancelled run released it.
    let quick = call(json!({"bg":true,"command":["sh","-c","sleep 0.5; exit 4"]})).unwrap()["id"].as_str().unwrap().to_string();
    let done = call(json!({"id":quick,"timeout":60})).unwrap();
    assert_eq!((done["exit_code"].as_i64(), done.get("timed_out")), (Some(4), None), "{done}");
    drop(input);
    server.wait().unwrap();
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn failed_attempts_keep_only_public_outputs_and_compare_matched_measurements() {
    let home = std::env::temp_dir().join(format!("compare-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo").unwrap();
    let root = home.join("projects/demo/lines/main");
    let cli = |args: &[&str]| {
        Command::new(crate::support::layr_bin()).current_dir(&root).arg("--home").arg(&home).args(args).output().unwrap()
    };
    let run = |args: &[&str]| -> Value {
        let out = cli(&[&["--json", "run"][..], args].concat());
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
    };
    fs::write(
        root.join("layr.toml"),
        r#"
[checks.bench]
command = "cp input report; ln -s /etc/passwd escape; echo failure; exit 9"
inputs = ["input"]
tools = []
artifacts = ["missing", "escape", "../outside"]
metrics = "report"
"#,
    )
    .unwrap();
    fs::write(root.join("input"), r#"{"p50":{"value":9,"unit":"ms"},"x":{"value":5,"unit":"s"},"old":{"value":1,"unit":"B"}}"#)
        .unwrap();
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
    let out = Command::new(crate::support::layr_bin())
        .current_dir(&root)
        .env("BENCH_SEED", "private-value")
        .arg("--home")
        .arg(&home)
        .args(["--json", "run", "--work", "--check", "bench"])
        .output()
        .unwrap();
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
        c.current_dir(&root)
            .arg("--home")
            .arg(&home)
            .args(args)
            .env_remove("FEATURE_OK")
            .env("LAYR_RUN_ID", "outer")
            .env("LAYR_COMMIT", "outer");
        c
    };
    fs::write(root.join("input"), "original").unwrap();
    assert!(cli(&["snap", "-m", "original"]).status().unwrap().success());
    let old = repo.get_line("main").unwrap().unwrap().layer_heads["main"].clone();
    fs::write(
        root.join("layr.toml"),
        r#"
[checks.unit]
command = 'test -z "${LAYR_COMMIT+x}${LAYR_RUN_ID+x}" && test "${FEATURE_OK-unset}" = unset'
inputs = ["input"]
tools = []
[checks.lease]
command = 'echo "${LAYR_LEASE_TICKET-unset}"'
inputs = ["input"]
tools = []
"#,
    )
    .unwrap();
    assert!(cli(&["snap", "-m", "declare check"]).status().unwrap().success());
    assert!(!cli(&["run", &old, "--check", "unit"]).status().unwrap().success());
    // A project overlay can amend a real command but cannot supply an empty one.
    fs::write(repo.project_dir.join("layr.toml"), "[checks.unit]\ninputs=['input']\ntools=[]\n").unwrap();
    let empty = cli(&["run", &old, "--check", "unit"]).output().unwrap();
    assert!(!empty.status.success() && String::from_utf8_lossy(&empty.stderr).contains("no command"), "{empty:?}");
    let check = |value: Option<&str>| -> Value {
        let mut c = cli(&["--json", "run", "--check", "unit"]);
        if let Some(v) = value {
            c.env("FEATURE_OK", v);
        }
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
    assert_eq!(nested(&["--check", "unit"])["skipped"], true);
    assert_eq!(nested(&["--check", "lease"])["tail"][0], ticket);
    assert_eq!(nested(&["--no-lease", "--check", "lease"])["tail"][0], "unset");
    drop(parent);
    assert_eq!(check(Some(""))["exit_code"], 1);
    assert!(cli(&["run", "--", "sh", "-c", r#"test -n "$LAYR_COMMIT" && test -n "$LAYR_RUN_ID""#]).status().unwrap().success());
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
        let out =
            Command::new(crate::support::layr_bin()).current_dir(&topic.path).arg("--home").arg(&home).args(args).output()?;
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
        cmd.current_dir(&root)
            .arg("--home")
            .arg(&home)
            .arg("--json")
            .args(args)
            .env("CODEX_TOOL_CALL_ID", call)
            .env("PWD", call)
            .env_remove("BENCH_SEED");
        if let Some(value) = seed {
            cmd.env("BENCH_SEED", value);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    fs::write(
        root.join("layr.toml"),
        r#"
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
"#,
    )
    .unwrap();
    fs::write(root.join("input"), r#"{"p50":{"value":5,"unit":"ms"}}"#).unwrap();
    cli(&["snap", "-m", "bench"], "a", None);
    let measure = |call: &str, seed: Option<&str>| cli(&["run", "--check", "import"], call, seed);
    let first = measure("a", None);
    let compare = |other: &Value| {
        cli(&["run", "--id", other["run"]["id"].as_str().unwrap(), "--compare", first["run"]["id"].as_str().unwrap()], "d", None)
            ["comparison"]
            .clone()
    };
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
