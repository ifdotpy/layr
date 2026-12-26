//! Migration preserves the native Git state of active and parked workspaces.
// # ci: macos overlayfs
use super::shared_store::{git, setup};
use crate::support::{layr_err, layr_json, layr_ok};
use layr_core::{Repo, resolve_line_git_dir};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

fn manifest(root: &Path) -> BTreeMap<PathBuf, (SystemTime, Vec<u8>)> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let meta = path.symlink_metadata().unwrap();
        if meta.is_dir() {
            files.extend(manifest(&path));
        }
        let bytes = if meta.is_file() { fs::read(&path).unwrap() } else { Vec::new() };
        files.insert(path, (meta.modified().unwrap(), bytes));
    }
    files
}

fn no_backup(repo: &Repo) {
    assert!(!repo.project_dir.join("common.git.migrating").exists());
    for e in fs::read_dir(&repo.project_dir).unwrap() {
        assert!(!e.unwrap().file_name().to_string_lossy().starts_with("legacy-git-backup-"));
    }
}

#[test]
fn dry_run_creates_zero_files_with_drifted_native_siblings() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("plan", true);
    let old = git(&main, &["rev-parse", "HEAD"]);
    let remote = "refs/remotes/origin/main";
    for name in ["fix-fork-apfs-birth", "stat-cache"] {
        let work = PathBuf::from(repo.line_new(name, None, None)?.path);
        git(&work, &["commit", "--allow-empty", "-m", name]);
        git(&work, &["update-ref", remote, &old]);
    }
    fs::write(main.join("seed"), "new")?;
    layr_ok(sb.home(), Some(&main), &["snap", "-m", "advance"]);
    let new = git(&main, &["rev-parse", "HEAD"]);
    repo.db.write(|tx| {
        tx.execute("INSERT INTO refs(layer,name,target_oid,immutable,updated_at) VALUES('main',?1,?2,0,1)", [remote, &new])?;
        Ok(())
    })?;
    git(&main, &["update-ref", remote, &new]);
    for name in ["fix-fork-apfs-birth", "stat-cache"] {
        let work = main.with_file_name(name);
        git(&work, &["update-ref", "refs/heads/main", &old]);
        assert_eq!(git(&work, &["rev-parse", remote]), old);
    }
    let wal = repo.project_dir.join("meta.sqlite-wal");
    drop(repo);
    fs::File::create_new(&wal)?;
    let before = manifest(sb.home());
    let plan: Value = layr_json(sb.home(), Some(&main), &["sys", "migrate-git", "--json"]);
    assert_eq!(plan["state"], "plan");
    assert_eq!(plan["lines"], 3);
    assert_eq!(plan["native_objects"], 2);
    assert_eq!(plan["refs"][remote], new);
    assert_eq!(plan["refs"]["refs/heads/main"], new);
    assert_eq!(manifest(sb.home()), before);
    Ok(())
}

