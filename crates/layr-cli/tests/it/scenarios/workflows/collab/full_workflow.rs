use crate::support::{layr_bin, layr_ok, run_layr, tmp_dir};
use std::fs;
use std::process::Command;

#[test]
fn cli_full_workflow_layers_checkpoints_overlap_and_queue() {
    let home = tmp_dir("workflow");

    // 1. Doctor & Peer ID
    let doc = layr_ok(&home, None, &["doctor"]);
    assert!(doc.contains("Layr v2 Doctor"));
    let pid = layr_ok(&home, None, &["peer", "id"]);
    assert!(pid.contains("Peer ID:"));

    // 2. Init project & create encrypted private layer
    layr_ok(&home, None, &["init", "demo"]);
    let main_dir = home.join("projects/demo/lines/main");
    assert!(main_dir.is_dir());

    layr_ok(&home, Some(&main_dir), &["layer", "create", "private", "--paths", ".env*"]);

    // 3. Write public + private files; verify mixed commit refused by leak guard
    fs::write(main_dir.join("app.txt"), "hello v2\n").unwrap();
    fs::write(main_dir.join(".env.local"), "API_KEY=secret123\n").unwrap();
    let mixed = run_layr(&home, Some(&main_dir), &["commit", "-m", "mixed bad"]);
    assert!(!mixed.status.success(), "mixed public+private commit must fail by default");

    // Commit public then private cleanly
    layr_ok(&home, Some(&main_dir), &["commit", "--layer", "main", "-m", "init app"]);
    layr_ok(&home, Some(&main_dir), &["commit", "--layer", "private", "-m", "add local env"]);

    let log_out = layr_ok(&home, Some(&main_dir), &["log"]);
    assert!(log_out.contains("init app"));
    let show_out = layr_ok(&home, Some(&main_dir), &["show", "@"]);
    assert!(show_out.contains("app.txt"));
    let blame_out = layr_ok(&home, Some(&main_dir), &["blame", "app.txt"]);
    assert!(blame_out.contains("hello v2"));

    // 4. Instant Checkpoint save & rollback
    fs::write(main_dir.join("app.txt"), "checkpoint-good\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["checkpoint", "save", "-m", "before-experiment"]);
    fs::write(main_dir.join("app.txt"), "broken-experiment\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["checkpoint", "rollback"]);
    assert_eq!(fs::read_to_string(main_dir.join("app.txt")).unwrap(), "checkpoint-good\n");
    // Restore clean file for next step
    fs::write(main_dir.join("app.txt"), "hello v2\n").unwrap();

    // 5. Overlap radar + Git fsmonitor v2 protocol
    layr_ok(&home, Some(&main_dir), &["line", "new", "agent-1"]);
    let a1_dir = home.join("projects/demo/lines/agent-1");
    fs::write(main_dir.join("app.txt"), "edit-from-main\n").unwrap();
    fs::write(a1_dir.join("app.txt"), "edit-from-agent-1\n").unwrap();
    let st_a1 = layr_ok(&home, Some(&a1_dir), &["status"]);
    assert!(st_a1.contains("Overlap radar") || st_a1.contains("main"));
    let watch_out = layr_ok(&home, Some(&main_dir), &["watch", "--once"]);
    assert!(watch_out.contains("app.txt"));

    let fsm = layr_ok(&home, Some(&a1_dir), &["fsmonitor", "2", "0"]);
    let parts: Vec<&str> = fsm.split('\0').collect();
    // No host watches this native line: Git gets the offline token and `/`, checks every file and
    // so sees the edit through the hook.
    assert_eq!(parts, ["layr:offline", "/", ""], "fsmonitor output: {parts:?}");
    let hook = format!("'{}' --home '{}' --project demo --line agent-1 git fsmonitor", layr_bin().display(), home.display());
    let git_st = Command::new("git")
        .current_dir(&a1_dir)
        .args([
            "--no-optional-locks",
            "-c",
            &format!("core.fsmonitor={hook}"),
            "-c",
            "core.fsmonitorHookVersion=2",
            "status",
            "--porcelain",
        ])
        .output()
        .unwrap();
    assert!(git_st.status.success() && String::from_utf8_lossy(&git_st.stdout).contains(" M app.txt"), "{git_st:?}");
    // Restore clean `main/app.txt` before landing `agent-1`'s change to `app.txt` via queue.
    fs::write(main_dir.join("app.txt"), "hello v2\n").unwrap();

    // 6. layr-cc multicall symlink dispatch (non-C command passes through transparently)
    let cc_dir = tmp_dir("cc-symlink");
    let cc_link = cc_dir.join("layr-cc");
    #[cfg(unix)]
    std::os::unix::fs::symlink(layr_bin(), &cc_link).unwrap();
    let cc_out = Command::new(&cc_link)
        .current_dir(&a1_dir)
        .env("LAYR_HOME", &home)
        .args(["sh", "-c", "echo LAYR_CC_OK"])
        .output()
        .unwrap();
    assert!(cc_out.status.success());
    assert!(String::from_utf8_lossy(&cc_out.stdout).contains("LAYR_CC_OK"));

    // 7. Run (normal + OS --sandbox --no-private --no-net) + Speculative Merge Queue + Op Log
    layr_ok(&home, Some(&a1_dir), &["commit", "--layer", "main", "-m", "agent fix"]);
    let run_out = layr_ok(&home, Some(&a1_dir), &["run", "@", "--", "cat", "app.txt"]);
    assert!(run_out.contains("edit-from-agent-1"));

    let sb_out = layr_ok(
        &home,
        Some(&a1_dir),
        &[
            "run",
            "@",
            "--sandbox",
            "--no-private",
            "--no-net",
            "--",
            "sh",
            "-c",
            "test ! -e .env.local && echo SANDBOX_OK > inside.txt && cat inside.txt",
        ],
    );
    assert!(sb_out.contains("SANDBOX_OK"));

    layr_ok(&home, Some(&a1_dir), &["merge", "@", "--queue", "--title", "Land agent fix"]);
    let q_out = layr_ok(&home, Some(&a1_dir), &["queue", "run", "--speculative"]);
    assert!(q_out.contains("MERGED"));

    let op_out = layr_ok(&home, Some(&a1_dir), &["op", "log"]);
    assert!(!op_out.trim().is_empty());

    // 8. Project config get/set & GC stats/run
    layr_ok(&home, Some(&main_dir), &["config", "set", "check.unit", "cargo test"]);
    assert_eq!(layr_ok(&home, Some(&main_dir), &["config", "get", "check.unit"]).trim(), "cargo test");
    let gc_stats = layr_ok(&home, Some(&main_dir), &["gc", "--stats"]);
    assert!(gc_stats.contains("ObjectPool:"));
    layr_ok(&home, Some(&main_dir), &["gc", "--grace-secs", "0"]);

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cc_dir);
}
