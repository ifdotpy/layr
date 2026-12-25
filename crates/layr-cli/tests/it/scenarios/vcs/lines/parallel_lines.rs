use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use crate::support::{assert_ok, layr_bin, run_layr, tmp_dir};

/// Snaps on many lines, and `land`, `push` and `close` ref fan-out, finish while a sibling line stays locked; its refs catch up on release.
#[test]
fn parallel_lines_never_wait_for_a_busy_sibling() -> anyhow::Result<()> {
    const N: usize = 6;
    let root = tmp_dir("parallel-lines");
    let home = root.join("home");
    let repo = layr_core::Repo::init(&home, "app")?;
    let lines = repo.project_dir.join("lines");
    let main = lines.join("main");
    let busy = lines.join("busy");
    let bare = home.join("origin.git");
    let git = |dir: &Path, args: &[&str]| {
        assert_ok(&Command::new("git").current_dir(dir).args(args).output().unwrap(), args[0]).trim().to_owned()
    };
    let has_ref = |dir: &Path, name: &str| Command::new("git").current_dir(dir)
        .args(["show-ref", "--verify", "--quiet", name]).status().unwrap().success();
    let cli = |dir: &Path, args: &[&str]| assert_ok(&run_layr(&home, Some(dir), args), args[0]).trim().to_owned();
    git(&home, &["init", "--bare", bare.to_str().unwrap()]);
    cli(&main, &["trust", "remote", "add", "origin", bare.to_str().unwrap()]);
    for i in 0..50 { fs::write(main.join(format!("f{i}.txt")), format!("file {i}\n"))?; }
    cli(&main, &["snap", "-m", "initial"]);
    let old = git(&main, &["rev-parse", "HEAD"]);
    for i in 0..N { cli(&main, &["fork", &format!("l{i}")]); }
    cli(&main, &["fork", "doomed"]);
    cli(&main, &["fork", "busy"]);
    assert!(has_ref(&busy, "refs/heads/doomed"));
    for i in 0..N {
        let dir = lines.join(format!("l{i}"));
        fs::write(dir.join("own.txt"), format!("line {i}\n"))?;
        fs::write(dir.join("f0.txt"), format!("edited by l{i}\n"))?;
    }

    // Stand-in for a long snap or land on line `busy`.
    let held = repo.lock_line_workspace("busy")?;
    let spawn = |dir: &Path, args: &[&str]| -> Child {
        Command::new(layr_bin()).current_dir(dir).arg("--home").arg(&home).args(args)
            .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    };
    let finish = |children: Vec<(String, Child)>| {
        let deadline = Instant::now() + Duration::from_secs(60);
        for (what, mut child) in children {
            while child.try_wait().unwrap().is_none() {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    panic!("`{what}` waited for the busy sibling line");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let out = child.wait_with_output().unwrap();
            assert_ok(&out, &what);
        }
    };
    finish((0..N).map(|i| {
        let msg = format!("snap l{i}");
        (msg.clone(), spawn(&lines.join(format!("l{i}")), &["snap", "-m", &msg]))
    }).collect());
    finish(vec![("land".into(), spawn(&lines.join("l0"), &["land", "-m", "land l0"]))]);
    let landed = git(&main, &["rev-parse", "refs/heads/main"]);
    assert_ne!(landed, old);
    finish(vec![
        ("push".into(), spawn(&main, &["push", "origin"])),
        ("close".into(), spawn(&main, &["close", "doomed"])),
    ]);

    // No snap lost or mixed up between lines.
    for i in 0..N {
        let dir = lines.join(format!("l{i}"));
        assert_eq!(git(&dir, &["log", "-1", "--format=%s"]), format!("snap l{i}"));
        assert_eq!(git(&dir, &["show", "HEAD:own.txt"]), format!("line {i}"));
        assert_eq!(git(&dir, &["show", "HEAD:f0.txt"]), format!("edited by l{i}"));
        assert_eq!(git(&dir, &["rev-parse", "HEAD^"]), old);
    }
    // The busy line's Git mirror was not touched while it was locked.
    assert_eq!(git(&busy, &["rev-parse", "refs/heads/main"]), old);
    assert!(!has_ref(&busy, "refs/remotes/origin/main"));
    assert!(has_ref(&busy, "refs/heads/doomed"));
    // Releasing the lock applies the queued updates with the current values.
    drop(held);
    assert_eq!(git(&busy, &["rev-parse", "refs/heads/main"]), landed);
    assert_eq!(git(&busy, &["rev-parse", "refs/remotes/origin/main"]), landed);
    assert!(!has_ref(&busy, "refs/heads/doomed"));
    assert_eq!(git(&busy, &["rev-parse", "HEAD"]), old);
    Ok(())
}