#[test]
fn rich_migration_survives_both_collectors_and_line_lifecycle() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("migrate", true);
    let run = |args: &[&str]| layr_ok(sb.home(), Some(&main), args);
    assert!(run(&["sys", "doctor"]).contains("legacy per-line .git mirrors (run layr sys migrate-git)"));
    run(&["remote", "add", "--local", "origin", "git@github.com:org/app.git"]);
    let old = git(&main, &["rev-parse", "HEAD"]);
    let work = PathBuf::from(repo.line_new("work", None, None)?.path);
    let parked = PathBuf::from(repo.line_new("parked", None, None)?.path);
    let native = PathBuf::from(repo.line_new("native", None, None)?.path);
    git(&native, &["commit", "--allow-empty", "-m", "native"]);
    let tip = git(&native, &["rev-parse", "HEAD"]);
    git(&native, &["tag", "--no-sign", "unique"]);
    git(&native, &["config", "user.name", "Local Author"]);
    git(&native, &["pack-refs", "--all"]);
    git(&native, &["repack", "-ad"]);
    git(&parked, &["switch", "--detach"]);
    git(&parked, &["commit", "--allow-empty", "-m", "detached"]);
    let detached = git(&parked, &["rev-parse", "HEAD"]);
    fs::write(parked.join("new"), "index only")?;
    git(&parked, &["add", "new"]);
    fs::remove_file(parked.join("new"))?;
    let staged = git(&parked, &["rev-parse", ":new"]);
    let reflog = fs::read(parked.join(".git/logs/HEAD"))?;
    run(&["sys", "archive", "parked"]);
    let archive = repo.get_archived_line("parked")?.unwrap().archive_dir;
    fs::write(work.join("seed"), "saved")?;
    git(&work, &["stash", "push"]);
    let stash = git(&work, &["rev-parse", "refs/stash"]);
    let stack = fs::read(work.join(".git/logs/refs/stash"))?;
    fs::write(work.join("rules"), "*.local\n")?;
    git(&work, &["config", "core.excludesFile", "rules"]);
    fs::create_dir_all(work.join(".git/info"))?;
    fs::write(work.join(".git/info/exclude"), "*.mine\n")?;
    layr_core::git_remotes::sync_git_info_exclude(&work.join(".git"), &["target"])?;
    fs::write(work.join(".git/MERGE_MSG"), "in progress")?;
    git(&work, &["update-ref", "refs/worktree/local", &old]);
    fs::write(main.join("seed"), "advance")?;
    run(&["snap", "-m", "advance"]);
    let new = git(&main, &["rev-parse", "HEAD"]);
    git(&native, &["update-ref", "refs/heads/main", &old]);
    let report: Value = serde_json::from_str(&run(&["sys", "migrate-git", "--apply", "--json"]))?;
    assert_eq!(report["state"], "migrated");
    assert_eq!(report["lines"], 4);
    assert_eq!(report["archived"], 1);
    no_backup(&repo);
    let common = repo.common_git();
    for root in [&main, &work, &native, &archive] {
        assert!(root.join(".git").is_file());
        let dg = resolve_line_git_dir(root)?;
        assert!(dg.starts_with(common.canonicalize()?.join("worktrees")));
        assert!(dg.join("locked").is_file());
        assert_eq!(git(root, &["rev-parse", "refs/heads/main"]), new);
    }
    assert!(run(&["sys", "doctor"]).contains("shared common.git"));
    assert_eq!(git(&common, &["config", "--get-all", "remote.origin.pushurl"]), "layr-push-disabled://use-layr-push");
    assert_eq!(git(&work, &["config", "--get-all", "remote.origin.url"]), "git@github.com:org/app.git");
    assert_eq!(git(&common, &["rev-parse", "--is-bare-repository"]), "true");
    assert_eq!(git(&work, &["rev-parse", "--is-bare-repository"]), "false");
    assert!(run(&["sys", "migrate-git", "--apply"]).contains("Already using"));
    assert_eq!(fs::read(resolve_line_git_dir(&archive)?.join("logs/HEAD"))?, reflog);
    assert_eq!(fs::read(common.join("logs/refs/stash"))?, stack);
    assert_eq!(fs::read(resolve_line_git_dir(&work)?.join("MERGE_MSG"))?, b"in progress");
    assert_eq!(git(&native, &["config", "--worktree", "user.name"]), "Local Author");
    let check_rules = || assert_eq!(git(&work, &["check-ignore", "a.mine", "target", "a.local"]), "a.mine\ntarget\na.local");
    check_rules();
    layr_core::git_remotes::sync_git_info_exclude(&resolve_line_git_dir(&work)?, &["target"])?;
    check_rules();
    assert_eq!(git(&work, &["rev-parse", "refs/worktree/local"]), old);
    git(&common, &["fsck", "--full"]);
    git(&common, &["gc", "--prune=now"]);
    run(&["sys", "gc", "--grace-secs", "0"]);
    git(&common, &["fsck", "--full"]);
    assert_eq!(git(&main, &["rev-parse", "refs/tags/unique"]), tip);
    assert_eq!(git(&native, &["rev-parse", "HEAD"]), tip);
    assert_eq!(git(&archive, &["rev-parse", "HEAD"]), detached);
    assert_eq!(git(&archive, &["rev-parse", ":new"]), staged);
    assert_eq!(git(&archive, &["show", ":new"]), "index only");
    assert_eq!(git(&work, &["rev-parse", "stash@{0}"]), stash);
    run(&["sys", "restore", "parked"]);
    assert_eq!(git(&parked, &["show", ":new"]), "index only");
    run(&["status"]);
    run(&["fork", "next"]);
    let next = main.with_file_name("next");
    fs::write(next.join("feature"), "feature")?;
    layr_ok(sb.home(), Some(&next), &["snap", "-m", "feature"]);
    layr_ok(sb.home(), Some(&next), &["land"]);
    run(&["close", "next"]);
    assert_eq!(fs::read(main.join("feature"))?, b"feature");
    Ok(())
}

