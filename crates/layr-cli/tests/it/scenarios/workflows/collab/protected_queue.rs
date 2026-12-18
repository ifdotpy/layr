use std::fs;
use std::process::Command;
use crate::support::{layr_ok, run_layr, tmp_dir};

#[test]
fn e2e_expected_target_oid_for_protected_merge_queue_and_git_push() {
    let home = tmp_dir("expect-cas");
    let bare = tmp_dir("expect-cas-bare");
    assert!(Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());

    layr_ok(&home, None, &["init", "app"]);
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("base.txt"), "v1\n").unwrap();
    fs::write(
        main_dir.join("layr.toml"),
        "[checks.ok]\ncommand = \"true\"\n",
    )
    .unwrap();
    layr_ok(&home, Some(&main_dir), &["commit", "-m", "base v1"]);
    let base_b = layr_ok(&home, Some(&main_dir), &["rev-parse", "@"])
        .trim()
        .to_string();

    // Protect main with check `ok`
    layr_ok(&home, Some(&main_dir), &["protect", "refs/heads/main", "--require", "ok"]);

    // Push base B to bare Git remote
    layr_ok(&home, Some(&main_dir), &["remote", "add", "origin", bare.to_str().unwrap(), "--local"]);
    layr_ok(&home, Some(&main_dir), &["push", "origin"]);

    // Create two feature lines off base B
    layr_ok(&home, Some(&main_dir), &["line", "new", "feat1", "--from", &base_b]);
    let feat1_dir = home.join("projects/app/lines/feat1");
    fs::write(feat1_dir.join("f1.txt"), "one\n").unwrap();
    layr_ok(&home, Some(&feat1_dir), &["commit", "-m", "feat1"]);
    let feat1_oid = layr_ok(&home, Some(&feat1_dir), &["rev-parse", "@"])
        .trim()
        .to_string();

    layr_ok(&home, Some(&main_dir), &["line", "new", "feat2", "--from", &base_b]);
    let feat2_dir = home.join("projects/app/lines/feat2");
    fs::write(feat2_dir.join("f2.txt"), "two\n").unwrap();
    layr_ok(&home, Some(&feat2_dir), &["commit", "-m", "feat2"]);
    let feat2_oid = layr_ok(&home, Some(&feat2_dir), &["rev-parse", "@"])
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
    let cur_main = layr_ok(&home, Some(&main_dir), &["rev-parse", "@"])
        .trim()
        .to_string();
    assert_eq!(cur_main, base_b, "main must remain untouched after --expect mismatch");

    // 2. Direct protected merge with MATCHING --expect succeeds and prints full candidate OID!
    let ok_merge = layr_ok(&home, Some(&main_dir), &["merge", &feat1_oid, "--expect", &base_b]);
    assert!(
        ok_merge.contains(&feat1_oid),
        "expected full installed candidate OID {feat1_oid} in output, got: {ok_merge}"
    );
    let main_after_m1 = layr_ok(&home, Some(&main_dir), &["rev-parse", "@"])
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
    let ok_push = layr_ok(&home, Some(&main_dir), &["push", "origin", "--expect", &base_b]);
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
    layr_ok(&home, Some(&main_dir), &["merge", &feat2_oid, "--queue", "--expect", &base_b, "--title", "stale queue"]);
    let q_out = layr_ok(&home, Some(&main_dir), &["queue", "run"]);
    assert!(q_out.contains("BLOCKED"), "expected stale queued change to be BLOCKED, got: {q_out}");
    assert_eq!(
        layr_ok(&home, Some(&main_dir), &["rev-parse", "@"]).trim(),
        feat1_oid
    );

    // 7. Queued change with matching --expect feat1_oid merges atomically!
    layr_ok(&home,
            Some(&main_dir),
            &["merge", &feat2_oid, "--queue", "--expect", &feat1_oid, "--title", "fresh queue"],);
    let q_out2 = layr_ok(&home, Some(&main_dir), &["queue", "run"]);
    assert!(q_out2.contains("MERGED"), "expected fresh queued change to be MERGED, got: {q_out2}");
    let main_after_q = layr_ok(&home, Some(&main_dir), &["rev-parse", "@"])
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
    layr_ok(&home, Some(&main_dir), &["protect", "refs/heads/main", "--require", "race"]);
    layr_ok(&home, Some(&main_dir), &["line", "new", "feat3", "--from", &main_after_q]);
    let feat3_dir = home.join("projects/app/lines/feat3");
    fs::write(feat3_dir.join("f3.txt"), "three\n").unwrap();
    layr_ok(&home, Some(&feat3_dir), &["commit", "-m", "feat3 race"]);
    let feat3_oid = layr_ok(&home, Some(&feat3_dir), &["rev-parse", "@"])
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
        layr_ok(h, None, &["init", "app"]);
        let m = h.join("projects/app/lines/main");
        layr_ok(h, Some(&m), &["remote", "add", "origin", bare.to_str().unwrap(), "--local"]);
        layr_ok(h, Some(&m), &["pull", "origin"]);
        fs::write(m.join(fname), content).unwrap();
        layr_ok(h, Some(&m), &["commit", "-m", fname]);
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
