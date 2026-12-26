//! Shared refs, local indexes and durable native Git roots.
// # ci: macos overlayfs
use crate::support::{assert_ok, layr_bin, layr_err, layr_ok, legacy_mirrors, sandbox, Sandbox};
use layr_core::{Repo, resolve_line_git_dir};
use std::{fs, path::{Path, PathBuf}, process::Command};

pub(super) fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git").current_dir(root)
        .args(["-c", "user.name=Test", "-c", "user.email=t@example.com", "-c", "gc.auto=0", "-c", "maintenance.auto=0"])
        .args(args).output().unwrap();
    assert_ok(&output, &args.join(" ")).trim().to_owned()
}

pub(super) fn setup(label: &str, legacy: bool) -> (Sandbox, Repo, PathBuf) {
    let sb = sandbox(label);
    let repo = Repo::init(sb.home(), "app").unwrap();
    if legacy { legacy_mirrors(&repo); }
    let main = repo.project_dir.join("lines/main");
    fs::write(main.join("seed"), "base").unwrap();
    layr_ok(sb.home(), Some(&main), &["snap", "-m", "base"]);
    (sb, repo, main)
}

#[test]
fn registered_roots_survive_gc_archive_and_restore() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("registered", false);
    let run = |args: &[&str]| layr_ok(sb.home(), Some(&main), args);
    run(&["fork", "work"]);
    let work = main.with_file_name("work");
    let common = repo.common_git();
    let dg = resolve_line_git_dir(&work)?;
    assert_eq!(dg, common.canonicalize()?.join("worktrees").join(repo.get_line("work")?.unwrap().storage_key()));
    assert_eq!(fs::read_to_string(dg.join("commondir"))?.trim(), "../..");
    assert_eq!(git(&common, &["rev-parse", "--is-bare-repository"]), "true");
    for root in [&main, &work] {
        assert!(root.join(".git").is_file());
        assert_eq!(git(root, &["rev-parse", "--is-bare-repository"]), "false");
        assert!(git(root, &["status", "--porcelain"]).is_empty());
        assert_eq!(git(root, &["config", "--worktree", "core.fsmonitor"]), "false");
    }
    let config = fs::read_to_string(common.join("config"))?;
    assert!(!config.contains("bare = true") && !config.contains("fsmonitor"));
    git(&work, &["checkout", "--detach"]);
    git(&work, &["commit", "--allow-empty", "-m", "detached"]);
    let detached = git(&work, &["rev-parse", "HEAD"]);
    fs::write(work.join("native"), "only in Git")?;
    git(&work, &["add", "native"]);
    let staged = git(&work, &["rev-parse", ":native"]);
    let pool_blob = repo.pool.put_git_object(layr_objects::GitObjKind::Blob, b"only in pool index")?;
    let garbage = repo.pool.put_git_object(layr_objects::GitObjKind::Blob, b"garbage")?;
    git(&work, &["update-index", "--add", "--cacheinfo", &format!("100644,{pool_blob},pooled")]);
    let status = git(&work, &["status", "--porcelain"]);
    let check = |dir: &Path| -> anyhow::Result<()> {
        assert!(dg.join("locked").is_file());
        assert_eq!(Path::new(fs::read_to_string(dg.join("gitdir"))?.trim()).canonicalize()?, dir.join(".git").canonicalize()?);
        assert_eq!(git(dir, &["rev-parse", "HEAD"]), detached);
        assert_eq!(git(dir, &["cat-file", "-t", &detached]), "commit");
        assert_eq!(git(dir, &["cat-file", "-t", &staged]), "blob");
        assert!(repo.pool.has_git(&pool_blob));
        assert_eq!(git(dir, &["status", "--porcelain"]), status);
        Ok(())
    };
    run(&["sys", "archive", "work"]);
    let archive = repo.get_archived_line("work")?.unwrap().archive_dir;
    check(&archive)?;
    git(&common, &["reflog", "expire", "--expire=now", "--all"]);
    git(&common, &["gc", "--prune=now"]);
    git(&common, &["fsck", "--full"]);
    run(&["sys", "gc", "--grace-secs", "0"]);
    assert!(!repo.pool.has_git(&garbage), "GC must actually sweep unrelated objects");
    check(&archive)?;
    run(&["sys", "restore", "work"]);
    check(&work)?;
    let gone = work.with_file_name("offline");
    fs::rename(&work, &gone)?;
    git(&common, &["worktree", "prune", "--expire=now"]);
    assert!(dg.join("locked").is_file());
    fs::rename(&gone, &work)?;
    check(&work)
}