#[test]
fn keep_backup_preserves_original_mirrors() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("backup", true);
    let head = fs::read(main.join(".git/HEAD"))?;
    let report: Value = layr_json(sb.home(), Some(&main), &["sys", "migrate-git", "--apply", "--keep-backup", "--json"]);
    let backup = PathBuf::from(report["backup"].as_str().unwrap());
    assert_eq!(backup.parent(), Some(repo.project_dir.as_path()));
    let line = repo.get_line("main")?.unwrap();
    assert_eq!(fs::read(backup.join(format!("{}.git/HEAD", line.storage_key())))?, head);
    Ok(())
}

fn refused(repo: &Repo, main: &Path, reasons: &[&str]) {
    let before = manifest(&repo.project_dir.join("lines"));
    for args in [&["sys", "migrate-git"][..], &["sys", "migrate-git", "--apply"]] {
        let out = layr_err(&repo.home, Some(main), args);
        for reason in reasons {
            assert!(String::from_utf8_lossy(&out.stderr).contains(reason), "{reason}: {out:?}");
        }
        assert!(!repo.shared_git());
        no_backup(repo);
        assert_eq!(manifest(&repo.project_dir.join("lines")), before);
    }
}

#[test]
fn rejects_divergent_native_branches_and_tags() -> anyhow::Result<()> {
    let (_sb, repo, main) = setup("ambiguous", true);
    let work = PathBuf::from(repo.line_new("work", None, None)?.path);
    for root in [&main, &work] {
        git(root, &["commit", "--allow-empty", "-m", root.file_name().unwrap().to_str().unwrap()]);
        git(root, &["tag", "--no-sign", "release"]);
        git(root, &["update-ref", "refs/heads/main", "HEAD"]);
    }
    let a = git(&main, &["rev-parse", "HEAD"]);
    let b = git(&work, &["rev-parse", "HEAD"]);
    refused(&repo, &main, &["ambiguous refs/heads/main", "ambiguous refs/tags/release", &a, &b, "main=", "work="]);
    Ok(())
}

#[test]
fn refuses_independent_stash_stacks() -> anyhow::Result<()> {
    let (_sb, repo, main) = setup("stashes", true);
    let work = PathBuf::from(repo.line_new("work", None, None)?.path);
    for root in [&main, &work] {
        fs::write(root.join("seed"), root.to_str().unwrap())?;
        git(root, &["stash", "push"]);
    }
    refused(&repo, &main, &["refs/stash", "main=", "work=", "branch"]);
    fs::copy(main.join(".git/refs/stash"), work.join(".git/refs/stash"))?;
    refused(&repo, &main, &["refs/stash", "main=", "work="]);
    Ok(())
}

