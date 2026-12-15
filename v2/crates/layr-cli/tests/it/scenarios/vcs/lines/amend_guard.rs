use std::fs;
use std::path::Path;
use crate::support::{assert_ok, run_layr, tmp_dir};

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
    let _ = fs::remove_dir_all(&home);
}