#[test]
fn drift_and_foreign_gitfiles_block_land_and_snap() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("gitfile-drift", false);
    let feat = PathBuf::from(repo.line_new("feat", None, None)?.path);
    fs::write(feat.join("feature"), "feature")?;
    layr_ok(sb.home(), Some(&feat), &["snap", "-m", "work"]);
    let base = git(&main, &["rev-parse", "HEAD"]);
    let refuse = |reason: &str| {
        for (dir, args) in [(&feat, &["land"][..]), (&main, &["snap", "-m", "attempt"][..])] {
            let err = layr_err(sb.home(), Some(dir), args);
            assert!(String::from_utf8_lossy(&err.stderr).contains(reason), "{err:?}");
        }
        assert_eq!(repo.get_line("main").unwrap().unwrap().layer_heads["main"], base);
        assert!(!main.join("feature").exists());
    };
    git(&main, &["commit", "--allow-empty", "-m", "native"]);
    let native = git(&main, &["rev-parse", "HEAD"]);
    refuse("native Git HEAD");
    assert_eq!(git(&main, &["rev-parse", "HEAD"]), native);
    git(&main, &["reset", "--soft", &base]);
    git(&main, &["checkout", "--detach"]);
    refuse("native Git HEAD");
    git(&main, &["switch", "main"]);
    fs::write(main.join(".git"), fs::read(feat.join(".git"))?)?;
    refuse("modified .git link");
    Ok(())
}

#[test]
fn close_is_local_and_respects_checkout_ownership_and_ref_locks() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("close-local", false);
    let c = PathBuf::from(repo.line_new("close-me", None, None)?.path);
    let r = PathBuf::from(repo.line_new("other", None, None)?.path);
    fs::write(main.join("seed"), "stash me")?;
    git(&main, &["stash"]);
    git(&r, &["commit", "--allow-empty", "-m", "only in R"]);
    let other = git(&r, &["rev-parse", "HEAD"]);
    let branch = "refs/heads/close-me";
    let tip = git(&c, &["rev-parse", "HEAD"]);
    let lock = repo.common_git().join(format!("{branch}.lock"));
    let close = ["close", "close-me"];
    fs::write(&lock, "busy")?;
    let err = layr_err(sb.home(), Some(&main), &close);
    assert!(String::from_utf8_lossy(&err.stderr).contains("lock"), "{err:?}");
    assert!(repo.get_line("close-me")?.is_some());
    assert_eq!(git(&c, &["rev-parse", branch]), tip);
    fs::remove_file(lock)?;
    git(&r, &["symbolic-ref", "HEAD", branch]);
    layr_err(sb.home(), Some(&main), &close);
    layr_err(sb.home(), Some(&main), &["close", "--force", "close-me"]);
    assert_eq!(git(&c, &["rev-parse", branch]), tip);
    git(&r, &["symbolic-ref", "HEAD", "refs/heads/other"]);
    layr_ok(sb.home(), Some(&main), &close);
    assert!(!c.exists());
    assert!(!Command::new("git").current_dir(&main).args(["show-ref","--verify","--quiet",branch]).status()?.success());
    assert_eq!(git(&r, &["rev-parse", "HEAD"]), other);
    assert!(git(&main, &["stash", "list"]).contains("stash@{0}"));
    layr_err(sb.home(), Some(&main), &["close", "other"]);
    assert!(repo.get_line("other")?.is_some());
    Ok(())
}

