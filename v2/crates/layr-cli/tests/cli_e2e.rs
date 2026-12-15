use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn layr_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_layr"))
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
    let mut cmd = Command::new(layr_bin());
    cmd.arg("--home").arg(home);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.output().expect("spawn layr")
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

#[cfg(target_os = "linux")]
#[test]
fn cli_live_host_fuse3_mount_checkpoint_fork_overlap_fsmonitor_and_run() {
    if !Path::new("/dev/fuse").exists() {
        eprintln!("skipping live FUSE3 CLI test: /dev/fuse missing");
        return;
    }

    let home = tmp_dir("live-fuse-cli");

    // 1. Start real `layr2 host start` in background with Drop guard so it never leaks on panic!
    struct HostGuard(std::process::Child);
    impl Drop for HostGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut host_guard = HostGuard(
        Command::new(layr_bin())
            .arg("--home")
            .arg(&home)
            .args(["host", "start", "--listen", "127.0.0.1:0"])
            .spawn()
            .expect("spawn layr2 host start"),
    );

    // Wait up to 5s for host.json & health
    let mut ready = false;
    for _ in 0..50 {
        let st = run_layr(&home, None, &["host", "status"]);
        let out = String::from_utf8_lossy(&st.stdout);
        if st.status.success() && out.contains("RUNNING") && out.contains("linux-fuse3") {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(ready, "layr2 host did not become ready with linux-fuse3");

    // 2. Init project, create public + encrypted private layer commits + layr.toml cache
    assert_ok(&run_layr(&home, None, &["init", "vfstest"]), "init vfstest");
    let main_dir = home.join("projects/vfstest/lines/main");
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["layer", "create", "private", "--paths", ".env*"]),
        "layer create private",
    );
    fs::write(
        main_dir.join("layr.toml"),
        "[caches.target]\npath = \"target\"\nadapter = \"none\"\n[caches.other]\npath = \"other\"\nadapter = \"none\"\n",
    )
    .unwrap();
    fs::write(main_dir.join("src.txt"), "hello-from-git-tree\n").unwrap();
    fs::write(main_dir.join(".env.secret"), "TOKEN=decrypted-through-fuse3\n").unwrap();
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["commit", "--layer", "main", "-m", "init public"]),
        "commit main",
    );
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["commit", "--layer", "private", "-m", "init private"]),
        "commit private",
    );

    assert_ok(
        &run_layr(&home, Some(&main_dir), &["trust", "remote", "add", "--local", "origin", "git@github.com:org/vfstest.git"]),
        "remote add origin",
    );

    // 3. `layr2 line new` creates LIVE FUSE3 mounts via `layr2 host`!
    let new_a = assert_ok(
        &run_layr(&home, Some(&main_dir), &["line", "new", "live-a"]),
        "line new live-a",
    );
    assert!(new_a.contains("live FUSE3"), "expected live FUSE3 mount, got: {new_a}");
    let new_b = assert_ok(
        &run_layr(&home, Some(&main_dir), &["line", "new", "live-b"]),
        "line new live-b",
    );
    assert!(new_b.contains("live FUSE3"));

    let dir_a = home.join("projects/vfstest/lines/live-a");
    let dir_b = home.join("projects/vfstest/lines/live-b");
    let remotes = Command::new("git").arg("-C").arg(&dir_a).args(["remote", "-v"]).output().unwrap();
    assert!(
        String::from_utf8_lossy(&remotes.stdout).contains("origin\tgit@github.com:org/vfstest.git (fetch)"),
        "live FUSE line .git/config must name the project origin: {}",
        String::from_utf8_lossy(&remotes.stdout)
    );

    // Verify reading BOTH Git lower + encrypted private layer live through kernel FUSE3!
    assert_eq!(fs::read_to_string(dir_a.join("src.txt")).unwrap(), "hello-from-git-tree\n");
    assert_eq!(
        fs::read_to_string(dir_a.join(".env.secret")).unwrap(),
        "TOKEN=decrypted-through-fuse3\n"
    );
    // Verify managed symlink for `target` points to native host cache dir (0% FUSE compile overhead!)
    let target_link = fs::read_link(dir_a.join("target")).unwrap();
    assert!(target_link.to_string_lossy().contains("caches/live-a/target"));

    let status = || assert_ok(&run_layr(&home, Some(&main_dir), &["status"]), "native status");
    fs::write(main_dir.join("src.txt"), "native edit").unwrap();
    let clean = status();
    assert!(!clean.contains("No live coverage") && !clean.contains("also dirty in"), "{clean}");

    // 4. Live 1-ms VFS checkpoint save -> unlink -> rollback!
    fs::write(dir_a.join("src.txt"), "edited-in-live-fuse3\n").unwrap();
    assert!(status().contains("also dirty in: live-a"));
    fs::write(main_dir.join("src.txt"), "hello-from-git-tree\n").unwrap();
    let ck = assert_ok(
        &run_layr(&home, Some(&dir_a), &["checkpoint", "save", "-m", "snap-1"]),
        "checkpoint save",
    );
    assert!(ck.contains("1-ms VFS checkpoint"), "got: {ck}");
    fs::remove_file(dir_a.join("src.txt")).unwrap();
    assert!(!dir_a.join("src.txt").exists());
    let rb = assert_ok(
        &run_layr(&home, Some(&dir_a), &["checkpoint", "rollback"]),
        "checkpoint rollback",
    );
    assert!(rb.contains("Rolled back live VFS"), "got: {rb}");
    assert_eq!(fs::read_to_string(dir_a.join("src.txt")).unwrap(), "edited-in-live-fuse3\n");

    // 5. Live Overlap Radar & Git fsmonitor v2 straight from FuseHub!
    fs::write(dir_b.join("src.txt"), "conflict-edit-in-live-b\n").unwrap();
    let st_a = assert_ok(&run_layr(&home, Some(&dir_a), &["status"]), "status live-a");
    assert!(st_a.contains("live-b"), "overlap radar must detect live-b: {st_a}");
    let fsm_a = assert_ok(
        &run_layr(&home, Some(&dir_a), &["fsmonitor", "2", "0"]),
        "fsmonitor live-a",
    );
    assert!(fsm_a.contains("src.txt"), "fsmonitor must report src.txt: {fsm_a:?}");

    // 6. Instant CoW FUSE3 fork preserves dirty upper edits!
    fs::write(dir_a.join("target/live.o"), "parent build").unwrap();
    fs::write(dir_a.join("other/stamp"), "parent").unwrap();
    let fk = assert_ok(
        &run_layr(&home, Some(&dir_a), &["fork", "live-a-fork", "--from-line", "live-a", "--mount", "target"]),
        "line fork live-a-fork",
    );
    assert!(fk.contains("live-a-fork"), "{fk}");
    let dir_fk = home.join("projects/vfstest/lines/live-a-fork");
    assert_eq!(fs::read_to_string(dir_fk.join("target/live.o")).unwrap(), "parent build");
    assert_ok(&run_layr(&home, Some(&dir_fk), &["checkpoint", "rollback"]), "rollback in fork");
    assert_eq!(fs::read_to_string(dir_fk.join("other/stamp")).unwrap(), "parent");
    fs::write(dir_fk.join("other/stamp"), "child").unwrap();
    assert_eq!(fs::read_to_string(dir_a.join("other/stamp")).unwrap(), "parent");
    fs::write(dir_fk.join("target/live.o"), "child build").unwrap();
    assert_eq!(fs::read_to_string(dir_a.join("target/live.o")).unwrap(), "parent build");
    assert_eq!(fs::read_to_string(dir_fk.join("src.txt")).unwrap(), "edited-in-live-fuse3\n");

    // 7. Live ephemeral FUSE3 `layr2 run @`!
    let run_out = run_layr(
        &home,
        Some(&dir_a),
        &["run", "@", "--", "sh", "-c", "cat src.txt && cat .env.secret"],
    );
    let run_stdout = assert_ok(&run_out, "run @ fuse3");
    let run_stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(run_stdout.contains("hello-from-git-tree"));
    assert!(run_stdout.contains("TOKEN=decrypted-through-fuse3"));
    assert!(run_stderr.contains("[layr run/fuse3]"), "expected live fuse3 run: {run_stderr}");

    let work = run_layr(&home, Some(&dir_a), &["--json", "run", "--work", "--", "sh", "-c", "cat src.txt && git status --porcelain -- target"]);
    let digest: layr_api::RunDigest = serde_json::from_str(&assert_ok(&work, "work on FUSE")).unwrap();
    assert_eq!(digest.tail, ["edited-in-live-fuse3"]);
    assert_eq!(digest.run.unwrap().freshness, "current");

    let failure = run_layr(&home, Some(&dir_a), &["--json", "run", "--freeze-on-fail", "--", "sh", "-c",
        "echo output > target/crash.txt; rm layr.toml; exit 23"]);
    assert_eq!(failure.status.code(), Some(23), "{failure:?}");
    let digest: layr_api::RunDigest = serde_json::from_slice(&failure.stdout).unwrap();
    let out = home.join("failed-fuse");
    assert_ok(&run_layr(&home, Some(&dir_a), &["debug", "restore", &digest.state_id.unwrap(),
        "--out", out.to_str().unwrap()]), "restore FUSE run");
    assert_eq!(fs::read_to_string(out.join("state/target/crash.txt")).unwrap(), "output\n");
    assert!(!out.join("state/.git").is_symlink());

    // 7b. Live VFS Agent Guardrails: `--no-private --allow-write src/**`!
    let new_guard = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &[
                "line",
                "new",
                "agent-guarded",
                "--no-private",
                "--allow-write",
                "src/**",
            ],
        ),
        "line new agent-guarded",
    );
    assert!(new_guard.contains("live FUSE3"));
    let dir_g = home.join("projects/vfstest/lines/agent-guarded");
    // Private layer `.env.secret` MUST be invisible!
    assert!(!dir_g.join(".env.secret").exists(), "--no-private must hide private layer");
    // Writing outside `src/**` MUST fail with EROFS!
    let err_outside = fs::write(dir_g.join("forbidden.txt"), "nope\n").unwrap_err();
    assert_eq!(
        err_outside.raw_os_error(),
        Some(libc::EROFS),
        "write outside --allow-write must return EROFS, got {err_outside:?}"
    );
    // Writing inside `src/**` MUST succeed!
    fs::create_dir_all(dir_g.join("src")).unwrap();
    fs::write(dir_g.join("src/allowed.rs"), "pub fn ok() {}\n").unwrap();
    assert_eq!(fs::read_to_string(dir_g.join("src/allowed.rs")).unwrap(), "pub fn ok() {}\n");

    // 7c. Round 45 & 48: live FUSE3 commit + `layr undo` must succeed, and lines with spaces/special chars (`feature one`) snap cleanly!
    fs::write(dir_b.join("fuse-undo.txt"), "undo-me\n").unwrap();
    assert_ok(&run_layr(&home, Some(&dir_b), &["snap", "-m", "fuse undo commit"]), "snap on live-b");
    assert_ok(&run_layr(&home, Some(&dir_b), &["undo"]), "undo on live-b FUSE3 line");
    assert!(!dir_b.join("fuse-undo.txt").exists(), "undo on live FUSE3 line must revert committed file");
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "feature one"]), "line new 'feature one'");
    let dir_sp = home.join("projects/vfstest/lines/feature one");
    fs::write(dir_sp.join("sp.txt"), "ok\n").unwrap();
    assert_ok(&run_layr(&home, Some(&dir_sp), &["snap", "-m", "snap on spaced fuse line"]), "snap on live FUSE3 'feature one'");
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "delete", "feature one", "--force"]), "del feature one");
    // Round 48: `layr undo` invoked from inside a subdirectory deleted by undo must succeed!
    let undo_sub = main_dir.join("ephemeral_sub");
    fs::create_dir_all(&undo_sub).unwrap();
    fs::write(undo_sub.join("f.txt"), "hello\n").unwrap();
    assert_ok(&run_layr(&home, Some(&undo_sub), &["snap", "-m", "add ephemeral_sub"]), "snap inside sub");
    assert_ok(&run_layr(&home, Some(&undo_sub), &["undo"]), "undo inside deleted sub");
    assert!(!undo_sub.exists(), "undo must remove ephemeral_sub cleanly");

    // 8. Clean unmount via `line delete` + `host stop` (zero EBUSY!)
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "delete", "agent-guarded", "--force"]), "del guarded");
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "delete", "live-a-fork", "--force"]), "del fork");
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "delete", "live-b", "--force"]), "del live-b");
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "delete", "live-a", "--force"]), "del live-a");
    assert_ok(&run_layr(&home, None, &["host", "stop"]), "host stop");
    let _ = host_guard.0.wait();
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn cli_regression_attar_164_cutover_defects() {
    let home = std::env::temp_dir().join(format!(
        "layr2-cli-164-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    ));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();

    assert_ok(&run_layr(&home, None, &["init", "proj"]), "init proj");
    let main_dir = home.join("projects/proj/lines/main");
    fs::write(main_dir.join(".gitignore"), "build/\n").unwrap();
    fs::write(main_dir.join("app.txt"), "v1\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["commit", "-m", "base"]), "commit base");

    // 1. Defect #5 + #2: `config set check.fast` MUST be found by `layr run --check fast` AND
    //    enforced automatically by direct `layr merge` into protected `main`!
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["config", "set", "check.fast", "test -f ok.flag"]),
        "config set check.fast",
    );
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["protect", "main", "--require", "fast"]),
        "protect main",
    );

    // Run `--check fast` on base (no ok.flag) -> MUST find check.fast and exit non-zero (NOT "not defined"!)
    let run_fail = run_layr(&home, Some(&main_dir), &["run", "--check", "fast", "@"]);
    assert!(!run_fail.status.success(), "check.fast should fail without ok.flag");
    let run_fail_err = String::from_utf8_lossy(&run_fail.stderr);
    assert!(
        !run_fail_err.contains("not defined"),
        "layr run --check fast must see check.fast from project config! stderr={run_fail_err}"
    );

    // Feature line WITHOUT ok.flag -> direct `layr merge feat-bad` into protected `main` MUST FAIL and NOT move main!
    let base_sha = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "base sha")
        .trim()
        .to_string();
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "feat-bad"]), "line new feat-bad");
    let bad_dir = home.join("projects/proj/lines/feat-bad");
    fs::write(bad_dir.join("app.txt"), "bad\n").unwrap();
    assert_ok(&run_layr(&home, Some(&bad_dir), &["commit", "-m", "bad change"]), "commit bad");
    let merge_bad = run_layr(&home, Some(&main_dir), &["merge", "feat-bad"]);
    assert!(!merge_bad.status.success(), "protected main MUST refuse direct merge when check.fast fails");
    let main_after_bad = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "sha after bad")
        .trim()
        .to_string();
    assert_eq!(main_after_bad, base_sha, "protected main MUST NOT advance on failed check");

    // Feature line WITH ok.flag + ignored build/ artifact in main -> direct `layr merge feat-good` MUST PASS and preserve build/!
    fs::create_dir_all(main_dir.join("build")).unwrap();
    fs::write(main_dir.join("build/out.bin"), b"precious-build").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "feat-good"]), "line new feat-good");
    let good_dir = home.join("projects/proj/lines/feat-good");
    fs::write(good_dir.join("ok.flag"), "ok\n").unwrap();
    fs::write(good_dir.join("app.txt"), "good\n").unwrap();
    assert_ok(&run_layr(&home, Some(&good_dir), &["commit", "-m", "good change"]), "commit good");
    assert_ok(&run_layr(&home, Some(&main_dir), &["merge", "feat-good"]), "merge feat-good");
    assert_eq!(fs::read_to_string(main_dir.join("app.txt")).unwrap(), "good\n");
    assert_eq!(
        fs::read(main_dir.join("build/out.bin")).unwrap(),
        b"precious-build",
        "ignored build output in main MUST survive merge"
    );

    // 2. Defect #7: `line new ghost --from deadbeef` MUST exit non-zero!
    let bad_line = run_layr(&home, Some(&main_dir), &["line", "new", "ghost", "--from", "deadbeef9999"]);
    assert!(!bad_line.status.success(), "line new --from unknown OID must fail");
    assert!(!home.join("projects/proj/lines/ghost").exists());

    // 3. Defect #8: `layr push github` MUST push `main` ONLY (NOT scratch line branches like feat-bad / feat-good)!
    let bare = std::env::temp_dir().join(format!("layr2-cli-164-bare-{}", uuid::Uuid::now_v7().simple()));
    assert!(Command::new("git").args(["init", "--bare", bare.to_str().unwrap()]).status().unwrap().success());
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["remote", "add", "github", bare.to_str().unwrap()]),
        "remote add github",
    );
    assert_ok(&run_layr(&home, Some(&main_dir), &["push", "github"]), "push github");
    let refs_out = String::from_utf8(
        Command::new("git")
            .arg("--git-dir")
            .arg(&bare)
            .args(["for-each-ref", "--format=%(refname)"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(refs_out.contains("refs/heads/main"));
    assert!(
        !refs_out.contains("refs/heads/feat-bad") && !refs_out.contains("refs/heads/feat-good"),
        "default git push must NOT leak local line branches to GitHub! refs={refs_out}"
    );

    // 4. Defect #4: `migrate-v1` on a Layr v1 store with unreadable sqlite DB MUST FAIL LOUDLY,
    //    and once readable MUST migrate versioned `@<uuidv7>` protect, remote.*.url, regenerable,
    //    and strip v1 LAYR_ROOT/LAYR_SOCKET prefix from checks!
    let v1_store = std::env::temp_dir().join(format!("layr2-cli-164-v1-{}", uuid::Uuid::now_v7().simple()));
    let v1_work = std::env::temp_dir().join(format!("layr2-cli-164-v1w-{}", uuid::Uuid::now_v7().simple()));
    let v1_proj = v1_store.join("projects/v1app");
    let v1_bare = v1_proj.join("git");
    fs::create_dir_all(v1_proj.join("meta/db")).unwrap();
    fs::create_dir_all(v1_proj.join("lines/main")).unwrap();
    assert!(Command::new("git").args(["init", "--bare", v1_bare.to_str().unwrap()]).status().unwrap().success());
    assert!(Command::new("git").args(["init", "-b", "main", v1_work.to_str().unwrap()]).status().unwrap().success());
    assert!(Command::new("git").current_dir(&v1_work).args(["config", "user.email", "t@layr.dev"]).status().unwrap().success());
    assert!(Command::new("git").current_dir(&v1_work).args(["config", "user.name", "Tester"]).status().unwrap().success());
    fs::write(v1_work.join("README.md"), "v1\n").unwrap();
    assert!(Command::new("git").current_dir(&v1_work).args(["add", "."]).status().unwrap().success());
    assert!(Command::new("git").current_dir(&v1_work).args(["commit", "-m", "v1"]).status().unwrap().success());
    let disp = "11223344556677889900aabbccddeeff";
    assert!(Command::new("git")
        .current_dir(&v1_work)
        .args(["push", v1_bare.to_str().unwrap(), &format!("main:refs/layr/states/{disp}")])
        .status()
        .unwrap()
        .success());
    let db_path = v1_proj.join("meta/db/layr.sqlite");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE states (id TEXT PRIMARY KEY, display TEXT UNIQUE, kind TEXT, line TEXT, time INTEGER);
             CREATE TABLE lines (id TEXT PRIMARY KEY, name TEXT, head TEXT, deleted INTEGER DEFAULT 0, time INTEGER);
             CREATE TABLE config (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE tags (name TEXT PRIMARY KEY, state TEXT, deleted INTEGER DEFAULT 0);
             CREATE TABLE git_map (state TEXT, gcommit TEXT, PRIMARY KEY(state, gcommit));
             INSERT INTO states(id, display, kind, line, time) VALUES('s1', '11223344556677889900aabbccddeeff', 'commit', 'l1', 1796416759695);
             INSERT INTO lines(id, name, head, deleted, time) VALUES('l1', 'main', 's1', 0, 1796416759695);
             INSERT INTO config(key, value) VALUES('protect@01a17789-4c75-71e2-80a8-e98fe9a0fcd6', '{\"main\":{\"check\":[\"fast\"]}}');
             INSERT INTO config(key, value) VALUES('remote.upstream.url@01a17789-4c75-71e2-80a8-e98fe9a0fcd6', '\"git@github.com:occam-tech/attar.git\"');
             INSERT INTO config(key, value) VALUES('regenerable@01a17789-4c75-71e2-80a8-e98fe9a0fcd6', '[\"target\"]');
             INSERT INTO config(key, value) VALUES('check.fast', '\"export LAYR_ROOT=/mnt/attar/layr-store LAYR_SOCKET=/run/layr.sock && tools/check-fast\"');",
        )
        .unwrap();
    }

    // Make DB unreadable -> migrate-v1 MUST FAIL LOUDLY (never degrade silently!)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = run_layr(
            &home,
            None,
            &["migrate-v1", v1_store.to_str().unwrap(), "--verify", "--skip-caches"],
        );
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            !unreadable.status.success(),
            "migrate-v1 MUST fail loudly when meta/db/layr.sqlite is unreadable!"
        );
    }

    // Now readable -> migrate-v1 MUST migrate protect, remote.upstream.url, regenerable, and strip LAYR_ROOT!
    assert_ok(
        &run_layr(
            &home,
            None,
            &["migrate-v1", v1_store.to_str().unwrap(), "--verify", "--skip-caches"],
        ),
        "migrate-v1 readable",
    );
    let v1app_main = home.join("projects/v1app/lines/main");
    let mig_check = assert_ok(&run_layr(&home, Some(&v1app_main), &["config", "get", "check.fast"]), "mig check");
    assert_eq!(mig_check.trim(), "tools/check-fast", "v1 LAYR_ROOT/LAYR_SOCKET prefix must be stripped");
    let mig_prot = assert_ok(&run_layr(&home, Some(&v1app_main), &["config", "get", "protect.main"]), "mig prot");
    assert!(mig_prot.contains("fast"), "v1 protect@uuid must be migrated: {mig_prot}");
    let list_prot = assert_ok(&run_layr(&home, Some(&v1app_main), &["protect"]), "list protections");
    assert!(
        list_prot.contains("refs/heads/main") && list_prot.contains("fast"),
        "layr protect (no args) must list migrated protections from checks_json: {list_prot}"
    );
    let mig_cache = assert_ok(&run_layr(&home, Some(&v1app_main), &["config", "get", "cache.target"]), "mig cache");
    assert!(mig_cache.contains("cargo"), "v1 regenerable target must be migrated: {mig_cache}");
    let mig_remotes = assert_ok(&run_layr(&home, Some(&v1app_main), &["remote", "list"]), "mig remotes");
    assert!(mig_remotes.contains("upstream"), "v1 remote.upstream.url@uuid must be migrated: {mig_remotes}");

    // 5. Queue run dirty-workspace safety (exact repro from attar#164 follow-up on v2.0.4):
    //    (a) Unrelated unsaved edit in `main` MUST survive `layr queue run` untouched + stay in `status`.
    //    (b) Colliding unsaved edit in `main` MUST fail loudly without advancing `main` or losing the edit!
    assert_ok(&run_layr(&home, None, &["init", "qsafe"]), "init qsafe");
    let qmain = home.join("projects/qsafe/lines/main");
    fs::write(qmain.join("file"), "incoming\n").unwrap();
    assert_ok(&run_layr(&home, Some(&qmain), &["commit", "-m", "commit incoming"]), "commit incoming");

    // Topic line modifying only `feature`
    assert_ok(&run_layr(&home, Some(&qmain), &["line", "new", "topic-a"]), "line new topic-a");
    let qtopic_a = home.join("projects/qsafe/lines/topic-a");
    fs::write(qtopic_a.join("feature"), "feat-v1\n").unwrap();
    assert_ok(&run_layr(&home, Some(&qtopic_a), &["commit", "-m", "add feature"]), "commit feature");
    assert_ok(&run_layr(&home, Some(&qtopic_a), &["merge", "main"]), "topic-a merge main");
    assert_ok(&run_layr(&home, Some(&qtopic_a), &["merge", "@", "--queue"]), "queue topic-a");

    // Operator writes unsaved edit to UNRELATED `main/file`
    fs::write(qmain.join("file"), "unsaved operator edit\n").unwrap();
    let qrun_ok = assert_ok(&run_layr(&home, Some(&qmain), &["queue", "run"]), "queue run unrelated dirty");
    assert!(qrun_ok.contains("[MERGED]"), "expected [MERGED], got: {qrun_ok}");
    assert_eq!(fs::read_to_string(qmain.join("feature")).unwrap(), "feat-v1\n");
    assert_eq!(
        fs::read_to_string(qmain.join("file")).unwrap(),
        "unsaved operator edit\n",
        "queue run MUST preserve unrelated unsaved edits in main!"
    );
    let qstatus = assert_ok(&run_layr(&home, Some(&qmain), &["status"]), "status after queue run");
    assert!(qstatus.contains("file"), "unrelated dirty edit must remain visible in status: {qstatus}");

    // Now test COLLIDING unsaved edit on `feature`: queue run MUST refuse cleanly and keep edit!
    let sha_before_collide = assert_ok(&run_layr(&home, Some(&qmain), &["rev-parse", "@"]), "sha before collide")
        .trim()
        .to_string();
    assert_ok(&run_layr(&home, Some(&qmain), &["line", "new", "topic-b"]), "line new topic-b");
    let qtopic_b = home.join("projects/qsafe/lines/topic-b");
    fs::write(qtopic_b.join("feature"), "feat-v2\n").unwrap();
    assert_ok(&run_layr(&home, Some(&qtopic_b), &["commit", "-m", "update feature"]), "commit feature v2");
    assert_ok(&run_layr(&home, Some(&qtopic_b), &["merge", "@", "--queue"]), "queue topic-b");

    fs::write(qmain.join("feature"), "unsaved colliding edit\n").unwrap();
    let qrun_collide = run_layr(&home, Some(&qmain), &["queue", "run"]);
    assert!(
        !qrun_collide.status.success(),
        "queue run MUST fail loudly when a colliding dirty edit in main would be overwritten!"
    );
    assert_eq!(
        fs::read_to_string(qmain.join("feature")).unwrap(),
        "unsaved colliding edit\n",
        "colliding unsaved edit in main MUST NOT be overwritten!"
    );
    assert_eq!(
        assert_ok(&run_layr(&home, Some(&qmain), &["rev-parse", "@"]), "sha after collide").trim(),
        sha_before_collide,
        "refs/heads/main MUST NOT advance when queue run refuses colliding dirty workspace!"
    );

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&bare);
    let _ = fs::remove_dir_all(&v1_store);
    let _ = fs::remove_dir_all(&v1_work);
}

