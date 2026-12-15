use std::fs;
use std::process::Command;
use crate::support::{assert_ok, layr_bin, run_layr, tmp_dir};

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
    // Restore clean `main/app.txt` before landing `agent-1`'s change to `app.txt` via queue.
    fs::write(main_dir.join("app.txt"), "hello v2\n").unwrap();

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
    std::os::unix::fs::symlink(layr_bin(), &cc_link).unwrap();
    let cc_out = Command::new(&cc_link)
        .current_dir(&a1_dir)
        .env("LAYR_HOME", &home)
        .args(["sh", "-c", "echo LAYR_CC_OK"])
        .output()
        .unwrap();
    assert!(cc_out.status.success());
    assert!(String::from_utf8_lossy(&cc_out.stdout).contains("LAYR_CC_OK"));

    // 8. Run (normal + OS --sandbox --no-private --no-net) + Speculative Merge Queue + Op Log
    assert_ok(
        &run_layr(&home, Some(&a1_dir), &["commit", "--layer", "main", "-m", "agent fix"]),
        "commit agent-1",
    );
    let run_out = assert_ok(
        &run_layr(&home, Some(&a1_dir), &["run", "@", "--", "cat", "app.txt"]),
        "run @",
    );
    assert!(run_out.contains("edit-from-agent-1"));

    let sb_out = assert_ok(
        &run_layr(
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
        ),
        "run @ --sandbox --no-private --no-net",
    );
    assert!(sb_out.contains("SANDBOX_OK"));

    assert_ok(
        &run_layr(
            &home,
            Some(&a1_dir),
            &["merge", "@", "--queue", "--title", "Land agent fix"],
        ),
        "merge --queue",
    );
    let q_out = assert_ok(
        &run_layr(&home, Some(&a1_dir), &["queue", "run", "--speculative"]),
        "queue run --speculative",
    );
    assert!(q_out.contains("MERGED"));

    let op_out = assert_ok(&run_layr(&home, Some(&a1_dir), &["op", "log"]), "op log");
    assert!(!op_out.trim().is_empty());

    // 9. One-shot non-destructive `migrate-v1 --verify` from a realistic Layr v1 store layout
    //    (`projects/legacy-app/git`, `meta/db/layr.sqlite`, `refs/layr/states/<display>`, dirty files, config!)
    let v1_store = tmp_dir("v1-store");
    let v1_work = tmp_dir("v1-work");
    let v1_proj = v1_store.join("projects/legacy-app");
    let v1_bare = v1_proj.join("git");
    fs::create_dir_all(&v1_bare).unwrap();
    fs::create_dir_all(v1_proj.join("meta/db")).unwrap();
    fs::create_dir_all(v1_proj.join("lines/main")).unwrap();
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
    let fake_display = "deadbeef00112233445566778899aabb";
    assert!(Command::new("git")
        .current_dir(&v1_work)
        .args(["push", v1_bare.to_str().unwrap(), &format!("main:refs/layr/states/{fake_display}")])
        .status()
        .unwrap()
        .success());
    // Populate realistic v1 `layr.sqlite` metadata + uncommitted dirty file in `lines/main`
    {
        let conn = rusqlite::Connection::open(v1_proj.join("meta/db/layr.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE states (id TEXT PRIMARY KEY, display TEXT UNIQUE, kind TEXT, line TEXT, time INTEGER, rec TEXT, present INTEGER DEFAULT 1, deleted INTEGER DEFAULT 0, dropped INTEGER DEFAULT 0, machine TEXT);
             CREATE TABLE lines (id TEXT PRIMARY KEY, name TEXT, owner INTEGER, machine TEXT, head TEXT, deleted INTEGER DEFAULT 0, time INTEGER, ord TEXT);
             CREATE TABLE config (key TEXT PRIMARY KEY, value TEXT, ord TEXT);
             CREATE TABLE tags (name TEXT PRIMARY KEY, state TEXT, message TEXT, time INTEGER, deleted INTEGER DEFAULT 0, ord TEXT);
             CREATE TABLE git_map (state TEXT, gcommit TEXT, PRIMARY KEY(state, gcommit));
             INSERT INTO states(id, display, kind, line, time) VALUES('st-1', 'deadbeef00112233445566778899aabb', 'commit', 'ln-1', 1796416759695);
             INSERT INTO lines(id, name, head, deleted, time) VALUES('ln-1', 'main', 'st-1', 0, 1796416759695);
             INSERT INTO lines(id, name, head, deleted, time) VALUES('ln-2', 'feature-migrated', 'st-1', 0, 1796416759695);
             INSERT INTO config(key, value) VALUES('check.fast', '\"tools/check-fast\"');
             INSERT INTO config(key, value) VALUES('checks.lines', '{\"main\":[\"fast\"]}');
             INSERT INTO config(key, value) VALUES('cloud.remote.garage.url', '\"s3://attar-artifacts/layr-stores/legacy-app\"');",
        )
        .unwrap();
    }
    fs::write(v1_proj.join("lines/main/README.md"), "# legacy v1\n").unwrap();
    fs::write(v1_proj.join("lines/main/UNCOMMITTED.txt"), "keep-me\n").unwrap();

    let imp_out = assert_ok(
        &run_layr(
            &home,
            None,
            &["migrate-v1", v1_store.to_str().unwrap(), "--verify", "--skip-caches"],
        ),
        "migrate-v1 --verify",
    );
    assert!(imp_out.contains("legacy-app"));
    assert!(imp_out.contains("verified:  PASS (1 files match v1 main 100%"));
    assert!(imp_out.contains("s3://attar-artifacts/layr-stores/legacy-app-v2"));
    let imported_main = home.join("projects/legacy-app/lines/main");
    let imported_readme = fs::read_to_string(imported_main.join("README.md")).unwrap();
    assert_eq!(imported_readme, "# legacy v1\n");
    assert_eq!(
        fs::read_to_string(imported_main.join("UNCOMMITTED.txt")).unwrap(),
        "keep-me\n",
        "migrate-v1 must preserve uncommitted dirty files!"
    );
    let rev_out = assert_ok(
        &run_layr(&home, Some(&imported_main), &["rev-parse", "@"]),
        "rev-parse @",
    );
    assert_eq!(rev_out.trim(), expected_sha, "migrate-v1 MUST preserve exact Git SHA-1 parity!");
    let cfg_fast = assert_ok(
        &run_layr(&home, Some(&imported_main), &["config", "get", "check.fast"]),
        "config get check.fast",
    );
    assert_eq!(cfg_fast.trim(), "tools/check-fast");
    assert_ok(
        &run_layr(&home, Some(&imported_main), &["config", "set", "check.unit", "cargo test"]),
        "config set check.unit",
    );
    assert_eq!(
        assert_ok(
            &run_layr(&home, Some(&imported_main), &["config", "get", "check.unit"]),
            "config get check.unit",
        )
        .trim(),
        "cargo test"
    );
    let v2_sha = String::from_utf8(
        Command::new("git")
            .current_dir(&imported_main)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert_eq!(v2_sha, expected_sha, "migrate-v1 MUST preserve exact native .git SHA-1 parity!");

    // 10. GC stats & GC run
    let gc_stats = assert_ok(&run_layr(&home, Some(&main_dir), &["gc", "--stats"]), "gc --stats");
    assert!(gc_stats.contains("ObjectPool:"));
    assert_ok(&run_layr(&home, Some(&main_dir), &["gc", "--grace-secs", "0"]), "gc");

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cc_dir);
    let _ = fs::remove_dir_all(&v1_store);
    let _ = fs::remove_dir_all(&v1_work);
}
