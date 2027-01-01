#![cfg(target_os = "linux")]

use crate::support::{assert_ok, layr_bin, layr_ok, run_layr, tmp_dir};
use std::fs;
use std::process::Command;

#[test]
fn cli_live_host_fuse3_mount_checkpoint_fork_overlap_fsmonitor_and_run() {
    if !layr_testkit::Backend::Fuse.require_or_skip() {
        return;
    }

    let home = tmp_dir("live-fuse-cli");

    // 1. Start a real `layr host start`; its guard stops it and unmounts leftovers on panic.
    let mut host_cmd = Command::new(layr_bin());
    host_cmd.arg("--home").arg(&home);
    let host = crate::support::Host::start(host_cmd, &home).expect("spawn layr host start");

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
    layr_ok(&home, None, &["init", "vfstest"]);
    let main_dir = home.join("projects/vfstest/lines/main");
    layr_ok(&home, Some(&main_dir), &["layer", "create", "private", "--paths", ".env*"]);
    fs::write(
        main_dir.join("layr.toml"),
        "[caches.target]\npath = \"target\"\nadapter = \"none\"\n[caches.other]\npath = \"other\"\nadapter = \"none\"\n",
    )
    .unwrap();
    fs::write(main_dir.join("src.txt"), "hello-from-git-tree\n").unwrap();
    fs::write(main_dir.join(".env.secret"), "TOKEN=decrypted-through-fuse3\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["commit", "--layer", "main", "-m", "init public"]);
    layr_ok(&home, Some(&main_dir), &["commit", "--layer", "private", "-m", "init private"]);

    layr_ok(&home, Some(&main_dir), &["trust", "remote", "add", "--local", "origin", "git@github.com:org/vfstest.git"]);

    // 3. `layr2 line new` creates LIVE FUSE3 mounts via `layr2 host`!
    let new_a = layr_ok(&home, Some(&main_dir), &["line", "new", "live-a"]);
    assert!(new_a.contains("live FUSE3"), "expected live FUSE3 mount, got: {new_a}");
    let new_b = layr_ok(&home, Some(&main_dir), &["line", "new", "live-b"]);
    assert!(new_b.contains("live FUSE3"));

    let dir_a = home.join("projects/vfstest/lines/live-a");
    let dir_b = home.join("projects/vfstest/lines/live-b");
    let remotes = Command::new("git").arg("-C").arg(&dir_a).args(["remote", "-v"]).output().unwrap();
    assert!(
        String::from_utf8_lossy(&remotes.stdout).contains("origin\tgit@github.com:org/vfstest.git (fetch)"),
        "live FUSE line .git/config must name the project origin: {}",
        String::from_utf8_lossy(&remotes.stdout)
    );
    // Git inside live FUSE3 lines must run Layr's fsmonitor hook cleanly with no remote-repo warning.
    let git_st = Command::new("git").arg("-C").arg(&dir_a).args(["status", "--porcelain"]).output().unwrap();
    assert!(git_st.status.success(), "{git_st:?}");
    assert!(
        !String::from_utf8_lossy(&git_st.stderr).contains("incompatible with fsmonitor"),
        "unexpected fsmonitor warning on live FUSE3 line: {}",
        String::from_utf8_lossy(&git_st.stderr)
    );

    // Partial snap with another dirty tracked file must succeed, and fsmonitor `git status`
    // must match `git -c core.fsmonitor=false status` across edits, creates, renames, and deletes.
    fs::write(dir_b.join("keep_dirty.txt"), "v1\n").unwrap();
    layr_ok(&home, Some(&dir_b), &["snap", "-m", "add keep_dirty"]);
    fs::write(dir_b.join("src.txt"), "partial-snap\n").unwrap();
    fs::write(dir_b.join("keep_dirty.txt"), "still-dirty\n").unwrap();
    layr_ok(&home, Some(&dir_b), &["snap", "-m", "snap only src", "src.txt"]);
    fs::write(dir_b.join("new_f.txt"), "created\n").unwrap();
    fs::rename(dir_b.join("new_f.txt"), dir_b.join("renamed_f.txt")).unwrap();
    fs::remove_file(dir_b.join("keep_dirty.txt")).unwrap();
    let st_hook = Command::new("git").arg("-C").arg(&dir_b).args(["status", "--porcelain"]).output().unwrap();
    let st_plain =
        Command::new("git").arg("-C").arg(&dir_b).args(["-c", "core.fsmonitor=false", "status", "--porcelain"]).output().unwrap();
    assert!(st_hook.status.success() && st_plain.status.success());
    assert!(String::from_utf8_lossy(&st_hook.stderr).is_empty(), "stderr: {}", String::from_utf8_lossy(&st_hook.stderr));
    assert_eq!(st_hook.stdout, st_plain.stdout, "fsmonitor git status diverged from full scan");
    fs::remove_file(dir_b.join("renamed_f.txt")).unwrap();
    layr_ok(&home, Some(&dir_b), &["undo"]);
    layr_ok(&home, Some(&dir_b), &["undo"]);

    // Verify reading BOTH Git lower + encrypted private layer live through kernel FUSE3!
    assert_eq!(fs::read_to_string(dir_a.join("src.txt")).unwrap(), "hello-from-git-tree\n");
    assert_eq!(fs::read_to_string(dir_a.join(".env.secret")).unwrap(), "TOKEN=decrypted-through-fuse3\n");
    // Verify managed symlink for `target` points to native host cache dir (0% FUSE compile overhead!)
    let target_link = fs::read_link(dir_a.join("target")).unwrap();
    assert!(target_link.to_string_lossy().contains("caches/live-a/target"));

    let status = || layr_ok(&home, Some(&main_dir), &["status"]);
    fs::write(main_dir.join("src.txt"), "native edit").unwrap();
    let clean = status();
    assert!(!clean.contains("Overlaps not checked") && !clean.contains("also dirty in"), "{clean}");
    let json: serde_json::Value = serde_json::from_str(&layr_ok(&home, Some(&main_dir), &["status", "--json"])).unwrap();
    assert!(json["uncovered_lines"].as_array().is_none_or(Vec::is_empty), "{json}");

    // 4. Live 1-ms VFS checkpoint save -> unlink -> rollback!
    fs::write(dir_a.join("src.txt"), "edited-in-live-fuse3\n").unwrap();
    assert!(status().contains("also dirty in: live-a"));
    fs::write(main_dir.join("src.txt"), "hello-from-git-tree\n").unwrap();
    let ck = layr_ok(&home, Some(&dir_a), &["checkpoint", "save", "-m", "snap-1"]);
    assert!(ck.contains("1-ms VFS checkpoint"), "got: {ck}");
    fs::remove_file(dir_a.join("src.txt")).unwrap();
    assert!(!dir_a.join("src.txt").exists());
    let rb = layr_ok(&home, Some(&dir_a), &["checkpoint", "rollback"]);
    assert!(rb.contains("Rolled back live VFS"), "got: {rb}");
    assert_eq!(fs::read_to_string(dir_a.join("src.txt")).unwrap(), "edited-in-live-fuse3\n");

    // 5. Live Overlap Radar & Git fsmonitor v2 straight from FuseHub!
    fs::write(dir_b.join("src.txt"), "conflict-edit-in-live-b\n").unwrap();
    let st_a = layr_ok(&home, Some(&dir_a), &["status"]);
    assert!(st_a.contains("live-b"), "overlap radar must detect live-b: {st_a}");
    let fsm = |token: &str| layr_ok(&home, Some(&dir_a), &["fsmonitor", "2", token]);
    // A token the host did not issue gets `/`: Git checks every file.
    let fresh = fsm("0");
    let (position, rest) = fresh.split_once('\0').unwrap();
    assert_eq!(rest, "/\0", "a token outside the host's generation must get `/`: {fresh:?}");
    // From the host's own position, only the paths written since: the same bytes again count.
    fs::write(dir_a.join("src.txt"), "edited-in-live-fuse3\n").unwrap();
    let fsm_a = fsm(position);
    let paths: Vec<&str> = fsm_a.split('\0').skip(1).collect();
    assert!(paths.contains(&"src.txt") && !paths.contains(&"/"), "fsmonitor must report src.txt: {fsm_a:?}");

    // 6. Instant CoW FUSE3 fork preserves dirty upper edits!
    fs::write(dir_a.join("target/live.o"), "parent build").unwrap();
    fs::write(dir_a.join("other/stamp"), "parent").unwrap();
    let fk = layr_ok(&home, Some(&dir_a), &["fork", "live-a-fork", "--from-line", "live-a", "--mount", "target"]);
    assert!(fk.contains("live-a-fork"), "{fk}");
    let dir_fk = home.join("projects/vfstest/lines/live-a-fork");
    assert_eq!(fs::read_to_string(dir_fk.join("target/live.o")).unwrap(), "parent build");
    layr_ok(&home, Some(&dir_fk), &["checkpoint", "rollback"]);
    assert_eq!(fs::read_to_string(dir_fk.join("other/stamp")).unwrap(), "parent");
    fs::write(dir_fk.join("other/stamp"), "child").unwrap();
    assert_eq!(fs::read_to_string(dir_a.join("other/stamp")).unwrap(), "parent");
    fs::write(dir_fk.join("target/live.o"), "child build").unwrap();
    assert_eq!(fs::read_to_string(dir_a.join("target/live.o")).unwrap(), "parent build");
    assert_eq!(fs::read_to_string(dir_fk.join("src.txt")).unwrap(), "edited-in-live-fuse3\n");

    // 7. Live ephemeral FUSE3 `layr2 run @`!
    let run_out = run_layr(&home, Some(&dir_a), &["run", "@", "--", "sh", "-c", "cat src.txt && cat .env.secret"]);
    let run_stdout = assert_ok(&run_out, "run @ fuse3");
    let run_stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(run_stdout.contains("hello-from-git-tree"));
    assert!(run_stdout.contains("TOKEN=decrypted-through-fuse3"));
    assert!(run_stderr.contains("[layr run/fuse3]"), "expected live fuse3 run: {run_stderr}");

    let work = run_layr(
        &home,
        Some(&dir_a),
        &["--json", "run", "--work", "--", "sh", "-c", "cat src.txt && git status --porcelain -- target"],
    );
    let digest: layr_api::RunDigest = serde_json::from_str(&assert_ok(&work, "work on FUSE")).unwrap();
    assert_eq!(digest.tail, ["edited-in-live-fuse3"]);
    assert_eq!(digest.run.unwrap().freshness, "current");

    let failure = run_layr(
        &home,
        Some(&dir_a),
        &["--json", "run", "--freeze-on-fail", "--", "sh", "-c", "echo output > target/crash.txt; rm layr.toml; exit 23"],
    );
    assert_eq!(failure.status.code(), Some(23), "{failure:?}");
    let digest: layr_api::RunDigest = serde_json::from_slice(&failure.stdout).unwrap();
    let out = home.join("failed-fuse");
    layr_ok(&home, Some(&dir_a), &["debug", "restore", &digest.state_id.unwrap(), "--out", out.to_str().unwrap()]);
    assert_eq!(fs::read_to_string(out.join("state/target/crash.txt")).unwrap(), "output\n");
    assert!(!out.join("state/.git").is_symlink());

    // 7b. Live VFS Agent Guardrails: `--no-private --allow-write src/**`!
    let new_guard = layr_ok(&home, Some(&main_dir), &["line", "new", "agent-guarded", "--no-private", "--allow-write", "src/**"]);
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
    layr_ok(&home, Some(&dir_b), &["snap", "-m", "fuse undo commit"]);
    layr_ok(&home, Some(&dir_b), &["undo"]);
    assert!(!dir_b.join("fuse-undo.txt").exists(), "undo on live FUSE3 line must revert committed file");
    layr_ok(&home, Some(&main_dir), &["line", "new", "feature one"]);
    let dir_sp = home.join("projects/vfstest/lines/feature one");
    fs::write(dir_sp.join("sp.txt"), "ok\n").unwrap();
    layr_ok(&home, Some(&dir_sp), &["snap", "-m", "snap on spaced fuse line"]);
    layr_ok(&home, Some(&main_dir), &["line", "delete", "feature one", "--force"]);
    // Round 48: `layr undo` invoked from inside a subdirectory deleted by undo must succeed!
    let undo_sub = main_dir.join("ephemeral_sub");
    fs::create_dir_all(&undo_sub).unwrap();
    fs::write(undo_sub.join("f.txt"), "hello\n").unwrap();
    layr_ok(&home, Some(&undo_sub), &["snap", "-m", "add ephemeral_sub"]);
    layr_ok(&home, Some(&undo_sub), &["undo"]);
    assert!(!undo_sub.exists(), "undo must remove ephemeral_sub cleanly");

    // 8. Clean unmount via `line delete` + `host stop` (zero EBUSY!)
    layr_ok(&home, Some(&main_dir), &["line", "delete", "agent-guarded", "--force"]);
    layr_ok(&home, Some(&main_dir), &["line", "delete", "live-a-fork", "--force"]);
    layr_ok(&home, Some(&main_dir), &["line", "delete", "live-b", "--force"]);
    layr_ok(&home, Some(&main_dir), &["line", "delete", "live-a", "--force"]);
    layr_ok(&home, None, &["host", "stop"]);
    drop(host);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn fuse_undo_keeps_untouched_baseline_across_restart() {
    use std::os::unix::fs::MetadataExt;
    use std::time::Duration;

    if !layr_testkit::Backend::Fuse.require_or_skip() {
        return;
    }
    let home = tmp_dir("fuse-undo-warm");
    let start_host = || {
        let mut cmd = Command::new(layr_bin());
        cmd.arg("--home").arg(&home);
        let h = crate::support::Host::start(cmd, &home).expect("spawn layr host start");
        for _ in 0..50 {
            let st = run_layr(&home, None, &["host", "status"]);
            if st.status.success() && String::from_utf8_lossy(&st.stdout).contains("RUNNING") {
                return h;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("layr host did not become ready");
    };
    let host1 = start_host();
    layr_ok(&home, None, &["init", "undo_warm"]);
    let main_dir = home.join("projects/undo_warm/lines/main");
    fs::write(main_dir.join("keep.txt"), "keep-v1\n").unwrap();
    fs::write(main_dir.join("edit.txt"), "edit-v1\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "base"]);
    layr_ok(&home, Some(&main_dir), &["fork", "work"]);
    let work = home.join("projects/undo_warm/lines/work");
    let mtime = |p: &str| {
        let m = fs::metadata(work.join(p)).unwrap();
        (m.mtime(), m.mtime_nsec())
    };
    let keep_base = mtime("keep.txt");
    std::thread::sleep(Duration::from_millis(1200));
    fs::write(work.join("edit.txt"), "edit-v2\n").unwrap();
    layr_ok(&home, Some(&work), &["snap", "-m", "edit one file"]);
    assert_eq!(mtime("keep.txt"), keep_base, "snap must keep untouched file at baseline");
    let edit_snapped = mtime("edit.txt");
    assert!(edit_snapped > keep_base);
    layr_ok(&home, Some(&work), &["undo"]);
    assert_eq!(fs::read_to_string(work.join("edit.txt")).unwrap(), "edit-v1\n");
    assert_eq!(mtime("keep.txt"), keep_base, "live undo must not shift untouched baseline");
    let edit_undone = mtime("edit.txt");
    assert!(edit_undone > edit_snapped, "undone file must advance past snapped mtime");
    // Restart the host daemon and verify persisted baseline stays warm while undone file stays stamped.
    layr_ok(&home, None, &["host", "stop"]);
    drop(host1);
    let host2 = start_host();
    assert_eq!(mtime("keep.txt"), keep_base, "reopened line after undo must keep untouched baseline");
    assert!(mtime("edit.txt") >= edit_undone, "reopened line after undo must keep undone file newer than snapped");
    layr_ok(&home, Some(&main_dir), &["line", "delete", "work", "--force"]);
    layr_ok(&home, None, &["host", "stop"]);
    drop(host2);
    let _ = fs::remove_dir_all(&home);
}
