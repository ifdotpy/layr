use std::fs;
use std::process::Command;
use crate::support::{assert_ok, run_layr};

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