#[test]
fn branch_names_and_cache_rules_do_not_alias() -> anyhow::Result<()> {
    let (_sb, repo, main) = setup("collisions", false);
    let a = PathBuf::from(repo.line_new("a", None, None)?.path);
    let b = PathBuf::from(repo.line_new("b", None, None)?.path);
    git(&main, &["branch", "Clash/child"]);
    for name in ["clash", "Clash", "A"] {
        assert!(repo.line_new(name, None, None).is_err());
        assert!(repo.get_line(name)?.is_none());
    }
    let rules = repo.project_dir.join("user-ignore");
    fs::write(&rules, "*.user\n")?;
    git(&main, &["config", "core.excludesFile", rules.to_str().unwrap()]);
    let dg = resolve_line_git_dir(&a)?;
    layr_core::git_remotes::sync_git_info_exclude(&dg, &["target"])?;
    for dir in [&a, &b] {
        fs::create_dir(dir.join("target"))?;
        fs::write(dir.join("target/real"), "real")?;
        fs::write(dir.join("hidden.user"), "hidden")?;
    }
    assert!(git(&a, &["status", "--porcelain", "-uall"]).is_empty());
    assert_eq!(git(&b, &["status", "--porcelain", "-uall"]), "?? target/real");
    assert_eq!(fs::read_to_string(rules)?, "*.user\n");
    Ok(())
}

#[test]
fn legacy_project_keeps_standalone_mirrors() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("legacy", true);
    let work = main.with_file_name("work");
    layr_ok(sb.home(), Some(&main), &["fork", "work"]);
    assert!(work.join(".git").is_dir());
    fs::write(work.join("seed"), "legacy")?;
    for args in [&["snap","-m","legacy"][..], &["land"], &["status"]] { layr_ok(sb.home(), Some(&work), args); }
    layr_ok(sb.home(), Some(&main), &["close","work"]);
    layr_ok(sb.home(), Some(&main), &["sys","gc","--grace-secs","0"]);
    assert_eq!(fs::read_to_string(main.join("seed"))?, "legacy");
    assert!(main.join(".git").is_dir() && !repo.common_git().exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn git_process_count_is_independent_of_siblings() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (sb, repo, main) = setup("git-processes", false);
    let bin = sb.dir().join("git-wrapper");
    fs::create_dir(&bin)?;
    let wrapper = bin.join("git");
    fs::write(&wrapper, "#!/bin/sh\necho git >> \"$CALLS\"\nPATH=$ORIGINAL_PATH exec git \"$@\"\n")?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))?;
    let calls = bin.join("calls");
    let original = std::env::var("PATH")?;
    let run = |root: &Path, args: &[&str]| {
        fs::write(&calls, "").unwrap();
        let out = Command::new(layr_bin()).current_dir(root).env("LAYR_HOME", sb.home())
            .env("CALLS", &calls).env("ORIGINAL_PATH", &original).env("PATH", format!("{}:{original}", bin.display()))
            .args(args).output().unwrap();
        assert_ok(&out, args[0]);
        fs::read_to_string(&calls).unwrap().lines().count()
    };
    let measure = |name: &str| -> anyhow::Result<_> {
        let f = run(&main, &["fork", name]);
        fs::write(main.join("seed"), name)?;
        let s = run(&main, &["snap","-m",name]);
        let dir = main.with_file_name(name);
        fs::write(dir.join(name), "feature")?;
        run(&dir, &["snap","-m","feature"]);
        let l = run(&dir, &["land"]);
        let c = run(&main, &["close", name]);
        Ok([f,s,l,c])
    };
    let small = measure("small")?;
    for i in 0..32 { repo.line_new(&format!("sibling{i}"), None, None)?; }
    let large = measure("large")?;
    assert!(small.iter().all(|n| *n > 0));
    assert_eq!(small, large);
    Ok(())
}