#[test]
fn e2e_git_backed_access_layers_cli_roundtrip_and_partial_clone() {
    let home_owner = tmp_dir("adr0009-owner");
    let home_full = tmp_dir("adr0009-full");
    let home_partial = tmp_dir("adr0009-partial");
    let bare_main = tmp_dir("adr0009-bare-main");
    let bare_internal = tmp_dir("adr0009-bare-internal");
    let bare_acme = tmp_dir("adr0009-bare-acme");

    for b in [&bare_main, &bare_internal, &bare_acme] {
        assert!(Command::new("git")
            .args(["init", "--bare", b.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
    }

    // 1. Owner initializes project and declares project-local remote + 2 Git-backed access layers
    assert_ok(&run_layr(&home_owner, None, &["init", "suite"]), "init suite");
    let owner_main = home_owner.join("projects/suite/lines/main");

    assert_ok(
        &run_layr(
            &home_owner,
            Some(&owner_main),
            &["remote", "add", "--local", "origin", bare_main.to_str().unwrap()],
        ),
        "remote add --local origin",
    );
    let rlist = assert_ok(&run_layr(&home_owner, Some(&owner_main), &["remote", "list"]), "remote list");
    assert!(rlist.contains("[project]"), "expected project-scoped remote: {rlist}");

    assert_ok(
        &run_layr(
            &home_owner,
            Some(&owner_main),
            &[
                "layer",
                "create",
                "internal",
                "--paths",
                "internal/**",
                "--remote",
                bare_internal.to_str().unwrap(),
            ],
        ),
        "layer create internal",
    );
    assert_ok(
        &run_layr(
            &home_owner,
            Some(&owner_main),
            &[
                "layer",
                "create",
                "client-acme",
                "--paths",
                "clients/acme/**",
                "--remote",
                bare_acme.to_str().unwrap(),
            ],
        ),
        "layer create client-acme",
    );

    let llist = assert_ok(&run_layr(&home_owner, Some(&owner_main), &["layer", "list"]), "layer list");
    assert!(llist.contains("internal") && llist.contains("git"), "expected git layer in list: {llist}");
    assert!(llist.contains("client-acme"), "expected client-acme layer in list: {llist}");

    // 2. Write files across all 3 access boundaries
    fs::write(owner_main.join("README.md"), "# Suite Core\n").unwrap();
    fs::create_dir_all(owner_main.join("internal")).unwrap();
    fs::write(owner_main.join("internal/secret-algo.rs"), "pub fn alpha() -> u32 { 42 }\n").unwrap();
    fs::create_dir_all(owner_main.join("clients/acme")).unwrap();
    fs::write(owner_main.join("clients/acme/theme.css"), "body { color: navy; }\n").unwrap();

    // Mixed commit across layers MUST fail (commit-message leak guard!)
    let mixed = run_layr(&home_owner, Some(&owner_main), &["commit", "-m", "oops mixed"]);
    assert!(!mixed.status.success(), "mixed commit across distinct access layers must be refused");

    assert_ok(
        &run_layr(&home_owner, Some(&owner_main), &["commit", "--layer", "main", "-m", "init core"]),
        "commit main",
    );
    assert_ok(
        &run_layr(
            &home_owner,
            Some(&owner_main),
            &["commit", "--layer", "internal", "-m", "init internal"],
        ),
        "commit internal",
    );
    assert_ok(
        &run_layr(
            &home_owner,
            Some(&owner_main),
            &["commit", "--layer", "client-acme", "-m", "init acme"],
        ),
        "commit acme",
    );

    // 3. Single `layr push` pushes `main` to origin AND each git-backed upper layer to its own repo!
    let push_out = assert_ok(&run_layr(&home_owner, Some(&owner_main), &["push"]), "push all layers");
    assert!(push_out.contains("git layers pushed"), "expected git layers pushed summary: {push_out}");

    // 4. Full-access developer clones `bare_main` -> automatically mounts main + internal + client-acme!
    let clone_full = assert_ok(
        &run_layr(&home_full, None, &["clone", bare_main.to_str().unwrap(), "suite"]),
        "full clone",
    );
    assert!(clone_full.contains("git layers mounted"), "expected mounted git layers: {clone_full}");
    let full_main = home_full.join("projects/suite/lines/main");
    assert_eq!(fs::read_to_string(full_main.join("README.md")).unwrap(), "# Suite Core\n");
    assert_eq!(
        fs::read_to_string(full_main.join("internal/secret-algo.rs")).unwrap(),
        "pub fn alpha() -> u32 { 42 }\n"
    );
    assert_eq!(
        fs::read_to_string(full_main.join("clients/acme/theme.css")).unwrap(),
        "body { color: navy; }\n"
    );

    // 5. Partial-access client/agent clones when `bare_internal` is unreachable/unauthorized ->
    //    MUST succeed gracefully and materialize ONLY main + client-acme!
    fs::remove_dir_all(&bare_internal).unwrap();
    let clone_partial = assert_ok(
        &run_layr(&home_partial, None, &["clone", bare_main.to_str().unwrap(), "suite"]),
        "partial clone",
    );
    assert!(
        clone_partial.contains("skipped unauthorized git layer 'internal'"),
        "expected skipped unauthorized notice: {clone_partial}"
    );
    let partial_main = home_partial.join("projects/suite/lines/main");
    assert_eq!(fs::read_to_string(partial_main.join("README.md")).unwrap(), "# Suite Core\n");
    assert_eq!(
        fs::read_to_string(partial_main.join("clients/acme/theme.css")).unwrap(),
        "body { color: navy; }\n"
    );
    assert!(
        !partial_main.join("internal/secret-algo.rs").exists(),
        "unauthorized internal layer must NOT be materialized on partial clone"
    );

    let _ = fs::remove_dir_all(&home_owner);
    let _ = fs::remove_dir_all(&home_full);
    let _ = fs::remove_dir_all(&home_partial);
    let _ = fs::remove_dir_all(&bare_main);
    let _ = fs::remove_dir_all(&bare_acme);
}

#[test]
fn e2e_native_line_and_run_expose_dot_git_and_index() {
    let home = tmp_dir("dotgit-run");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init app");
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("hello.txt"), "hello world\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["commit", "-m", "init"]), "commit");
    let _head1 = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "rev-parse")
        .trim()
        .to_string();

    // Native line MUST have a populated `.git/index` so `git ls-files` lists tracked files
    // and `git status --porcelain` stays completely clean after commits.
    let ls_out = Command::new("git")
        .current_dir(&main_dir)
        .args(["ls-files"])
        .output()
        .unwrap();
    assert!(ls_out.status.success());
    assert!(
        String::from_utf8_lossy(&ls_out.stdout).contains("hello.txt"),
        "expected hello.txt in native line git ls-files, got: {}",
        String::from_utf8_lossy(&ls_out.stdout)
    );
    let st_out = Command::new("git")
        .current_dir(&main_dir)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(st_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&st_out.stdout).trim(),
        "",
        "expected clean git status after layr commit, got: {}",
        String::from_utf8_lossy(&st_out.stdout)
    );

    // Subsequent edit + commit MUST also reset `.git/index` so `git status --porcelain` stays empty.
    fs::write(main_dir.join("hello.txt"), "hello world v2\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["commit", "-m", "edit hello"]), "commit 2");
    let head = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "rev-parse 2")
        .trim()
        .to_string();
    let st_out2 = Command::new("git")
        .current_dir(&main_dir)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(st_out2.status.success());
    assert_eq!(
        String::from_utf8_lossy(&st_out2.stdout).trim(),
        "",
        "expected clean git status after second layr commit, got: {}",
        String::from_utf8_lossy(&st_out2.stdout)
    );

    // Native `layr run @` MUST expose `.git` with matching HEAD and populated `.git/index`.
    let run_out = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &["run", "@", "--", "sh", "-c", "git rev-parse HEAD && git ls-files"],
        ),
        "layr run git parity",
    );
    assert!(
        run_out.contains(&head) && run_out.contains("hello.txt"),
        "expected HEAD {head} and hello.txt inside layr run, got: {run_out}"
    );

    // Declared npm cache symlink MUST preserve the leaf basename (`node_modules`) so
    // Node.js CJS `realpath()` + `require()` resolution finds sibling packages!
    fs::write(
        main_dir.join("layr.toml"),
        "[caches.npm_react_host]\npath = \"app/node_modules\"\nadapter = \"npm\"\nhistory = 2\nlimit_gb = 1\n",
    )
    .unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["commit", "-m", "add npm cache"]), "commit layr.toml");
    let link_out = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &["run", "@", "--", "sh", "-c", "readlink app/node_modules"],
        ),
        "layr run npm cache leaf name",
    );
    assert!(
        link_out.trim().ends_with("/npm_react_host/node_modules"),
        "expected managed npm cache symlink to end in /npm_react_host/node_modules, got: {link_out}"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn e2e_expected_target_oid_for_protected_merge_queue_and_git_push() {
    let home = tmp_dir("expect-cas");
    let bare = tmp_dir("expect-cas-bare");
    assert!(Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());

    assert_ok(&run_layr(&home, None, &["init", "app"]), "init app");
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("base.txt"), "v1\n").unwrap();
    fs::write(
        main_dir.join("layr.toml"),
        "[checks.ok]\ncommand = \"true\"\n",
    )
    .unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["commit", "-m", "base v1"]), "commit v1");
    let base_b = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "rev-parse base")
        .trim()
        .to_string();

    // Protect main with check `ok`
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["protect", "refs/heads/main", "--require", "ok"]),
        "protect main",
    );

    // Push base B to bare Git remote
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["remote", "add", "origin", bare.to_str().unwrap(), "--local"]),
        "remote add origin",
    );
    assert_ok(&run_layr(&home, Some(&main_dir), &["push", "origin"]), "initial push");

    // Create two feature lines off base B
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "feat1", "--from", &base_b]), "line feat1");
    let feat1_dir = home.join("projects/app/lines/feat1");
    fs::write(feat1_dir.join("f1.txt"), "one\n").unwrap();
    assert_ok(&run_layr(&home, Some(&feat1_dir), &["commit", "-m", "feat1"]), "commit feat1");
    let feat1_oid = assert_ok(&run_layr(&home, Some(&feat1_dir), &["rev-parse", "@"]), "rev-parse feat1")
        .trim()
        .to_string();

    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "feat2", "--from", &base_b]), "line feat2");
    let feat2_dir = home.join("projects/app/lines/feat2");
    fs::write(feat2_dir.join("f2.txt"), "two\n").unwrap();
    assert_ok(&run_layr(&home, Some(&feat2_dir), &["commit", "-m", "feat2"]), "commit feat2");
    let feat2_oid = assert_ok(&run_layr(&home, Some(&feat2_dir), &["rev-parse", "@"]), "rev-parse feat2")
        .trim()
        .to_string();

    // 1. Direct protected merge with WRONG --expect fails and leaves main untouched!
    let bad_merge = run_layr(
        &home,
        Some(&main_dir),
        &["merge", &feat1_oid, "--expect", &feat2_oid],
    );
    assert!(!bad_merge.status.success(), "merge with wrong --expect must fail");
    let bad_err = String::from_utf8_lossy(&bad_merge.stderr);
    assert!(
        bad_err.contains(&feat2_oid) && bad_err.contains(&base_b),
        "expected both expected and actual OIDs in error, got: {bad_err}"
    );
    let cur_main = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "main untouched")
        .trim()
        .to_string();
    assert_eq!(cur_main, base_b, "main must remain untouched after --expect mismatch");

    // 2. Direct protected merge with MATCHING --expect succeeds and prints full candidate OID!
    let ok_merge = assert_ok(
        &run_layr(&home, Some(&main_dir), &["merge", &feat1_oid, "--expect", &base_b]),
        "merge feat1 with matching --expect",
    );
    assert!(
        ok_merge.contains(&feat1_oid),
        "expected full installed candidate OID {feat1_oid} in output, got: {ok_merge}"
    );
    let main_after_m1 = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "main after m1")
        .trim()
        .to_string();
    assert_eq!(main_after_m1, feat1_oid);

    // 3. Git push with WRONG --expect fails and leaves bare remote at base_b!
    let bad_push = run_layr(&home, Some(&main_dir), &["push", "origin", "--expect", &feat2_oid]);
    assert!(!bad_push.status.success(), "push with mismatched --expect must fail");
    let bare_head_still_b = Command::new("git")
        .args(["--git-dir", bare.to_str().unwrap(), "rev-parse", "refs/heads/main"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&bare_head_still_b.stdout).trim(), base_b);

    // 4. Git push with MATCHING --expect B advances bare remote to feat1_oid and verifies readback!
    let ok_push = assert_ok(
        &run_layr(&home, Some(&main_dir), &["push", "origin", "--expect", &base_b]),
        "push with matching --expect",
    );
    assert!(ok_push.contains(&feat1_oid), "expected installed OID in push output: {ok_push}");
    let bare_head_after = Command::new("git")
        .args(["--git-dir", bare.to_str().unwrap(), "rev-parse", "refs/heads/main"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&bare_head_after.stdout).trim(), feat1_oid);

    // 5. Repeating `push --expect B` when remote ALREADY equals C (feat1_oid != B) MUST FAIL
    //    (catches the Git `--force-with-lease` "up-to-date" quirk!).
    let stale_repeat = run_layr(&home, Some(&main_dir), &["push", "origin", "--expect", &base_b]);
    assert!(
        !stale_repeat.status.success(),
        "push --expect B must fail when remote already equals C != B"
    );

    // 6. Queued change with stale --expect B fails cleanly and leaves main at feat1_oid!
    assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &["merge", &feat2_oid, "--queue", "--expect", &base_b, "--title", "stale queue"],
        ),
        "queue feat2 with stale expect",
    );
    let q_out = assert_ok(&run_layr(&home, Some(&main_dir), &["queue", "run"]), "queue run stale");
    assert!(q_out.contains("BLOCKED"), "expected stale queued change to be BLOCKED, got: {q_out}");
    assert_eq!(
        assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "main after stale queue").trim(),
        feat1_oid
    );

    // 7. Queued change with matching --expect feat1_oid merges atomically!
    assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &["merge", &feat2_oid, "--queue", "--expect", &feat1_oid, "--title", "fresh queue"],
        ),
        "queue feat2 with matching expect",
    );
    let q_out2 = assert_ok(&run_layr(&home, Some(&main_dir), &["queue", "run"]), "queue run fresh");
    assert!(q_out2.contains("MERGED"), "expected fresh queued change to be MERGED, got: {q_out2}");
    let main_after_q = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "main after q")
        .trim()
        .to_string();
    assert_ne!(main_after_q, feat1_oid);

    // 8. Concurrent mid-check target move MUST abort protected merge before advancing main!
    // Define a project-level check `race` that advances `refs/heads/main` in meta.sqlite while the check runs.
    fs::write(
        home.join("projects/app/layr.toml"),
        format!(
            "[checks.race]\ncommand = \"python3 -c \\\"import sqlite3; c=sqlite3.connect('{}'); c.execute('UPDATE refs SET target_oid=? WHERE name=?', ('{}', 'refs/heads/main')); c.commit()\\\"\"\n",
            home.join("projects/app/meta.sqlite").display(),
            feat1_oid
        ),
    )
    .unwrap();
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["protect", "refs/heads/main", "--require", "race"]),
        "protect main with race check",
    );
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "feat3", "--from", &main_after_q]), "line feat3");
    let feat3_dir = home.join("projects/app/lines/feat3");
    fs::write(feat3_dir.join("f3.txt"), "three\n").unwrap();
    assert_ok(&run_layr(&home, Some(&feat3_dir), &["commit", "-m", "feat3 race"]), "commit feat3");
    let feat3_oid = assert_ok(&run_layr(&home, Some(&feat3_dir), &["rev-parse", "@"]), "rev-parse feat3")
        .trim()
        .to_string();
    let raced_merge = run_layr(
        &home,
        Some(&main_dir),
        &["merge", &feat3_oid, "--expect", &main_after_q],
    );
    assert!(
        !raced_merge.status.success(),
        "protected merge MUST fail when target ref moves during checks"
    );
    let raced_err = String::from_utf8_lossy(&raced_merge.stderr);
    assert!(
        raced_err.contains(&main_after_q) && raced_err.contains(&feat1_oid),
        "expected raced merge error to report expected and actual OIDs, got: {raced_err}"
    );
    assert!(
        !main_dir.join("f3.txt").exists(),
        "main working tree must remain untouched when mid-check CAS fails"
    );

    // 9. Concurrent leased Git push race: two builders starting from the same bare tip `feat1_oid`
    //    push distinct commits concurrently with `--expect <feat1_oid>`. Exactly ONE wins and
    //    the other fails with a lease rejection!
    let home_b1 = tmp_dir("expect-race-b1");
    let home_b2 = tmp_dir("expect-race-b2");
    for (h, fname, content) in [
        (&home_b1, "b1.txt", "builder1\n"),
        (&home_b2, "b2.txt", "builder2\n"),
    ] {
        assert_ok(&run_layr(h, None, &["init", "app"]), "init racer");
        let m = h.join("projects/app/lines/main");
        assert_ok(
            &run_layr(h, Some(&m), &["remote", "add", "origin", bare.to_str().unwrap(), "--local"]),
            "racer remote add",
        );
        assert_ok(&run_layr(h, Some(&m), &["pull", "origin"]), "racer pull");
        fs::write(m.join(fname), content).unwrap();
        assert_ok(&run_layr(h, Some(&m), &["commit", "-m", fname]), "racer commit");
    }
    let m1 = home_b1.join("projects/app/lines/main");
    let m2 = home_b2.join("projects/app/lines/main");
    let (res1, res2) = std::thread::scope(|s| {
        let h1 = s.spawn(|| run_layr(&home_b1, Some(&m1), &["push", "origin", "--expect", &feat1_oid]));
        let h2 = s.spawn(|| run_layr(&home_b2, Some(&m2), &["push", "origin", "--expect", &feat1_oid]));
        (h1.join().unwrap(), h2.join().unwrap())
    });
    assert_eq!(
        (res1.status.success() as u8) + (res2.status.success() as u8),
        1,
        "exactly one concurrent leased push must win; res1={:?} ({}) res2={:?} ({})",
        res1.status,
        String::from_utf8_lossy(&res1.stderr),
        res2.status,
        String::from_utf8_lossy(&res2.stderr)
    );

    let _ = fs::remove_dir_all(&home_b1);
    let _ = fs::remove_dir_all(&home_b2);
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&bare);
}

