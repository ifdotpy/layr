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
    fs::write(layr_core::resolve_line_git_dir(&main_dir).unwrap().join("index.lock"), "locked").unwrap();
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
    let _ = fs::remove_file(layr_core::resolve_line_git_dir(&main_dir).unwrap().join("index.lock"));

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
    crate::support::legacy_mirrors(&layr_core::Repo::open(&home, "app").unwrap());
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
    let status_no_head = run_layr(&home, Some(&main_dir), &["status"]);
    let status_no_head_err = String::from_utf8_lossy(&status_no_head.stderr);
    assert!(
        !status_no_head.status.success() && status_no_head_err.contains("missing .git/HEAD"),
        "status with missing .git/HEAD must report missing .git/HEAD, got: {status_no_head_err}"
    );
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
    let _ = fs::remove_file(&hook);

    // 9. Native `git commit` blocks `layr push` / `layr push --branch` (even `--force`) and `layr pull`
    //    with an explicit "ahead of Layr head" hint, while `--tags` and clean `main` pushes with a
    //    drifted sibling continue cleanly and still mirror `origin/main` into the sibling.
    let bare = tmp_dir("git-head-drift-bare");
    assert!(Command::new("git").args(["init", "--bare", "-q", bare.to_str().unwrap()]).status().unwrap().success());
    layr_ok(&home, Some(&main_dir), &["remote", "add", "--local", "origin", bare.to_str().unwrap()]);
    layr_ok(&home, Some(&main_dir), &["push", "origin"]);
    let pushed_base = layr_ok(&home, Some(&main_dir), &["rev-parse", "@"]).trim().to_string();
    let bare_ref = |r: &str| {
        let o = Command::new("git").arg("--git-dir").arg(&bare).args(["rev-parse", "--verify", "-q", r]).output().unwrap();
        o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    assert_eq!(bare_ref("refs/heads/main").as_deref(), Some(pushed_base.as_str()));

    layr_ok(&home, Some(&main_dir), &["git", "tag", "v-pending"]);
    fs::write(main_dir.join("native-push.txt"), "from git commit\n").unwrap();
    git_in(&main_dir, &["add", "native-push.txt"]);
    git_in(&main_dir, &["commit", "-m", "accidental git commit"]);

    let bad_push = run_layr(&home, Some(&main_dir), &["push", "origin"]);
    let bad_push_err = String::from_utf8_lossy(&bad_push.stderr);
    assert!(!bad_push.status.success(), "push origin must fail when main has native Git commit");
    assert!(
        bad_push_err.contains("native Git HEAD") && bad_push_err.contains("ahead of Layr head")
            && bad_push_err.contains("layr snap -m") && bad_push_err.contains("git reset --soft"),
        "expected actionable ahead-of-Layr-head error, got: {bad_push_err}"
    );
    assert_eq!(bare_ref("refs/heads/main").as_deref(), Some(pushed_base.as_str()));
    assert_eq!(bare_ref("refs/tags/v-pending"), None, "blocked push must not publish pending tags");

    // `--tags` on a Git remote remains exempt.
    layr_ok(&home, Some(&main_dir), &["push", "origin", "--tags"]);
    assert_eq!(bare_ref("refs/tags/v-pending").as_deref(), Some(pushed_base.as_str()));

    // Adopting directly with `layr snap` (no reset needed) unblocks `layr push origin`.
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "adopt native push"]);
    let adopted = layr_ok(&home, Some(&main_dir), &["rev-parse", "@"]).trim().to_string();
    let ok_push = run_layr(&home, Some(&main_dir), &["push", "origin"]);
    assert!(ok_push.status.success(), "push after snap failed: {}", String::from_utf8_lossy(&ok_push.stderr));
    assert!(!String::from_utf8_lossy(&ok_push.stderr).contains("native Git HEAD"));
    assert_eq!(bare_ref("refs/heads/main").as_deref(), Some(adopted.as_str()));

    // Drifted sibling blocks `--branch` (with or without `--force`), but does not block `main` push
    // and still gets its own `origin/main` mirror updated without touching its native HEAD.
    layr_ok(&home, Some(&main_dir), &["fork", "sib-drift"]);
    let sib_dir = home.join("projects/app/lines/sib-drift");
    fs::write(sib_dir.join("sib.txt"), "native sib\n").unwrap();
    git_in(&sib_dir, &["add", "sib.txt"]);
    git_in(&sib_dir, &["commit", "-m", "native on sibling"]);
    let sib_native_head = String::from_utf8_lossy(
        &Command::new("git").current_dir(&sib_dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
    ).trim().to_string();
    for args in [&["push", "origin", "--branch", "sib-drift"][..], &["push", "origin", "--branch", "sib-drift", "--force"][..]] {
        let out = run_layr(&home, Some(&sib_dir), args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains("native Git HEAD") && err.contains("ahead of Layr head"), "args={args:?} err={err}");
    }
    assert_eq!(bare_ref("refs/heads/sib-drift"), None);

    fs::write(main_dir.join("main-next.txt"), "next\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "main next"]);
    let main_next = layr_ok(&home, Some(&main_dir), &["rev-parse", "@"]).trim().to_string();
    let main_push = run_layr(&home, Some(&main_dir), &["push", "origin"]);
    let main_push_err = String::from_utf8_lossy(&main_push.stderr);
    assert!(main_push.status.success() && !main_push_err.contains("native Git HEAD"), "unexpected main push stderr: {main_push_err}");
    assert_eq!(bare_ref("refs/heads/main").as_deref(), Some(main_next.as_str()));
    let sib_origin = String::from_utf8_lossy(
        &Command::new("git").current_dir(&sib_dir).args(["rev-parse", "refs/remotes/origin/main"]).output().unwrap().stdout,
    ).trim().to_string();
    let sib_head_after = String::from_utf8_lossy(
        &Command::new("git").current_dir(&sib_dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
    ).trim().to_string();
    assert_eq!(sib_origin, main_next, "origin/main mirror should still update in drifted sibling");
    assert_eq!(sib_head_after, sib_native_head, "sibling native HEAD must remain untouched");

    // Pushing `origin` from inside drifted sibling still pushes clean `main` AND warns about `sib-drift`.
    let push_from_sib = run_layr(&home, Some(&sib_dir), &["push", "origin"]);
    let push_from_sib_err = String::from_utf8_lossy(&push_from_sib.stderr);
    assert!(
        push_from_sib.status.success()
            && push_from_sib_err.contains("warning:")
            && push_from_sib_err.contains("native Git HEAD")
            && push_from_sib_err.contains("ahead of Layr head"),
        "expected warning when pushing origin from drifted sibling, got: {push_from_sib_err}"
    );

    // Non-Git remote preflight blocks on a drifted active line (including `--tags` and `--layer '*'`),
    // while explicit non-main `--layer` skips the main-HEAD guard.
    layr_ok(&home, Some(&main_dir), &["remote", "add", "--local", "cloud", "peer://127.0.0.1:1"]);
    for args in [&["push", "cloud"][..], &["push", "cloud", "--tags"][..], &["push", "cloud", "--layer", "*"][..]] {
        let out = run_layr(&home, Some(&sib_dir), args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains("native Git HEAD"), "cloud args={args:?} err={err}");
    }
    let priv_push = run_layr(&home, Some(&sib_dir), &["push", "cloud", "--layer", "notes"]);
    assert!(!String::from_utf8_lossy(&priv_push.stderr).contains("native Git HEAD"), "non-main layer push must not trip main HEAD guard");
    layr_ok(&home, Some(&main_dir), &["remote", "remove", "--local", "cloud"]);

    // A drifted sibling does not block a non-Git push from another line: the push names the
    // sibling and holds back only its ref, so neither of its two heads is published.
    let store = tmp_dir("git-head-drift-s3");
    layr_ok(&home, Some(&main_dir), &["remote", "add", "--local", "mirror", &format!("s3+file://{}", store.display())]);
    for args in [&["push", "mirror", "--tags"][..], &["push", "mirror"][..]] {
        let out = run_layr(&home, Some(&main_dir), args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?} with drifted sibling failed: {err}");
        assert!(
            err.contains("warning: not pushing line 'sib-drift'") && err.contains("native Git HEAD"),
            "{args:?}: expected a warning naming the drifted sibling, got: {err}"
        );
        let meta_path = walkdir_find(&store, "meta.json").expect("s3+file mirror has meta.json");
        let meta: serde_json::Value = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        let ref_names: Vec<&str> = meta["refs"].as_array().unwrap().iter().filter_map(|r| r["name"].as_str()).collect();
        assert!(ref_names.contains(&"refs/heads/main"), "{args:?}: refs={ref_names:?}");
        assert!(!ref_names.contains(&"refs/heads/sib-drift"), "{args:?}: drifted line ref must be held back: {ref_names:?}");
    }
    layr_ok(&home, Some(&main_dir), &["remote", "remove", "--local", "mirror"]);
    let _ = fs::remove_dir_all(&store);

    // Project-local `layr.toml` with partial `[caches.<name>]` limits (no `path`) must keep local remotes visible.
    let proj_toml = home.join("projects/app/layr.toml");
    let orig_toml = fs::read_to_string(&proj_toml).unwrap();
    fs::write(&proj_toml, format!("{orig_toml}\n[caches.target]\nhistory = 3\n")).unwrap();
    layr_ok(&home, Some(&main_dir), &["push"]);
    fs::write(&proj_toml, orig_toml).unwrap();

    // Both empty and non-empty native commits on `main` must block `layr pull origin` BEFORE
    // advancing `refs/heads/main`, so `git reset --soft` AND `layr snap -m ...` both recover cleanly.
    let remote_next = String::from_utf8_lossy(
        &Command::new("git").current_dir(&bare)
            .env("GIT_AUTHOR_NAME", "Remote").env("GIT_AUTHOR_EMAIL", "r@e")
            .env("GIT_COMMITTER_NAME", "Remote").env("GIT_COMMITTER_EMAIL", "r@e")
            .args(["commit-tree", "refs/heads/main^{tree}", "-p", &main_next, "-m", "remote advance"])
            .output().unwrap().stdout,
    ).trim().to_string();
    assert!(Command::new("git").current_dir(&bare).args(["update-ref", "refs/heads/main", &remote_next]).status().unwrap().success());
    git_in(&main_dir, &["commit", "--allow-empty", "-m", "empty native commit"]);
    let main_native_head = String::from_utf8_lossy(
        &Command::new("git").current_dir(&main_dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
    ).trim().to_string();
    let pull_blocked = run_layr(&home, Some(&main_dir), &["pull", "origin"]);
    let pull_err = String::from_utf8_lossy(&pull_blocked.stderr);
    assert!(!pull_blocked.status.success() && pull_err.contains("native Git HEAD") && pull_err.contains("ahead of Layr head"), "pull err: {pull_err}");
    let main_head_after_pull = String::from_utf8_lossy(
        &Command::new("git").current_dir(&main_dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
    ).trim().to_string();
    assert_eq!(main_head_after_pull, main_native_head, "blocked pull must preserve native Git HEAD");
    // Private-layer snap on a drifted native HEAD must fail BEFORE advancing SQLite heads or touching HEAD.
    let heads_before_priv_drift: String = db.query_row("SELECT layer_heads_json FROM lines WHERE name = 'main'", [], |r| r.get(0)).unwrap();
    fs::write(main_dir.join("notes/drifted.txt"), "private edit\n").unwrap();
    let priv_drift = run_layr(&home, Some(&main_dir), &["snap", "--layer", "notes", "-m", "priv while drifted"]);
    assert!(!priv_drift.status.success() && String::from_utf8_lossy(&priv_drift.stderr).contains("native Git HEAD"));
    let heads_after_priv_drift: String = db.query_row("SELECT layer_heads_json FROM lines WHERE name = 'main'", [], |r| r.get(0)).unwrap();
    assert_eq!(heads_after_priv_drift, heads_before_priv_drift, "failed private snap must not advance DB heads");
    assert_eq!(
        String::from_utf8_lossy(&Command::new("git").current_dir(&main_dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout).trim(),
        main_native_head
    );
    let _ = fs::remove_file(main_dir.join("notes/drifted.txt"));
    // Non-empty native commit: `layr snap` must still succeed after blocked `pull` (refs/heads/main did not advance),
    // including when `layr pull origin` is attempted from a clean sibling line!
    layr_ok(&home, Some(&main_dir), &["fork", "clean-sib"]);
    let clean_sib = home.join("projects/app/lines/clean-sib");
    fs::write(main_dir.join("nonempty-pull.txt"), "local\n").unwrap();
    git_in(&main_dir, &["add", "nonempty-pull.txt"]);
    git_in(&main_dir, &["commit", "-m", "nonempty native"]);
    let pull_from_clean_sib = run_layr(&home, Some(&clean_sib), &["pull", "origin"]);
    assert!(!pull_from_clean_sib.status.success() && String::from_utf8_lossy(&pull_from_clean_sib.stderr).contains("native Git HEAD"));
    let pull_blocked2 = run_layr(&home, Some(&main_dir), &["pull", "origin"]);
    assert!(!pull_blocked2.status.success() && String::from_utf8_lossy(&pull_blocked2.stderr).contains("native Git HEAD"));
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "adopt after blocked pull"]);
    layr_ok(&home, Some(&main_dir), &["undo"]);
    let _ = fs::remove_file(main_dir.join("nonempty-pull.txt"));
    layr_ok(&home, Some(&main_dir), &["pull", "origin"]);
    assert_eq!(layr_ok(&home, Some(&main_dir), &["rev-parse", "@"]).trim(), remote_next);

    // 10. Pending upper-layer repair with unborn Layr `main` + native Git commit must preserve staged-only index edits.
    let home_unborn = tmp_dir("git-head-drift-unborn");
    layr_ok(&home_unborn, None, &["init", "uapp"]);
    let umain = home_unborn.join("projects/uapp/lines/main");
    layr_ok(&home_unborn, Some(&umain), &["layer", "create", "notes", "--paths", "notes/**", "--visibility", "private"]);
    fs::create_dir_all(umain.join("notes")).unwrap();
    fs::write(umain.join("notes/n.txt"), "note\n").unwrap();
    layr_ok(&home_unborn, Some(&umain), &["snap", "--layer", "notes", "-m", "notes only"]);
    layr_ok(&home_unborn, Some(&umain), &["remote", "add", "--local", "origin", bare.to_str().unwrap()]);
    fs::write(umain.join("native.txt"), "native\n").unwrap();
    git_in(&umain, &["add", "native.txt"]);
    git_in(&umain, &["commit", "-m", "native on unborn layr main"]);
    fs::write(umain.join("staged-keep.txt"), "precious\n").unwrap();
    git_in(&umain, &["add", "staged-keep.txt"]);
    fs::remove_file(umain.join("staged-keep.txt")).unwrap();
    let udb = rusqlite::Connection::open(home_unborn.join("projects/uapp/meta.sqlite")).unwrap();
    udb.execute("UPDATE lines SET pending_from_heads_json = '{}' WHERE name = 'main'", []).unwrap();
    let upush = run_layr(&home_unborn, Some(&umain), &["push", "origin"]);
    let upush_err = String::from_utf8_lossy(&upush.stderr);
    assert!(!upush.status.success() && upush_err.contains("native Git HEAD") && upush_err.contains("git update-ref -d HEAD"), "upush_err={upush_err}");
    let kept = Command::new("git").current_dir(&umain).args(["show", ":staged-keep.txt"]).output().unwrap();
    assert!(kept.status.success() && String::from_utf8_lossy(&kept.stdout) == "precious\n", "pending repair must preserve staged-only index edits");

    // 11. `layr new --from-git <path> <project>` transfers `origin` (relative `*.git` paths resolved
    //     to canonical absolute paths, SCP-style SSH URLs, and skips unsafe credential/helper URLs).
    let src_git = tmp_dir("from-git-origin-src");
    git_in(&src_git, &["init", "-b", "main"]);
    fs::write(src_git.join("readme.txt"), "from git\n").unwrap();
    git_in(&src_git, &["add", "readme.txt"]);
    git_in(&src_git, &["commit", "-m", "seed"]);
    let rel_bare = src_git.join("remotes/upstream.git");
    fs::create_dir_all(rel_bare.parent().unwrap()).unwrap();
    assert!(Command::new("git").args(["init", "--bare", "-q", rel_bare.to_str().unwrap()]).status().unwrap().success());
    git_in(&src_git, &["remote", "add", "origin", "remotes/upstream.git"]);
    let home_imp = tmp_dir("from-git-origin-home");
    layr_ok(&home_imp, None, &["new", "--from-git", src_git.to_str().unwrap(), "arb2"]);
    let imp_main = home_imp.join("projects/arb2/lines/main");
    let imp_remote = String::from_utf8_lossy(&Command::new("git").current_dir(&imp_main).args(["remote", "get-url", "origin"]).output().unwrap().stdout).trim().to_string();
    assert_eq!(imp_remote, fs::canonicalize(&rel_bare).unwrap().to_str().unwrap());
    layr_ok(&home_imp, Some(&imp_main), &["push", "origin"]);
    layr_ok(&home_imp, Some(&imp_main), &["pull", "origin"]);
    let pushed_imp = String::from_utf8_lossy(&Command::new("git").arg("--git-dir").arg(&rel_bare).args(["rev-parse", "refs/heads/main"]).output().unwrap().stdout).trim().to_string();
    assert_eq!(pushed_imp, layr_ok(&home_imp, Some(&imp_main), &["rev-parse", "@"]).trim());

    // Non-`git` SCP-style SSH, host-alias, and bracketed IPv6 origins transfer cleanly (with or without `.git`).
    for (proj, ssh_url) in [("arb-ssh", "alex@magritte-server:/srv/arb2"), ("arb-alias", "gh-work:org/repo"), ("arb-v6", "[::1]:org/repo.git")] {
        git_in(&src_git, &["remote", "set-url", "origin", ssh_url]);
        layr_ok(&home_imp, None, &["new", "--from-git", src_git.to_str().unwrap(), proj]);
        let got = String::from_utf8_lossy(&Command::new("git").current_dir(home_imp.join("projects").join(proj).join("lines/main")).args(["remote", "get-url", "origin"]).output().unwrap().stdout).trim().to_string();
        assert_eq!(got, ssh_url);
    }

    // Ambiguous multi-URL, distinct-pushurl, and repo-local pushInsteadOf origins are skipped with a warning.
    git_in(&src_git, &["remote", "set-url", "origin", "https://github.com/o/a.git"]);
    git_in(&src_git, &["config", "--add", "remote.origin.url", "https://github.com/o/b.git"]);
    let multi = run_layr(&home_imp, None, &["new", "--from-git", src_git.to_str().unwrap(), "arb-multi"]);
    assert!(multi.status.success() && String::from_utf8_lossy(&multi.stderr).contains("skipped importing 'origin'"));
    assert!(!fs::read_to_string(home_imp.join("projects/arb-multi/layr.toml")).unwrap_or_default().contains("origin"));
    git_in(&src_git, &["config", "--unset-all", "remote.origin.url"]);
    git_in(&src_git, &["config", "remote.origin.url", "https://github.com/o/a.git"]);
    git_in(&src_git, &["config", "remote.origin.pushurl", "https://github.com/o/fork.git"]);
    let split_push = run_layr(&home_imp, None, &["new", "--from-git", src_git.to_str().unwrap(), "arb-pushurl"]);
    assert!(split_push.status.success() && String::from_utf8_lossy(&split_push.stderr).contains("skipped importing 'origin'"));
    assert!(!fs::read_to_string(home_imp.join("projects/arb-pushurl/layr.toml")).unwrap_or_default().contains("origin"));
    git_in(&src_git, &["config", "remote.origin.pushurl", "https://github.com/o/a.git\r"]);
    let cr_push = run_layr(&home_imp, None, &["new", "--from-git", src_git.to_str().unwrap(), "arb-crpush"]);
    assert!(cr_push.status.success() && String::from_utf8_lossy(&cr_push.stderr).contains("skipped importing 'origin'"));
    assert!(!fs::read_to_string(home_imp.join("projects/arb-crpush/layr.toml")).unwrap_or_default().contains("origin"));
    git_in(&src_git, &["config", "--unset-all", "remote.origin.pushurl"]);
    git_in(&src_git, &["config", "url.git@github.com:.pushInsteadOf", "https://github.com/"]);
    let push_instead = run_layr(&home_imp, None, &["new", "--from-git", src_git.to_str().unwrap(), "arb-pushinsteadof"]);
    assert!(push_instead.status.success() && String::from_utf8_lossy(&push_instead.stderr).contains("skipped importing 'origin'"));
    assert!(!fs::read_to_string(home_imp.join("projects/arb-pushinsteadof/layr.toml")).unwrap_or_default().contains("origin"));
    git_in(&src_git, &["config", "--unset-all", "url.git@github.com:.pushInsteadOf"]);

    // Single-argument `layr new --full` routes host aliases (with or without `/`) through `cmd_clone`
    // as project `repo` (offline check: pre-creating `repo` triggers `already exists` before any SSH call).
    layr_ok(&home_imp, None, &["init", "repo"]);
    for src in ["gh-work:org/repo", "gh-work:repo.git", "[::1]:repo.git"] {
        let single_alias = run_layr(&home_imp, None, &["new", "--full", src]);
        let single_err = String::from_utf8_lossy(&single_alias.stderr);
        assert!(!single_alias.status.success() && single_err.contains("project 'repo' already exists"), "src={src} single_err={single_err}");
    }

    // Credential-bearing (including token-only HTTPS), trailing-space, remote-helper, unknown-scheme,
    // and option-injection URLs are rejected without echoing the URL.
    for (proj, bad_url) in [
        ("arb-pw", "https://u:supersecret@github.com/o/r.git"),
        ("arb-tok", "https://tokensecret@github.com/o/r.git"),
        ("arb-sp", "https://github.com/o/r.git "),
        ("arb-ext", "ext::/tmp/evil.git"),
        ("arb-scheme", "ext://evil.git"),
        ("arb-opt", "user@-oProxyCommand=sh:repo.git"),
    ] {
        git_in(&src_git, &["remote", "set-url", "origin", bad_url]);
        let out = run_layr(&home_imp, None, &["new", "--from-git", src_git.to_str().unwrap(), proj]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && err.contains("skipped importing 'origin'") && !err.contains("supersecret") && !err.contains("tokensecret") && !err.contains("evil.git") && !err.contains("ProxyCommand"), "proj={proj} err={err}");
        let cfg = fs::read_to_string(home_imp.join("projects").join(proj).join("layr.toml")).unwrap_or_default();
        assert!(!cfg.contains("origin"), "unsafe origin must not be persisted for {proj}: {cfg}");
    }

    let _ = fs::remove_dir_all(&home_imp);
    let _ = fs::remove_dir_all(&src_git);
    let _ = fs::remove_dir_all(&home_unborn);
    let _ = fs::remove_dir_all(&bare);
    let _ = fs::remove_dir_all(&home);
}

/// Managed cache symlinks stay hidden via `.git/info/exclude` and `layr snap` lists captured files.
#[test]
fn managed_cache_symlinks_excluded_and_snap_lists_files() {
    let home = tmp_dir("cache-exclude-and-snap-list");
    layr_ok(&home, None, &["init", "app"]);
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join(".gitignore"), "/target/\nnotes/\n").unwrap();
    fs::write(main_dir.join("layr.toml"), "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n").unwrap();
    fs::write(main_dir.join("keep.txt"), "v1\n").unwrap();
    fs::write(main_dir.join("drop.txt"), "bye\n").unwrap();
    let init_snap = layr_ok(&home, Some(&main_dir), &["snap", "-m", "seed"]);
    assert!(init_snap.contains("  A keep.txt\n") && init_snap.contains("  A .gitignore\n"), "init_snap={init_snap}");

    // 1. `layr snap` reports A/M/D with newly added untracked files listed before modified/deleted.
    fs::write(main_dir.join("keep.txt"), "v2\n").unwrap();
    fs::remove_file(main_dir.join("drop.txt")).unwrap();
    fs::write(main_dir.join("_tmp_stray"), "").unwrap();
    let snap_out = layr_ok(&home, Some(&main_dir), &["snap", "-m", "mixed"]);
    let pos_a = snap_out.find("  A _tmp_stray\n").unwrap_or_else(|| panic!("missing A _tmp_stray in: {snap_out}"));
    let pos_m = snap_out.find("  M keep.txt\n").unwrap_or_else(|| panic!("missing M keep.txt in: {snap_out}"));
    let pos_d = snap_out.find("  D drop.txt\n").unwrap_or_else(|| panic!("missing D drop.txt in: {snap_out}"));
    assert!(pos_a < pos_m && pos_m < pos_d, "expected A before M before D: {snap_out}");

    // 2. Private-layer snap lists A/M/D as well, and `--json` stays pure JSON.
    layr_ok(&home, Some(&main_dir), &["layer", "create", "priv", "--paths", "notes/**", "--visibility", "private"]);
    fs::create_dir_all(main_dir.join("notes")).unwrap();
    fs::write(main_dir.join("notes/secret.md"), "s1\n").unwrap();
    let priv_out = layr_ok(&home, Some(&main_dir), &["snap", "--layer", "priv", "-m", "priv seed"]);
    assert!(priv_out.contains("  A notes/secret.md\n"), "priv_out={priv_out}");
    fs::write(main_dir.join("notes/secret.md"), "s2\n").unwrap();
    let json_out = layr_ok(&home, Some(&main_dir), &["snap", "--layer", "priv", "-m", "priv json", "--json"]);
    let parsed: serde_json::Value = serde_json::from_str(&json_out).expect("valid json");
    assert!(parsed.is_array());

    // 3. >20 files truncate with `... (+N more)`, and `--amend` compares against the pre-amend head
    //    so a newly captured untracked file is not concealed behind 25 prior files.
    for i in 0..25 { fs::write(main_dir.join(format!("bulk_{i:02}.txt")), "x\n").unwrap(); }
    let bulk_out = layr_ok(&home, Some(&main_dir), &["snap", "-m", "bulk"]);
    assert!(bulk_out.contains("  ... (+6 more)\n"), "bulk_out={bulk_out}");
    fs::write(main_dir.join("_amend_stray"), "").unwrap();
    let amend_out = layr_ok(&home, Some(&main_dir), &["snap", "--amend", "-m", "bulk amended"]);
    assert!(amend_out.contains("  A _amend_stray\n") && !amend_out.contains("bulk_00.txt"), "amend_out={amend_out}");

    // 4. `layr line new` excludes managed `target` symlink via `.git/info/exclude`, preserves user
    //    rules across `snap` (even through a symlinked LAYR_HOME), does NOT misclassify a user
    //    symlink chained through `target` (`app -> target/app`), and `cache clean` drops the exclude
    //    even when run through the aliased `LAYR_HOME`.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("target/app", main_dir.join("app")).unwrap();
        layr_ok(&home, Some(&main_dir), &["snap", "-m", "track user symlink"]);
    }
    layr_ok(&home, Some(&main_dir), &["line", "new", "feat"]);
    let feat_dir = home.join("projects/app/lines/feat");
    assert!(feat_dir.join("target").symlink_metadata().unwrap().file_type().is_symlink());
    let git_status_ok = |dir: &std::path::Path| {
        let out = Command::new("git").current_dir(dir).args(["status", "--porcelain"]).output().unwrap();
        assert!(out.status.success(), "git status failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    assert!(git_status_ok(&feat_dir).is_empty(), "managed cache symlink must not appear untracked");
    let excl = fs::read_to_string(layr_core::resolve_line_git_dir(&feat_dir).unwrap().join("info/exclude")).unwrap();
    assert!(excl.contains("/target\n"), "exclude={excl}");
    fs::write(layr_core::resolve_line_git_dir(&feat_dir).unwrap().join("info/exclude"), format!("*.local\n{excl}")).unwrap();

    #[cfg(unix)]
    {
        // Deleting tracked `app -> target/app` on main and rebasing `feat` must remove `app` on disk.
        fs::write(feat_dir.join("target/app"), "bin\n").unwrap();
        fs::remove_file(main_dir.join("app")).unwrap();
        layr_ok(&home, Some(&main_dir), &["snap", "-m", "drop user symlink"]);
        layr_ok(&home, Some(&feat_dir), &["git", "rebase", "main"]);
        assert!(feat_dir.join("app").symlink_metadata().is_err(), "tracked symlink through target must be removed on rebase");
    }

    #[cfg(unix)]
    let alias_home = {
        let alias_home = tmp_dir("layr-home-alias");
        let _ = fs::remove_dir_all(&alias_home);
        std::os::unix::fs::symlink(&home, &alias_home).unwrap();
        let alias_feat = alias_home.join("projects/app/lines/feat");
        fs::write(alias_feat.join("keep.txt"), "v3\n").unwrap();
        layr_ok(&alias_home, Some(&alias_feat), &["snap", "-m", "via alias home"]);
        let excl_after = fs::read_to_string(layr_core::resolve_line_git_dir(&feat_dir).unwrap().join("info/exclude")).unwrap();
        assert!(excl_after.contains("*.local\n") && excl_after.contains("/target\n"), "excl_after={excl_after}");
        // `layr cache clean` through the aliased LAYR_HOME must unlink `target` and remove its exclusion.
        layr_ok(&alias_home, Some(&alias_feat), &["cache", "clean"]);
        alias_home
    };
    #[cfg(not(unix))]
    layr_ok(&home, Some(&feat_dir), &["cache", "clean"]);
    assert!(feat_dir.join("target").symlink_metadata().is_err(), "cache clean must remove managed symlink");
    fs::write(feat_dir.join("target"), "plain file\n").unwrap();
    assert!(git_status_ok(&feat_dir).contains("?? target"), "regular file after cache clean must be visible");

    // 5. Foreign symlinked `.git` is never modified by `layr cache warm`.
    #[cfg(unix)]
    {
        let foreign_git = tmp_dir("foreign-git-dir");
        fs::create_dir_all(foreign_git.join("info")).unwrap();
        fs::write(foreign_git.join("info/exclude"), "foreign-only\n").unwrap();
        fs::remove_file(feat_dir.join(".git")).unwrap();
        std::os::unix::fs::symlink(&foreign_git, feat_dir.join(".git")).unwrap();
        let _ = run_layr(&home, Some(&feat_dir), &["cache", "warm"]);
        assert_eq!(fs::read_to_string(foreign_git.join("info/exclude")).unwrap(), "foreign-only\n");
        let _ = fs::remove_dir_all(&foreign_git);
        let _ = fs::remove_file(&alias_home);
    }

    // 6. `layr pull` with no remotes or a URL hints `layr trust remote add`, and `git:///path`
    //    explains to use a local path or `file:///path` instead of treating it as a network host.
    let no_rem = run_layr(&home, Some(&main_dir), &["pull"]);
    let no_rem_err = String::from_utf8_lossy(&no_rem.stderr);
    assert!(!no_rem.status.success() && no_rem_err.contains("layr trust remote add"), "no_rem_err={no_rem_err}");
    let url_pull = run_layr(&home, Some(&main_dir), &["pull", "https://user:secret_tok@github.com/org/repo.git"]);
    let url_pull_err = String::from_utf8_lossy(&url_pull.stderr);
    assert!(!url_pull.status.success() && url_pull_err.contains("layr trust remote add --local") && !url_pull_err.contains("secret_tok"), "url_pull_err={url_pull_err}");
    let bad_git = run_layr(&home, Some(&main_dir), &["trust", "remote", "add", "--local", "origin", "git:///tmp/local-repo"]);
    let bad_git_err = String::from_utf8_lossy(&bad_git.stderr);
    assert!(!bad_git.status.success() && bad_git_err.contains("--full file:///tmp/local-repo") && bad_git_err.contains("'/tmp/local-repo'"), "bad_git_err={bad_git_err}");
    let bad_new = run_layr(&home, None, &["new", "git:///tmp/local-repo", "badproj"]);
    let bad_new_err = String::from_utf8_lossy(&bad_new.stderr);
    assert!(!bad_new.status.success() && bad_new_err.contains("--full file:///tmp/local-repo") && !home.join("projects/badproj").exists(), "bad_new_err={bad_new_err}");
    // Single-argument `layr new --full file:///...` routes cleanly to `cmd_clone`.
    let file_bare = tmp_dir("file-url-bare");
    assert!(Command::new("git").args(["init", "--bare", "-q", file_bare.to_str().unwrap()]).status().unwrap().success());
    layr_ok(&home, Some(&main_dir), &["trust", "remote", "add", "--local", "fb", file_bare.to_str().unwrap()]);
    layr_ok(&home, Some(&main_dir), &["push", "fb"]);
    let file_clone = run_layr(&home, None, &["new", "--full", &format!("file://{}", file_bare.display())]);
    assert!(file_clone.status.success(), "file_clone failed: {}", String::from_utf8_lossy(&file_clone.stderr));
    let _ = fs::remove_dir_all(&file_bare);

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn closed_line_prunes_mirrored_branch_refs_and_preserves_native_git() {
    let home = tmp_dir("closed-line-ref-prune");
    layr_ok(&home, None, &["init", "repo"]);
    crate::support::legacy_mirrors(&layr_core::Repo::open(&home, "repo").unwrap());
    let main_dir = home.join("projects/repo/lines/main");
    fs::write(main_dir.join("base.txt"), "base\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "base"]);

    let has_ref = |dir: &std::path::Path, r: &str| {
        Command::new("git").current_dir(dir).args(["show-ref", "--verify", "--quiet", r]).status().unwrap().success()
    };

    // 1. `land --close` prunes `refs/heads/<closed>` from both `main` and surviving sibling `.git`.
    layr_ok(&home, Some(&main_dir), &["fork", "sib"]);
    layr_ok(&home, Some(&main_dir), &["fork", "landed"]);
    let sib_dir = home.join("projects/repo/lines/sib");
    let landed_dir = home.join("projects/repo/lines/landed");
    fs::write(landed_dir.join("feat.txt"), "v1\n").unwrap();
    layr_ok(&home, Some(&landed_dir), &["snap", "-m", "feat"]);
    // Refresh sibling so `sib/.git` also mirrors `refs/heads/landed`.
    fs::write(sib_dir.join("sib.txt"), "s\n").unwrap();
    layr_ok(&home, Some(&sib_dir), &["snap", "-m", "sib"]);
    assert!(has_ref(&sib_dir, "refs/heads/landed"));

    layr_ok(&home, Some(&landed_dir), &["land", "--close"]);
    assert!(!has_ref(&main_dir, "refs/heads/landed"), "land --close must prune refs/heads/landed from main/.git");
    assert!(!has_ref(&sib_dir, "refs/heads/landed"), "land --close must prune refs/heads/landed from sibling/.git");

    // 2. `close --force` prunes a lagging mirror in `main/.git` (main saw base, closed line snapped newer commit).
    layr_ok(&home, Some(&main_dir), &["fork", "lag"]);
    let lag_dir = home.join("projects/repo/lines/lag");
    fs::write(main_dir.join("m2.txt"), "m2\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "main mirrors lag at base"]);
    assert!(has_ref(&main_dir, "refs/heads/lag"));
    fs::write(lag_dir.join("lag.txt"), "ahead\n").unwrap();
    layr_ok(&home, Some(&lag_dir), &["snap", "-m", "lag moves ahead"]);
    layr_ok(&home, Some(&main_dir), &["close", "lag", "--force"]);
    assert!(!has_ref(&main_dir, "refs/heads/lag"), "close must prune lagging Layr-mirrored refs/heads/lag");

    // 3. `close --force` preserves an independent native Git commit on `refs/heads/<name>` in `main/.git`.
    layr_ok(&home, Some(&main_dir), &["fork", "keep-native"]);
    let native_commit = Command::new("git").current_dir(&main_dir)
        .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@e").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@e")
        .args(["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "independent native commit"])
        .output().unwrap();
    assert!(native_commit.status.success());
    let native_oid = String::from_utf8_lossy(&native_commit.stdout).trim().to_string();
    assert!(Command::new("git").current_dir(&main_dir).args(["update-ref", "refs/heads/keep-native", &native_oid]).status().unwrap().success());
    let close_native = run_layr(&home, Some(&main_dir), &["close", "keep-native", "--force"]);
    assert!(close_native.status.success(), "close keep-native failed: {}", String::from_utf8_lossy(&close_native.stderr));
    let close_native_err = String::from_utf8_lossy(&close_native.stderr);
    assert!(close_native_err.contains("preserving independent Git ref refs/heads/keep-native"), "close should warn when preserving native branch: {close_native_err}");
    let kept = Command::new("git").current_dir(&main_dir).args(["rev-parse", "refs/heads/keep-native"]).output().unwrap();
    assert!(kept.status.success() && String::from_utf8_lossy(&kept.stdout).trim() == native_oid, "independent native branch ref must survive close");

    // 4. `close --force` preserves `refs/heads/<name>` repointed to an unrelated Layr commit.
    layr_ok(&home, Some(&main_dir), &["fork", "unrelated-src"]);
    let un_src = home.join("projects/repo/lines/unrelated-src");
    fs::write(un_src.join("u.txt"), "u\n").unwrap();
    layr_ok(&home, Some(&un_src), &["snap", "-m", "unrelated layr commit"]);
    let unrelated_oid = String::from_utf8_lossy(
        &Command::new("git").current_dir(&un_src).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
    ).trim().to_string();
    layr_ok(&home, Some(&main_dir), &["fork", "keep-unrelated"]);
    assert!(Command::new("git").current_dir(&main_dir).args(["update-ref", "refs/heads/keep-unrelated", &unrelated_oid]).status().unwrap().success());
    layr_ok(&home, Some(&main_dir), &["close", "keep-unrelated", "--force"]);
    let kept_un = Command::new("git").current_dir(&main_dir).args(["rev-parse", "refs/heads/keep-unrelated"]).output().unwrap();
    assert!(kept_un.status.success() && String::from_utf8_lossy(&kept_un.stdout).trim() == unrelated_oid, "unrelated Layr commit on native branch must survive close");
    // Same protection must hold across `land --close` (destination refresh must not overwrite unrelated Layr commit).
    layr_ok(&home, Some(&main_dir), &["fork", "land-unrelated"]);
    let lu_dir = home.join("projects/repo/lines/land-unrelated");
    fs::write(lu_dir.join("lu.txt"), "lu\n").unwrap();
    layr_ok(&home, Some(&lu_dir), &["snap", "-m", "land unrelated"]);
    assert!(Command::new("git").current_dir(&main_dir).args(["update-ref", "refs/heads/land-unrelated", &unrelated_oid]).status().unwrap().success());
    layr_ok(&home, Some(&lu_dir), &["land", "--close"]);
    let kept_lu = Command::new("git").current_dir(&main_dir).args(["rev-parse", "refs/heads/land-unrelated"]).output().unwrap();
    assert!(kept_lu.status.success() && String::from_utf8_lossy(&kept_lu.stdout).trim() == unrelated_oid, "unrelated Layr commit on native branch must survive land --close");

    // 5. `close --force` preserves a branch checked out in a linked Git worktree.
    layr_ok(&home, Some(&main_dir), &["fork", "keep-wt"]);
    fs::write(main_dir.join("m3.txt"), "m3\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "mirror keep-wt"]);
    let wt_dir = home.join("linked-wt");
    assert!(Command::new("git").current_dir(&main_dir).args(["worktree", "add", wt_dir.to_str().unwrap(), "keep-wt"]).status().unwrap().success());
    let close_wt = run_layr(&home, Some(&main_dir), &["close", "keep-wt", "--force"]);
    assert!(close_wt.status.success(), "close keep-wt failed: {}", String::from_utf8_lossy(&close_wt.stderr));
    let close_wt_err = String::from_utf8_lossy(&close_wt.stderr);
    assert!(close_wt_err.contains("preserving Git ref refs/heads/keep-wt") && close_wt_err.contains("linked worktree"), "close should warn when preserving worktree branch: {close_wt_err}");
    assert!(has_ref(&main_dir, "refs/heads/keep-wt"), "branch checked out in linked Git worktree must survive close");
    let _ = Command::new("git").current_dir(&main_dir).args(["worktree", "remove", "--force", wt_dir.to_str().unwrap()]).status();

    // 6. Implicit-ref line (`attached_ref: None`, as created for live FUSE lines) prunes both DB ref and mirror on close.
    layr_ok(&home, Some(&main_dir), &["fork", "implicit-ref"]);
    let imp_dir = home.join("projects/repo/lines/implicit-ref");
    let repo = layr_core::Repo::open(&home, "repo").unwrap();
    repo.db.write(|tx| { tx.execute("UPDATE lines SET attached_ref = NULL WHERE name = 'implicit-ref'", [])?; Ok(()) }).unwrap();
    fs::write(imp_dir.join("imp.txt"), "imp\n").unwrap();
    layr_ok(&home, Some(&imp_dir), &["snap", "-m", "snap implicit-ref line"]);
    fs::write(main_dir.join("m4.txt"), "m4\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "mirror implicit-ref"]);
    assert!(has_ref(&main_dir, "refs/heads/implicit-ref"));
    layr_ok(&home, Some(&main_dir), &["close", "implicit-ref", "--force"]);
    assert!(repo.get_ref("main", "refs/heads/implicit-ref").unwrap().is_none(), "implicit-ref DB ref must be removed on close");
    assert!(!has_ref(&main_dir, "refs/heads/implicit-ref"), "implicit-ref mirror must be pruned on close");

    // 7. Unsnapped implicit-ref line (`attached_ref: None`, like a freshly mounted FUSE line) preserves pre-existing DB ref.
    let pre_oid = String::from_utf8_lossy(
        &Command::new("git").current_dir(&main_dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
    ).trim().to_string();
    repo.set_ref("main", "refs/heads/pre-existing", &pre_oid, false).unwrap();
    let unsnapped_dir = home.join("projects/repo/lines/pre-existing");
    fs::create_dir_all(&unsnapped_dir).unwrap();
    let pre_line = layr_core::LineRecord {
        name: "pre-existing".into(), path: unsnapped_dir.to_string_lossy().into_owned(), mount_kind: "native".into(),
        layer_heads: std::collections::BTreeMap::from([("main".into(), pre_oid.clone())]), active_epoch: 0,
        attached_ref: None, change_id: layr_core::new_change_id(), dirty_paths: Vec::new(), unlanded_paths: Vec::new(),
        storage_id: Some(layr_core::Repo::new_line_storage_id()), is_attached: false, created_at: layr_core::now_unix(),
        write_activity: Default::default(), write_activity_gen: 0, pending_workspace_op: false,
    };
    repo.register_fuse_line(&pre_line).unwrap();
    layr_ok(&home, Some(&main_dir), &["close", "pre-existing", "--force"]);
    assert_eq!(
        repo.get_ref("main", "refs/heads/pre-existing").unwrap().map(|r| r.target_oid),
        Some(pre_oid.clone()),
        "closing an unsnapped implicit-ref line must not delete a pre-existing unrelated DB ref"
    );
    // Setting a same-name DB ref AFTER registering an unsnapped implicit-ref line must also not grant ownership.
    let post_dir = home.join("projects/repo/lines/post-ref-set");
    fs::create_dir_all(&post_dir).unwrap();
    let post_line = layr_core::LineRecord {
        name: "post-ref-set".into(), path: post_dir.to_string_lossy().into_owned(), mount_kind: "native".into(),
        layer_heads: std::collections::BTreeMap::from([("main".into(), pre_oid.clone())]), active_epoch: 0,
        attached_ref: None, change_id: layr_core::new_change_id(), dirty_paths: Vec::new(), unlanded_paths: Vec::new(),
        storage_id: Some(layr_core::Repo::new_line_storage_id()), is_attached: false, created_at: layr_core::now_unix(),
        write_activity: Default::default(), write_activity_gen: 0, pending_workspace_op: false,
    };
    repo.register_fuse_line(&post_line).unwrap();
    repo.set_ref("main", "refs/heads/post-ref-set", &pre_oid, false).unwrap();
    layr_ok(&home, Some(&main_dir), &["close", "post-ref-set", "--force"]);
    assert_eq!(
        repo.get_ref("main", "refs/heads/post-ref-set").unwrap().map(|r| r.target_oid),
        Some(pre_oid),
        "closing an unsnapped implicit-ref line must not delete a DB ref created via ref_set after registration"
    );

    // 8. Name reuse across generations: closing gen-2 must not prune a sibling ref repointed back to gen-1's OID.
    layr_ok(&home, Some(&main_dir), &["fork", "reused"]);
    let reused_dir = home.join("projects/repo/lines/reused");
    fs::write(reused_dir.join("g1.txt"), "g1\n").unwrap();
    layr_ok(&home, Some(&reused_dir), &["snap", "-m", "gen1"]);
    let gen1_oid = String::from_utf8_lossy(
        &Command::new("git").current_dir(&reused_dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
    ).trim().to_string();
    layr_ok(&home, Some(&main_dir), &["close", "reused", "--force"]);
    layr_ok(&home, Some(&main_dir), &["fork", "reused"]);
    fs::write(reused_dir.join("g2.txt"), "g2\n").unwrap();
    layr_ok(&home, Some(&reused_dir), &["snap", "-m", "gen2"]);
    assert!(Command::new("git").current_dir(&main_dir).args(["update-ref", "refs/heads/reused", &gen1_oid]).status().unwrap().success());
    layr_ok(&home, Some(&main_dir), &["close", "reused", "--force"]);
    let kept_g1 = Command::new("git").current_dir(&main_dir).args(["rev-parse", "refs/heads/reused"]).output().unwrap();
    assert!(kept_g1.status.success() && String::from_utf8_lossy(&kept_g1.stdout).trim() == gen1_oid, "gen-1 OID repointed in native Git must survive gen-2 close");

    // 9. Quoted branch name (`a"b`) lagging mirror is still pruned on close despite JSON escaping.
    layr_ok(&home, Some(&main_dir), &["fork", r#"a"b"#]);
    let quoted_dir = home.join(r#"projects/repo/lines/a"b"#);
    fs::write(main_dir.join("m5.txt"), "m5\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "mirror quoted"]);
    assert!(has_ref(&main_dir, r#"refs/heads/a"b"#));
    fs::write(quoted_dir.join("q.txt"), "q\n").unwrap();
    layr_ok(&home, Some(&quoted_dir), &["snap", "-m", "quoted ahead"]);
    layr_ok(&home, Some(&main_dir), &["close", r#"a"b"#, "--force"]);
    assert!(!has_ref(&main_dir, r#"refs/heads/a"b"#), "quoted branch lagging mirror must be pruned on close");

    // 10. `land --close` preserves both an independent native Git commit and a linked worktree branch in `main/.git`.
    layr_ok(&home, Some(&main_dir), &["fork", "land-native"]);
    let ln_dir = home.join("projects/repo/lines/land-native");
    fs::write(ln_dir.join("ln.txt"), "ln\n").unwrap();
    layr_ok(&home, Some(&ln_dir), &["snap", "-m", "land native"]);
    assert!(Command::new("git").current_dir(&main_dir).args(["update-ref", "refs/heads/land-native", &native_oid]).status().unwrap().success());
    layr_ok(&home, Some(&ln_dir), &["land", "--close"]);
    let kept_ln = Command::new("git").current_dir(&main_dir).args(["rev-parse", "refs/heads/land-native"]).output().unwrap();
    assert!(kept_ln.status.success() && String::from_utf8_lossy(&kept_ln.stdout).trim() == native_oid, "land --close must preserve independent native branch");

    layr_ok(&home, Some(&main_dir), &["fork", "land-wt"]);
    let lwt_dir = home.join("projects/repo/lines/land-wt");
    fs::write(main_dir.join("m6.txt"), "m6\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "mirror land-wt"]);
    let wt_land = home.join("linked-wt-land");
    assert!(Command::new("git").current_dir(&main_dir).args(["worktree", "add", wt_land.to_str().unwrap(), "land-wt"]).status().unwrap().success());
    fs::write(lwt_dir.join("lwt.txt"), "lwt\n").unwrap();
    layr_ok(&home, Some(&lwt_dir), &["snap", "-m", "land wt"]);
    layr_ok(&home, Some(&lwt_dir), &["land", "--close"]);
    assert!(has_ref(&main_dir, "refs/heads/land-wt"), "land --close must preserve branch checked out in linked Git worktree");
    let _ = Command::new("git").current_dir(&main_dir).args(["worktree", "remove", "--force", wt_land.to_str().unwrap()]).status();

    // 11. Undo after a sibling mirrored the undone snap rewinds the sibling's ref so subsequent close prunes it cleanly.
    layr_ok(&home, Some(&main_dir), &["fork", "undo-sib"]);
    let us_dir = home.join("projects/repo/lines/undo-sib");
    fs::write(us_dir.join("u1.txt"), "u1\n").unwrap();
    layr_ok(&home, Some(&us_dir), &["snap", "-m", "u1"]);
    let u1_oid = String::from_utf8_lossy(
        &Command::new("git").current_dir(&us_dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
    ).trim().to_string();
    fs::write(us_dir.join("u2.txt"), "u2\n").unwrap();
    layr_ok(&home, Some(&us_dir), &["snap", "-m", "u2"]);
    let u2_oid = String::from_utf8_lossy(
        &Command::new("git").current_dir(&us_dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
    ).trim().to_string();
    // Refresh `sib` mirror so `sib/.git/refs/heads/undo-sib` points at `u2` without adding an op_log entry.
    repo.refresh_line_git("sib").unwrap();
    let sib_before_undo = String::from_utf8_lossy(
        &Command::new("git").current_dir(&sib_dir).args(["rev-parse", "refs/heads/undo-sib"]).output().unwrap().stdout,
    ).trim().to_string();
    assert_eq!(sib_before_undo, u2_oid, "sibling mirror should point at u2 before undo");
    layr_ok(&home, Some(&us_dir), &["undo"]);
    let sib_after_undo = String::from_utf8_lossy(
        &Command::new("git").current_dir(&sib_dir).args(["rev-parse", "refs/heads/undo-sib"]).output().unwrap().stdout,
    ).trim().to_string();
    assert_eq!(sib_after_undo, u1_oid, "undo must rewind sibling mirror from undone snap back to u1");
    layr_ok(&home, Some(&main_dir), &["close", "undo-sib", "--force"]);
    assert!(!has_ref(&sib_dir, "refs/heads/undo-sib"), "close after undo must prune rewound sibling mirror");

    // 12. Undoing the very first snap on `main` (transition to unborn HEAD) removes `.git/refs/heads/main`.
    let unborn_home = tmp_dir("unborn-undo");
    layr_ok(&unborn_home, None, &["init", "solo"]);
    let solo_main = unborn_home.join("projects/solo/lines/main");
    fs::write(solo_main.join("first.txt"), "first\n").unwrap();
    layr_ok(&unborn_home, Some(&solo_main), &["snap", "-m", "first snap"]);
    assert!(has_ref(&solo_main, "refs/heads/main"));
    layr_ok(&unborn_home, Some(&solo_main), &["undo"]);
    assert!(!has_ref(&solo_main, "refs/heads/main"), "undo to unborn HEAD must remove refs/heads/main");
    let _ = fs::remove_dir_all(&unborn_home);

    let _ = fs::remove_dir_all(&home);
}

fn walkdir_find(dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = walkdir_find(&path, name) { return Some(found); }
        } else if path.file_name().is_some_and(|n| n == name) {
            return Some(path);
        }
    }
    None
}
