use std::fs;
use std::process::Command;
use crate::support::{assert_ok, layr_bin, run_layr, tmp_dir};

#[test]
fn e2e_native_line_and_run_expose_dot_git_and_index() {
    let home = tmp_dir("dotgit-run");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init app");
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("hello.txt"), "hello world\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["commit", "-m", "init"]), "commit");
    let _head1 = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "rev-parse")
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
    assert_ok(&run_layr(&home, Some(&main_dir), &["commit", "-m", "edit hello"]), "commit 2");
    let head = assert_ok(&run_layr(&home, Some(&main_dir), &["rev-parse", "@"]), "rev-parse 2")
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
    let run_out = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &["run", "@", "--", "sh", "-c", "git rev-parse HEAD && git ls-files"],
        ),
        "layr run git parity",
    );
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
    assert_ok(&run_layr(&home, Some(&main_dir), &["commit", "-m", "add npm cache"]), "commit layr.toml");
    let link_out = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &["run", "@", "--", "sh", "-c", "readlink app/node_modules"],
        ),
        "layr run npm cache leaf name",
    );
    assert!(
        link_out.trim().ends_with("/npm_react_host/node_modules"),
        "expected managed npm cache symlink to end in /npm_react_host/node_modules, got: {link_out}"
    );

    let _ = fs::remove_dir_all(&home);
}

#[test]
fn e2e_git_index_sync_fails_closed_on_git_error() {
    let home = tmp_dir("git-fail-closed");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init app");
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("a.txt"), "v1\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["commit", "-m", "v1"]), "commit v1");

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