#[test]
fn refuses_ref_collisions_and_duplicate_checkout() -> anyhow::Result<()> {
    let (_sb, repo, main) = setup("collision", true);
    let work = PathBuf::from(repo.line_new("work", None, None)?.path);
    git(&main, &["branch", "clash"]);
    git(&work, &["branch", "Clash/child"]);
    refused(&repo, &main, &["collision", "Clash/child", "clash"]);
    git(&work, &["branch", "-D", "Clash/child"]);
    // A detached line with a same-level case-variant branch must still fail closed.
    git(&work, &["checkout", "--detach"]);
    git(&work, &["branch", "-D", "work"]);
    git(&work, &["branch", "Work"]);
    refused(&repo, &main, &["collision", "refs/heads/Work", "refs/heads/work"]);
    git(&work, &["branch", "-D", "Work"]);
    git(&work, &["branch", "work"]);
    git(&work, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    refused(&repo, &main, &["both check out refs/heads/main"]);
    Ok(())
}

#[cfg(unix)]
#[test]
fn refuses_unsafe_metadata_and_linked_worktrees() -> anyhow::Result<()> {
    use std::os::unix::fs::symlink;
    let (sb, repo, main) = setup("unsafe", true);
    let dir = main.join(".git");
    let other = sb.dir().join("outside");
    for name in ["index.lock", "refs/heads/main.lock", "gc.pid"] {
        fs::write(dir.join(name), "")?;
        refused(&repo, &main, &[name, "active Git lock"]);
        fs::remove_file(dir.join(name))?;
    }
    for path in [dir.join("refs/heads/main"), dir.join("HEAD"), dir.clone()] {
        fs::rename(&path, &other)?;
        symlink(&other, &path)?;
        refused(&repo, &main, &[path.to_str().unwrap()]);
        fs::remove_file(&path)?;
        fs::rename(&other, &path)?;
    }
    git(&main, &["worktree", "add", "--detach", other.to_str().unwrap()]);
    refused(&repo, &main, &[".git/worktrees"]);
    assert_eq!(git(&other, &["rev-parse", "HEAD"]), git(&main, &["rev-parse", "HEAD"]));
    Ok(())
}

#[test]
fn refuses_pending_mounted_and_newer_projects() -> anyhow::Result<()> {
    let (_sb, repo, main) = setup("pending", true);
    let change = |sql: &str| {
        repo.db.write(|tx| {
            tx.execute_batch(sql)?;
            Ok(())
        })
    };
    change("UPDATE lines SET pending_from_heads_json='{}'")?;
    refused(&repo, &main, &["pending", "layr status"]);
    change("UPDATE lines SET pending_from_heads_json=NULL, mount_kind='fuse'")?;
    refused(&repo, &main, &["fuse"]);
    change("UPDATE lines SET mount_kind='native'")?;
    let version = repo.db.read(|db| Ok(db.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))?))?;
    change(&format!("PRAGMA user_version={}", version + 1))?;
    refused(&repo, &main, &["newer schema"]);
    Ok(())
}

#[cfg(unix)]
#[test]
fn mid_switch_failure_restores_every_original() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (sb, repo, main) = setup("rollback", true);
    let work = PathBuf::from(repo.line_new("work", None, None)?.path);
    let busy = PathBuf::from(repo.line_new("zzz", None, None)?.path);
    let original = [manifest(&main.join(".git")), manifest(&work.join(".git")), manifest(&busy.join(".git"))];
    let perms = fs::metadata(&busy)?.permissions();
    fs::set_permissions(&busy, fs::Permissions::from_mode(0o555))?;
    let out = layr_err(sb.home(), Some(&main), &["sys", "migrate-git", "--apply"]);
    fs::set_permissions(&busy, perms)?;
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("migration rolled back") && err.contains("zzz/.git"), "{err}");
    assert!(!repo.shared_git());
    no_backup(&repo);
    for (root, before) in [&main, &work, &busy].iter().zip(original) {
        assert!(root.join(".git").is_dir());
        assert_eq!(manifest(&root.join(".git")), before);
    }
    layr_ok(sb.home(), Some(&main), &["sys", "migrate-git", "--apply"]);
    Ok(())
}