#[test]
fn e2e_git_index_sync_fails_closed_on_git_error() {
    let home = tmp_dir("git-fail-closed");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init app");
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("a.txt"), "v1\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["commit", "-m", "v1"]), "commit v1");

    // Place a `.git/index.lock` file so `git read-tree --reset` MUST fail on commit.
    fs::write(main_dir.join(".git/index.lock"), "locked").unwrap();
    fs::write(main_dir.join("a.txt"), "v2\n").unwrap();
    let out = run_layr(&home, Some(&main_dir), &["commit", "-m", "v2 while locked"]);
    assert!(
        !out.status.success(),
        "layr commit must fail closed when git read-tree --reset fails (index.lock present)"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("read-tree") || stderr.contains("index.lock"),
        "expected read-tree/index.lock failure detail, got: {stderr}"
    );
    let _ = fs::remove_file(main_dir.join(".git/index.lock"));

    // Running `layr run` with PATH lacking `git` must ALSO fail closed instead of silently skipping `.git/index`.
    let out_run = Command::new(layr_bin())
        .current_dir(&main_dir)
        .env("LAYR_HOME", &home)
        .env("PATH", "/nonexistent-bin-dir")
        .args(["run", "@", "--", "/bin/echo", "ok"])
        .output()
        .unwrap();
    assert!(
        !out_run.status.success(),
        "layr run must fail closed when git subprocess fails during .git setup"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn e2e_v23_unified_cli_surface_and_legacy_aliases() {
    let home = tmp_dir("v23-surface");

    // 1. `--help` exposes ONLY the clean unified v2.3 commands and hides legacy v2 aliases.
    let help = assert_ok(&run_layr(&home, None, &["--help"]), "layr --help");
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
        "  mcp ",
    ] {
        assert!(help.contains(expected), "missing v2.3 command `{expected}` in --help:\n{help}");
    }
    for hidden in [
        "  commit ",
        "  line ",
        "  merge ",
        "  cache ",
        "  peer ",
        "  host ",
        "  node ",
        "  debug ",
        "  change ",
        "  queue ",
        "  protect ",
    ] {
        assert!(!help.contains(hidden), "legacy command `{hidden}` should be hidden from --help:\n{help}");
    }

    // 2. Project init (`layr new`), code snapshot (`layr snap "msg"`), and workspace lifecycle (`fork` / `close`).
    assert_ok(&run_layr(&home, None, &["new", "surface"]), "layr new surface");
    let main_dir = home.join("projects/surface/lines/main");
    fs::write(
        main_dir.join("layr.toml"),
        "[caches.target]\npath = \"target\"\nadapter = \"cargo\"\n\n[checks.ok]\ncommand = \"true\"\n",
    )
    .unwrap();
    fs::write(main_dir.join("hello.txt"), "v1\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "initial v2.3 snap"]), "layr snap initial");

    let head_before_artifact = assert_ok(
        &run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]),
        "layr git rev-parse @",
    )
    .trim()
    .to_string();

    // 3. Artifact snapshot (`layr snap --artifact target`) MUST NOT move HEAD.
    fs::create_dir_all(main_dir.join("target/debug")).unwrap();
    fs::write(main_dir.join("target/debug/out.rlib"), "fake-rlib").unwrap();
    let art_out = assert_ok(
        &run_layr(&home, Some(&main_dir), &["snap", "--artifact", "target", "--format", "tree"]),
        "layr snap --artifact target",
    );
    assert!(art_out.contains("Saved cache 'target'"), "unexpected artifact snap output: {art_out}");
    let head_after_artifact = assert_ok(
        &run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]),
        "layr git rev-parse @ after artifact",
    )
    .trim()
    .to_string();
    assert_eq!(head_before_artifact, head_after_artifact, "--artifact must never advance HEAD");

    // 4. `layr fork` (create + list), `layr run check:ok`, `layr review`, `layr land`, `layr close`.
    assert_ok(&run_layr(&home, Some(&main_dir), &["fork", "agent-1"]), "layr fork agent-1");
    let fork_list = assert_ok(&run_layr(&home, Some(&main_dir), &["fork"]), "layr fork list");
    assert!(fork_list.contains("agent-1") && fork_list.contains("main"), "fork list: {fork_list}");

    let a1_dir = home.join("projects/surface/lines/agent-1");
    fs::write(a1_dir.join("feature.txt"), "from agent-1\n").unwrap();
    assert_ok(&run_layr(&home, Some(&a1_dir), &["snap", "--checkpoint", "-m", "wip"]), "layr snap --checkpoint");
    let cps = assert_ok(&run_layr(&home, Some(&a1_dir), &["undo", "--checkpoints"]), "layr undo --checkpoints");
    assert!(cps.contains("wip"), "checkpoints output: {cps}");

    assert_ok(&run_layr(&home, Some(&a1_dir), &["snap", "add feature"]), "layr snap add feature");
    assert_ok(&run_layr(&home, Some(&a1_dir), &["run", "check:ok"]), "layr run check:ok");

    let rev_open = assert_ok(
        &run_layr(&home, Some(&a1_dir), &["review", "open", "@", "--title", "Agent 1 change"]),
        "layr review open",
    );
    let change_id = rev_open
        .split_whitespace()
        .find(|w| w.starts_with("chg-") || (w.len() >= 8 && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')))
        .unwrap_or("")
        .to_string();
    let rev_ls = assert_ok(&run_layr(&home, Some(&a1_dir), &["review", "ls"]), "layr review ls");
    assert!(rev_ls.contains("Agent 1 change"), "review ls: {rev_ls}");
    if !change_id.is_empty() && rev_ls.contains(&change_id) {
        assert_ok(&run_layr(&home, Some(&a1_dir), &["review", "approve", &change_id]), "layr review approve");
    }

    let a1_oid = assert_ok(&run_layr(&home, Some(&a1_dir), &["git", "rev-parse", "@"]), "rev-parse a1")
        .trim()
        .to_string();
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["land", &a1_oid, "--expect", &head_after_artifact]),
        "layr land agent-1",
    );
    assert_eq!(fs::read_to_string(main_dir.join("feature.txt")).unwrap(), "from agent-1\n");

    assert_ok(&run_layr(&home, Some(&main_dir), &["close", "agent-1", "--force"]), "layr close agent-1");
    let op_log = assert_ok(&run_layr(&home, Some(&main_dir), &["undo", "--log"]), "layr undo --log");
    assert!(!op_log.trim().is_empty(), "undo --log should list operations");

    // 5. `layer`, `trust`, `daemon`, and `sys` surfaces.
    let layers_out = assert_ok(&run_layr(&home, Some(&main_dir), &["layer", "ls"]), "layr layer ls");
    assert!(layers_out.contains("main"), "layer ls: {layers_out}");
    let id_out = assert_ok(&run_layr(&home, Some(&main_dir), &["trust", "id"]), "layr trust id");
    assert!(id_out.contains("Peer ID:"), "trust id: {id_out}");
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["trust", "gate", "main", "--require", "ok"]),
        "layr trust gate",
    );
    let d_stat = assert_ok(&run_layr(&home, Some(&main_dir), &["daemon", "status"]), "layr daemon status");
    assert!(d_stat.contains("layr-host:"), "daemon status: {d_stat}");
    let ver = assert_ok(&run_layr(&home, Some(&main_dir), &["sys", "version"]), "layr sys version");
    assert!(
        ver.contains(&format!("layr version {}", env!("CARGO_PKG_VERSION"))),
        "sys version: {ver}"
    );
    let node_missing = run_layr(
        &home,
        Some(&main_dir),
        &["daemon", "status", "--role", "node", "--socket", "/tmp/layr-nonexistent-node-e2e.sock"],
    );
    assert!(!node_missing.status.success(), "daemon status --role node should fail when socket is absent");
    let stats = assert_ok(&run_layr(&home, Some(&main_dir), &["sys", "stats"]), "layr sys stats");
    assert!(stats.contains("Action cache (layr-cc):"), "sys stats: {stats}");
    assert_ok(&run_layr(&home, Some(&main_dir), &["sys", "doctor"]), "layr sys doctor");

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
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"layr_status","arguments":{{}}}}}}"#).unwrap();
    }
    let mcp_out = mcp_child.wait_with_output().unwrap();
    assert!(mcp_out.status.success(), "layr mcp serve failed: {}", String::from_utf8_lossy(&mcp_out.stderr));
    let mcp_stdout = String::from_utf8_lossy(&mcp_out.stdout);
    assert!(mcp_stdout.contains("layr_status") && mcp_stdout.contains("layr_fork"), "mcp tools/list: {mcp_stdout}");
    assert!(mcp_stdout.contains("layer_heads"), "mcp layr_status call: {mcp_stdout}");

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn cli_v2_6_asset_layer_pins_from_git_and_continuous_remote() {
    let home = tmp_dir("v2-6-cli");
    assert_ok(&run_layr(&home, None, &["new", "studio"]), "layr new studio");
    let main_dir = home.join("projects/studio/lines/main");
    fs::write(main_dir.join("README.md"), "# Studio\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "init"]), "layr snap init");

    // 1. Asset layer creation with --visibility asset & --max-cache-gb
    let create_asset = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &[
                "layer",
                "create",
                "assets",
                "--visibility",
                "asset",
                "--paths",
                "assets/**",
                "--max-cache-gb",
                "25",
            ],
        ),
        "layr layer create assets",
    );
    assert!(
        create_asset.contains("asset layer 'assets'") && create_asset.contains("25GiB"),
        "unexpected create asset output: {create_asset}"
    );
    let list_out = assert_ok(&run_layr(&home, Some(&main_dir), &["layer", "ls"]), "layr layer ls");
    assert!(
        list_out.contains("assets") && list_out.contains("asset") && list_out.contains("max_cache_gb=25GiB"),
        "layer ls should show asset layer & max_cache_gb: {list_out}"
    );

    // Reject invalid --max-cache-gb on private layer
    let bad_cap = run_layr(
        &home,
        Some(&main_dir),
        &["layer", "create", "badpriv", "--visibility", "private", "--max-cache-gb", "5"],
    );
    assert!(!bad_cap.status.success(), "--max-cache-gb must be rejected for private layer");

    // 2. Pin / pins (--json) / unpin
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["layer", "pin", "assets", "assets/hero.glb"]),
        "layr layer pin",
    );
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["layer", "pin", "assets", "assets/models/"]),
        "layr layer pin dir",
    );
    let pins_json = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "layer", "pins", "assets"]),
        "layr layer pins --json",
    );
    let parsed_pins: serde_json::Value = serde_json::from_str(&pins_json).unwrap();
    assert_eq!(parsed_pins.as_array().unwrap().len(), 2);

    assert_ok(
        &run_layr(&home, Some(&main_dir), &["layer", "unpin", "assets", "assets/hero.glb"]),
        "layr layer unpin",
    );
    let pins_after = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "layer", "pins"]),
        "layr layer pins after unpin",
    );
    let parsed_after: serde_json::Value = serde_json::from_str(&pins_after).unwrap();
    assert_eq!(parsed_after.as_array().unwrap().len(), 1);

    // 3. Import an existing local Git repository via `layr layer create --from-git`
    let src_git = tmp_dir("v2-6-from-git");
    assert!(Command::new("git").args(["init", "-b", "main"]).current_dir(&src_git).status().unwrap().success());
    assert!(Command::new("git").args(["config", "user.name", "Test"]).current_dir(&src_git).status().unwrap().success());
    assert!(Command::new("git").args(["config", "user.email", "test@layr.local"]).current_dir(&src_git).status().unwrap().success());
    fs::create_dir_all(src_git.join("internal")).unwrap();
    fs::write(src_git.join("internal/secret_sauce.txt"), "top-tier algorithm\n").unwrap();
    assert!(Command::new("git").args(["add", "."]).current_dir(&src_git).status().unwrap().success());
    assert!(Command::new("git").args(["commit", "-m", "initial internal"]).current_dir(&src_git).status().unwrap().success());

    let import_out = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &[
                "layer",
                "create",
                "internal",
                "--from-git",
                src_git.to_str().unwrap(),
                "--paths",
                "internal/**",
            ],
        ),
        "layr layer create --from-git",
    );
    assert!(
        import_out.contains("git-backed access layer 'internal'") && import_out.contains("imported tip="),
        "unexpected --from-git output: {import_out}"
    );

    // 4. `layr trust remote add --sync continuous` and `layr trust remote list`
    let add_remote = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &[
                "trust",
                "remote",
                "add",
                "studio-peer",
                "peer://127.0.0.1:7420",
                "--sync",
                "continuous",
                "--local",
            ],
        ),
        "layr trust remote add --sync continuous",
    );
    assert!(add_remote.contains("sync=continuous"), "add remote output: {add_remote}");

    let list_remotes = assert_ok(
        &run_layr(&home, Some(&main_dir), &["trust", "remote", "list"]),
        "layr trust remote list",
    );
    assert!(
        list_remotes.contains("studio-peer") && list_remotes.contains("sync=continuous"),
        "remote list should display sync=continuous: {list_remotes}"
    );

    // Verify workspace version matches compiled package version
    let ver = assert_ok(&run_layr(&home, Some(&main_dir), &["sys", "version"]), "layr sys version");
    assert!(
        ver.contains(env!("CARGO_PKG_VERSION")),
        "expected version {}, got: {ver}",
        env!("CARGO_PKG_VERSION")
    );

    let _ = fs::remove_dir_all(&src_git);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn cli_agentic_wave1_exact_reads_who_else_why_and_machine_lease() {
    let home = tmp_dir("agentic-wave1");
    assert_ok(&run_layr(&home, None, &["new", "w1"]), "layr new");
    let main_dir = home.join("projects/w1/lines/main");

    fs::write(main_dir.join("app.rs"), "fn one() {}\nfn two() {}\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "initial app"]), "snap 1");
    let c1 = assert_ok(&run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]), "rev-parse 1")
        .trim()
        .to_string();

    fs::write(main_dir.join("app.rs"), "fn one() {}\nfn two() {}\nfn three() {}\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "add three"]), "snap 2");
    let c2 = assert_ok(&run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]), "rev-parse 2")
        .trim()
        .to_string();

    // 1. Exact-state file read via `layr show <rev>:<path>` (raw and --json)
    let raw_c1 = assert_ok(
        &run_layr(&home, Some(&main_dir), &["git", "show", &format!("{c1}:app.rs")]),
        "show c1:app.rs",
    );
    assert_eq!(raw_c1, "fn one() {}\nfn two() {}\n");

    let json_c1 = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "git", "show", &format!("{c1}:app.rs")]),
        "show --json c1:app.rs",
    );
    let file_dto: layr_api::FileAtRev = serde_json::from_str(&json_c1).unwrap();
    assert_eq!(file_dto.oid, c1);
    assert_eq!(file_dto.content, "fn one() {}\nfn two() {}\n");

    // 2. Exact-state blame via `layr git blame --rev <c2> app.rs --json`
    let blame_json = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "git", "blame", "--rev", &c2, "app.rs"]),
        "blame --rev",
    );
    let blame_dto: layr_api::BlameAtRev = serde_json::from_str(&blame_json).unwrap();
    assert_eq!(blame_dto.rows.len(), 3);
    assert_eq!(blame_dto.rows[0].oid, c1);
    assert_eq!(blame_dto.rows[2].oid, c2);

    // 3. Pre-edit overlap awareness via `layr status app.rs --json` (folded into status, 0 new verbs)
    assert_ok(&run_layr(&home, Some(&main_dir), &["fork", "agent-b"]), "fork agent-b");
    let sib_dir = home.join("projects/w1/lines/agent-b");
    fs::write(sib_dir.join("app.rs"), "fn one() {}\nfn two() {}\nfn three_wip() {}\n").unwrap();
    let who_json = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "status", "app.rs"]),
        "status app.rs",
    );
    let who_dto: layr_api::WhoElseReport = serde_json::from_str(&who_json).unwrap();
    assert_eq!(who_dto.matches.len(), 1);
    assert_eq!(who_dto.matches[0].line, "agent-b");
    assert_eq!(who_dto.matches[0].source, layr_api::WhoElseSource::WorkingTree);

    // 3a. After agent-b SNAPS its change (unlanded), `status app.rs` must STILL see it (P0.1)!
    assert_ok(
        &run_layr(&home, Some(&sib_dir), &["snap", "-m", "wip three"]),
        "snap agent-b",
    );
    let who_after_snap = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "status", "app.rs"]),
        "status app.rs after snap",
    );
    let who_after_dto: layr_api::WhoElseReport = serde_json::from_str(&who_after_snap).unwrap();
    assert_eq!(who_after_dto.matches.len(), 1);
    assert_eq!(who_after_dto.matches[0].line, "agent-b");
    assert_eq!(who_after_dto.matches[0].source, layr_api::WhoElseSource::Unlanded);

    // 3b. Abandon agent-b with `--reason` and ensure `layr why` surfaces the rejected attempt
    let close_json = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &["--json", "close", "agent-b", "--force", "--reason", "three_wip failed borrowck"],
        ),
        "close agent-b --reason",
    );
    let close_val: serde_json::Value = serde_json::from_str(&close_json).unwrap();
    assert_eq!(close_val["closed"], "agent-b");

    // 3c. Universal --json on `diff`, `git show @` (changed_files only), and `undo --op` CAS guard
    let show_commit_json = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "git", "show", "@"]),
        "git show @ --json",
    );
    let show_commit_val: serde_json::Value = serde_json::from_str(&show_commit_json).unwrap();
    assert_eq!(show_commit_val["changed_files"], serde_json::json!(["app.rs"]));

    let bad_undo = run_layr(&home, Some(&main_dir), &["--json", "undo", "--op", "op-nonexistent"]);
    assert!(!bad_undo.status.success(), "undo --op with wrong id must fail");
    let bad_undo_err: serde_json::Value = serde_json::from_str(
        &String::from_utf8_lossy(&bad_undo.stderr),
    )
    .expect("json error on stderr");
    assert_eq!(bad_undo_err["ok"], false);

    // 4. `layr --json run --exclusive` returns RunDigest + `layr why` has check evidence & rejected note
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["sys", "config", "set", "check.smoke", "true"]),
        "config check.smoke",
    );
    let run_json = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "run", "--exclusive", "--check", "smoke"]),
        "run --exclusive --check smoke",
    );
    let run_digest: layr_api::RunDigest = serde_json::from_str(&run_json).unwrap();
    assert_eq!(run_digest.exit_code, 0);
    let why_json = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "why", "-L", "3,3", "app.rs"]),
        "why --json",
    );
    let why_dto: layr_api::WhyReport = serde_json::from_str(&why_json).unwrap();
    assert_eq!(why_dto.origins.len(), 1);
    assert_eq!(why_dto.origins[0].oid, c2);
    assert_eq!(why_dto.origins[0].checks.len(), 1);
    assert_eq!(why_dto.origins[0].checks[0].name, "smoke");
    assert_eq!(why_dto.origins[0].checks[0].exit_code, Some(0));
    let notes: Vec<_> = why_dto
        .origins
        .iter()
        .flat_map(|o| o.notes.iter())
        .chain(why_dto.path_notes.iter())
        .collect();
    assert!(
        notes.iter().any(|n| n.tag == "rejected" && n.body.contains("three_wip")),
        "expected rejected note from close --reason in why output: {why_dto:?}"
    );

    // A verified, unindexed Git parent is sufficient for both blame and evidence.
    let db = rusqlite::Connection::open(home.join("projects/w1/meta.sqlite")).unwrap();
    db.execute("DELETE FROM commits WHERE oid = ?1", [&c1]).unwrap();
    let why = assert_ok(&run_layr(&home, Some(&main_dir),
        &["--json", "why", "--rev", &c2, "-L", "1,3", "app.rs"]), "why across gap");
    let report: layr_api::WhyReport = serde_json::from_str(&why).unwrap();
    assert_eq!(report.attribution_mode, "first_parent");
    assert_eq!(report.origins[0].oid, c1);
    assert_eq!(report.origins[0].subject, "initial app");
    assert_eq!(report.origins[1].oid, c2);
    assert!(!db.query_row("SELECT EXISTS(SELECT 1 FROM commits WHERE oid = ?1)", [&c1],
        |r| r.get::<_, bool>(0)).unwrap());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn e2e_p2_path_snap_private_layer_rebase_and_readonly_gate_inspect() {
    let home = tmp_dir("p2-guards");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("app.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
    fs::write(main_dir.join(".env"), "TOKEN=dev\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "init"]), "init snap");

    // Pre-existing feature line created BEFORE `private` layer exists
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "feat-old", "--from", "main"]), "fork feat-old");
    let feat_dir = home.join("projects/app/lines/feat-old");

    // Retroactively add E2EE private layer matching `.env*`
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["layer", "create", "private", "--paths", ".env*"]),
        "layer create private",
    );
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "--layer", "private", "-m", "init env"]), "snap priv");
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "--layer", "main", "-m", "drop env from main"]), "snap main");

    // 1. Path-filtered `snap` on `main` file succeeds WITHOUT `--layer main` even with dirty `.env.local` in `private`
    fs::write(feat_dir.join(".env.local"), "SECRET=xyz\n").unwrap();
    fs::write(feat_dir.join("app.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
    assert_ok(
        &run_layr(&home, Some(&feat_dir), &["snap", "-m", "feat: update app", "app.rs"]),
        "path-filtered snap without --layer",
    );

    // 2. Pre-existing line with `.env` re-routed + dirty `.env.local` in `private` can rebase & land cleanly,
    //    and `.env` / `.env.local` remain intact on disk without leaking into `main`.
    assert_ok(&run_layr(&home, Some(&feat_dir), &["git", "rebase", "main"]), "rebase with private dirty");
    assert_eq!(fs::read_to_string(feat_dir.join(".env")).unwrap(), "TOKEN=dev\n");
    assert_eq!(fs::read_to_string(feat_dir.join(".env.local")).unwrap(), "SECRET=xyz\n");
    assert_ok(&run_layr(&home, Some(&feat_dir), &["land"]), "land feat-old");
    assert!(!main_dir.join(".env.local").exists(), ".env.local must not leak to main");

    // 3. `trust gate <ref>` without mutating flags is read-only inspect (never wipes required checks!)
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["trust", "gate", "refs/heads/main", "--require", "smoke"]),
        "set gate",
    );
    let shown = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "trust", "gate", "refs/heads/main"]),
        "inspect gate",
    );
    let shown_v: serde_json::Value = serde_json::from_str(&shown).unwrap();
    assert_eq!(shown_v["checks"], serde_json::json!(["smoke"]), "bare trust gate must inspect, not wipe");
    let cleared = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "trust", "gate", "refs/heads/main", "--clear"]),
        "clear gate",
    );
    let cleared_v: serde_json::Value = serde_json::from_str(&cleared).unwrap();
    assert_eq!(cleared_v["checks"], serde_json::json!([]));

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn e2e_p3_stash_pop_restores_working_tree_without_commit() {
    let home = tmp_dir("p3-stash-pop");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("a.txt"), "base-a\n").unwrap();
    fs::write(main_dir.join("b.txt"), "base-b\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "init"]), "init snap");

    // 1. Stash uncommitted edits to `a.txt` + a new file `wip.txt`, land an unrelated commit on `b.txt`,
    //    then `stash pop` must restore `a.txt` & `wip.txt` as uncommitted working-tree edits WITHOUT moving HEAD.
    fs::write(main_dir.join("a.txt"), "stashed-a\n").unwrap();
    fs::write(main_dir.join("wip.txt"), "draft\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["git", "stash", "push", "-m", "wip"]), "stash push");
    assert_eq!(fs::read_to_string(main_dir.join("a.txt")).unwrap(), "base-a\n");
    assert!(!main_dir.join("wip.txt").exists());

    fs::write(main_dir.join("b.txt"), "committed-b\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "update b"]), "commit b");
    let head_before = assert_ok(&run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]), "rev-parse before")
        .trim()
        .to_string();

    // Unrelated dirty edit in `other.txt` must be preserved alongside stash pop
    fs::write(main_dir.join("other.txt"), "keep-me\n").unwrap();
    let pop_out = assert_ok(&run_layr(&home, Some(&main_dir), &["--json", "git", "stash", "pop"]), "stash pop");
    let pop_v: serde_json::Value = serde_json::from_str(&pop_out).unwrap();
    assert_eq!(pop_v["has_conflicts"], false);
    assert_eq!(pop_v["commit_oid"].as_str().unwrap(), head_before);

    let head_after = assert_ok(&run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]), "rev-parse after")
        .trim()
        .to_string();
    assert_eq!(head_after, head_before, "stash pop must NOT create a commit or move HEAD");
    assert_eq!(fs::read_to_string(main_dir.join("a.txt")).unwrap(), "stashed-a\n");
    assert_eq!(fs::read_to_string(main_dir.join("wip.txt")).unwrap(), "draft\n");
    assert_eq!(fs::read_to_string(main_dir.join("other.txt")).unwrap(), "keep-me\n");
    let stashes_after = assert_ok(&run_layr(&home, Some(&main_dir), &["--json", "git", "stash", "list"]), "stash list");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&stashes_after).unwrap().as_array().unwrap().len(), 0);

    // Clean up working tree for conflict & collision tests
    fs::remove_file(main_dir.join("wip.txt")).unwrap();
    fs::remove_file(main_dir.join("other.txt")).unwrap();
    fs::write(main_dir.join("a.txt"), "base-a\n").unwrap();

    // 2. Conflicting stash pop writes conflict markers to working tree, keeps HEAD unchanged, AND keeps stash ref.
    fs::write(main_dir.join("a.txt"), "stash-side\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["git", "stash", "push", "-m", "conflict-wip"]), "stash push 2");
    fs::write(main_dir.join("a.txt"), "head-side\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "head edit a"]), "commit a");
    let head_conflict = assert_ok(&run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]), "rev-parse conflict")
        .trim()
        .to_string();

    // Local dirty edit on the same path must refuse cleanly without mutating disk or dropping stash
    fs::write(main_dir.join("a.txt"), "dirty-local\n").unwrap();
    let refused = run_layr(&home, Some(&main_dir), &["git", "stash", "pop"]);
    assert!(!refused.status.success(), "stash pop must refuse when local dirty edit collides");
    assert_eq!(fs::read_to_string(main_dir.join("a.txt")).unwrap(), "dirty-local\n");

    // Reset local edit to HEAD, then pop conflicting stash
    fs::write(main_dir.join("a.txt"), "head-side\n").unwrap();
    let cpop_out = assert_ok(&run_layr(&home, Some(&main_dir), &["--json", "git", "stash", "pop"]), "conflict stash pop");
    let cpop_v: serde_json::Value = serde_json::from_str(&cpop_out).unwrap();
    assert_eq!(cpop_v["has_conflicts"], true);
    assert_eq!(cpop_v["commit_oid"].as_str().unwrap(), head_conflict);
    let head_after_conflict = assert_ok(&run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]), "rev-parse after conflict")
        .trim()
        .to_string();
    assert_eq!(head_after_conflict, head_conflict, "conflicting stash pop must NOT move HEAD");
    let conflicted_body = fs::read_to_string(main_dir.join("a.txt")).unwrap();
    assert!(conflicted_body.contains("<<<<<<<"), "expected conflict markers in working tree: {conflicted_body}");
    let stashes_kept = assert_ok(&run_layr(&home, Some(&main_dir), &["--json", "git", "stash", "list"]), "stash list kept");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&stashes_kept).unwrap().as_array().unwrap().len(), 1, "conflicting stash must be preserved");

    // 3. Stashed executable bit (`chmod +x`) survives stash push + pop on clean HEAD.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(main_dir.join("a.txt"), "head-side\n").unwrap();
        let script = main_dir.join("run.sh");
        fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
        assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "add script"]), "add script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        assert_ok(&run_layr(&home, Some(&main_dir), &["git", "stash", "push", "-m", "chmod-x"]), "stash chmod");
        assert_eq!(fs::metadata(&script).unwrap().permissions().mode() & 0o111, 0);
        assert_ok(&run_layr(&home, Some(&main_dir), &["git", "stash", "pop"]), "pop chmod");
        assert_ne!(
            fs::metadata(&script).unwrap().permissions().mode() & 0o111,
            0,
            "executable bit must survive stash pop"
        );
    }

    // 4. `--since` rejects naive datetime without timezone instead of silently dropping the time-of-day.
    let bad_since = run_layr(&home, Some(&main_dir), &["log", "--since", "2026-12-11T15:30:00"]);
    assert!(!bad_since.status.success(), "naive datetime without timezone offset must be rejected");

    // 5. Repeatable `-m` on `snap`, `land <current-line>` targeting `main`, self-land refusal, and `bisect -- true` refusal.
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "commit run.sh mode"]), "snap run.sh");
    assert_ok(&run_layr(&home, Some(&main_dir), &["fork", "feat-r5"]), "fork feat-r5");
    let feat_dir = main_dir.parent().unwrap().join("feat-r5");
    fs::write(feat_dir.join("r5.txt"), "hello\n").unwrap();
    assert_ok(
        &run_layr(&home, Some(&feat_dir), &["snap", "-m", "feat(r5): title", "-m", "Body paragraph"]),
        "snap multi -m",
    );
    let log_feat = assert_ok(&run_layr(&home, Some(&feat_dir), &["--json", "log", "-n", "1"]), "log feat-r5");
    let log_v: serde_json::Value = serde_json::from_str(&log_feat).unwrap();
    assert_eq!(log_v[0]["message"].as_str().unwrap(), "feat(r5): title\n\nBody paragraph");
    // Landing `<current-line>` from `<current-line>` must advance `main`, NOT self-merge!
    let main_before = assert_ok(&run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]), "main before")
        .trim()
        .to_string();
    assert_ok(&run_layr(&home, Some(&feat_dir), &["land", "feat-r5"]), "land feat-r5 from feat-r5");
    let main_after = assert_ok(&run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]), "main after")
        .trim()
        .to_string();
    assert_ne!(main_before, main_after, "layr land <current-line> must advance main");
    assert!(main_dir.join("r5.txt").exists(), "r5.txt must exist on main after land");
    // Self-land on `main` must fail clearly.
    let self_land = run_layr(&home, Some(&main_dir), &["land", "main"]);
    assert!(!self_land.status.success(), "layr land main from main must be refused");
    // `bisect -- true` must refuse instead of falsely blaming `bad`.
    let bad_bisect = run_layr(
        &home,
        Some(&main_dir),
        &["run", "--bisect", &format!("{main_before}..{main_after}"), "--", "true"],
    );
    assert!(!bad_bisect.status.success(), "bisect must fail when bad commit exits 0");

    // 6. `snap --amend` reuses HEAD message when `-m` omitted, `diff A..B`, and `log <rev> --path` walks ancestors.
    // The landed head is held by main, so amend a new commit (#496).
    fs::write(feat_dir.join("r5.txt"), "hello again\n").unwrap();
    assert_ok(&run_layr(&home, Some(&feat_dir), &["snap", "-m", "feat(r5): follow-up", "-m", "Body paragraph"]), "snap follow-up");
    fs::write(feat_dir.join("r5.txt"), "hello amended\n").unwrap();
    assert_ok(&run_layr(&home, Some(&feat_dir), &["snap", "--amend"]), "snap --amend no -m");
    let log_amended = assert_ok(&run_layr(&home, Some(&feat_dir), &["--json", "log", "-n", "1"]), "log amended");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&log_amended).unwrap()[0]["message"].as_str().unwrap(),
        "feat(r5): follow-up\n\nBody paragraph"
    );
    let diff_range = assert_ok(
        &run_layr(&home, Some(&main_dir), &["diff", &format!("{main_before}..{main_after}"), "--stat"]),
        "diff A..B --stat",
    );
    assert!(diff_range.contains("r5.txt"), "diff A..B must show r5.txt: {diff_range}");
    let log_rev_path = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "log", &main_after, "--path", "a.txt"]),
        "log <rev> --path walks ancestors",
    );
    assert!(
        !serde_json::from_str::<serde_json::Value>(&log_rev_path).unwrap().as_array().unwrap().is_empty(),
        "log <rev> --path must walk ancestors of <rev>"
    );

    // 7. Standalone `layr layer rotate <name>` rotates and signs the private layer key cleanly.
    assert_ok(&run_layr(&home, Some(&main_dir), &["layer", "create", "secrets", "--visibility", "private", "--paths", ".env*"]), "layer create secrets");
    let rot_out = assert_ok(&run_layr(&home, Some(&main_dir), &["--json", "layer", "rotate", "secrets"]), "layer rotate secrets");
    let rot_j: serde_json::Value = serde_json::from_str(&rot_out).unwrap();
    assert_eq!(rot_j["layer"].as_str(), Some("secrets"));
    assert_ne!(rot_j["old_key_id"], rot_j["new_key_id"]);

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn e2e_commit_author_config_and_git_branch_push() {
    let home = tmp_dir("author-branch");
    let layr = |cwd: &Path, args: &[&str]| -> Output {
        Command::new(layr_bin())
            .arg("--home")
            .arg(&home)
            .args(args)
            .current_dir(cwd)
            .env_remove("LAYR_AUTHOR_NAME")
            .env_remove("LAYR_AUTHOR_EMAIL")
            .output()
            .expect("spawn layr")
    };
    let git_out = |git_dir: &Path, args: &[&str]| -> String {
        let out = Command::new("git").arg("--git-dir").arg(git_dir).args(args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    assert_ok(&layr(&main_dir, &["config", "set", "user.name", "Test Author"]), "set user.name");
    assert_ok(&layr(&main_dir, &["config", "set", "user.email", "author@example.com"]), "set user.email");
    assert!(!layr(&main_dir, &["config", "set", "user.email", "not-an-email"]).status.success());
    let got = assert_ok(&layr(&main_dir, &["config", "get", "user.email"]), "get user.email");
    assert_eq!(got.trim(), "author@example.com");

    fs::write(main_dir.join("app.txt"), "v1\n").unwrap();
    assert_ok(&layr(&main_dir, &["snap", "-m", "init"]), "snap init");

    let bare = tmp_dir("author-branch-bare");
    assert!(Command::new("git").args(["init", "--bare", "-q", bare.to_str().unwrap()]).status().unwrap().success());
    assert_ok(&layr(&main_dir, &["remote", "add", "github", bare.to_str().unwrap()]), "remote add");

    assert_ok(&layr(&main_dir, &["line", "new", "feat-x", "--from", "main"]), "line new");
    let feat_dir = home.join("projects/app/lines/feat-x");
    fs::write(feat_dir.join("app.txt"), "v2\n").unwrap();
    assert_ok(&layr(&feat_dir, &["snap", "-m", "feat: v2"]), "snap feat");
    let head = assert_ok(&layr(&feat_dir, &["rev-parse", "@"]), "rev-parse").trim().to_string();

    // 1. `--branch` publishes the line head to that branch only; remote main stays absent.
    assert_ok(&layr(&feat_dir, &["push", "github", "--branch", "feat-x"]), "push branch");
    assert_eq!(git_out(&bare, &["rev-parse", "refs/heads/feat-x"]), head);
    assert!(git_out(&bare, &["for-each-ref", "--format=%(refname)", "refs/heads/main"]).is_empty());
    // 2. New commits carry the configured author, not the peer identity.
    assert_eq!(
        git_out(&bare, &["log", "-1", "--format=%an <%ae>", "refs/heads/feat-x"]),
        "Test Author <author@example.com>"
    );
    // 3. The default branch is refused.
    assert!(!layr(&feat_dir, &["push", "github", "--branch", "main"]).status.success());

    // 4. A rewritten head needs --force; with it the branch moves and reads back.
    fs::write(feat_dir.join("app.txt"), "v2b\n").unwrap();
    assert_ok(&layr(&feat_dir, &["snap", "--amend", "-m", "feat: v2b"]), "amend");
    let head2 = assert_ok(&layr(&feat_dir, &["rev-parse", "@"]), "rev-parse 2").trim().to_string();
    assert_ne!(head, head2);
    assert!(!layr(&feat_dir, &["push", "github", "--branch", "feat-x"]).status.success());
    assert_eq!(git_out(&bare, &["rev-parse", "refs/heads/feat-x"]), head);
    assert_ok(&layr(&feat_dir, &["push", "github", "--branch", "feat-x", "--force"]), "force push");
    assert_eq!(git_out(&bare, &["rev-parse", "refs/heads/feat-x"]), head2);

    let _ = fs::remove_dir_all(&bare);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn e2e_line_git_config_shows_project_remotes_and_git_origin() {
    let home = tmp_dir("git-origin");
    let git = |dir: &Path, args: &[&str]| -> (bool, String) {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("app.txt"), "v1\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "init"]), "snap");
    assert_eq!(git(&main_dir, &["remote", "-v"]).1, "");

    // A project git remote reaches every line folder at once; peer and global remotes do not.
    assert_ok(&run_layr(&home, Some(&main_dir), &["trust", "remote", "add", "--local", "origin", "git@github.com:org/app.git"]), "add origin");
    assert_ok(&run_layr(&home, Some(&main_dir), &["trust", "remote", "add", "--local", "studio", "peer://127.0.0.1:7421"]), "add peer");
    assert_ok(&run_layr(&home, Some(&main_dir), &["trust", "remote", "add", "shared", "git@github.com:org/other.git"]), "add global");
    assert_eq!(
        git(&main_dir, &["remote", "-v"]).1,
        "origin\tgit@github.com:org/app.git (fetch)\norigin\tlayr-push-disabled://use-layr-push (push)"
    );
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "feat"]), "line new");
    let feat_dir = home.join("projects/app/lines/feat");
    assert_eq!(git(&feat_dir, &["remote", "get-url", "origin"]).1, "git@github.com:org/app.git");
    assert!(!git(&feat_dir, &["push", "origin", "HEAD:refs/heads/x"]).0, "plain git push must fail");

    // `git.origin` is validated, wins over the `origin` remote, and an empty value removes it.
    assert!(!run_layr(&home, Some(&main_dir), &["sys", "config", "get", "git.origin"]).status.success());
    for bad in ["https://u:pw@github.com/org/app.git", "/srv/app.git", "https://h/a b.git"] {
        assert!(!run_layr(&home, Some(&main_dir), &["sys", "config", "set", "git.origin", bad]).status.success(), "{bad}");
    }
    let set = assert_ok(&run_layr(&home, Some(&main_dir), &["sys", "config", "set", "git.origin", "https://github.com/org/app.git"]), "set git.origin");
    assert!(set.contains("feat") && set.contains("main"), "{set}");
    let got = assert_ok(&run_layr(&home, Some(&feat_dir), &["sys", "config", "get", "git.origin"]), "get git.origin");
    assert_eq!(got.trim(), "https://github.com/org/app.git");
    for dir in [&main_dir, &feat_dir] {
        assert_eq!(git(dir, &["remote", "get-url", "origin"]).1, "https://github.com/org/app.git");
    }
    assert_ok(&run_layr(&home, Some(&main_dir), &["sys", "config", "set", "git.origin", ""]), "unset git.origin");
    assert_eq!(git(&feat_dir, &["remote", "get-url", "origin"]).1, "git@github.com:org/app.git");
    assert_ok(&run_layr(&home, Some(&main_dir), &["trust", "remote", "remove", "--local", "origin"]), "remove origin");
    assert_eq!(git(&feat_dir, &["remote", "-v"]).1, "");
    assert_eq!(git(&feat_dir, &["config", "core.checkStat"]).1, "minimal");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn status_rechecks_live_paths_and_tracks_the_current_merge_base() {
    let home = tmp_dir("overlap");
    let dir = |name: &str| home.join("projects/app/lines").join(name);
    let run = |line: &str, args: &[&str]| assert_ok(&run_layr(&home, Some(&dir(line)), args), "overlap");
    let json = |line: &str, args: &[&str]| serde_json::from_str::<serde_json::Value>(&run(line, args)).unwrap();
    assert_ok(&run_layr(&home, None, &["new", "app"]), "new");
    fs::write(dir("main/x"), "base").unwrap();
    run("main", &["snap", "-m", "base"]);
    for line in ["viewer", "a"] { run("main", &["fork", line]); }
    fs::write(dir("viewer/x"), "viewer").unwrap();
    fs::write(dir("a/x"), "live").unwrap();
    assert!(run("viewer", &["status"]).contains("also dirty in: a"));
    run("a", &["status"]);
    fs::write(dir("a/x"), "base").unwrap();
    assert_eq!(json("viewer", &["--json", "status"])["overlaps"], serde_json::json!({}));
    fs::write(dir("a/x"), "saved").unwrap();
    run("a", &["snap", "-m", "edit"]);
    run("a", &["fork", "stack", "--from", "a"]);
    fs::write(dir("stack/y"), "independent").unwrap();
    run("stack", &["snap", "-m", "more"]);
    let status = run("viewer", &["status"]);
    assert!(status.contains("unlanded in: a, stack") && !status.contains("also dirty in"));
    run("a", &["land"]);
    assert_eq!(json("stack", &["--json", "status"])["unlanded_paths"], serde_json::json!(["y"]));
    assert_eq!(json("viewer", &["--json", "status"])["overlaps"], serde_json::json!({}));
    assert_eq!(json("viewer", &["--json", "status", "x"])["matches"], serde_json::json!([]));
    let lines = json("viewer", &["--json", "line", "list"]);
    let stack = lines.as_array().unwrap().iter().find(|row| row["name"] == "stack").unwrap();
    assert_eq!(stack["unlanded_paths"], serde_json::json!(["y"]));

    fs::write(dir("stack/.gitignore"), "extra\n").unwrap();
    for line in ["viewer", "stack"] { fs::write(dir(line).join("extra"), "untracked").unwrap(); }
    assert_eq!(json("viewer", &["--json", "status", "extra"])["matches"], serde_json::json!([]));
    assert_eq!(json("viewer", &["--json", "status"])["overlaps"], serde_json::json!({}));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir("main/x"), dir("main/link")).unwrap();
        run("main", &["snap", "-m", "tracked absolute link"]);
        run("main", &["fork", "copy", "--from-line", "main"]);
        assert_eq!(fs::read_link(dir("copy/link")).unwrap(), dir("main/x"));
    }
    fs::write(dir("main/layr.toml"), "[caches.bad]\npath='../invalid'\nadapter='none'\n").unwrap();
    run("main", &["snap", "-m", "invalid cache"]);
    assert!(!run_layr(&home, Some(&dir("main")), &["--json", "fork", "retry"]).status.success());
    assert!(!dir("retry").exists());
    fs::remove_file(dir("main/layr.toml")).unwrap();
    run("main", &["snap", "-m", "remove invalid cache"]);
    run("main", &["fork", "retry"]);
    fs::remove_dir_all(home).unwrap();
}

