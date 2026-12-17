use std::fs;
use std::process::Command;
use crate::support::{layr_bin, layr_ok, run_layr, tmp_dir};

#[test]
fn e2e_native_line_and_run_expose_dot_git_and_index() {
    let home = tmp_dir("dotgit-run");
    layr_ok(&home, None, &["init", "app"]);
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("hello.txt"), "hello world\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["commit", "-m", "init"]);
    let _head1 = layr_ok(&home, Some(&main_dir), &["rev-parse", "@"])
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
    layr_ok(&home, Some(&main_dir), &["commit", "-m", "edit hello"]);
    let head = layr_ok(&home, Some(&main_dir), &["rev-parse", "@"])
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
    let run_out = layr_ok(&home, Some(&main_dir), &["run", "@", "--", "sh", "-c", "git rev-parse HEAD && git ls-files"]);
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
    layr_ok(&home, Some(&main_dir), &["commit", "-m", "add npm cache"]);
    let link_out = layr_ok(&home, Some(&main_dir), &["run", "@", "--", "sh", "-c", "readlink app/node_modules"]);
    assert!(
        link_out.trim().ends_with("/npm_react_host/node_modules"),
        "expected managed npm cache symlink to end in /npm_react_host/node_modules, got: {link_out}"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn e2e_git_index_sync_fails_closed_on_git_error() {
    let home = tmp_dir("git-fail-closed");
    layr_ok(&home, None, &["init", "app"]);
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("a.txt"), "v1\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["commit", "-m", "v1"]);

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
fn e2e_native_git_head_drift_blocks_run_and_land_with_warning() {
    let home = tmp_dir("git-head-drift");
    layr_ok(&home, None, &["init", "app"]);
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("a.txt"), "v1\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "v1"]);

    layr_ok(&home, Some(&main_dir), &["fork", "feat"]);
    let feat_dir = home.join("projects/app/lines/feat");

    let git_in = |dir: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    };

    // 1. Native `git commit` inside feature line: `run @` and `land` must fail loudly (no silent no-op),
    //    `status` must warn, while read-only `diff` and `log @` keep working.
    fs::write(feat_dir.join("a.txt"), "v2-native\n").unwrap();
    git_in(&feat_dir, &["add", "a.txt"]);
    git_in(&feat_dir, &["commit", "-m", "native commit"]);

    let run_out = run_layr(&home, Some(&feat_dir), &["run", "@", "--", "true"]);
    assert!(!run_out.status.success(), "run @ must fail on drifted native git HEAD");
    assert!(String::from_utf8_lossy(&run_out.stderr).contains("native Git HEAD"));

    let land_out = run_layr(&home, Some(&feat_dir), &["land"]);
    assert!(!land_out.status.success(), "land must fail on drifted native git HEAD");
    assert!(String::from_utf8_lossy(&land_out.stderr).contains("native Git HEAD"));

    let status_out = layr_ok(&home, Some(&feat_dir), &["status"]);
    assert!(status_out.contains("Warning:") && status_out.contains("native Git HEAD"), "status: {status_out}");
    let status_json: serde_json::Value = serde_json::from_str(&layr_ok(&home, Some(&feat_dir), &["--json", "status"])).unwrap();
    assert!(status_json["git_head_warning"].as_str().is_some_and(|w| w.contains("native Git HEAD")), "json: {status_json}");
    let run_parent = run_layr(&home, Some(&feat_dir), &["run", "@~1", "--", "true"]);
    assert!(!run_parent.status.success(), "run @~1 must also catch native Git HEAD drift");
    let bisect_drifted = run_layr(&home, Some(&feat_dir), &["run", "--bisect", "main..@", "--", "true"]);
    assert!(!bisect_drifted.status.success(), "run --bisect must catch native Git HEAD drift");
    let _ = layr_ok(&home, Some(&feat_dir), &["diff"]);
    let _ = layr_ok(&home, Some(&feat_dir), &["log", "@"]);

    // Adopting with `layr snap` re-syncs HEAD and unblocks both `run @` and `land`.
    layr_ok(&home, Some(&feat_dir), &["snap", "-m", "adopt native"]);
    layr_ok(&home, Some(&feat_dir), &["run", "@", "--", "true"]);
    layr_ok(&home, Some(&feat_dir), &["land"]);
    assert_eq!(fs::read_to_string(main_dir.join("a.txt")).unwrap(), "v2-native\n");

    // 2. Native fast-forward `git merge main` onto a known Layr commit must ALSO be caught,
    //    including parent suffixes (`ff-line^`, `"ff-line ^"`).
    layr_ok(&home, Some(&main_dir), &["fork", "ff-line"]);
    let ff_dir = home.join("projects/app/lines/ff-line");
    fs::write(main_dir.join("b.txt"), "from-main\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "main v3"]);

    let main_oid = layr_ok(&home, Some(&main_dir), &["git", "rev-parse", "main"]).trim().to_string();
    git_in(&ff_dir, &["merge", "--ff-only", &main_oid]);

    let ff_run = run_layr(&home, Some(&ff_dir), &["run", "@", "--", "true"]);
    assert!(!ff_run.status.success(), "run @ must fail after native fast-forward git merge");
    let ff_land = run_layr(&home, Some(&ff_dir), &["land"]);
    assert!(!ff_land.status.success(), "land must fail after native fast-forward git merge");
    let ff_land_parent = run_layr(&home, Some(&main_dir), &["land", "ff-line ^"]);
    assert!(!ff_land_parent.status.success(), "land 'ff-line ^' must fail after drift");
    let ff_close = run_layr(&home, Some(&main_dir), &["close", "ff-line"]);
    assert!(!ff_close.status.success(), "close must fail after native fast-forward git merge");
    assert!(String::from_utf8_lossy(&ff_close.stderr).contains("--force"));

    // 3. `land -m` must check destination drift BEFORE making an orphaned commit on the source line.
    layr_ok(&home, Some(&main_dir), &["fork", "clean-src"]);
    let src_dir = home.join("projects/app/lines/clean-src");
    let src_before = layr_ok(&home, Some(&src_dir), &["git", "rev-parse", "@"]).trim().to_string();
    fs::write(src_dir.join("c.txt"), "src edit\n").unwrap();
    git_in(&main_dir, &["commit", "--allow-empty", "-m", "native empty on main"]);
    let dst_drifted = run_layr(&home, Some(&src_dir), &["land", "-m", "should not commit"]);
    assert!(!dst_drifted.status.success(), "land -m must fail when destination main drifted");
    assert_eq!(layr_ok(&home, Some(&src_dir), &["git", "rev-parse", "@"]).trim(), src_before);

    // 4. Corrupt/zero/mismatched `.git/layr-index-synced` and corrupt `.git/HEAD` must fail closed even when HEAD matches.
    fs::write(src_dir.join(".git/layr-index-synced"), "not-a-hex-oid\n").unwrap();
    let bad_marker = run_layr(&home, Some(&src_dir), &["run", "@", "--", "true"]);
    assert!(!bad_marker.status.success(), "corrupt layr-index-synced must fail closed");
    fs::write(src_dir.join(".git/layr-index-synced"), format!("{}\n", "0".repeat(40))).unwrap();
    let zero_marker = run_layr(&home, Some(&src_dir), &["run", "@", "--", "true"]);
    assert!(!zero_marker.status.success(), "zero layr-index-synced must fail closed");
    let _ = fs::remove_file(src_dir.join(".git/layr-index-synced"));
    fs::write(src_dir.join(".git/HEAD"), "garbage-head\n").unwrap();
    let bad_head = run_layr(&home, Some(&src_dir), &["run", "@", "--", "true"]);
    assert!(!bad_head.status.success(), "corrupt HEAD must fail closed");
    layr_ok(&home, Some(&main_dir), &["close", "clean-src", "--force"]);

    // 5. Ref-lock failure during `land` must recover cleanly once the lock is removed (no stuck pending repair).
    layr_ok(&home, Some(&main_dir), &["fork", "reflock-src"]);
    let reflock_dir = home.join("projects/app/lines/reflock-src");
    // Realign main from step 3's empty native commit first so `land` reaches ref-update.
    git_in(&main_dir, &["reset", "--soft", &main_oid]);
    fs::write(reflock_dir.join("d.txt"), "reflock\n").unwrap();
    layr_ok(&home, Some(&reflock_dir), &["snap", "-m", "reflock edit"]);
    let lock_path = main_dir.join(".git/refs/heads/main.lock");
    fs::write(&lock_path, "locked").unwrap();
    let locked_land = run_layr(&home, Some(&reflock_dir), &["land"]);
    assert!(!locked_land.status.success(), "land must fail closed when refs/heads/main.lock exists");
    fs::remove_file(&lock_path).unwrap();
    let recovered = layr_ok(&home, Some(&main_dir), &["status"]);
    assert!(!recovered.contains("Warning:"), "status after lock removal should repair cleanly: {recovered}");
    assert_eq!(fs::read_to_string(main_dir.join("d.txt")).unwrap(), "reflock\n");

    // 6. `--dry-run --trash-only` must be rejected by CLI rather than deleting trash.
    let bad_sweep = run_layr(&home, Some(&main_dir), &["sys", "sweep", "--dry-run", "--trash-only"]);
    assert!(!bad_sweep.status.success(), "sys sweep --dry-run --trash-only must fail");

    // 7. Missing `.git/HEAD` and marker with an existing `.git/index` must fail closed in
    // `undo`, plain `snap`, private-layer `snap` (without advancing DB), and multi-layer repair.
    layr_ok(&home, Some(&main_dir), &["layer", "create", "notes", "--paths", "notes/**", "--visibility", "private"]);
    fs::create_dir_all(main_dir.join("notes")).unwrap();
    fs::write(main_dir.join("notes/base.txt"), "base\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "--layer", "notes", "-m", "notes base"]);
    fs::write(main_dir.join("staged-only.txt"), "keep-me\n").unwrap();
    git_in(&main_dir, &["add", "staged-only.txt"]);
    fs::remove_file(main_dir.join("staged-only.txt")).unwrap();
    fs::write(main_dir.join("unrelated-wt.txt"), "wt-edit\n").unwrap();
    let head_backup = fs::read(main_dir.join(".git/HEAD")).unwrap();
    let db = rusqlite::Connection::open(home.join("projects/app/meta.sqlite")).unwrap();
    let heads_before: String = db.query_row("SELECT layer_heads_json FROM lines WHERE name = 'main'", [], |r| r.get(0)).unwrap();
    fs::remove_file(main_dir.join(".git/HEAD")).unwrap();
    let _ = fs::remove_file(main_dir.join(".git/layr-index-synced"));
    let undo_fail = run_layr(&home, Some(&main_dir), &["undo"]);
    assert!(!undo_fail.status.success(), "undo must fail closed when .git/HEAD is missing but .git/index exists");
    // 7a. Plain main-only snap must hit the staged-index guard (not mixed-layer rejection).
    let snap_fail = run_layr(&home, Some(&main_dir), &["snap", "-m", "should fail"]);
    let snap_err = String::from_utf8_lossy(&snap_fail.stderr);
    assert!(!snap_fail.status.success() && snap_err.contains("cannot verify staged .git/index"), "unexpected snap error: {snap_err}");
    // 7b. Private-layer snap must fail closed BEFORE advancing SQLite layer_heads.
    fs::write(main_dir.join("notes/n.txt"), "note\n").unwrap();
    let priv_snap_fail = run_layr(&home, Some(&main_dir), &["snap", "--layer", "notes", "-m", "private snap"]);
    let priv_err = String::from_utf8_lossy(&priv_snap_fail.stderr);
    assert!(!priv_snap_fail.status.success() && priv_err.contains(".git/HEAD is missing"), "unexpected private snap error: {priv_err}");
    let heads_after_priv: String = db.query_row("SELECT layer_heads_json FROM lines WHERE name = 'main'", [], |r| r.get(0)).unwrap();
    assert_eq!(heads_after_priv, heads_before, "failed private snap must not advance DB heads");
    // 7c. Multi-layer pending repair (both main & notes changed) with missing HEAD must fail closed.
    let pending_json = format!(r#"{{"main":"{main_oid}"}}"#);
    db.execute("UPDATE lines SET pending_from_heads_json = ?1 WHERE name = 'main'", [&pending_json]).unwrap();
    let repair_fail = run_layr(&home, Some(&main_dir), &["status"]);
    let repair_err = String::from_utf8_lossy(&repair_fail.stderr);
    assert!(!repair_fail.status.success() && repair_err.contains("missing .git/HEAD"), "unexpected missing-HEAD repair error: {repair_err}");
    assert!(!main_dir.join(".git/HEAD").exists(), "failed repair must not recreate .git/HEAD");
    // 7d. Multi-layer pending repair with intact HEAD must also preserve staged-only index edits.
    fs::write(main_dir.join(".git/HEAD"), head_backup).unwrap();
    let intact_repair = run_layr(&home, Some(&main_dir), &["status"]);
    let intact_err = String::from_utf8_lossy(&intact_repair.stderr);
    assert!(!intact_repair.status.success() && intact_err.contains("staged native Git changes"), "unexpected intact-HEAD repair error: {intact_err}");
    let staged = Command::new("git").current_dir(&main_dir).args(["show", ":staged-only.txt"]).output().unwrap();
    assert!(staged.status.success() && String::from_utf8_lossy(&staged.stdout) == "keep-me\n");
    // 7e. Marker-only missing HEAD (without .git/index) must also fail plain snap without advancing DB.
    db.execute("UPDATE lines SET pending_from_heads_json = NULL WHERE name = 'main'", []).unwrap();
    let _ = fs::remove_file(main_dir.join("notes/n.txt"));
    fs::remove_file(main_dir.join(".git/HEAD")).unwrap();
    fs::remove_file(main_dir.join(".git/index")).unwrap();
    fs::write(main_dir.join(".git/layr-index-synced"), format!("{main_oid}\n")).unwrap();
    let marker_snap = run_layr(&home, Some(&main_dir), &["snap", "-m", "marker only"]);
    assert!(!marker_snap.status.success() && String::from_utf8_lossy(&marker_snap.stderr).contains(".git/HEAD is missing"));
    let heads_after_marker: String = db.query_row("SELECT layer_heads_json FROM lines WHERE name = 'main'", [], |r| r.get(0)).unwrap();
    assert_eq!(heads_after_marker, heads_before, "marker-only missing-HEAD snap must not advance DB heads");

    // 8. A rejecting `.git/hooks/reference-transaction` hook must not break Layr's mirror ref update.
    fs::write(main_dir.join(".git/HEAD"), format!("ref: refs/heads/main\n")).unwrap();
    let hooks_dir = main_dir.join(".git/hooks");
    fs::create_dir_all(&hooks_dir).unwrap();
    let hook = hooks_dir.join("reference-transaction");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "ignores reference-transaction hook"]);
    assert!(!layr_ok(&home, Some(&main_dir), &["status"]).contains("Warning:"));

    let _ = fs::remove_dir_all(&home);
}