#[test]
fn post_switch_status_failure_restores_all_mirrors() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("post-switch", true);
    let work = PathBuf::from(repo.line_new("work", None, None)?.path);
    git(&work, &["config", "status.showUntrackedFiles", "invalid-mode"]);
    let before = [manifest(&main.join(".git")), manifest(&work.join(".git"))];
    let out = layr_err(sb.home(), Some(&main), &["sys", "migrate-git", "--apply"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("migration rolled back") && err.contains("status"), "{err}");
    assert!(!repo.shared_git());
    no_backup(&repo);
    assert_eq!([manifest(&main.join(".git")), manifest(&work.join(".git"))], before);
    Ok(())
}

#[test]
fn missing_objects_fail_before_publication() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("missing-object", true);
    let bogus = "1234567890123456789012345678901234567890";
    let tag = main.join(".git/refs/tags/broken");
    fs::write(&tag, bogus)?;
    refused(&repo, &main, &["missing Git object", bogus]);
    fs::remove_file(tag)?;
    git(&main, &["update-index", "--add", "--cacheinfo", &format!("100644,{bogus},missing")]);
    let before = manifest(&main.join(".git"));
    let out = layr_err(sb.home(), Some(&main), &["sys", "migrate-git", "--apply"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains(bogus), "{out:?}");
    assert_eq!(manifest(&main.join(".git")), before);
    assert!(!repo.shared_git());
    no_backup(&repo);
    Ok(())
}

#[test]
fn superseded_owner_tip_after_amend_is_not_native_drift() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("amended", true);
    let sibling = PathBuf::from(repo.line_new("sibling", None, None)?.path);
    fs::write(main.join("seed"), "before")?;
    layr_ok(sb.home(), Some(&main), &["snap", "-m", "before"]);
    let old = git(&main, &["rev-parse", "HEAD"]);
    fs::write(main.join("seed"), "after")?;
    layr_ok(sb.home(), Some(&main), &["snap", "--amend", "-m", "after"]);
    let new = git(&main, &["rev-parse", "HEAD"]);
    assert_ne!(old, new);
    git(&sibling, &["update-ref", "refs/heads/main", &old]);
    let plan: Value = layr_json(sb.home(), Some(&main), &["sys", "migrate-git", "--json"]);
    assert_eq!(plan["refs"]["refs/heads/main"], new);
    Ok(())
}

#[test]
fn wal_recovery_is_reserved_for_project_open() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("wal", true);
    let wal = repo.project_dir.join("meta.sqlite-wal");
    let shm = repo.project_dir.join("meta.sqlite-shm");
    let db = repo.project_dir.join("meta.sqlite");
    // Save a crash image before closing the last connection checkpoints it.
    let writer = repo.db.connect()?;
    writer.execute_batch("PRAGMA wal_autocheckpoint=0; CREATE TABLE recovered(n INTEGER)")?;
    let image = fs::read(&db)?;
    let bytes = fs::read(&wal)?;
    assert!(bytes.len() > 32);
    drop(writer);
    drop(repo);
    fs::write(&db, image)?;
    fs::write(&wal, bytes)?;
    assert!(!shm.exists());
    let before = manifest(sb.home());
    for args in [&["--project", "app", "sys", "migrate-git"][..], &["sys", "migrate-git"]] {
        let out = layr_err(sb.home(), Some(&main), args);
        assert!(String::from_utf8_lossy(&out.stderr).contains("WAL"), "{out:?}");
    }
    assert_eq!(manifest(sb.home()), before);
    let opened = Repo::open(sb.home(), "app")?;
    opened.db.read(|db| Ok(db.execute_batch("SELECT * FROM recovered")?))?;
    Ok(())
}

