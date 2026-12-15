use std::fs;
use crate::support::{assert_ok, run_layr, tmp_dir};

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
