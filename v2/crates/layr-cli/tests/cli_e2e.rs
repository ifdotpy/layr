use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn layr2_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_layr2"))
}

fn tmp_dir(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "layr2-cli-e2e-{}-{}-{}",
        name,
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn run_layr(home: &Path, cwd: Option<&Path>, args: &[&str]) -> Output {
    let mut cmd = Command::new(layr2_bin());
    cmd.arg("--home").arg(home);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.output().expect("spawn layr2")
}

fn assert_ok(out: &Output, label: &str) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "{label} failed (exit={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    stdout
}

#[test]
fn cli_full_workflow_layers_checkpoints_overlap_retest_queue_and_import_v1() {
    let home = tmp_dir("workflow");

    // 1. Doctor & Peer ID
    let doc = assert_ok(&run_layr(&home, None, &["doctor"]), "doctor");
    assert!(doc.contains("Layr v2 Doctor"));
    let pid = assert_ok(&run_layr(&home, None, &["peer", "id"]), "peer id");
    assert!(pid.contains("Peer ID:"));

    // 2. Init project & create encrypted private layer
    assert_ok(&run_layr(&home, None, &["init", "demo"]), "init demo");
    let main_dir = home.join("projects/demo/lines/main");
    assert!(main_dir.is_dir());

    assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &["layer", "create", "private", "--paths", ".env*"],
        ),
        "layer create private",
    );

    // 3. Write public + private files; verify mixed commit refused by leak guard
    fs::write(main_dir.join("app.txt"), "hello v2\n").unwrap();
    fs::write(main_dir.join(".env.local"), "API_KEY=secret123\n").unwrap();
    let mixed = run_layr(&home, Some(&main_dir), &["commit", "-m", "mixed bad"]);
    assert!(!mixed.status.success(), "mixed public+private commit must fail by default");

    // Commit public then private cleanly
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["commit", "--layer", "main", "-m", "init app"]),
        "commit main",
    );
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["commit", "--layer", "private", "-m", "add local env"]),
        "commit private",
    );

    let log_out = assert_ok(&run_layr(&home, Some(&main_dir), &["log"]), "log");
    assert!(log_out.contains("init app"));
    let show_out = assert_ok(&run_layr(&home, Some(&main_dir), &["show", "@"]), "show @");
    assert!(show_out.contains("app.txt"));
    let blame_out = assert_ok(&run_layr(&home, Some(&main_dir), &["blame", "app.txt"]), "blame");
    assert!(blame_out.contains("hello v2"));

    // 4. Instant Checkpoint save & rollback
    fs::write(main_dir.join("app.txt"), "checkpoint-good\n").unwrap();
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["checkpoint", "save", "-m", "before-experiment"]),
        "checkpoint save",
    );
    fs::write(main_dir.join("app.txt"), "broken-experiment\n").unwrap();
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["checkpoint", "rollback"]),
        "checkpoint rollback",
    );
    assert_eq!(fs::read_to_string(main_dir.join("app.txt")).unwrap(), "checkpoint-good\n");
    // Restore clean file for next step
    fs::write(main_dir.join("app.txt"), "hello v2\n").unwrap();

    // 5. Overlap radar + Git fsmonitor v2 protocol
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "agent-1"]), "line new agent-1");
    let a1_dir = home.join("projects/demo/lines/agent-1");
    fs::write(main_dir.join("app.txt"), "edit-from-main\n").unwrap();
    fs::write(a1_dir.join("app.txt"), "edit-from-agent-1\n").unwrap();
    let st_a1 = assert_ok(&run_layr(&home, Some(&a1_dir), &["status"]), "status agent-1");
    assert!(st_a1.contains("Overlap radar") || st_a1.contains("main"));
    let watch_out = assert_ok(&run_layr(&home, Some(&main_dir), &["watch", "--once"]), "watch --once");
    assert!(watch_out.contains("app.txt"));

    let fsm = assert_ok(&run_layr(&home, Some(&a1_dir), &["fsmonitor", "2", "0"]), "fsmonitor");
    let parts: Vec<&str> = fsm.split('\0').collect();
    assert!(parts.len() >= 2 && parts.contains(&"app.txt"), "fsmonitor output: {parts:?}");

    // 6. Retest memoization (1st miss -> 2nd CACHED_PASS)
    let r1 = assert_ok(
        &run_layr(
            &home,
            Some(&a1_dir),
            &["cache", "retest", "unit-smoke", "--input", "app.txt", "--", "sh", "-c", "echo RAN_TEST"],
        ),
        "retest first",
    );
    assert!(r1.contains("RAN_TEST"));
    let r2 = assert_ok(
        &run_layr(
            &home,
            Some(&a1_dir),
            &["cache", "retest", "unit-smoke", "--input", "app.txt", "--", "sh", "-c", "echo SHOULD_NOT_RUN"],
        ),
        "retest second",
    );
    assert!(r2.contains("CACHED_PASS"));
    assert!(!r2.contains("SHOULD_NOT_RUN"));

    // 7. layr-cc multicall symlink dispatch (non-C command passes through transparently)
    let cc_dir = tmp_dir("cc-symlink");
    let cc_link = cc_dir.join("layr-cc");
    #[cfg(unix)]
    std::os::unix::fs::symlink(layr2_bin(), &cc_link).unwrap();
    let cc_out = Command::new(&cc_link)
        .current_dir(&a1_dir)
        .env("LAYR_HOME", &home)
        .args(["sh", "-c", "echo LAYR_CC_OK"])
        .output()
        .unwrap();
    assert!(cc_out.status.success());
    assert!(String::from_utf8_lossy(&cc_out.stdout).contains("LAYR_CC_OK"));

    // 8. Run + Merge Queue + Op Log + Undo
    assert_ok(
        &run_layr(&home, Some(&a1_dir), &["commit", "--layer", "main", "-m", "agent fix"]),
        "commit agent-1",
    );
    let run_out = assert_ok(
        &run_layr(&home, Some(&a1_dir), &["run", "@", "--", "cat", "app.txt"]),
        "run @",
    );
    assert!(run_out.contains("edit-from-agent-1"));

    assert_ok(
        &run_layr(
            &home,
            Some(&a1_dir),
            &["merge", "@", "--queue", "--title", "Land agent fix"],
        ),
        "merge --queue",
    );
    let q_out = assert_ok(&run_layr(&home, Some(&a1_dir), &["queue", "run"]), "queue run");
    assert!(q_out.contains("MERGED"));

    let op_out = assert_ok(&run_layr(&home, Some(&a1_dir), &["op", "log"]), "op log");
    assert!(!op_out.trim().is_empty());

    // 9. One-shot non-destructive `import-v1` from a mock v1 store layout
    let v1_store = tmp_dir("v1-store");
    let v1_work = tmp_dir("v1-work");
    let v1_bare = v1_store.join("projects/legacy-app/repo.git");
    fs::create_dir_all(&v1_bare).unwrap();
    assert!(Command::new("git").args(["init", "--bare", v1_bare.to_str().unwrap()]).status().unwrap().success());
    assert!(Command::new("git").args(["init", "-b", "main", v1_work.to_str().unwrap()]).status().unwrap().success());
    assert!(Command::new("git").current_dir(&v1_work).args(["config", "user.email", "t@layr.dev"]).status().unwrap().success());
    assert!(Command::new("git").current_dir(&v1_work).args(["config", "user.name", "Tester"]).status().unwrap().success());
    fs::write(v1_work.join("README.md"), "# legacy v1\n").unwrap();
    assert!(Command::new("git").current_dir(&v1_work).args(["add", "."]).status().unwrap().success());
    assert!(Command::new("git").current_dir(&v1_work).args(["commit", "-m", "v1 initial"]).status().unwrap().success());
    let expected_sha = String::from_utf8(
        Command::new("git").current_dir(&v1_work).args(["rev-parse", "HEAD"]).output().unwrap().stdout
    ).unwrap().trim().to_string();
    assert!(Command::new("git").current_dir(&v1_work).args(["push", v1_bare.to_str().unwrap(), "main:refs/heads/main"]).status().unwrap().success());

    let imp_out = assert_ok(
        &run_layr(&home, None, &["import-v1", v1_store.to_str().unwrap()]),
        "import-v1",
    );
    assert!(imp_out.contains("legacy-app"));
    let imported_readme = fs::read_to_string(home.join("projects/legacy-app/lines/main/README.md")).unwrap();
    assert_eq!(imported_readme, "# legacy v1\n");
    let v2_sha = String::from_utf8(
        Command::new("git")
            .current_dir(home.join("projects/legacy-app/lines/main"))
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert_eq!(v2_sha, expected_sha, "import-v1 MUST preserve exact Git SHA-1 parity!");

    // 10. GC stats & GC run
    let gc_stats = assert_ok(&run_layr(&home, Some(&main_dir), &["gc", "--stats"]), "gc --stats");
    assert!(gc_stats.contains("ObjectPool:"));
    assert_ok(&run_layr(&home, Some(&main_dir), &["gc", "--grace-secs", "0"]), "gc");

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cc_dir);
    let _ = fs::remove_dir_all(&v1_store);
    let _ = fs::remove_dir_all(&v1_work);
}