#[test]
fn refuses_divergent_sqlite_owner() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("divergent", true);
    let base = git(&main, &["rev-parse", "HEAD"]);
    fs::write(main.join("seed"), "sqlite")?;
    layr_ok(sb.home(), Some(&main), &["snap", "-m", "sqlite"]);
    git(&main, &["reset", "--hard", &base]);
    git(&main, &["commit", "--allow-empty", "-m", "native"]);
    refused(&repo, &main, &["ambiguous refs/heads/main", "SQLite="]);
    Ok(())
}

#[test]
fn refuses_rewound_owner_even_with_line_history() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("rewind", true);
    let base = git(&main, &["rev-parse", "HEAD"]);
    fs::write(main.join("seed"), "sqlite")?;
    layr_ok(sb.home(), Some(&main), &["snap", "-m", "sqlite"]);
    git(&main, &["reset", "--hard", &base]);
    refused(&repo, &main, &["ambiguous refs/heads/main", "SQLite="]);
    Ok(())
}

#[test]
fn refuses_distinct_tags_on_one_history() -> anyhow::Result<()> {
    let (_sb, repo, main) = setup("tag-history", true);
    let other = PathBuf::from(repo.line_new("other", None, None)?.path);
    git(&main, &["tag", "--no-sign", "release"]);
    git(&other, &["commit", "--allow-empty", "-m", "later"]);
    git(&other, &["tag", "--no-sign", "release"]);
    refused(&repo, &main, &["ambiguous refs/tags/release"]);
    Ok(())
}

#[test]
fn refuses_conflicting_sqlite_stash() -> anyhow::Result<()> {
    let (_sb, repo, main) = setup("sql-stash", true);
    repo.set_ref("main", "refs/stash", &git(&main, &["rev-parse", "HEAD"]), false)?;
    fs::write(main.join("seed"), "saved")?;
    git(&main, &["stash", "push"]);
    refused(&repo, &main, &["ambiguous refs/stash", "SQLite="]);
    Ok(())
}

#[cfg(unix)]
#[test]
fn detached_line_survives_migration() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("detached", true);
    repo.line_new("earlier", None, None)?;
    let work = PathBuf::from(repo.line_new("fix:login", None, None)?.path);
    layr_ok(sb.home(), Some(&main), &["sys", "migrate-git", "--apply"]);
    fs::write(work.join("seed"), "new")?;
    layr_ok(sb.home(), Some(&work), &["snap", "-m", "change"]);
    layr_ok(sb.home(), Some(&work), &["status"]);
    layr_ok(sb.home(), Some(&work), &["land"]);
    layr_ok(sb.home(), Some(&main), &["close", "fix:login"]);
    Ok(())
}

#[test]
fn migration_preserves_hook_selection() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("hooks", true);
    let custom = PathBuf::from(repo.line_new("custom", None, None)?.path);
    let configured = PathBuf::from(repo.line_new("configured", None, None)?.path);
    for root in [&main, &custom, &configured] {
        fs::create_dir_all(root.join(".git/hooks"))?;
        fs::write(root.join(".git/hooks/pre-commit.sample"), "sample")?;
        if root != &main {
            fs::write(root.join(".git/hooks/pre-commit"), "custom")?;
        }
    }
    git(&configured, &["config", "core.hooksPath", ".githooks"]);
    let hooks = |root: &Path| git(root, &["config", "--default", "unset", "--get", "core.hooksPath"]);
    let inherited = hooks(&main);
    layr_ok(sb.home(), Some(&main), &["sys", "migrate-git", "--apply"]);
    assert_eq!(hooks(&main), inherited);
    assert_eq!(hooks(&configured), ".githooks");
    if inherited == "unset" {
        assert_eq!(Path::new(&hooks(&custom)), resolve_line_git_dir(&custom)?.join("hooks"));
    } else {
        assert_eq!(hooks(&custom), inherited);
    }
    Ok(())
}