#[test]
fn closing_attached_worktree_detaches_only_on_success() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("external", false);
    let ext = sb.dir().join("outside");
    repo.line_new("ext", None, Some(&ext))?;
    let dg = resolve_line_git_dir(&ext)?;
    let tip = git(&ext, &["rev-parse", "HEAD"]);
    let lock = repo.common_git().join("refs/heads/ext.lock");
    fs::write(&lock, "busy")?;
    assert!(repo.line_delete("ext", false).is_err());
    assert_eq!(git(&ext, &["symbolic-ref", "HEAD"]), "refs/heads/ext");
    assert!(repo.get_line("ext")?.is_some());
    fs::remove_file(lock)?;
    repo.line_delete("ext", false)?;
    assert_eq!(git(&ext, &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD");
    assert_eq!(git(&ext, &["rev-parse", "HEAD"]), tip);
    assert!(git(&ext, &["status", "--porcelain"]).is_empty());
    assert!(git(&main, &["branch", "--list", "ext"]).is_empty());
    assert!(dg.join("locked").is_file());
    repo.undo()?;
    assert_eq!(git(&ext, &["symbolic-ref", "HEAD"]), "refs/heads/ext");
    assert_eq!(git(&ext, &["rev-parse", "HEAD"]), tip);
    repo.undo()?;
    assert_eq!(git(&ext, &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD");
    repo.line_new("ext", None, None)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn offline_volume_keeps_registered_git_and_monitor() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("offline-volume", false);
    let mut line = repo.get_line("main")?.unwrap();
    let root = sb.dir().join("volume");
    fs::create_dir(&root)?;
    line.path = root.display().to_string();
    line.mount_kind = "fuse".to_owned();
    line.is_attached = true;
    line.name = "volume".to_owned();
    line.attached_ref = Some("refs/heads/volume".to_owned());
    line.storage_id = Some(Repo::new_line_storage_id());
    let dg = repo.prepare_fuse_git(&line)?;
    std::os::unix::fs::symlink(&dg, root.join(".git"))?;
    let before = repo.op_log(1)?[0].op_id.clone();
    repo.register_fuse_line(&line)?;
    assert_eq!(repo.op_log(1)?[0].op_id, before);
    assert!(repo.undo().is_err());
    assert!(repo.get_line("volume")?.is_some());
    assert!(!repo.vfs_offline(&line));
    assert_eq!(git(&root, &["config", "--worktree", "core.fsmonitor"]), "layr git fsmonitor");
    assert_eq!(git(&main, &["config", "--worktree", "core.fsmonitor"]), "false");
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), line.layer_heads["main"]);
    fs::remove_file(root.join(".git"))?;
    assert!(repo.vfs_offline(&line));
    git(&main, &["worktree", "prune", "--expire=now"]);
    assert!(dg.join("locked").is_file());
    repo.check_line_git_head_synced(&line)?;
    Ok(())
}

#[test]
fn locked_snap_retries_and_locked_land_recovers_without_losing_staged_content() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("snap-lock", false);
    let lock = repo.common_git().join("refs/heads/main.lock");
    let base = git(&main, &["rev-parse", "HEAD"]);
    fs::write(main.join("seed"), "updated")?;
    fs::write(&lock, "busy")?;
    layr_err(sb.home(), Some(&main), &["snap", "-m", "locked"]);
    assert_eq!(repo.get_line("main")?.unwrap().layer_heads["main"], base);
    assert_eq!(git(&main, &["rev-parse", "HEAD"]), base);
    assert_eq!(git(&main, &["show", ":seed"]), "base");
    fs::remove_file(&lock)?;
    layr_ok(sb.home(), Some(&main), &["snap", "-m", "retry"]);
    let work = PathBuf::from(repo.line_new("work", None, None)?.path);
    fs::write(work.join("feature"), "new")?;
    layr_ok(sb.home(), Some(&work), &["snap", "-m", "feature"]);
    fs::write(main.join("seed"), "index only")?;
    git(&main, &["add", "seed"]);
    fs::write(main.join("seed"), "updated")?;
    layr_err(sb.home(), Some(&work), &["land"]);
    assert_eq!(git(&main, &["show", ":seed"]), "index only");
    assert!(!main.join("feature").exists());
    git(&main, &["restore", "--staged", "seed"]);
    fs::write(&lock, "busy")?;
    layr_err(sb.home(), Some(&work), &["land"]);
    fs::remove_file(&lock)?;
    layr_ok(sb.home(), Some(&main), &["status"]);
    assert_eq!(fs::read_to_string(main.join("feature"))?, "new");
    assert_eq!(git(&main, &["rev-parse", "HEAD"]), repo.get_line("main")?.unwrap().layer_heads["main"]);
    assert!(git(&main, &["status", "--porcelain"]).is_empty());
    Ok(())
}

#[test]
fn nested_ref_survives_detached_fork_and_can_be_pruned() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("nested-ref", false);
    let run = |args: &[&str]| layr_ok(sb.home(), Some(&main), args);
    let nested = "refs/heads/topic/nested";
    let oid = git(&main, &["rev-parse", "HEAD"]);
    run(&["git", "tag", "release"]);
    run(&["git", "ref", "set", nested, "@"]);
    assert_eq!(git(&main, &["rev-parse", "refs/tags/release"]), oid);
    assert_eq!(fs::read_to_string(repo.common_git().join(nested))?.trim(), oid);
    run(&["fork", "topic"]);
    let dir = resolve_line_git_dir(&main.with_file_name("topic"))?;
    assert_eq!(fs::read_to_string(dir.join("HEAD"))?.trim(), oid);
    run(&["git", "ref", "delete", nested]);
    assert!(git(&main, &["branch", "--list", "topic/*"]).is_empty());
    assert_eq!(fs::read_to_string(dir.join("HEAD"))?.trim(), oid);
    Ok(())
}