#[cfg(unix)]
#[test]
fn closed_stdout_is_normal_for_text_and_json() {
    use std::{os::fd::OwnedFd, os::unix::net::UnixStream, process::Stdio};
    let home = tmp_dir("pipe");
    assert_ok(&run_layr(&home, None, &["new", "app"]), "new");
    for format in [None, Some("--json")] {
        let (reader, writer) = UnixStream::pair().unwrap();
        drop(reader);
        let out = Command::new(layr_bin()).arg("--home").arg(&home)
            .args(["-p", "app", "line", "list"]).args(format)
            .stdout(Stdio::from(OwnedFd::from(writer))).output().unwrap();
        assert_ok(&out, "closed stdout");
        assert!(out.stderr.is_empty());
    }
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn failed_run_freezes_the_executed_workspace_and_keeps_its_log_after_gc() {
    let base = tmp_dir("failed-run");
    let home = base.join("alias");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&base, &home).unwrap();
    assert_ok(&run_layr(&home, None, &["new", "app"]), "new");
    let main = home.join("projects/app/lines/main");
    let cli = |args: &[&str]| run_layr(&home, Some(&main), args);
    fs::write(main.join("layr.toml"), "[caches.target]\npath = \"target\"\nadapter = \"none\"\n").unwrap();
    fs::write(main.join("input"), "original").unwrap();
    let foreign_target = home.join("outside-secret.txt");
    fs::write(&foreign_target, "do-not-capture").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&foreign_target, main.join("foreign_link")).unwrap();
    assert_ok(&cli(&["snap", "-m", "initial"]), "snap");
    fs::write(main.join("caller.txt"), "unsaved").unwrap();
    let out = cli(&["--json", "run", "--freeze-on-fail", "--", "sh", "-c",
        "echo failed; echo crash > crash.txt; echo cache-crash > target/crash.txt; exit 42"]);
    assert_eq!(out.status.code(), Some(42), "{out:?}");
    let digest: layr_api::RunDigest = serde_json::from_slice(&out.stdout).unwrap();
    let state_id = digest.state_id.unwrap();
    assert_ok(&cli(&["sys", "gc", "--grace-secs", "0"]), "gc");
    let restore = home.join("restore");
    assert_ok(&cli(&["debug", "restore", &state_id, "--out", restore.to_str().unwrap()]), "restore after gc");
    assert_eq!(fs::read_to_string(restore.join("state/crash.txt")).unwrap(), "crash\n");
    assert!(!fs::symlink_metadata(restore.join("state/target")).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_to_string(restore.join("state/target/crash.txt")).unwrap(), "cache-crash\n");
    assert!(!restore.join("state/caller.txt").exists());
    #[cfg(unix)]
    {
        let link = restore.join("state/foreign_link");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), foreign_target);
    }
    let repo = layr_core::Repo::open(&home, "app").unwrap();
    let oid = layr_objects::ObjectId::from_hex(&digest.log_ref.unwrap()).unwrap();
    assert_eq!(repo.pool.get_blob(&oid).unwrap(), b"failed\n");
    repo.db.write(|tx| Ok(tx.execute_batch(
        "CREATE TRIGGER reject_log BEFORE INSERT ON run_logs BEGIN SELECT RAISE(FAIL, 'test'); END;"
    )?)).unwrap();
    let failed_log = cli(&["--json", "run", "--", "sh", "-c", "echo failure; exit 43"]);
    assert_eq!(failed_log.status.code(), Some(43), "{failed_log:?}");
    let digest: layr_api::RunDigest = serde_json::from_slice(&failed_log.stdout).unwrap();
    assert!(digest.log_ref.is_none() && digest.exit_code == 43);
    let _ = fs::remove_dir_all(base);
}

