use std::fs;
use std::path::Path;
use std::process::Output;
use crate::support::{assert_ok, run_layr, tmp_dir};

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
    let _ = fs::remove_dir_all(&home);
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
    let _ = fs::remove_dir_all(&home);
}