#[test]
fn force_close_preserves_native_tip_and_handles_missing_metadata() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("force-close", false);
    let empty = Repo::init(sb.home(), "empty")?;
    let ext = sb.dir().join("unborn");
    empty.line_new("external", None, Some(&ext))?;
    git(&ext, &["commit", "--allow-empty", "-m", "native"]);
    let tip = git(&ext, &["rev-parse", "HEAD"]);
    empty.line_delete("external", true)?;
    assert_eq!(git(&ext, &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD");
    assert_eq!(git(&ext, &["rev-parse", "refs/heads/external"]), tip);
    for name in ["native", "deleted", "missing", "switched"] {
        let work = PathBuf::from(repo.line_new(name, None, None)?.path);
        let branch = format!("refs/heads/{name}");
        match name {
            "native" => { git(&work, &["commit", "--allow-empty", "-m", "native"]); }
            "deleted" => { git(&work, &["update-ref", "-d", &branch]); }
            "missing" => fs::remove_dir_all(resolve_line_git_dir(&work)?)?,
            _ => { git(&work, &["switch", "--detach"]); }
        }
        let native = (name == "native").then(|| git(&work, &["rev-parse", "HEAD"]));
        layr_err(sb.home(), Some(&main), &["close", name]);
        layr_ok(sb.home(), Some(&main), &["close", "--force", name]);
        assert!(repo.get_line(name)?.is_none());
        if let Some(oid) = native { assert_eq!(git(&main, &["rev-parse", &branch]), oid); }
        else { repo.line_new(name, None, None)?; }
    }
    Ok(())
}

#[test]
fn snap_repairs_only_git_after_index_lock() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("snap-index", false);
    let lock = resolve_line_git_dir(&main)?.join("index.lock");
    fs::write(main.join("seed"), "snapped")?;
    fs::write(&lock, "busy")?;
    layr_err(sb.home(), Some(&main), &["snap", "-m", "locked"]);
    assert!(repo.has_pending_workspace_op("main")?);
    fs::remove_file(lock)?;
    fs::write(main.join("seed"), "later")?;
    layr_ok(sb.home(), Some(&main), &["status"]);
    assert!(!repo.has_pending_workspace_op("main")?);
    assert_eq!(git(&main, &["show", ":seed"]), "snapped");
    assert_eq!(fs::read_to_string(main.join("seed"))?, "later");
    layr_ok(sb.home(), Some(&main), &["snap", "-m", "later"]);
    assert_eq!(git(&main, &["show", "HEAD:seed"]), "later");
    Ok(())
}

#[test]
fn pull_repairs_git_on_next_land() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("pull-index", false);
    let work = PathBuf::from(repo.line_new("work", None, None)?.path);
    fs::write(work.join("new"), "land")?;
    layr_ok(sb.home(), Some(&work), &["snap", "-m", "work"]);
    let remote = sb.dir().join("remote.git");
    git(&main, &["clone", "--bare", ".", remote.to_str().unwrap()]);
    let tip = git(&remote, &["commit-tree", "main^{tree}", "-p", "main", "-m", "next"]);
    git(&remote, &["update-ref", "refs/heads/main", &tip]);
    layr_ok(sb.home(), Some(&main), &["remote", "add", "--local", "origin", remote.to_str().unwrap()]);
    let lock = resolve_line_git_dir(&main)?.join("index.lock");
    fs::write(&lock, "busy")?;
    layr_err(sb.home(), Some(&main), &["pull", "origin"]);
    assert_eq!(repo.get_line("main")?.unwrap().layer_heads["main"], tip);
    assert!(repo.has_pending_workspace_op("main")?);
    fs::remove_file(lock)?;
    layr_ok(sb.home(), Some(&work), &["land"]);
    assert!(!repo.has_pending_workspace_op("main")?);
    assert_eq!(git(&main, &["show", "HEAD:new"]), "land");
    Ok(())
}