#[test]
fn work_run_pins_input_before_waiting_and_never_certifies_head() {
    use std::{process::Stdio, thread::sleep, time::Duration};
    let home = tmp_dir("work-run");
    let line = home.join("projects/example/lines/main");
    assert_ok(&run_layr(&home, None, &["new", "example"]), "init");
    let run = |args: &[&str]| run_layr(&home, Some(&line), args);
    let digest = |out: Output| serde_json::from_slice::<serde_json::Value>(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    fs::write(line.join("layr.toml"), r#"
[checks.smoke]
command = "cat value && grep -q '^1$' value"
inputs = ["value"]
tools = []
"#).unwrap();
    let file = line.join("value");
    fs::write(&file, "1\n").unwrap();
    assert_ok(&run(&["snap", "-m", "baseline"]), "commit");
    let check = ["--json", "run", "--check", "smoke"];
    assert_eq!(digest(run(&check))["run"]["freshness"], "current");
    fs::write(&file, "2\n").unwrap();
    let head = digest(run(&check));
    assert_eq!(head["skipped"], true);
    assert_eq!(head["run"]["freshness"], "stale");
    let work = digest(run(&["--json", "run", "--work", "--check", "smoke"]));
    assert_eq!(work["exit_code"], 1);
    assert_eq!(work["tail"][0], "2");
    assert_eq!(work["run"]["freshness"], "current");
    assert_eq!(work["commit_oid"], head["commit_oid"]);
    assert_ne!(work["run"]["tree"], head["run"]["tree"]);
    assert_eq!(digest(run(&check))["skipped"], true);
    for opt in ["--save-caches", "--memo=x", "--bisect=a..b", "--on=peer", "@"] {
        assert!(!run(&["run", "--work", opt, "--", "true"]).status.success(), "{opt}");
    }

    let lease = layr_run::MachineLease::acquire(&home, layr_run::LeaseMode::Exclusive).unwrap();
    let child = Command::new(layr_bin()).current_dir(&line).arg("--home").arg(&home)
        .args(["--json", "run", "--work", "--", "sh", "-c",
            "git status --short && cat value && git fsck --no-dangling"])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let queued = || fs::read_dir(home.join("leases")).unwrap().flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("wait-"));
    for _ in 0..500 { if queued() { break; } sleep(Duration::from_millis(10)); }
    assert!(queued());
    fs::write(&file, "3\n").unwrap();
    assert_ok(&run(&["sys", "gc", "--grace-secs", "0"]), "gc");
    drop(lease);
    let finished = digest(child.wait_with_output().unwrap());
    assert_eq!(finished["run"]["snapshot"], work["run"]["snapshot"]);
    assert_ne!(finished["run"]["id"], work["run"]["id"]);
    assert_eq!(finished["exit_code"], 0);
    assert_eq!(finished["run"]["freshness"], "stale");
    assert!(finished["tail"].as_array().unwrap().iter().any(|s| s == "2"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "3\n");
    let noise = digest(run(&["--json", "run", "--", "sh", "-c",
        "yes warning: | head -30; echo 'error: E0308'; yes data | head -50; exit 7"]));
    assert_eq!(noise["exit_code"], 7);
    assert_eq!(noise["signal_lines"][0], "error: E0308");
    assert_eq!(noise["signal_lines"][1], "warning: (×30)");
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn work_run_validates_build_against_the_frozen_inputs() {
    let home = tmp_dir("run-adapter");
    let root = home.join("projects/example/lines/main");
    assert_ok(&run_layr(&home, None, &["new", "example"]), "init");
    let run = |args: &[&str]| run_layr(&home, Some(&root), args);
    let config = root.join("layr.toml");
    fs::write(&config, "[caches.deps]\npath='node_modules'\nadapter='pnpm'\n[caches.other]\npath='out[1]'\n[checks.ok]\ncommand='true'\n").unwrap();
    let lock = root.join("pnpm-lock.yaml");
    fs::write(&lock, "a").unwrap();
    assert_ok(&run(&["snap", "-m", "baseline"]), "commit");
    assert_ok(&run(&["run", "--save-caches", "--", "sh", "-c", "echo old >node_modules/marker"]), "seed");
    let check = ["run", "--work", "--", "test", "-f", "node_modules/marker"];
    assert_ok(&run(&check), "same lockfile");
    let status = run(&["run", "--work", "--", "sh", "-c", "touch out1; git status --porcelain"]);
    assert_eq!(assert_ok(&status, "clean cache links"), "?? out1\n");
    assert!(!root.join(".git/info/exclude").exists());
    fs::write(lock, "b").unwrap();
    assert_eq!(run(&check).status.code(), Some(1));
    fs::write(config, "[checks.ok]\ncommand='false'\n").unwrap();
    let changed = run(&["run", "--work", "--check", "ok"]);
    assert!(!changed.status.success() && String::from_utf8_lossy(&changed.stderr).contains("layr.toml"));
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn git_tracking_refs_follow_confirmed_branches_without_touching_workspaces() -> anyhow::Result<()> {
    let root = tmp_dir("tracking");
    let home = root.join("home");
    let repo = layr_core::Repo::init(&home, "app")?;
    let main = repo.project_dir.join("lines/main");
    let side = repo.project_dir.join("lines/side");
    let bare = home.join("origin.git");
    let git = |dir: &Path, args: &[&str]| {
        assert_ok(&Command::new("git").current_dir(dir).args(args).output().unwrap(), args[0]).trim().to_owned()
    };
    let cli = |args: &[&str]| assert_ok(&run_layr(&home, Some(&main), args), args[0]).trim().to_owned();
    git(&home, &["init", "--bare", bare.to_str().unwrap()]);
    cli(&["trust", "remote", "add", "origin", bare.to_str().unwrap()]);
    fs::write(main.join("file"), "first")?;
    cli(&["snap", "-m", "initial"]);
    let old = git(&main, &["rev-parse", "HEAD"]);
    cli(&["ref", "set", "refs/heads/main/nested", "@"]);
    cli(&["fork", "side"]);
    assert_eq!(git(&side, &["rev-parse", "refs/heads/main"]), old);
    fs::write(side.join("file"), "staged")?;
    git(&side, &["add", "file"]);
    fs::write(side.join("file"), "unstaged")?;
    let snapshot = || [".git/index", ".git/HEAD", ".git/config", "file"].map(|p| fs::read(side.join(p)).unwrap());
    let saved = snapshot();
    let local = "refs/heads/main";
    let side_main = || git(&side, &["rev-parse", local]);
    let check = |branch: &str, oid: &str| {
        let name = format!("refs/remotes/origin/{branch}");
        assert_eq!(git(&bare, &["rev-parse", &format!("refs/heads/{branch}")]), oid);
        assert_eq!(cli(&["rev-parse", &name]), oid);
        for dir in [&main, &side] {
            assert_eq!(git(dir, &["rev-parse", &name]), oid);
        }
        assert_eq!(snapshot(), saved);
        assert_eq!(git(&side, &["rev-parse", "HEAD"]), old);
    };
    cli(&["push", "origin"]);
    check("main", &old);
    git(&side, &["pack-refs", "--all"]);
    fs::write(main.join("file"), "second")?;
    cli(&["snap", "-m", "second"]);
    let new = git(&main, &["rev-parse", "HEAD"]);
    assert_eq!(side_main(), new);
    assert_eq!(cli(&["rev-parse", "refs/heads/main/nested"]), old);
    // A lagging remote cannot rewind the local main mirror, even on a dirty line.
    git(&side, &["update-ref", local, &old]);
    assert_ok(&run_layr(&home, Some(&side), &["pull", "origin"]), "dirty pull");
    assert_eq!(side_main(), new);
    assert_eq!(cli(&["rev-parse", "origin/main"]), old);
    assert!(!run_layr(&home, Some(&main), &["push", "origin", "--expect", &new]).status.success());
    check("main", &old);
    #[cfg(unix)]
    {
        use std::{os::unix::fs::PermissionsExt, thread::sleep, time::Duration};
        // Keep receive-pack busy after the CLI dies. A retry must queue behind Git.
        let hook = bare.join("hooks/pre-receive");
        fs::create_dir_all(hook.parent().unwrap())?;
        fs::write(&hook, "#!/bin/sh\ntouch waiting\ni=0\nwhile test ! -f release && test $i -lt 200; do sleep .05; i=$((i+1)); done\n")?;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
        let mut push = Command::new(layr_bin()).current_dir(&main).arg("--home").arg(&home)
            .args(["push", "origin"]).spawn()?;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !bare.join("waiting").exists() {
            assert!(std::time::Instant::now() < deadline && push.try_wait()?.is_none());
            sleep(Duration::from_millis(10));
        }
        push.kill()?;
        push.wait()?;
        let id = layr_objects::ObjectId::hash_bytes(b"refs/remotes/origin/main").to_hex();
        let lock = fs::File::open(repo.project_dir.join(format!("locks/tracking-{id}")))?;
        let result = lock.try_lock();
        fs::write(bare.join("release"), "")?;
        fs::remove_file(hook)?;
        assert!(matches!(result, Err(std::fs::TryLockError::WouldBlock)));
    }
    cli(&["push", "origin"]);
    check("main", &new);
    let name = "refs/remotes/origin/main";
    assert_eq!(cli(&["log", "origin/main"]), cli(&["log", name]));
    assert_eq!(cli(&["rev-parse", "origin/main~1"]), old);
    assert_eq!(cli(&["diff", "origin/main~1..@"]), cli(&["diff", &format!("{name}~1..@")]));
    let seq = repo.op_log(1)?[0].seq;
    for op in ["fetch", "pull", "push"] {
        git(&side, &["update-ref", local, &old]);
        git(&side, &["update-ref", name, &old]);
        git(&main, &["update-ref", "-d", name]);
        cli(&[op, "origin"]);
        assert_eq!(side_main(), new);
        check("main", &new);
        assert_eq!(repo.op_log(1)?[0].seq, seq);
    }
    cli(&["push", "origin", "--branch", "topic/nested"]);
    check("topic/nested", &new);
    assert_ok(&run_layr(&home, Some(&side), &["push", "origin", "--branch", "topic/nested", "--force"]), "force");
    check("topic/nested", &old);
    check("main", &new);
    // A peer clone initializes HEAD before importing refs. A refresh must seed
    // missing tracking refs and repair stale ones, including after a home move.
    git(&main, &["update-ref", "-d", name]);
    repo.refresh_line_git("main")?;
    check("main", &new);
    let alt = side.join(".git/objects/info/alternates");
    fs::write(&alt, format!("{}/old/objects/git\n", root.display()))?;
    git(&main, &["update-ref", name, &old]);
    repo.refresh_line_git("main")?;
    cli(&["fetch", "origin"]);
    assert_eq!(fs::read_to_string(&alt)?.lines().next().unwrap(), repo.pool.git_objects_dir().to_str().unwrap());
    check("main", &new);
    // Two transports can finish while a sibling is committing. Both must reach it.
    let busy = repo.lock_line_workspace("side")?;
    let push = |b| Command::new(layr_bin()).current_dir(&main).arg("--home").arg(&home)
        .args(["push", "origin", "--branch", b]).spawn();
    let mut a = push("a")?;
    let mut b = push("b")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while ["a", "b"].iter().any(|b| !main.join(".git/refs/remotes/origin").join(b).is_file()) {
        assert!(std::time::Instant::now() < deadline, "main mirror never updated");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    drop(busy);
    assert!(a.wait()?.success() && b.wait()?.success());
    check("a", &new);
    check("b", &new);

    #[cfg(unix)]
    {
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&home, &alias)?;
        git(&side, &["update-ref", name, &old]);
        assert_ok(&run_layr(&alias, Some(&main), &["--project", "app", "fetch", "origin"]), "aliased home");
        check("main", &new);
    }
    // A transport can finish between preparing a new workspace and publishing it.
    let (created, _) = repo.create_native_line("during", None, None, true, None, |_| {
        cli(&["push", "origin", "--branch", "during"]);
        Ok(())
    })?;
    assert_eq!(git(Path::new(&created.path), &["rev-parse", "origin/during"]), new);
    let native = git(&side, &["-c", "user.name=Local", "-c", "user.email=local@example.org",
        "commit-tree", "HEAD^{tree}", "-m", "local only"]);
    git(&side, &["update-ref", local, &native]);
    git(&side, &["update-ref", name, &native]);
    cli(&["fetch", "origin"]);
    repo.refresh_line_git("side")?;
    assert_eq!(git(&side, &["rev-parse", name]), native);
    assert_eq!(side_main(), native);

    // Offline Linux FUSE and macOS FSKit (attached) have a host Git directory but no mount.
    let attached = root.join("attached");
    let mut line = repo.line_new("external", Some(&old), Some(&attached))?;
    assert_eq!(git(&attached, &["rev-parse", name]), new);
    for (label, attached) in [("offline", false), ("volume", true), ("legacy", false)] {
        line.name = label.into();
        line.is_attached = attached;
        line.path = root.join(label).to_string_lossy().into_owned();
        line.mount_kind = "fuse".into();
        line.storage_id = Some(layr_core::Repo::new_line_storage_id());
        let dg = repo.line_git_dir(&line);
        let branch = if label == "legacy" { "main" } else { label };
        repo.sync_workspace_git(&dg, &dg, branch, Some(&old))?;
        repo.register_fuse_line(&line)?;
        git(&dg, &["update-ref", local, &old]);
        git(&dg, &["update-ref", name, &old]);
        cli(&["fetch", "origin"]);
        assert_eq!(git(&dg, &["rev-parse", name]), new);
        assert_eq!(git(&dg, &["symbolic-ref", "HEAD"]), format!("refs/heads/{branch}"));
        assert_eq!(git(&dg, &["rev-parse", local]), if label == "legacy" { &old } else { &new }.as_str());
        assert_eq!(git(&dg, &["rev-parse", "HEAD"]), old);
        assert!(!Path::new(&line.path).exists());
    }
    cli(&["trust", "remote", "add", "team/upstream", bare.to_str().unwrap()]);
    cli(&["push", "team/upstream"]);
    cli(&["fetch", "team/upstream"]);
    assert_eq!(cli(&["rev-parse", "team/upstream/main"]), new);
    fs::rename(&attached, root.join("moved"))?;
    git(&root, &["clone", "-b", "main", bare.to_str().unwrap(), "attached"]);
    cli(&["push", "origin", "--branch", "probe"]);
    let probe = "refs/remotes/origin/probe";
    assert!(!attached.join(".git").join(probe).exists());
    let dg = repo.line_git_dir(&line);
    assert_eq!(git(&dg, &["rev-parse", probe]), new);
    repo.undo()?;
    assert!(!dg.join(probe).exists());
    // A Git mirror may have a file/dir conflict until a stale ref is pruned.
    // It must not prevent creation of the line or unrelated refs.
    git(&bare, &["update-ref", "-d", "refs/heads/a"]);
    cli(&["push", "origin", "--branch", "a/sub"]);
    let after = repo.line_new("after", None, None)?;
    assert_eq!(git(Path::new(&after.path), &["rev-parse", name]), new);
    // A single fetch publishes the new local main even when no checkout advances.
    let upstream = git(&bare, &["-c", "user.name=Remote", "-c", "user.email=remote@example.org",
        "commit-tree", "refs/heads/main^{tree}", "-p", local, "-m", "remote"]);
    git(&bare, &["update-ref", local, &upstream]);
    cli(&["fetch", "origin"]);
    assert_eq!(cli(&["rev-parse", local]), upstream);
    assert_eq!(git(Path::new(&after.path), &["rev-parse", local]), upstream);
    assert_eq!(git(&main, &["rev-parse", "HEAD"]), new);
    assert_eq!(side_main(), native);
    assert_eq!(snapshot(), saved);
    repo.set_ref("main", "refs/tags/origin/main", &old, false)?;
    assert_eq!(cli(&["rev-parse", "origin/main"]), old);
    repo.set_ref("main", "refs/heads/origin/main", &new, false)?;
    assert_eq!(cli(&["rev-parse", "origin/main"]), new);
    repo.set_ref("main", name, &old, true)?;
    let blocked = run_layr(&home, Some(&main), &["fetch", "origin"]);
    assert!(!blocked.status.success() && String::from_utf8_lossy(&blocked.stderr).contains("immutable"));
    assert_eq!(cli(&["rev-parse", name]), old);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn rebase_stops_on_new_conflicts_only_when_asked() {
    let home = tmp_dir("rebase-stop");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("a.txt"), "base\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "init"]), "init snap");
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "feat", "--from", "main"]), "line new");
    let feat_dir = home.join("projects/app/lines/feat");
    fs::write(feat_dir.join("a.txt"), "feat\n").unwrap();
    assert_ok(&run_layr(&home, Some(&feat_dir), &["snap", "-m", "feat: edit a"]), "feat snap");
    fs::write(main_dir.join("a.txt"), "main\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "main: edit a"]), "main snap");

    let head = || assert_ok(&run_layr(&home, Some(&feat_dir), &["log", "-n", "1"]), "log");
    let before = head();
    let assert_stopped = |out: Output, label: &str| {
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(!out.status.success(), "{label} must fail\n{stderr}");
        assert!(stderr.contains("conflicts in: a.txt") && stderr.contains("is unchanged"), "{label}: {stderr}");
        assert_eq!(head(), before, "{label} moved the line");
        assert_eq!(fs::read_to_string(feat_dir.join("a.txt")).unwrap(), "feat\n", "{label} changed the file");
    };

    assert_stopped(run_layr(&home, Some(&feat_dir), &["git", "rebase", "main", "--stop-on-conflicts"]), "flag");

    // The project setting makes it the default, also for `land --rebase`.
    let local = home.join("projects/app/layr.toml");
    fs::write(&local, "[rebase]\nstop_on_conflicts = true\n").unwrap();
    assert_stopped(run_layr(&home, Some(&feat_dir), &["git", "rebase", "main"]), "setting");
    assert_stopped(run_layr(&home, Some(&feat_dir), &["land", "--rebase"]), "land --rebase");

    // Cherry-pick, revert and stash pop follow the same setting.
    let main_head = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "main head").trim().to_string();
    assert_stopped(run_layr(&home, Some(&feat_dir), &["git", "cherry-pick", &main_head]), "cherry-pick");
    let out = run_layr(&home, Some(&feat_dir), &["--json", "git", "cherry-pick", &main_head]);
    assert!(!out.status.success(), "cherry-pick --json must fail");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((v["has_conflicts"].as_bool(), v["stopped"].as_bool()), (Some(true), Some(true)), "{v}");
    assert_eq!(v["conflicted_paths"], serde_json::json!(["a.txt"]), "{v}");
    assert_eq!(head(), before);

    fs::write(main_dir.join("a.txt"), "main2\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "main: edit a again"]), "main snap 2");
    let main_before = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "main head 2");
    let out = run_layr(&home, Some(&main_dir), &["git", "revert", &main_head]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(!out.status.success() && stderr.contains("revert stopped") && stderr.contains("conflicts in: a.txt"), "{stderr}");
    assert_eq!(assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "main head 3"), main_before);
    assert_eq!(fs::read_to_string(main_dir.join("a.txt")).unwrap(), "main2\n");

    fs::write(feat_dir.join("a.txt"), "wip\n").unwrap();
    assert_ok(&run_layr(&home, Some(&feat_dir), &["git", "stash", "push", "-m", "wip"]), "stash push");
    fs::write(feat_dir.join("a.txt"), "feat2\n").unwrap();
    assert_ok(&run_layr(&home, Some(&feat_dir), &["snap", "-m", "feat: edit a again"]), "feat snap 2");
    let out = run_layr(&home, Some(&feat_dir), &["git", "stash", "pop"]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(!out.status.success() && stderr.contains("stash pop stopped") && stderr.contains("conflicts in: a.txt"), "{stderr}");
    assert_eq!(fs::read_to_string(feat_dir.join("a.txt")).unwrap(), "feat2\n");
    let stashes = assert_ok(&run_layr(&home, Some(&feat_dir), &["git", "stash", "list"]), "stash list");
    assert!(stashes.contains("refs/stash/"), "the stash must be kept: {stashes}");
    let before = head();

    // Without it, ADR-0004 holds: the conflict is recorded in the rebased commit.
    fs::remove_file(&local).unwrap();
    let out = assert_ok(&run_layr(&home, Some(&feat_dir), &["git", "rebase", "main"]), "default rebase");
    assert!(out.contains("with conflicts in: a.txt"), "{out}");
    assert_ne!(head(), before);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn no_stop_on_conflicts_overrides_the_project_setting() {
    let home = tmp_dir("no-stop");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("a.txt"), "base\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "init"]), "init snap");
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "feat", "--from", "main"]), "line new");
    let feat_dir = home.join("projects/app/lines/feat");
    fs::write(feat_dir.join("a.txt"), "feat\n").unwrap();
    assert_ok(&run_layr(&home, Some(&feat_dir), &["snap", "-m", "feat: edit a"]), "feat snap");
    fs::write(main_dir.join("a.txt"), "main\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "main: edit a"]), "main snap");
    fs::write(home.join("projects/app/layr.toml"), "[rebase]\nstop_on_conflicts = true\n").unwrap();
    let main_head = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "main head").trim().to_string();
    let head = || assert_ok(&run_layr(&home, Some(&feat_dir), &["rev-parse", "@"]), "feat head");

    // Both flags together are refused before anything runs.
    let before = head();
    let out = run_layr(&home, Some(&feat_dir), &["git", "cherry-pick", &main_head, "--stop-on-conflicts", "--no-stop-on-conflicts"]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("cannot be used with"), "{out:?}");
    assert_eq!(head(), before);

    // The opt-out commits the markers and names the paths on a line of their own.
    let out = assert_ok(&run_layr(&home, Some(&feat_dir), &["git", "cherry-pick", &main_head, "--no-stop-on-conflicts"]), "pick");
    assert!(out.lines().any(|l| l == "conflicts committed in: a.txt"), "{out}");
    assert_ne!(head(), before);
    assert!(fs::read_to_string(feat_dir.join("a.txt")).unwrap().contains("<<<<<<<"));

    // JSON: stopped is false, has_conflicts and conflicted_paths are set.
    assert_ok(&run_layr(&home, Some(&feat_dir), &["git", "revert", "@"]), "undo pick");
    let json = assert_ok(&run_layr(&home, Some(&feat_dir), &["--json", "git", "revert", &main_head, "--no-stop-on-conflicts"]), "revert json");
    let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
    assert_eq!((v["stopped"].as_bool(), v["has_conflicts"].as_bool()), (Some(false), Some(true)), "{v}");
    assert_eq!(v["conflicted_paths"], serde_json::json!(["a.txt"]), "{v}");

    // Rebase and stash pop accept it too.
    let rebase_line = |name: &str| {
        assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", name, "--from", "main~1"]), "line new");
        let dir = home.join("projects/app/lines").join(name);
        fs::write(dir.join("a.txt"), format!("{name}\n")).unwrap();
        assert_ok(&run_layr(&home, Some(&dir), &["snap", "-m", name]), "snap");
        dir
    };
    let r = rebase_line("reb");
    let out = assert_ok(&run_layr(&home, Some(&r), &["git", "rebase", "main", "--no-stop-on-conflicts"]), "rebase");
    assert!(out.lines().any(|l| l == "conflicts committed in: a.txt"), "{out}");
    let p = rebase_line("pop");
    fs::write(p.join("a.txt"), "wip\n").unwrap();
    assert_ok(&run_layr(&home, Some(&p), &["git", "stash", "push", "-m", "wip"]), "stash push");
    fs::write(p.join("a.txt"), "pop2\n").unwrap();
    assert_ok(&run_layr(&home, Some(&p), &["snap", "-m", "pop2"]), "snap");
    let out = assert_ok(&run_layr(&home, Some(&p), &["git", "stash", "pop", "--no-stop-on-conflicts"]), "stash pop");
    assert!(out.lines().any(|l| l == "conflicts written in: a.txt"), "{out}");

    // Without a flag the setting still stops, and land never lands conflicts.
    let l = rebase_line("landing");
    let main_before = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "main head");
    let out = run_layr(&home, Some(&l), &["land", "--rebase"]);
    assert!(!out.status.success(), "land must refuse");
    fs::remove_file(home.join("projects/app/layr.toml")).unwrap();
    let out = run_layr(&home, Some(&l), &["land", "--rebase"]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(!out.status.success() && stderr.contains("resolve in 'landing' before landing"), "{stderr}");
    assert_eq!(assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "main head"), main_before);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn union_merge_attribute_resolves_appends_and_reports_them() {
    let home = tmp_dir("union");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    fs::create_dir_all(main_dir.join("docs")).unwrap();
    fs::write(main_dir.join(".gitattributes"), "docs/decision-log.md merge=union\n").unwrap();
    fs::write(main_dir.join("docs/decision-log.md"), "# Log\n\n## D001\nfirst\n").unwrap();
    fs::write(main_dir.join("notes.md"), "base\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "init"]), "init snap");
    let new_line = |name: &str| {
        assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", name, "--from", "main"]), "line new");
        home.join("projects/app/lines").join(name)
    };
    let append = |dir: &Path, entry: &str, msg: &str| {
        let log = dir.join("docs/decision-log.md");
        let text = fs::read_to_string(&log).unwrap();
        fs::write(&log, format!("{text}\n{entry}\n")).unwrap();
        assert_ok(&run_layr(&home, Some(dir), &["snap", "-m", msg]), msg);
    };
    let (a, b, c) = (new_line("a"), new_line("b"), new_line("c"));
    append(&main_dir, "## D002\nmain entry", "main: D002");
    append(&a, "## D003\nline a entry", "a: D003");
    append(&b, "## D004\nline b entry", "b: D004");
    append(&c, "## D005\nline c entry", "c: D005");

    // Rebase: no conflict, both entries kept, target first, and the merge is reported.
    // The project stops on conflicts, and a union-merged file is not a conflict.
    fs::write(home.join("projects/app/layr.toml"), "[rebase]\nstop_on_conflicts = true\n").unwrap();
    let out = assert_ok(&run_layr(&home, Some(&a), &["git", "rebase", "main"]), "rebase a");
    assert!(out.contains("union-merged: docs/decision-log.md (1 region)") && out.contains("Rebased cleanly"), "{out}");
    let log = fs::read_to_string(a.join("docs/decision-log.md")).unwrap();
    assert_eq!(log, "# Log\n\n## D001\nfirst\n\n## D002\nmain entry\n\n## D003\nline a entry\n");

    // The JSON result carries the same list.
    let json = assert_ok(&run_layr(&home, Some(&b), &["--json", "git", "rebase", "main"]), "rebase b --json");
    let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
    assert_eq!(v["union_merged"], serde_json::json!([{ "path": "docs/decision-log.md", "regions": 1 }]), "{json}");

    // land --rebase lands with both entries and reports the union.
    let out = assert_ok(&run_layr(&home, Some(&c), &["land", "--rebase"]), "land --rebase");
    assert!(out.contains("union-merged: docs/decision-log.md (1 region)"), "{out}");
    let landed = fs::read_to_string(main_dir.join("docs/decision-log.md")).unwrap();
    assert!(landed.ends_with("## D002\nmain entry\n\n## D005\nline c entry\n"), "{landed}");

    // The merge queue rebases b onto the new main and reports the union, in text and JSON.
    let b_head = assert_ok(&run_layr(&home, Some(&b), &["rev-parse", "@"]), "b head").trim().to_string();
    assert_ok(&run_layr(&home, Some(&main_dir), &["merge", &b_head, "--queue", "--title", "b"]), "queue b");
    let out = assert_ok(&run_layr(&home, Some(&main_dir), &["queue", "run"]), "queue run");
    assert!(out.contains("MERGED") && out.contains("union-merged: docs/decision-log.md (1 region)"), "{out}");
    let e_head = {
        let e = new_line("e");
        fs::write(e.join("docs/decision-log.md"), format!("{}\n## D006\ne entry\n", fs::read_to_string(e.join("docs/decision-log.md")).unwrap())).unwrap();
        assert_ok(&run_layr(&home, Some(&e), &["snap", "-m", "e: D006"]), "e snap");
        append(&main_dir, "## D007\nmain entry 2", "main: D007");
        assert_ok(&run_layr(&home, Some(&e), &["rev-parse", "@"]), "e head").trim().to_string()
    };
    assert_ok(&run_layr(&home, Some(&main_dir), &["merge", &e_head, "--queue", "--title", "e"]), "queue e");
    let json = assert_ok(&run_layr(&home, Some(&main_dir), &["--json", "queue", "run"]), "queue run --json");
    let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
    assert_eq!(v[0]["union_merged"], serde_json::json!([{ "path": "docs/decision-log.md", "regions": 1 }]), "{json}");

    // Rewrites of the same existing lines still conflict, and a path without the
    // attribute merges exactly as before.
    fs::remove_file(home.join("projects/app/layr.toml")).unwrap();
    let d = new_line("d");
    for (dir, text) in [(&main_dir, "main rewrite\n"), (&d, "d rewrite\n")] {
        let log = fs::read_to_string(dir.join("docs/decision-log.md")).unwrap();
        fs::write(dir.join("docs/decision-log.md"), log.replace("first\n", text)).unwrap();
        fs::write(dir.join("notes.md"), text).unwrap();
        assert_ok(&run_layr(&home, Some(dir), &["snap", "-m", "rewrite"]), "rewrite");
    }
    let out = assert_ok(&run_layr(&home, Some(&d), &["git", "rebase", "main"]), "rebase d");
    assert!(out.contains("with conflicts in: docs/decision-log.md, notes.md") && !out.contains("union-merged"), "{out}");
    let notes = fs::read(d.join("notes.md")).unwrap();
    assert_eq!(notes, layr_core::merge_3way(b"base\n", b"main rewrite\n", b"d rewrite\n").content);
    let _ = fs::remove_dir_all(&home);
}

/// #496: the `main` line and `refs/heads/main` hold sibling commits with the same change
/// (an amend, then the ref moved back). `layr git rebase refs/heads/main` must bring the
/// line back on the ref: the amended commit is dropped, later work is replayed, no extra commit.
#[test]
fn attached_line_out_of_step_with_its_ref_rebases_back() {
    let home = tmp_dir("out-of-step");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    let rev = |r: &str| assert_ok(&run_layr(&home, Some(&main_dir), &["git", "rev-parse", r]), "rev-parse").trim().to_string();
    fs::write(main_dir.join("a.txt"), "base\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "base"]), "base");
    fs::write(main_dir.join("a.txt"), "release\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "release"]), "release");
    let released = rev("@");
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "--amend", "-m", "release (amended)"]), "amend");
    let amended = rev("@");
    assert_ne!(amended, released);
    fs::write(main_dir.join("c.txt"), "work\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "work"]), "work");
    assert_ok(&run_layr(&home, Some(&main_dir), &["git", "ref", "set", "refs/heads/main", &released]), "ref set");

    // Stuck before the rebase: a commit refuses, and status names the command that works.
    fs::write(main_dir.join("d.txt"), "d\n").unwrap();
    let out = run_layr(&home, Some(&main_dir), &["snap", "-m", "d"]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("advanced independently"), "{out:?}");
    fs::remove_file(main_dir.join("d.txt")).unwrap();
    let status = assert_ok(&run_layr(&home, Some(&main_dir), &["status"]), "status");
    assert!(status.contains("Next:    layr git rebase refs/heads/main"), "{status}");

    let json = assert_ok(&run_layr(&home, Some(&main_dir), &["--json", "git", "rebase", "refs/heads/main"]), "rebase");
    let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
    assert_eq!(v["dropped_commits"], serde_json::json!([amended]), "{v}");
    let head = rev("@");
    assert_eq!(rev("@~1"), released, "work is replayed directly on the ref commit");
    assert_eq!(rev("refs/heads/main"), head, "the ref moves forward with the line");
    assert_eq!(fs::read_to_string(main_dir.join("c.txt")).unwrap(), "work\n");
    assert_eq!(fs::read_to_string(main_dir.join("a.txt")).unwrap(), "release\n");
    let status = assert_ok(&run_layr(&home, Some(&main_dir), &["status"]), "status");
    assert!(!status.contains("behind"), "{status}");
    fs::write(main_dir.join("d.txt"), "d\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "d"]), "snap after recovery");
}

/// The target holds the line's change and a later edit of the same lines. The rebase drops
/// the duplicate and does not report a conflict. A change that the target lacks still conflicts.
#[test]
fn rebase_drops_a_change_that_the_target_edited_again() {
    let home = tmp_dir("same-change");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    let next_dir = home.join("projects/app/lines/next");
    let rev = |dir: &Path, r: &str| assert_ok(&run_layr(&home, Some(dir), &["git", "rev-parse", r]), "rev-parse").trim().to_string();
    let snap = |dir: &Path, text: &str, msg: &str| {
        fs::write(dir.join("version"), text).unwrap();
        assert_ok(&run_layr(&home, Some(dir), &["snap", "-m", msg]), msg);
    };
    snap(&main_dir, "1\n", "base");
    snap(&main_dir, "2\n", "release 2");
    let released = rev(&main_dir, "@");
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "--amend", "-m", "release 2 (amended)"]), "amend");
    let amended = rev(&main_dir, "@");
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "next", "--from", &released]), "line new");
    snap(&next_dir, "3\n", "release 3");
    let target = rev(&next_dir, "@");
    assert_ok(&run_layr(&home, Some(&main_dir), &["git", "ref", "set", "refs/heads/main", &target]), "ref set");

    let rebase = ["--json", "git", "rebase", "--stop-on-conflicts", "refs/heads/main"];
    let json = assert_ok(&run_layr(&home, Some(&main_dir), &rebase), "rebase");
    let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
    assert_eq!(v["dropped_commits"], serde_json::json!([amended]), "{v}");
    assert_eq!(rev(&main_dir, "@"), target, "no extra commit");
    assert_eq!(rev(&main_dir, "refs/heads/main"), target);
    assert_eq!(fs::read_to_string(main_dir.join("version")).unwrap(), "3\n");

    // The target changes the same line in another way: a real conflict, nothing moves.
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "other", "--from", &released]), "line new");
    let other_dir = home.join("projects/app/lines/other");
    snap(&other_dir, "4\n", "release 4");
    let before = rev(&other_dir, "@");
    let out = run_layr(&home, Some(&other_dir), &rebase);
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(rev(&other_dir, "@"), before);

    // `redo` reverts a change of the shared history and applies it again. The shared commit
    // has the same change, but `redo` must keep its own: this is a real conflict too.
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "redo", "--from", &released]), "line new");
    let redo_dir = home.join("projects/app/lines/redo");
    snap(&redo_dir, "1\n", "back to 1");
    let shared = rev(&redo_dir, "@");
    snap(&redo_dir, "2\n", "2 again");
    let before = rev(&redo_dir, "@");
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "five", "--from", &shared]), "line new");
    let five_dir = home.join("projects/app/lines/five");
    snap(&five_dir, "5\n", "release 5");
    let five = rev(&five_dir, "@");
    let out = run_layr(&home, Some(&redo_dir), &["git", "rebase", "--stop-on-conflicts", &five]);
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(rev(&redo_dir, "@"), before);
}

