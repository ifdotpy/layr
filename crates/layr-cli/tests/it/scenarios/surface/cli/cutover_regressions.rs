use std::fs;
use std::process::Command;
use crate::support::{layr_ok, run_layr};

#[test]
fn cli_regression_attar_164_cutover_defects() {
    let home = std::env::temp_dir().join(format!(
        "layr2-cli-164-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    ));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();

    layr_ok(&home, None, &["init", "proj"]);
    let main_dir = home.join("projects/proj/lines/main");
    fs::write(main_dir.join(".gitignore"), "build/\n").unwrap();
    fs::write(main_dir.join("app.txt"), "v1\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["commit", "-m", "base"]);

    // 1. Defect #5 + #2: `config set check.fast` MUST be found by `layr run --check fast` AND
    //    enforced automatically by direct `layr merge` into protected `main`!
    layr_ok(&home, Some(&main_dir), &["config", "set", "check.fast", "test -f ok.flag"]);
    layr_ok(&home, Some(&main_dir), &["protect", "main", "--require", "fast"]);
    let prot_list = layr_ok(&home, Some(&main_dir), &["protect"]);
    assert!(prot_list.contains("main") && prot_list.contains("fast"), "protect list: {prot_list}");
    let prot_cfg = layr_ok(&home, Some(&main_dir), &["config", "get", "protect.main"]);
    assert!(prot_cfg.contains("fast"), "config get protect.main: {prot_cfg}");

    // Run `--check fast` on base (no ok.flag) -> MUST find check.fast and exit non-zero (NOT "not defined"!)
    let run_fail = run_layr(&home, Some(&main_dir), &["run", "--check", "fast", "@"]);
    assert!(!run_fail.status.success(), "check.fast should fail without ok.flag");
    let run_fail_err = String::from_utf8_lossy(&run_fail.stderr);
    assert!(
        !run_fail_err.contains("not defined"),
        "layr run --check fast must see check.fast from project config! stderr={run_fail_err}"
    );

    // Feature line WITHOUT ok.flag -> direct `layr merge feat-bad` into protected `main` MUST FAIL and NOT move main!
    let base_sha = layr_ok(&home, Some(&main_dir), &["rev-parse", "@"])
        .trim()
        .to_string();
    layr_ok(&home, Some(&main_dir), &["line", "new", "feat-bad"]);
    let bad_dir = home.join("projects/proj/lines/feat-bad");
    fs::write(bad_dir.join("app.txt"), "bad\n").unwrap();
    layr_ok(&home, Some(&bad_dir), &["commit", "-m", "bad change"]);
    let merge_bad = run_layr(&home, Some(&main_dir), &["merge", "feat-bad"]);
    assert!(!merge_bad.status.success(), "protected main MUST refuse direct merge when check.fast fails");
    let main_after_bad = layr_ok(&home, Some(&main_dir), &["rev-parse", "@"])
        .trim()
        .to_string();
    assert_eq!(main_after_bad, base_sha, "protected main MUST NOT advance on failed check");

    // Feature line WITH ok.flag + ignored build/ artifact in main -> direct `layr merge feat-good` MUST PASS and preserve build/!
    fs::create_dir_all(main_dir.join("build")).unwrap();
    fs::write(main_dir.join("build/out.bin"), b"precious-build").unwrap();
    layr_ok(&home, Some(&main_dir), &["line", "new", "feat-good"]);
    let good_dir = home.join("projects/proj/lines/feat-good");
    fs::write(good_dir.join("ok.flag"), "ok\n").unwrap();
    fs::write(good_dir.join("app.txt"), "good\n").unwrap();
    layr_ok(&home, Some(&good_dir), &["commit", "-m", "good change"]);
    layr_ok(&home, Some(&main_dir), &["merge", "feat-good"]);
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
    layr_ok(&home, Some(&main_dir), &["remote", "add", "github", bare.to_str().unwrap()]);
    layr_ok(&home, Some(&main_dir), &["push", "github"]);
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

    // 4. Queue run dirty-workspace safety (exact repro from attar#164 follow-up on v2.0.4):
    //    (a) Unrelated unsaved edit in `main` MUST survive `layr queue run` untouched + stay in `status`.
    //    (b) Colliding unsaved edit in `main` MUST fail loudly without advancing `main` or losing the edit!
    layr_ok(&home, None, &["init", "qsafe"]);
    let qmain = home.join("projects/qsafe/lines/main");
    fs::write(qmain.join("file"), "incoming\n").unwrap();
    layr_ok(&home, Some(&qmain), &["commit", "-m", "commit incoming"]);

    // Topic line modifying only `feature`
    layr_ok(&home, Some(&qmain), &["line", "new", "topic-a"]);
    let qtopic_a = home.join("projects/qsafe/lines/topic-a");
    fs::write(qtopic_a.join("feature"), "feat-v1\n").unwrap();
    layr_ok(&home, Some(&qtopic_a), &["commit", "-m", "add feature"]);
    layr_ok(&home, Some(&qtopic_a), &["merge", "main"]);
    layr_ok(&home, Some(&qtopic_a), &["merge", "@", "--queue"]);

    // Operator writes unsaved edit to UNRELATED `main/file`
    fs::write(qmain.join("file"), "unsaved operator edit\n").unwrap();
    let qrun_ok = layr_ok(&home, Some(&qmain), &["queue", "run"]);
    assert!(qrun_ok.contains("[MERGED]"), "expected [MERGED], got: {qrun_ok}");
    assert_eq!(fs::read_to_string(qmain.join("feature")).unwrap(), "feat-v1\n");
    assert_eq!(
        fs::read_to_string(qmain.join("file")).unwrap(),
        "unsaved operator edit\n",
        "queue run MUST preserve unrelated unsaved edits in main!"
    );
    let qstatus = layr_ok(&home, Some(&qmain), &["status"]);
    assert!(qstatus.contains("file"), "unrelated dirty edit must remain visible in status: {qstatus}");

    // Now test COLLIDING unsaved edit on `feature`: queue run MUST refuse cleanly and keep edit!
    let sha_before_collide = layr_ok(&home, Some(&qmain), &["rev-parse", "@"])
        .trim()
        .to_string();
    layr_ok(&home, Some(&qmain), &["line", "new", "topic-b"]);
    let qtopic_b = home.join("projects/qsafe/lines/topic-b");
    fs::write(qtopic_b.join("feature"), "feat-v2\n").unwrap();
    layr_ok(&home, Some(&qtopic_b), &["commit", "-m", "update feature"]);
    layr_ok(&home, Some(&qtopic_b), &["merge", "@", "--queue"]);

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
        layr_ok(&home, Some(&qmain), &["rev-parse", "@"]).trim(),
        sha_before_collide,
        "refs/heads/main MUST NOT advance when queue run refuses colliding dirty workspace!"
    );

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&bare);
}