#[cfg(unix)]
#[test]
fn staged_content_check_never_runs_worktree_monitor() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (sb, _, main) = setup("staged-monitor", false);
    let hook = sb.dir().join("monitor");
    let called = sb.dir().join("called");
    fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\nexit 1\n", called.display()))?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
    fs::write(main.join("seed"), "index")?;
    git(&main, &["add", "seed"]);
    fs::write(main.join("seed"), "changed")?;
    git(&main, &["config", "--worktree", "core.fsmonitor", hook.to_str().unwrap()]);
    let err = layr_err(sb.home(), Some(&main), &["snap", "-m", "refuse"]);
    assert!(String::from_utf8_lossy(&err.stderr).contains("index-only"), "{err:?}");
    assert!(!called.exists());
    Ok(())
}

#[test]
fn import_gitfile_reports_skipped_local_edits() -> anyhow::Result<()> {
    let (sb, _, main) = setup("import-gitfile", false);
    fs::write(main.join("seed"), "local")?;
    let result = layr_ok(sb.home(), None, &["new", "--from-git", main.to_str().unwrap(), "copy", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&result)?;
    assert_eq!(json["skipped_uncommitted"], serde_json::json!(["seed"]));
    assert_eq!(fs::read_to_string(sb.home().join("projects/copy/lines/main/seed"))?, "base");
    Ok(())
}

#[test]
fn inherited_excludes_refresh_and_revert_on_clean() -> anyhow::Result<()> {
    let (_sb, _, main) = setup("exclude-refresh", false);
    let dg = resolve_line_git_dir(&main)?;
    git(&main, &["config", "core.excludesFile", "rules"]);
    let sync = |paths: &[&str]| layr_core::git_remotes::sync_git_info_exclude(&dg, paths);
    for rule in ["one", "two", "two"] {
        fs::write(main.join("rules"), rule)?;
        sync(&["target"])?;
        let text = fs::read_to_string(dg.join("info/exclude"))?;
        assert_eq!(text.lines().filter(|l| *l == rule).count(), 1);
        assert_eq!(text.matches("/target").count(), 1);
        if rule == "two" { assert!(!text.contains("one")); }
    }
    sync(&[])?;
    assert_eq!(git(&main, &["config", "--get", "core.excludesFile"]), "rules");
    assert!(!git(&main, &["config", "--worktree", "--list"]).contains("core.excludesfile="));
    sync(&["target"])?;
    fs::remove_file(dg.join("info/exclude"))?;
    sync(&[])?;
    assert!(!git(&main, &["config", "--worktree", "--list"]).contains("core.excludesfile="));
    Ok(())
}

#[test]
fn gc_marks_private_worktree_refs() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("worktree-ref", false);
    let keep = repo.pool.put_git_object(layr_objects::GitObjKind::Blob, b"private ref")?;
    let garbage = repo.pool.put_git_object(layr_objects::GitObjKind::Blob, b"unused")?;
    git(&main, &["update-ref", "refs/worktree/keep", &keep.to_string()]);
    layr_ok(sb.home(), Some(&main), &["sys", "gc", "--grace-secs", "0"]);
    assert!(repo.pool.has_git(&keep));
    assert!(!repo.pool.has_git(&garbage));
    Ok(())
}

fn interrupted_snap(sb: &Sandbox, repo: &Repo, dir: &Path, lock: &Path) -> anyhow::Result<()> {
    let name = dir.file_name().unwrap().to_str().unwrap();
    let before = git(dir, &["rev-parse", "HEAD"]);
    fs::write(dir.join("seed"), "snapped")?;
    fs::write(lock, "busy")?;
    let err = layr_err(sb.home(), Some(dir), &["snap", "-m", "locked"]);
    fs::remove_file(lock)?;
    assert!(repo.has_pending_workspace_op(name)?, "{err:?}");
    assert_ne!(repo.get_line(name)?.unwrap().layer_heads["main"], before);
    assert_eq!(git(dir, &["rev-parse", "HEAD"]), before);
    Ok(())
}

