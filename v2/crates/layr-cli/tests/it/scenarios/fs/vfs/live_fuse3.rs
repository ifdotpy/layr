use std::fs;
use std::path::Path;
use std::process::Command;
use crate::support::{assert_ok, layr_bin, run_layr, tmp_dir};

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
