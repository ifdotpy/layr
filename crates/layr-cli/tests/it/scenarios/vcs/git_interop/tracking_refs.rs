use crate::support::{assert_ok, layr_bin, layr_err, layr_ok, run_layr, tmp_dir};
use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn git_tracking_refs_follow_confirmed_branches_without_touching_workspaces() -> anyhow::Result<()> {
    let root = tmp_dir("tracking");
    let home = root.join("home");
    let repo = layr_core::Repo::init(&home, "app")?;
    let main = repo.project_dir.join("lines/main");
    let side = repo.project_dir.join("lines/side");
    let bare = home.join("origin.git");
    let git = |dir: &Path, args: &[&str]| {
        assert_ok(&Command::new("git").current_dir(dir).args(args).output().unwrap(), args[0]).trim().to_owned()
    };
    let cli = |args: &[&str]| assert_ok(&run_layr(&home, Some(&main), args), args[0]).trim().to_owned();
    git(&home, &["init", "--bare", bare.to_str().unwrap()]);
    cli(&["trust", "remote", "add", "origin", bare.to_str().unwrap()]);
    fs::write(main.join("file"), "first")?;
    cli(&["snap", "-m", "initial"]);
    let old = git(&main, &["rev-parse", "HEAD"]);
    cli(&["ref", "set", "refs/heads/main/nested", "@"]);
    cli(&["fork", "side"]);
    assert_eq!(git(&side, &["rev-parse", "refs/heads/main"]), old);
    fs::write(side.join("file"), "staged")?;
    git(&side, &["add", "file"]);
    fs::write(side.join("file"), "unstaged")?;
    let side_git = layr_core::resolve_line_git_dir(&side)?;
    let snapshot = || {
        [
            fs::read(side_git.join("index")).unwrap(),
            fs::read(side_git.join("HEAD")).unwrap(),
            fs::read(repo.common_git().join("config")).unwrap(),
            fs::read(side.join("file")).unwrap(),
        ]
    };
    let saved = snapshot();
    let local = "refs/heads/main";
    let side_main = || git(&side, &["rev-parse", local]);
    let check = |branch: &str, oid: &str| {
        let name = format!("refs/remotes/origin/{branch}");
        assert_eq!(git(&bare, &["rev-parse", &format!("refs/heads/{branch}")]), oid);
        assert_eq!(cli(&["rev-parse", &name]), oid);
        for dir in [&main, &side] {
            assert_eq!(git(dir, &["rev-parse", &name]), oid);
        }
        assert_eq!(snapshot(), saved);
        assert_eq!(git(&side, &["rev-parse", "HEAD"]), old);
    };
    cli(&["push", "origin"]);
    check("main", &old);
    git(&side, &["pack-refs", "--all"]);
    fs::write(main.join("file"), "second")?;
    cli(&["snap", "-m", "second"]);
    let new = git(&main, &["rev-parse", "HEAD"]);
    assert_eq!(side_main(), new);
    assert_eq!(cli(&["rev-parse", "refs/heads/main/nested"]), old);
    // A lagging remote cannot rewind the local main branch, even on a dirty line.
    layr_ok(&home, Some(&side), &["pull", "origin"]);
    assert_eq!(side_main(), new);
    assert_eq!(cli(&["rev-parse", "origin/main"]), old);
    assert!(!run_layr(&home, Some(&main), &["push", "origin", "--expect", &new]).status.success());
    check("main", &old);
    #[cfg(unix)]
    {
        use std::{os::unix::fs::PermissionsExt, thread::sleep, time::Duration};
        // Keep receive-pack busy after the CLI dies. A retry must queue behind Git.
        let hook = bare.join("hooks/pre-receive");
        fs::create_dir_all(hook.parent().unwrap())?;
        fs::write(
            &hook,
            "#!/bin/sh\ntouch waiting\ni=0\nwhile test ! -f release && test $i -lt 200; do sleep .05; i=$((i+1)); done\n",
        )?;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
        let mut push = Command::new(layr_bin()).current_dir(&main).arg("--home").arg(&home).args(["push", "origin"]).spawn()?;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !bare.join("waiting").exists() {
            assert!(std::time::Instant::now() < deadline && push.try_wait()?.is_none());
            sleep(Duration::from_millis(10));
        }
        push.kill()?;
        push.wait()?;
        let id = layr_objects::ObjectId::hash_bytes(b"refs/remotes/origin/main").to_hex();
        let lock = fs::File::open(repo.project_dir.join(format!("locks/tracking-{id}")))?;
        let result = lock.try_lock();
        fs::write(bare.join("release"), "")?;
        fs::remove_file(hook)?;
        assert!(matches!(result, Err(std::fs::TryLockError::WouldBlock)));
    }
    cli(&["push", "origin"]);
    check("main", &new);
    let name = "refs/remotes/origin/main";
    assert_eq!(cli(&["log", "origin/main"]), cli(&["log", name]));
    assert_eq!(cli(&["rev-parse", "origin/main~1"]), old);
    assert_eq!(cli(&["diff", "origin/main~1..@"]), cli(&["diff", &format!("{name}~1..@")]));
    let seq = repo.op_log(1)?[0].seq;
    for op in ["fetch", "pull", "push"] {
        git(&side, &["update-ref", name, &old]);
        git(&main, &["update-ref", "-d", name]);
        cli(&[op, "origin"]);
        assert_eq!(side_main(), new);
        check("main", &new);
        assert_eq!(repo.op_log(1)?[0].seq, seq);
    }
    cli(&["push", "origin", "--branch", "topic/nested"]);
    check("topic/nested", &new);
    layr_ok(&home, Some(&side), &["push", "origin", "--branch", "topic/nested", "--force"]);
    check("topic/nested", &old);
    check("main", &new);
    // A peer clone initializes HEAD before importing refs. A refresh must seed
    // missing tracking refs and repair stale ones, including after a home move.
    git(&main, &["update-ref", "-d", name]);
    repo.refresh_line_git("main")?;
    check("main", &new);
    git(&main, &["update-ref", name, &old]);
    let alt = repo.common_git().join("objects/info/alternates");
    fs::write(&alt, format!("{}/old/objects/git\n", root.display()))?;
    repo.refresh_line_git("main")?;
    cli(&["fetch", "origin"]);
    assert_eq!(fs::read_to_string(&alt)?.lines().next().unwrap(), repo.pool.git_objects_dir().to_str().unwrap());
    check("main", &new);
    // Two transports can finish while a sibling is committing. Both must reach it.
    let busy = repo.lock_line_workspace("side")?;
    let push =
        |b| Command::new(layr_bin()).current_dir(&main).arg("--home").arg(&home).args(["push", "origin", "--branch", b]).spawn();
    let mut a = push("a")?;
    let mut b = push("b")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while ["a", "b"].iter().any(|b| !repo.common_git().join("refs/remotes/origin").join(b).is_file()) {
        assert!(std::time::Instant::now() < deadline, "common.git tracking ref never updated");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    drop(busy);
    assert!(a.wait()?.success() && b.wait()?.success());
    check("a", &new);
    check("b", &new);

    #[cfg(unix)]
    {
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&home, &alias)?;
        git(&side, &["update-ref", name, &old]);
        layr_ok(&alias, Some(&main), &["--project", "app", "fetch", "origin"]);
        check("main", &new);
    }
    // A transport can finish between preparing a new workspace and publishing it.
    let (created, _) = repo.create_native_line("during", None, None, true, None, |_| {
        cli(&["push", "origin", "--branch", "during"]);
        Ok(())
    })?;
    assert_eq!(git(Path::new(&created.path), &["rev-parse", "origin/during"]), new);
    let native = git(
        &side,
        &["-c", "user.name=Local", "-c", "user.email=local@example.org", "commit-tree", "HEAD^{tree}", "-m", "local only"],
    );
    git(&side, &["update-ref", name, &native]);
    cli(&["fetch", "origin"]);
    repo.refresh_line_git("side")?;
    assert_eq!(git(&side, &["rev-parse", name]), native);
    git(&side, &["update-ref", name, &new]);

    // Offline Linux FUSE and macOS FSKit (attached) have a host Git directory but no mount.
    let attached = root.join("attached");
    let mut line = repo.line_new("external", Some(&old), Some(&attached))?;
    assert_eq!(git(&attached, &["rev-parse", name]), new);
    for (label, attached) in [("offline", false), ("volume", true)] {
        line.name = label.into();
        line.attached_ref = Some(format!("refs/heads/{label}"));
        line.is_attached = attached;
        line.path = root.join(label).to_string_lossy().into_owned();
        line.mount_kind = "fuse".into();
        line.storage_id = Some(layr_core::Repo::new_line_storage_id());
        let dg = repo.prepare_fuse_git(&line)?;
        repo.register_fuse_line(&line)?;
        git(&dg, &["update-ref", name, &old]);
        cli(&["fetch", "origin"]);
        assert_eq!(git(&dg, &["rev-parse", name]), new);
        assert_eq!(git(&dg, &["symbolic-ref", "HEAD"]), format!("refs/heads/{label}"));
        assert_eq!(git(&dg, &["rev-parse", local]), new);
        assert_eq!(git(&dg, &["rev-parse", "HEAD"]), old);
        assert!(!Path::new(&line.path).exists());
    }
    cli(&["trust", "remote", "add", "team/upstream", bare.to_str().unwrap()]);
    cli(&["push", "team/upstream"]);
    cli(&["fetch", "team/upstream"]);
    assert_eq!(cli(&["rev-parse", "team/upstream/main"]), new);
    fs::rename(&attached, root.join("moved"))?;
    git(&root, &["clone", "-b", "main", bare.to_str().unwrap(), "attached"]);
    cli(&["push", "origin", "--branch", "probe"]);
    let probe = "refs/remotes/origin/probe";
    assert!(!attached.join(".git").join(probe).exists());
    let dg = repo.line_git_dir(&line);
    assert_eq!(git(&dg, &["rev-parse", probe]), new);
    repo.undo()?;
    assert!(!repo.common_git().join(probe).exists());
    // A Git mirror may have a file/dir conflict until a stale ref is pruned.
    // It must not prevent creation of the line or unrelated refs.
    git(&bare, &["update-ref", "-d", "refs/heads/a"]);
    cli(&["push", "origin", "--branch", "a/sub"]);
    let after = repo.line_new("after", None, None)?;
    assert_eq!(git(Path::new(&after.path), &["rev-parse", name]), new);
    // `fetch` updates only the remote tracking ref; `refs/heads/main` stays untouched until `pull`.
    let upstream = git(
        &bare,
        &[
            "-c",
            "user.name=Remote",
            "-c",
            "user.email=remote@example.org",
            "commit-tree",
            "refs/heads/main^{tree}",
            "-p",
            local,
            "-m",
            "remote",
        ],
    );
    git(&bare, &["update-ref", local, &upstream]);
    cli(&["fetch", "origin"]);
    assert_eq!(cli(&["rev-parse", name]), upstream);
    assert_eq!(cli(&["rev-parse", local]), new);
    assert_eq!(git(Path::new(&after.path), &["rev-parse", name]), upstream);
    assert_eq!(git(Path::new(&after.path), &["rev-parse", local]), new);
    assert_eq!(git(&main, &["rev-parse", "HEAD"]), new);
    assert_eq!(side_main(), new);
    assert_eq!(snapshot(), saved);
    cli(&["pull", "origin"]);
    assert_eq!(cli(&["rev-parse", local]), upstream);
    assert_eq!(git(Path::new(&after.path), &["rev-parse", local]), upstream);
    repo.set_ref("main", "refs/tags/origin/main", &old, false)?;
    assert_eq!(cli(&["rev-parse", "origin/main"]), old);
    repo.set_ref("main", "refs/heads/origin/main", &new, false)?;
    assert_eq!(cli(&["rev-parse", "origin/main"]), new);
    repo.set_ref("main", name, &old, true)?;
    let blocked = run_layr(&home, Some(&main), &["fetch", "origin"]);
    assert!(!blocked.status.success() && String::from_utf8_lossy(&blocked.stderr).contains("immutable"));
    assert_eq!(cli(&["rev-parse", name]), old);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn git_push_preserves_transport_url_insteadof_consistently_with_lease_and_fetch() -> anyhow::Result<()> {
    let root = tmp_dir("push-insteadof");
    let home = root.join("home");
    let bare_a = root.join("bare-a.git");
    let bare_b = root.join("bare-b.git");
    let git = |dir: &Path, args: &[&str]| {
        assert_ok(&Command::new("git").current_dir(dir).args(args).output().unwrap(), args[0]).trim().to_owned()
    };
    git(&root, &["init", "--bare", bare_a.to_str().unwrap()]);
    git(&root, &["init", "--bare", bare_b.to_str().unwrap()]);

    let repo = layr_core::Repo::init(&home, "app")?;
    let main = repo.project_dir.join("lines/main");
    assert_ok(&run_layr(&home, Some(&main), &["trust", "remote", "add", "origin", bare_a.to_str().unwrap()]), "add");
    fs::write(main.join("f.txt"), "c1")?;
    assert_ok(&run_layr(&home, Some(&main), &["snap", "-m", "c1"]), "snap1");
    let c1 = git(&main, &["rev-parse", "HEAD"]);

    let run_with_rewrite = |args: &[&str]| {
        Command::new(layr_bin())
            .current_dir(&main)
            .env("LAYR_HOME", &home)
            .arg("--home")
            .arg(&home)
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", format!("url.{}.insteadOf", bare_b.display()))
            .env("GIT_CONFIG_VALUE_0", bare_a.as_os_str())
            .args(args)
            .output()
            .unwrap()
    };

    // 1. Ordinary push with `url.<B>.insteadOf = <A>` must update B and leave A empty.
    assert_ok(&run_with_rewrite(&["push", "origin"]), "push1");
    assert_eq!(git(&bare_b, &["rev-parse", "refs/heads/main"]), c1);
    assert!(
        !Command::new("git")
            .args(["--git-dir", bare_a.to_str().unwrap(), "rev-parse", "--verify", "refs/heads/main"])
            .output()?
            .status
            .success()
    );

    // 2. Leased push `--expect <c1>` must check lease, push, and read back on B while leaving A empty.
    fs::write(main.join("f.txt"), "c2")?;
    assert_ok(&run_layr(&home, Some(&main), &["snap", "-m", "c2"]), "snap2");
    let c2 = git(&main, &["rev-parse", "HEAD"]);
    assert_ok(&run_with_rewrite(&["push", "origin", "--expect", &c1]), "push2");
    assert_eq!(git(&bare_b, &["rev-parse", "refs/heads/main"]), c2);
    assert!(
        !Command::new("git")
            .args(["--git-dir", bare_a.to_str().unwrap(), "rev-parse", "--verify", "refs/heads/main"])
            .output()?
            .status
            .success()
    );

    // 3. Fetch with the same rewrite reads B cleanly.
    assert_ok(&run_with_rewrite(&["fetch", "origin"]), "fetch");
    fs::remove_dir_all(root)?;
    Ok(())
}

/// Rebase onto `origin/main` refuses when a native `git fetch` moved it past Layr's copy, and says so when there is nothing to replay.
#[test]
fn rebase_onto_remote_ref_refuses_native_fetch_drift_and_reports_no_op() -> anyhow::Result<()> {
    remote_ref_drift()
}

fn remote_ref_drift() -> anyhow::Result<()> {
    let root = tmp_dir("rebase-remote-drift");
    let home = root.join("home");
    let repo = layr_core::Repo::init(&home, "app")?;
    let main = repo.project_dir.join("lines/main");
    let (bare, other) = (root.join("origin.git"), root.join("other"));
    let git = |dir: &Path, args: &[&str]| {
        assert_ok(&Command::new("git").current_dir(dir).args(args).output().unwrap(), args[0]).trim().to_owned()
    };
    let refused = |cwd: &Path, args: &[&str]| String::from_utf8_lossy(&layr_err(&home, Some(cwd), args).stderr).into_owned();
    git(&root, &["init", "--bare", "-b", "main", bare.to_str().unwrap()]);
    layr_ok(&home, Some(&main), &["trust", "remote", "add", "origin", bare.to_str().unwrap(), "--local"]);
    fs::write(main.join("base.txt"), "base\n")?;
    layr_ok(&home, Some(&main), &["snap", "-m", "base"]);
    layr_ok(&home, Some(&main), &["push", "origin"]);
    let base = git(&main, &["rev-parse", "HEAD"]);
    layr_ok(&home, Some(&main), &["fork", "work"]);
    let work = repo.project_dir.join("lines/work");
    fs::write(work.join("work.txt"), "work\n")?;
    layr_ok(&home, Some(&work), &["snap", "-m", "work"]);
    let work_head = git(&work, &["rev-parse", "HEAD"]);
    layr_ok(&home, Some(&work), &["push", "origin", "--branch", "topic"]);

    // Someone else advances main and topic outside this project; the line fetches them natively.
    git(&root, &["clone", "-q", bare.to_str().unwrap(), other.to_str().unwrap()]);
    let upstream_commit = |file: &str, push: &[&str]| {
        fs::write(other.join(file), file).unwrap();
        git(&other, &["add", file]);
        git(&other, &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", file]);
        git(&other, &[&["push", "-q"][..], push].concat());
        git(&other, &["rev-parse", "HEAD"])
    };
    let c1 = upstream_commit("upstream.txt", &["origin", "main"]);
    git(&other, &["fetch", "-q", "origin", "topic"]);
    git(&other, &["checkout", "-q", "-b", "topic", "FETCH_HEAD"]);
    upstream_commit("topic.txt", &["origin", "topic"]);
    git(&other, &["checkout", "-q", "main"]);
    git(&work, &["fetch", "-q", "origin"]);
    assert_eq!(
        repo.get_ref("main", "refs/remotes/origin/main")?.unwrap().target_oid,
        base,
        "Layr copy stays at the last layr fetch"
    );
    let err = refused(&work, &["git", "rebase", "origin/main"]);
    assert!(
        err.contains("'origin/main' is ambiguous")
            && err.contains(&base[..10])
            && err.contains(&c1[..10])
            && err.contains("layr pull origin --fetch-only"),
        "{err}"
    );
    assert_eq!(git(&work, &["rev-parse", "HEAD"]), work_head, "a refused rebase must not move the line");
    // Commands that resolve an explicit base or `--expect` use the active line's Git too.
    assert!(refused(&work, &["fork", "child", "--from", "origin/main"]).contains("is ambiguous"));
    assert!(refused(&work, &["push", "origin", "--expect", "origin/main"]).contains("is ambiguous"));
    for args in [
        &["line", "new", "child", "--from", "origin/main"][..],
        &["land", "--expect", "origin/main"],
        &["change", "open", "--title", "test", "--expect", "origin/main"],
        &["queue", "add", "missing", "--expect", "origin/main"],
    ] {
        let err = refused(&work, args);
        assert!(err.contains("is ambiguous") && err.contains(&base[..10]) && err.contains(&c1[..10]), "{args:?}: {err}");
    }
    // Layr fetches only main from Git, so a drifted topic branch is not told to fetch.
    let topic = refused(&work, &["git", "rebase", "origin/topic"]);
    assert!(topic.contains("git update-ref -d refs/remotes/origin/topic") && !topic.contains("--fetch-only"), "{topic}");
    // Layr's own hash, named in the error, works without a fetch.
    let out = layr_ok(&home, Some(&work), &["git", "rebase", &base[..10]]);
    assert!(out.contains(&format!("Already up to date: line 'work' already contains {}", &base[..10])), "{out}");
    assert_eq!(git(&work, &["rev-parse", "HEAD"]), work_head);
    // A layer other than main never compares against Git's refs/remotes.
    repo.set_ref("private", "refs/remotes/origin/main", &base, false)?;
    assert_eq!(repo.resolve_single_rev(Some("work"), "private", "origin/main")?.as_deref(), Some(base.as_str()));

    // Upstream rewrites main after the native fetch: `layr pull --fetch-only` keeps Git's
    // native-only commit, so the error repeats until Git's copy is dropped.
    git(&other, &["reset", "-q", "--hard", &base]);
    let c2 = upstream_commit("rewritten.txt", &["--force", "origin", "main"]);
    layr_ok(&home, Some(&work), &["pull", "origin", "--fetch-only"]);
    let err = refused(&work, &["git", "rebase", "origin/main"]);
    assert!(
        err.contains(&c2[..10]) && err.contains(&c1[..10]) && err.contains("git update-ref -d refs/remotes/origin/main"),
        "{err}"
    );
    git(&work, &["update-ref", "-d", "refs/remotes/origin/main"]);
    let out = layr_ok(&home, Some(&work), &["git", "rebase", "origin/main"]);
    assert!(out.contains("Rebased cleanly"), "{out}");
    let rebased = git(&work, &["rev-parse", "HEAD"]);
    assert_eq!(git(&work, &["rev-parse", "HEAD~1"]), c2);
    assert!(work.join("rewritten.txt").is_file() && work.join("work.txt").is_file());

    // Nothing left to replay: say so and keep the head.
    let out = layr_ok(&home, Some(&work), &["git", "rebase", "origin/main"]);
    assert!(out.contains("Already up to date: line 'work' already contains origin/main") && out.contains(&c2[..10]), "{out}");
    assert_eq!(git(&work, &["rev-parse", "HEAD"]), rebased);
    fs::remove_dir_all(root)?;
    Ok(())
}