fn undo_interrupted_snap(packed: bool) -> anyhow::Result<()> {
    let (sb, repo, main) = setup("undo-locked", false);
    let base = git(&main, &["rev-parse", "HEAD"]);
    let packed_lock = repo.common_git().join("packed-refs.lock");
    let lock = if packed {
        git(&main, &["pack-refs", "--all"]);
        // Some Git versions write a loose ref without taking packed-refs.lock.
        // Lock the common HEAD too so publication always fails after read-tree.
        fs::write(&packed_lock, "busy")?;
        repo.common_git().join("HEAD.lock")
    } else { resolve_line_git_dir(&main)?.join("index.lock") };
    interrupted_snap(&sb, &repo, &main, &lock)?;
    if packed { fs::remove_file(packed_lock)?; }
    assert_eq!(git(&main, &["show", ":seed"]), if packed { "snapped" } else { "base" });
    layr_ok(sb.home(), Some(&main), &["undo"]);
    assert_eq!(fs::read_to_string(main.join("seed"))?, "base");
    assert_eq!(git(&main, &["rev-parse", "HEAD"]), base);
    assert_eq!(repo.get_line("main")?.unwrap().layer_heads["main"], base);
    assert_eq!(git(&main, &["show", ":seed"]), "base");
    assert!(!repo.has_pending_workspace_op("main")?);
    Ok(())
}

#[test]
fn undo_after_index_lock_restores_disk_and_git() -> anyhow::Result<()> {
    undo_interrupted_snap(false)
}

#[test]
fn undo_after_packed_refs_lock_restores_disk_and_git() -> anyhow::Result<()> {
    undo_interrupted_snap(true)
}

fn pending_work() -> anyhow::Result<(Sandbox, Repo, PathBuf, PathBuf)> {
    let (sb, repo, main) = setup("pending-work", false);
    let work = PathBuf::from(repo.line_new("work", None, None)?.path);
    fs::write(main.join("upstream"), "main")?;
    layr_ok(sb.home(), Some(&main), &["snap", "-m", "upstream"]);
    interrupted_snap(&sb, &repo, &work, &resolve_line_git_dir(&work)?.join("index.lock"))?;
    Ok((sb, repo, main, work))
}

fn land_pending(rev: &str) -> anyhow::Result<()> {
    let (sb, repo, main, work) = pending_work()?;
    layr_ok(sb.home(), Some(&work), &["land", rev, "--target", "main"]);
    assert!(!repo.has_pending_workspace_op("work")?);
    assert_eq!(git(&work, &["show", "HEAD:seed"]), "snapped");
    assert_eq!(git(&main, &["show", "HEAD:seed"]), "snapped");
    Ok(())
}

#[test]
fn land_at_repairs_pending_source() -> anyhow::Result<()> {
    land_pending("@")
}

#[test]
fn land_full_ref_repairs_pending_source() -> anyhow::Result<()> {
    land_pending("refs/heads/work")
}

#[test]
fn rebase_repairs_pending_work() -> anyhow::Result<()> {
    let (sb, repo, _, work) = pending_work()?;
    layr_ok(sb.home(), Some(&work), &["git", "rebase", "main"]);
    assert!(!repo.has_pending_workspace_op("work")?);
    assert_eq!(git(&work, &["show", "HEAD:upstream"]), "main");
    assert_eq!(git(&work, &["show", "HEAD:seed"]), "snapped");
    Ok(())
}

#[test]
fn revert_repairs_pending_work() -> anyhow::Result<()> {
    let (sb, repo, _, work) = pending_work()?;
    layr_ok(sb.home(), Some(&work), &["git", "revert", "@"]);
    assert!(!repo.has_pending_workspace_op("work")?);
    assert_eq!(git(&work, &["show", "HEAD:seed"]), "base");
    assert_eq!(fs::read_to_string(work.join("seed"))?, "base");
    Ok(())
}

#[test]
fn close_repairs_pending_work() -> anyhow::Result<()> {
    let (sb, repo, main, _) = pending_work()?;
    layr_ok(sb.home(), Some(&main), &["close", "work"]);
    assert!(repo.get_line("work")?.is_none());
    repo.line_new("work", None, None)?;
    Ok(())
}

#[test]
fn filtered_cache_paths_leave_worktree_excludes_disabled() -> anyhow::Result<()> {
    let (_sb, _, main) = setup("filtered-excludes", false);
    layr_core::git_remotes::sync_git_info_exclude(&resolve_line_git_dir(&main)?, &["", "./", "bad\nrule"])?;
    assert!(!git(&main, &["config", "--worktree", "--list"]).contains("core.excludesfile="));
    Ok(())
}
