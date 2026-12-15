use std::fs;
use std::path::Path;
use crate::support::{layr_ok, run_layr, tmp_dir};

/// #496: `--amend` (also as `layr commit --amend`) refuses with exit 2 when the head is
/// already held by the line's target, a remote ref, or another line. Amending a commit that
/// only this line holds still works, including a conflict fix after a cherry-pick.
#[test]
fn amend_refuses_to_rewrite_held_history() {
    let home = tmp_dir("amend-held");
    layr_ok(&home, None, &["init", "app"]);
    let lines = home.join("projects/app/lines");
    let main_dir = lines.join("main");
    fs::write(main_dir.join("a.txt"), "base\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "base"]);
    let new_line = |name: &str| {
        layr_ok(&home, Some(&main_dir), &["line", "new", name, "--from", "main"]);
        let dir = lines.join(name);
        fs::write(dir.join(format!("{name}.txt")), format!("{name}\n")).unwrap();
        layr_ok(&home, Some(&dir), &["snap", "-m", name]);
        dir
    };
    let head = |dir: &Path| layr_ok(&home, Some(dir), &["git", "rev-parse", "@"]).trim().to_string();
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
    layr_ok(&home, Some(&fa), &["land"]);
    refused(&fa, &["snap", "--amend", "-m", "x"], "ref refs/heads/main");
    // (b) a remote ref holds the head; `layr commit --amend` is the same command.
    let fb = new_line("fb");
    let fb_head = head(&fb);
    layr_ok(&home, Some(&fb), &["git", "ref", "set", "refs/remotes/origin/review", &fb_head]);
    refused(&fb, &["commit", "--amend", "-m", "x"], "ref refs/remotes/origin/review");
    // The remote copy of the line's own branch is guarded by `push --force` instead.
    let fo = new_line("fo");
    let fo_head = head(&fo);
    layr_ok(&home, Some(&fo), &["git", "ref", "set", "refs/remotes/origin/fo", &fo_head]);
    layr_ok(&home, Some(&fo), &["snap", "--amend", "-m", "fo amended"]);
    // The exception covers only that ref: a second remote ref on the commit still holds it.
    let fo_head = head(&fo);
    layr_ok(&home, Some(&fo), &["git", "ref", "set", "refs/remotes/origin/fo", &fo_head]);
    layr_ok(&home, Some(&fo), &["git", "ref", "set", "refs/remotes/upstream/review2", &fo_head]);
    refused(&fo, &["snap", "--amend", "-m", "fo again"], "ref refs/remotes/upstream/review2");
    // (c) another line was forked from the head.
    let fc = new_line("fc");
    layr_ok(&home, Some(&fc), &["line", "new", "child", "--from", "fc"]);
    refused(&fc, &["snap", "--amend", "-m", "x"], "child");
    // (d) the main line head is held by a line landed into it.
    refused(&main_dir, &["snap", "--amend", "-m", "x"], "refs/heads/fa");

    // Allowed: fold a conflict fix into a fresh cherry-pick on a line nothing else holds.
    let src = new_line("src");
    fs::write(src.join("a.txt"), "src\n").unwrap();
    layr_ok(&home, Some(&src), &["snap", "-m", "src edits a"]);
    let src_head = head(&src);
    let pv = new_line("pv");
    fs::write(pv.join("a.txt"), "pv\n").unwrap();
    layr_ok(&home, Some(&pv), &["snap", "-m", "pv edits a"]);
    layr_ok(&home, Some(&pv), &["git", "cherry-pick", &src_head, "--no-stop-on-conflicts"]);
    let picked = head(&pv);
    fs::write(pv.join("a.txt"), "resolved\n").unwrap();
    layr_ok(&home, Some(&pv), &["snap", "--amend", "-m", "pick src, resolved"]);
    assert_ne!(head(&pv), picked);
    assert_eq!(head(&src), src_head, "the source line is untouched");

    // `layr git commit` names the real command and exits 2; `commit` is listed in --help.
    let out = run_layr(&home, Some(&pv), &["git", "commit", "--amend", "-m", "x"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("use `layr snap -m"), "{out:?}");
    let help = layr_ok(&home, None, &["--help"]);
    assert!(help.lines().any(|l| l.trim_start().starts_with("snap") && l.contains("[alias: commit]")), "{help}");
    let _ = fs::remove_dir_all(&home);
}
