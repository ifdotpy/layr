use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use crate::support::{assert_ok, layr_bin, run_layr, tmp_dir};

#[test]
fn e2e_commit_author_config_and_git_branch_push() {
    let home = tmp_dir("author-branch");
    let layr = |cwd: &Path, args: &[&str]| -> Output {
        Command::new(layr_bin())
            .arg("--home")
            .arg(&home)
            .args(args)
            .current_dir(cwd)
            .env_remove("LAYR_AUTHOR_NAME")
            .env_remove("LAYR_AUTHOR_EMAIL")
            .output()
            .expect("spawn layr")
    };
    let git_out = |git_dir: &Path, args: &[&str]| -> String {
        let out = Command::new("git").arg("--git-dir").arg(git_dir).args(args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    assert_ok(&layr(&main_dir, &["config", "set", "user.name", "Test Author"]), "set user.name");
    assert_ok(&layr(&main_dir, &["config", "set", "user.email", "author@example.com"]), "set user.email");
    assert!(!layr(&main_dir, &["config", "set", "user.email", "not-an-email"]).status.success());
    let got = assert_ok(&layr(&main_dir, &["config", "get", "user.email"]), "get user.email");
    assert_eq!(got.trim(), "author@example.com");

    fs::write(main_dir.join("app.txt"), "v1\n").unwrap();
    assert_ok(&layr(&main_dir, &["snap", "-m", "init"]), "snap init");

    let bare = tmp_dir("author-branch-bare");
    assert!(Command::new("git").args(["init", "--bare", "-q", bare.to_str().unwrap()]).status().unwrap().success());
    assert_ok(&layr(&main_dir, &["remote", "add", "github", bare.to_str().unwrap()]), "remote add");

    assert_ok(&layr(&main_dir, &["line", "new", "feat-x", "--from", "main"]), "line new");
    let feat_dir = home.join("projects/app/lines/feat-x");
    fs::write(feat_dir.join("app.txt"), "v2\n").unwrap();
    assert_ok(&layr(&feat_dir, &["snap", "-m", "feat: v2"]), "snap feat");
    let head = assert_ok(&layr(&feat_dir, &["rev-parse", "@"]), "rev-parse").trim().to_string();

    // 1. `--branch` publishes the line head to that branch only; remote main stays absent.
    assert_ok(&layr(&feat_dir, &["push", "github", "--branch", "feat-x"]), "push branch");
    assert_eq!(git_out(&bare, &["rev-parse", "refs/heads/feat-x"]), head);
    assert!(git_out(&bare, &["for-each-ref", "--format=%(refname)", "refs/heads/main"]).is_empty());
    // 2. New commits carry the configured author, not the peer identity.
    assert_eq!(
        git_out(&bare, &["log", "-1", "--format=%an <%ae>", "refs/heads/feat-x"]),
        "Test Author <author@example.com>"
    );
    // 3. The default branch is refused.
    assert!(!layr(&feat_dir, &["push", "github", "--branch", "main"]).status.success());

    // 4. A rewritten head needs --force; with it the branch moves and reads back.
    fs::write(feat_dir.join("app.txt"), "v2b\n").unwrap();
    assert_ok(&layr(&feat_dir, &["snap", "--amend", "-m", "feat: v2b"]), "amend");
    let head2 = assert_ok(&layr(&feat_dir, &["rev-parse", "@"]), "rev-parse 2").trim().to_string();
    assert_ne!(head, head2);
    assert!(!layr(&feat_dir, &["push", "github", "--branch", "feat-x"]).status.success());
    assert_eq!(git_out(&bare, &["rev-parse", "refs/heads/feat-x"]), head);
    assert_ok(&layr(&feat_dir, &["push", "github", "--branch", "feat-x", "--force"]), "force push");
    assert_eq!(git_out(&bare, &["rev-parse", "refs/heads/feat-x"]), head2);

    let _ = fs::remove_dir_all(&bare);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn e2e_line_git_config_shows_project_remotes_and_git_origin() {
    let home = tmp_dir("git-origin");
    let git = |dir: &Path, args: &[&str]| -> (bool, String) {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("app.txt"), "v1\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "init"]), "snap");
    assert_eq!(git(&main_dir, &["remote", "-v"]).1, "");

    // A project git remote reaches every line folder at once; peer and global remotes do not.
    assert_ok(&run_layr(&home, Some(&main_dir), &["trust", "remote", "add", "--local", "origin", "git@github.com:org/app.git"]), "add origin");
    assert_ok(&run_layr(&home, Some(&main_dir), &["trust", "remote", "add", "--local", "studio", "peer://127.0.0.1:7421"]), "add peer");
    assert_ok(&run_layr(&home, Some(&main_dir), &["trust", "remote", "add", "shared", "git@github.com:org/other.git"]), "add global");
    assert_eq!(
        git(&main_dir, &["remote", "-v"]).1,
        "origin\tgit@github.com:org/app.git (fetch)\norigin\tlayr-push-disabled://use-layr-push (push)"
    );
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "feat"]), "line new");
    let feat_dir = home.join("projects/app/lines/feat");
    assert_eq!(git(&feat_dir, &["remote", "get-url", "origin"]).1, "git@github.com:org/app.git");
    assert!(!git(&feat_dir, &["push", "origin", "HEAD:refs/heads/x"]).0, "plain git push must fail");

    // `git.origin` is validated, wins over the `origin` remote, and an empty value removes it.
    assert!(!run_layr(&home, Some(&main_dir), &["sys", "config", "get", "git.origin"]).status.success());
    for bad in ["https://u:pw@github.com/org/app.git", "/srv/app.git", "https://h/a b.git"] {
        assert!(!run_layr(&home, Some(&main_dir), &["sys", "config", "set", "git.origin", bad]).status.success(), "{bad}");
    }
    let set = assert_ok(&run_layr(&home, Some(&main_dir), &["sys", "config", "set", "git.origin", "https://github.com/org/app.git"]), "set git.origin");
    assert!(set.contains("feat") && set.contains("main"), "{set}");
    let got = assert_ok(&run_layr(&home, Some(&feat_dir), &["sys", "config", "get", "git.origin"]), "get git.origin");
    assert_eq!(got.trim(), "https://github.com/org/app.git");
    for dir in [&main_dir, &feat_dir] {
        assert_eq!(git(dir, &["remote", "get-url", "origin"]).1, "https://github.com/org/app.git");
    }
    assert_ok(&run_layr(&home, Some(&main_dir), &["sys", "config", "set", "git.origin", ""]), "unset git.origin");
    assert_eq!(git(&feat_dir, &["remote", "get-url", "origin"]).1, "git@github.com:org/app.git");
    assert_ok(&run_layr(&home, Some(&main_dir), &["trust", "remote", "remove", "--local", "origin"]), "remove origin");
    assert_eq!(git(&feat_dir, &["remote", "-v"]).1, "");
    assert_eq!(git(&feat_dir, &["config", "core.checkStat"]).1, "minimal");
    let _ = fs::remove_dir_all(&home);
}