#[test]
fn doctor_detects_interrupted_migration() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("interrupted", true);
    let doctor = || layr_ok(sb.home(), Some(&main), &["sys", "doctor"]);
    let stage = repo.project_dir.join("common.git.migrating");
    fs::create_dir(&stage)?;
    assert!(doctor().contains("common.git.migrating"));
    fs::rename(stage, repo.common_git())?;
    fs::write(repo.common_git().join("HEAD"), "ref: refs/heads/main\n")?;
    fs::create_dir(repo.common_git().join("worktrees"))?;
    assert!(doctor().contains("incomplete Git migration"));
    Ok(())
}

#[test]
fn only_git_stores_are_alternates() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("stores", true);
    fs::create_dir_all(sb.home().join("objects/packs"))?;
    fs::create_dir_all(repo.git_packs_dir())?;
    layr_ok(sb.home(), Some(&main), &["sys", "migrate-git", "--apply"]);
    let alts = fs::read_to_string(repo.common_git().join("objects/info/alternates"))?;
    assert_eq!(alts.lines().map(PathBuf::from).collect::<Vec<_>>(), [repo.pool.git_objects_dir(), repo.git_packs_dir()]);
    Ok(())
}

#[test]
fn refuses_foreign_alternates() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("alternates", true);
    fs::write(
        main.join(".git/objects/info/alternates"),
        format!("{}\n{}\n", repo.pool.git_objects_dir().display(), sb.dir().display()),
    )?;
    refused(&repo, &main, &["unsupported Git alternate"]);
    Ok(())
}

#[test]
fn refuses_dangling_symbolic_refs() -> anyhow::Result<()> {
    let (_sb, repo, main) = setup("symbolic", true);
    git(&main, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/gone"]);
    refused(&repo, &main, &["dangling", "refs/remotes/origin/gone"]);
    Ok(())
}

#[test]
fn home_can_move_before_and_after_migration() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("relocated", true);
    let tip = git(&main, &["rev-parse", "HEAD"]);
    drop(repo);
    let moved = sb.dir().join("moved");
    fs::rename(sb.home(), &moved)?;
    let line = moved.join("projects/app/lines/main");
    layr_ok(&moved, Some(&line), &["sys", "migrate-git"]);
    layr_ok(&moved, Some(&line), &["sys", "migrate-git", "--apply"]);
    fs::rename(&moved, sb.home())?;
    layr_ok(sb.home(), Some(&main), &["status"]);
    assert_eq!(git(&main, &["rev-parse", "HEAD"]), tip);
    Ok(())
}

#[test]
fn stale_managed_remotes_leave_no_worktree_overrides() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("remotes", true);
    for name in ["origin", "gone"] {
        layr_ok(sb.home(), Some(&main), &["remote", "add", "--local", name, "git@github.com:org/old.git"]);
    }
    git(&main, &["config", "remote.origin.prune", "true"]);
    let mut cfg = repo.load_project_local_config()?;
    cfg.remotes.remove("gone");
    cfg.remotes.get_mut("origin").unwrap().url = "git@github.com:org/new.git".into();
    repo.save_repo_config(&cfg)?;
    layr_ok(sb.home(), Some(&main), &["sys", "migrate-git", "--apply"]);
    let remotes = git(&main, &["remote", "-v"]);
    assert_eq!(remotes.lines().count(), 2, "{remotes}");
    assert!(remotes.contains("new.git") && !remotes.contains("old.git"));
    assert_eq!(git(&main, &["config", "remote.origin.prune"]), "true");
    let keys = git(&main, &["config", "--worktree", "--name-only", "--list"]);
    assert!(!keys.contains("core.repositoryformatversion") && !keys.contains("extensions."), "{keys}");
    Ok(())
}