/// #496: `--amend` (also as `layr commit --amend`) refuses with exit 2 when the head is
/// already held by the line's target, a remote ref, or another line. Amending a commit that
/// only this line holds still works, including a conflict fix after a cherry-pick.
#[test]
fn amend_refuses_to_rewrite_held_history() {
    let home = tmp_dir("amend-held");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let lines = home.join("projects/app/lines");
    let main_dir = lines.join("main");
    fs::write(main_dir.join("a.txt"), "base\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "base"]), "base");
    let new_line = |name: &str| {
        assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", name, "--from", "main"]), "line new");
        let dir = lines.join(name);
        fs::write(dir.join(format!("{name}.txt")), format!("{name}\n")).unwrap();
        assert_ok(&run_layr(&home, Some(&dir), &["snap", "-m", name]), "snap");
        dir
    };
    let head = |dir: &Path| assert_ok(&run_layr(&home, Some(dir), &["git", "rev-parse", "@"]), "head").trim().to_string();
    let refused = |dir: &Path, args: &[&str], holder: &str| {
        let before = head(dir);
        let out = run_layr(&home, Some(dir), args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(err.contains(&format!("refusing to amend {}", &before[..10])) && err.contains(holder) && err.contains("layr snap -m"), "{err}");
        assert_eq!(head(dir), before, "a refused amend changes nothing");
    };

    // (a) the head is already landed in the target.
    let fa = new_line("fa");
    assert_ok(&run_layr(&home, Some(&fa), &["land"]), "land");
    refused(&fa, &["snap", "--amend", "-m", "x"], "ref refs/heads/main");
    // (b) a remote ref holds the head; `layr commit --amend` is the same command.
    let fb = new_line("fb");
    let fb_head = head(&fb);
    assert_ok(&run_layr(&home, Some(&fb), &["git", "ref", "set", "refs/remotes/origin/review", &fb_head]), "ref set");
    refused(&fb, &["commit", "--amend", "-m", "x"], "ref refs/remotes/origin/review");
    // The remote copy of the line's own branch is guarded by `push --force` instead.
    let fo = new_line("fo");
    let fo_head = head(&fo);
    assert_ok(&run_layr(&home, Some(&fo), &["git", "ref", "set", "refs/remotes/origin/fo", &fo_head]), "ref set own");
    assert_ok(&run_layr(&home, Some(&fo), &["snap", "--amend", "-m", "fo amended"]), "amend own pushed branch");
    // The exception covers only that ref: a second remote ref on the commit still holds it.
    let fo_head = head(&fo);
    assert_ok(&run_layr(&home, Some(&fo), &["git", "ref", "set", "refs/remotes/origin/fo", &fo_head]), "ref set own 2");
    assert_ok(&run_layr(&home, Some(&fo), &["git", "ref", "set", "refs/remotes/upstream/review2", &fo_head]), "ref set other");
    refused(&fo, &["snap", "--amend", "-m", "fo again"], "ref refs/remotes/upstream/review2");
    // (c) another line was forked from the head.
    let fc = new_line("fc");
    assert_ok(&run_layr(&home, Some(&fc), &["line", "new", "child", "--from", "fc"]), "fork");
    refused(&fc, &["snap", "--amend", "-m", "x"], "child");
    // (d) the main line head is held by a line landed into it.
    refused(&main_dir, &["snap", "--amend", "-m", "x"], "refs/heads/fa");

    // Allowed: fold a conflict fix into a fresh cherry-pick on a line nothing else holds.
    let src = new_line("src");
    fs::write(src.join("a.txt"), "src\n").unwrap();
    assert_ok(&run_layr(&home, Some(&src), &["snap", "-m", "src edits a"]), "src");
    let src_head = head(&src);
    let pv = new_line("pv");
    fs::write(pv.join("a.txt"), "pv\n").unwrap();
    assert_ok(&run_layr(&home, Some(&pv), &["snap", "-m", "pv edits a"]), "pv");
    assert_ok(&run_layr(&home, Some(&pv), &["git", "cherry-pick", &src_head, "--no-stop-on-conflicts"]), "pick");
    let picked = head(&pv);
    fs::write(pv.join("a.txt"), "resolved\n").unwrap();
    assert_ok(&run_layr(&home, Some(&pv), &["snap", "--amend", "-m", "pick src, resolved"]), "amend after pick");
    assert_ne!(head(&pv), picked);
    assert_eq!(head(&src), src_head, "the source line is untouched");

    // `layr git commit` names the real command and exits 2; `commit` is listed in --help.
    let out = run_layr(&home, Some(&pv), &["git", "commit", "--amend", "-m", "x"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("use `layr snap -m"), "{out:?}");
    let help = assert_ok(&run_layr(&home, None, &["--help"]), "help");
    assert!(help.lines().any(|l| l.trim_start().starts_with("snap") && l.contains("[alias: commit]")), "{help}");
}
