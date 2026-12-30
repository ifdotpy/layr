//! An aborted probe must never nominate a culprit.
// # ci: macos overlayfs
use std::fs;
use std::process::Command;

#[test]
fn bisect_aborts_like_git_on_failed_probes() {
    let home = std::env::temp_dir().join(format!("bisect-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo").unwrap();
    let root = home.join("projects/demo/lines/main");
    for i in 1..=3 {
        fs::write(root.join("input"), format!("{i}\n")).unwrap();
        repo.commit("main", layr_core::CommitOptions { message: format!("step {i}"), ..Default::default() }).unwrap();
    }
    let git = |args: &[&str]| {
        Command::new("git")
            .current_dir(&root)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", home.join("empty.gitconfig"))
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        Command::new(crate::support::layr_bin())
            .current_dir(&root)
            .arg("--home")
            .arg(&home)
            .args(["run", "--json"])
            .args(args)
            .output()
            .unwrap()
    };
    for (probe, code) in [
        ("exit 126", 126),
        ("./nonexistent-command", 127),
        ("exit 128", 128),
        #[cfg(unix)]
        ("kill -TERM $$", 143),
    ] {
        assert!(git(&["bisect", "start", "--first-parent", "--no-checkout", "HEAD", "HEAD~2"]).status.success());
        let reference = git(&["bisect", "run", "sh", "-c", probe]);
        assert!(git(&["bisect", "reset"]).status.success());
        assert!(!reference.status.success(), "{reference:?}");
        // Both a midpoint and the final endpoint must use the same exit classifier.
        for range in ["HEAD~2..HEAD", "HEAD^..HEAD"] {
            let out = run(&["--bisect", range, "--", "sh", "-c", probe]);
            assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains(&format!("exit {code}")), "{out:?}");
        }
        let job = run(&["--", "sh", "-c", probe]);
        assert_eq!(job.status.code(), Some(code));
    }
    let missing = run(&["--bisect", "HEAD~2..HEAD", "--", "./nonexistent-command"]);
    assert!(!missing.status.success() && missing.stdout.is_empty(), "{missing:?}");
    let same = run(&["--bisect", "HEAD..HEAD", "--", "false"]);
    assert!(!same.status.success() && same.stdout.is_empty(), "{same:?}");
    // An executable missing only in the newer tree is a real regression.
    let bad = run(&["--bisect", "HEAD~2..HEAD", "--", "sh", "-c", r#"[ "$(cat input)" = 1 ] || exit 127"#]);
    assert!(bad.status.success(), "{bad:?}");
    let result: serde_json::Value = serde_json::from_slice(&bad.stdout).unwrap();
    let expected = git(&["rev-parse", "HEAD^"]);
    assert_eq!(result["first_bad_oid"], String::from_utf8_lossy(&expected.stdout).trim());
    // Relative endpoints follow the caller's line even when main has diverged.
    let topic = repo.line_new("topic", Some("HEAD~2"), None).unwrap();
    fs::write(std::path::Path::new(&topic.path).join("input"), "topic\n").unwrap();
    let first = repo.commit("topic", layr_core::CommitOptions { message: "topic".into(), ..Default::default() }).unwrap();
    let out = Command::new(crate::support::layr_bin())
        .current_dir(&topic.path)
        .arg("--home")
        .arg(&home)
        .args(["run", "--json", "--bisect", "HEAD^..HEAD", "--", "grep", "-qx", "1", "input"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["first_bad_oid"], first[0].oid);
    for i in [4, 5] {
        fs::write(root.join("input"), format!("{i}\n")).unwrap();
        repo.commit("main", layr_core::CommitOptions { message: format!("step {i}"), ..Default::default() }).unwrap();
    }
    let probe = "grep -qx 3 input && exit 125; exit 127";
    let skipped = run(&["--bisect", "HEAD~4..HEAD", "--", "sh", "-c", probe]);
    assert!(!skipped.status.success() && skipped.stdout.is_empty(), "{skipped:?}");
    assert!(String::from_utf8_lossy(&skipped.stderr).contains("bisect aborted"));
    fs::remove_dir_all(&home).unwrap();
}