#[test]
fn backfills_missing_storage_ids_only_on_apply() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("legacy-ids", true);
    repo.line_new("parked", None, None)?;
    layr_ok(sb.home(), Some(&main), &["sys", "archive", "parked"]);
    repo.db.write(|tx| {
        Ok(tx.execute_batch(
            "UPDATE lines SET storage_id=NULL;
        UPDATE archived_lines SET row_json=json_set(row_json,'$.storage_id',NULL)",
        )?)
    })?;
    let plan = || layr_ok(sb.home(), Some(&main), &["sys", "migrate-git"]);
    let first = plan();
    assert!(first.contains("preview"));
    assert_eq!(plan(), first);
    assert!(repo.get_line("main")?.unwrap().storage_id.is_none());
    layr_ok(sb.home(), Some(&main), &["sys", "migrate-git", "--apply"]);
    layr_ok(sb.home(), Some(&main), &["sys", "restore", "parked"]);
    assert!(repo.get_line("parked")?.unwrap().storage_id.is_some());
    let id = repo.get_line("main")?.unwrap().storage_id.unwrap();
    assert_eq!(resolve_line_git_dir(&main)?, repo.common_git().canonicalize()?.join("worktrees").join(id));
    layr_ok(sb.home(), Some(&main), &["status"]);
    Ok(())
}

#[test]
fn branch_exchange_holds_migration_gate() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("gate", true);
    let tip = layr_objects::GitOid::from_hex(&git(&main, &["rev-parse", "HEAD"]))?;
    let gate = fs::File::create(repo.project_dir.join("locks/git-migration.lock"))?;
    gate.try_lock()?;
    gate.unlock()?;
    repo.sync_git_branch("origin", "main", |_| {
        assert!(matches!(gate.try_lock(), Err(fs::TryLockError::WouldBlock)));
        Ok((tip, ()))
    })?;
    // The exclusive publisher must acquire the gate and see the exchanged tip.
    let report: Value = layr_json(sb.home(), Some(&main), &["sys", "migrate-git", "--apply", "--json"]);
    assert_eq!(report["refs"]["refs/remotes/origin/main"], tip.to_hex());
    gate.try_lock()?;
    Ok(())
}

#[test]
fn rejects_private_ref_collisions_within_one_mirror() -> anyhow::Result<()> {
    let (_sb, repo, main) = setup("private", true);
    let oid = git(&main, &["rev-parse", "HEAD"]);
    fs::write(main.join(".git/packed-refs"), format!("{oid} refs/worktree/a\n{oid} refs/worktree/A/b\n"))?;
    refused(&repo, &main, &["collision", "refs/worktree/a"]);
    Ok(())
}

/// A legacy namespace-detached line whose conflicting ref was packed still keeps `layr-detached`.
#[test]
fn preserves_packed_namespace_detached_lines() -> anyhow::Result<()> {
    let (sb, repo, main) = setup("packed-detached", true);
    layr_ok(sb.home(), Some(&main), &["ref", "set", "refs/heads/topic/nested", "@"]);
    let topic = PathBuf::from(repo.line_new("topic", None, None)?.path);
    assert!(!fs::read_to_string(topic.join(".git/HEAD"))?.starts_with("ref: "));
    // Packing refs prunes the loose `.git/refs/heads/topic/` directory.
    git(&topic, &["pack-refs", "--all"]);
    assert!(!topic.join(".git/refs/heads/topic").exists());
    layr_ok(sb.home(), Some(&main), &["sys", "migrate-git", "--apply"]);
    let dg = resolve_line_git_dir(&topic)?;
    assert_eq!(fs::read_to_string(dg.join("layr-detached"))?, "refs/heads/topic");
    fs::write(topic.join("seed"), "next")?;
    layr_ok(sb.home(), Some(&topic), &["snap", "-m", "after migrate"]);
    layr_ok(sb.home(), Some(&main), &["land", "topic"]);
    layr_ok(sb.home(), Some(&main), &["close", "topic"]);
    Ok(())
}
