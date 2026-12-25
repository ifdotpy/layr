#![cfg(unix)]
// # ci: macos overlayfs
use layr_core::{CommitOptions, Repo};
use layr_objects::{GitObjKind, GitOid, git_hash};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

#[test]
fn work_tree_freezes_disk_without_moving_heads_or_index_and_pins_objects() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("work-tree-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "example")?;
    let main = repo.get_line("main")?.unwrap();
    let dir = Path::new(&main.path);
    let git = |args: &[&str]| {
        let out = Command::new("git").current_dir(dir).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    fs::write(dir.join(".gitignore"), "ignored\n")?;
    fs::write(dir.join("data"), "original")?;
    fs::write(dir.join("delete"), "old")?;
    fs::write(dir.join(".gitmodules"), "")?;
    fs::create_dir(dir.join("nested"))?;
    symlink("../data", dir.join("nested/old-link"))?;
    let base = repo.commit("main", CommitOptions { message: "baseline".into(), ..Default::default() })?[0].oid.clone();
    let original = repo.scan_line_workspace(&repo.get_line("main")?.unwrap())?;
    assert_eq!(repo.write_git_tree_from_flat(&original["main"])?.to_hex(), git(&["rev-parse", "HEAD^{tree}"]));
    fs::write(dir.join("data"), "staged")?;
    git(&["add", "data"]);
    fs::create_dir(dir.join("module"))?;
    git(&["update-index", "--add", "--cacheinfo", &format!("160000,{base},module")]);
    let index = fs::read(layr_core::resolve_line_git_dir(dir)?.join("index"))?;
    fs::write(dir.join("data"), "work")?;
    fs::write(dir.join("ignored"), "irrelevant")?;
    fs::remove_file(dir.join("delete"))?;
    fs::write(dir.join("new"), "added")?;
    fs::set_permissions(dir.join("new"), fs::Permissions::from_mode(0o755))?;
    symlink("data", dir.join("link"))?;
    let raw = std::ffi::OsStr::from_bytes(b"../raw-\xff");
    symlink(raw, dir.join("nested/new-link"))?;
    let before = repo.op_log(1)?[0].op_id.clone();
    let snapshot = repo.capture_work_tree("main", &base)?;
    let id = &snapshot.tree_id;
    assert!(repo.matches_work_tree("main", id, &snapshot.layer_heads)?);
    fs::write(dir.join("data"), "changed while queued")?;
    assert!(!repo.matches_work_tree("main", id, &snapshot.layer_heads)?);
    assert!(!repo.pool.has_git(&git_hash(GitObjKind::Blob, b"changed while queued")));
    assert_eq!(repo.op_log(1)?[0].op_id, before);
    assert_eq!(git(&["rev-parse", "HEAD"]), base);
    assert_eq!(git(&["show", ":data"]), "staged");
    assert_eq!(fs::read(layr_core::resolve_line_git_dir(dir)?.join("index"))?, index);
    assert_eq!(repo.get_ref("main", "refs/heads/main")?.unwrap().target_oid, base);
    assert!(repo.capture_work_tree("main", "wrong-base").is_err());

    let orphan = repo.pool.put_git_object(GitObjKind::Blob, b"unrelated garbage")?;
    Repo::gc_all_projects(&home, Duration::ZERO)?;
    assert!(!repo.pool.has_git(&orphan));
    assert_eq!(git(&["cat-file", "-t", id]), "tree");
    assert_eq!(git(&["show", &format!("{id}:data")]), "work");
    assert!(git(&["ls-tree", id, "module"]).contains(&format!("160000 commit {base}")));
    let mut run = repo.get_line("main")?.unwrap();
    run.path = home.join("isolated").display().to_string();
    run.mount_kind = "ephemeral".to_string();
    let dest = Path::new(&run.path);
    repo.materialize_line_layers(&run)?;
    repo.apply_work_tree(&run, &snapshot)?;
    assert_eq!(fs::read(dest.join("data"))?, b"work");
    assert_eq!(fs::read_link(dest.join("link"))?, Path::new("data"));
    assert_eq!(fs::read_link(dest.join("nested/new-link"))?, Path::new(raw));
    assert_eq!(fs::read(dest.join("new"))?, b"added");
    assert_ne!(dest.join("new").metadata()?.permissions().mode() & 0o111, 0);
    assert!(!dest.join("delete").exists() && !dest.join("ignored").exists());
    assert!(dest.join("module").is_dir());
    let oid = GitOid::from_hex(id)?;
    drop(snapshot);
    Repo::gc_all_projects(&home, Duration::ZERO)?;
    assert!(!repo.pool.has_git(&oid));
    fs::remove_dir_all(home)?;
    Ok(())
}

#[test]
fn work_tree_rejects_unsaved_upper_files_without_copying_them_to_git() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("work-tree-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "example")?;
    repo.create_private_layer("private", vec!["secret*".to_string()])?;
    let line = repo.get_line("main")?.unwrap();
    let dir = Path::new(&line.path);
    fs::write(dir.join("public"), "visible")?;
    let base = repo.commit("main", CommitOptions { message: "public".into(), ..Default::default() })?[0].oid.clone();
    fs::write(dir.join("secret"), "hidden")?;
    assert!(repo.capture_work_tree("main", &base).is_err());
    let private = repo.commit("main", CommitOptions { message: "private".into(), ..Default::default() })?[0].oid.clone();
    let snapshot = repo.capture_work_tree("main", &base)?;
    assert_eq!(snapshot.layer_heads["private"], private);
    assert!(repo.matches_work_tree("main", &snapshot.tree_id, &snapshot.layer_heads)?);
    fs::write(dir.join("secret"), "another value")?;
    assert!(repo.matches_work_tree("main", &snapshot.tree_id, &snapshot.layer_heads).is_err());
    assert_eq!(snapshot.tree_id, repo.get_commit(&base)?.unwrap().tree_id);
    assert!(!repo.pool.has_git(&git_hash(GitObjKind::Blob, b"hidden")));
    drop(snapshot);
    fs::remove_dir_all(home)?;
    Ok(())
}

#[test]
fn live_fork_checks_both_sides_before_publication() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("fork-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "demo")?;
    repo.create_private_layer("private", vec!["local".into()])?;
    let src = repo.get_line("main")?.unwrap();
    let root = Path::new(&src.path);
    fs::write(root.join("input"), "original")?;
    fs::write(root.join("local"), "unsaved")?;
    for name in ["moving-source", "changed-copy"] {
        let result = repo.create_native_line(name, None, None, true, Some(&src), |copy| {
            let path = if name == "moving-source" { root.join("input") } else { Path::new(&copy.path).join("local") };
            Ok(fs::write(path, "changed")?)
        });
        assert!(result.unwrap_err().to_string().contains("input_changed"));
        assert!(repo.get_line(name)?.is_none() && !root.with_file_name(name).exists());
        assert!(repo.get_ref("main", &format!("refs/heads/{name}"))?.is_none());
    }
    let replaced = root.with_file_name("replaced");
    let result = repo.create_native_line("replaced", None, None, true, Some(&src), |_| -> anyhow::Result<()> {
        fs::rename(&replaced, root.with_file_name("original"))?;
        fs::create_dir(&replaced)?;
        fs::write(replaced.join("draft"), "keep")?;
        anyhow::bail!("stop before publication")
    });
    assert!(result.is_err());
    assert_eq!(fs::read(replaced.join("draft"))?, b"keep");
    let copy = repo.line_fork("main", "copy")?;
    assert_eq!(fs::read(Path::new(&copy.path).join("local"))?, b"unsaved");
    assert!(!repo.pool.has_git(&git_hash(GitObjKind::Blob, b"unsaved")));
    fs::remove_dir_all(home)?;
    Ok(())
}

fn set_dir_mtime(dir: &Path, secs: u64) -> anyhow::Result<()> {
    Ok(fs::File::open(dir)?.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))?)
}

/// On APFS an older directory mtime also moves its birth time back. The fork
/// must still recognize its own workspace root when the source root is old or
/// a step before publication lowers the new root's mtime.
#[test]
fn fork_keeps_root_identity_when_root_mtime_moves_back() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("fork-mtime-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "demo")?;
    let src = repo.get_line("main")?.unwrap();
    let root = Path::new(&src.path);
    fs::write(root.join("dirty"), "unsaved")?;
    set_dir_mtime(root, 1_577_836_800)?;
    let copy = repo.line_fork("main", "old-source")?;
    assert_eq!(fs::read(Path::new(&copy.path).join("dirty"))?, b"unsaved");
    let src = repo.get_line("main")?.unwrap();
    // A failed fork must still recognize and remove its own lowered root.
    let result = repo.create_native_line("failed", None, None, true, Some(&src), |copy| -> anyhow::Result<()> {
        set_dir_mtime(Path::new(&copy.path), 1_577_836_800)?;
        anyhow::bail!("stop before publication")
    });
    assert!(result.unwrap_err().to_string().contains("stop before publication"));
    assert!(repo.get_line("failed")?.is_none() && !repo.project_dir.join("lines/failed").exists());
    let (lowered, ()) = repo.create_native_line("lowered", None, None, true, Some(&src), |copy| {
        set_dir_mtime(Path::new(&copy.path), 1_577_836_800)
    })?;
    assert_eq!(fs::read(Path::new(&lowered.path).join("dirty"))?, b"unsaved");
    fs::remove_dir_all(home)?;
    Ok(())
}

/// A root swapped for an identical copy before publication must fail closed,
/// and the cleanup must leave the replacement alone.
#[test]
fn fork_rejects_replaced_root_with_identical_content() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("fork-swap-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "demo")?;
    let src = repo.get_line("main")?.unwrap();
    fs::write(Path::new(&src.path).join("dirty"), "unsaved")?;
    let result = repo.create_native_line("swapped", None, None, true, Some(&src), |copy| -> anyhow::Result<()> {
        let path = Path::new(&copy.path);
        let moved = home.join("moved");
        fs::rename(path, &moved)?;
        let out = Command::new("cp").arg("-pR").arg(&moved).arg(path).output()?;
        anyhow::ensure!(out.status.success(), "cp: {}", String::from_utf8_lossy(&out.stderr));
        Ok(())
    });
    let err = result.unwrap_err().to_string();
    assert!(err.contains("workspace directory replaced"), "{err}");
    let swapped = repo.project_dir.join("lines/swapped");
    assert!(repo.get_line("swapped")?.is_none());
    assert_eq!(fs::read(swapped.join("dirty"))?, b"unsaved");
    fs::remove_dir_all(home)?;
    Ok(())
}

#[test]
fn retry_preserves_interrupted_copies_and_refuses_replaced_roots() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("claim-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "demo")?;
    let lines = repo.project_dir.join("lines");
    let dst = lines.join("copy");
    let interrupt = || -> anyhow::Result<()> {
        let _lock = repo.lock_line_creation("copy", None)?;
        repo.create_line_dir("copy")?;
        fs::write(dst.join("draft"), "keep")?;
        // Simulate interruption before DB registration.
        Ok(())
    };
    interrupt()?;
    fs::rename(&dst, lines.join("moved"))?;
    fs::create_dir(&dst)?;
    fs::write(dst.join("other"), "external")?;
    assert!(repo.line_fork("main", "copy").is_err());
    assert_eq!(fs::read(dst.join("other"))?, b"external");
    fs::remove_dir_all(&dst)?;
    fs::rename(lines.join("moved"), &dst)?; // The failed retry must retain the proof.
    if dst.metadata()?.created().is_ok() {
        repo.line_fork("main", "copy")?;
        let saved = fs::read_dir(&repo.project_dir)?.flatten()
            .find(|e| e.file_name().to_string_lossy().starts_with("interrupted-")).unwrap();
        assert_eq!(fs::read(saved.path().join("draft"))?, b"keep");
        assert!(!dst.join("draft").exists());
    } else {
        assert!(repo.line_fork("main", "copy").is_err());
    }
    fs::remove_dir_all(home)?;
    Ok(())
}

#[test]
fn discovery_waits_for_a_busy_project() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("busy-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "demo")?;
    // The locker stands in for another process. Drop this handle first: its
    // idle shared connection would itself block the exclusive lock.
    let (db, path) = (repo.db.clone(), repo.project_dir.join("lines/main"));
    drop(repo);
    let conn = db.connect()?;
    drop(db);
    conn.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")?;
    let probe = std::thread::spawn({
        let home = home.clone();
        move || Repo::discover(home, &path)
    });
    std::thread::sleep(Duration::from_millis(250));
    drop(conn);
    assert_eq!(probe.join().unwrap()?.1, "main");
    fs::remove_dir_all(home)?;
    Ok(())
}

#[test]
fn empty_attach_and_parallel_restore_leave_no_staging_directories() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("attach-{}", uuid::Uuid::now_v7()));
    let dst = home.with_extension("attached");
    let repo = Repo::init(&home, "demo")?;
    fs::create_dir(&dst)?;
    let dep = repo.project_dir.join("lines/main/dep");
    fs::create_dir(&dep)?;
    for i in 0..64 { fs::write(dep.join(format!("file{i}")), "input")?; }
    repo.commit("main", CommitOptions { message: "baseline".into(), ..Default::default() })?;
    let copy = repo.line_new("copy", None, Some(&dst))?;
    assert_eq!(fs::read_dir(dst.join("dep"))?.count(), 64);
    // Undo and import can populate an existing line before its Git mirror exists.
    fs::remove_dir_all(&dst)?;
    repo.materialize_line_layers(&copy)?;
    assert_eq!(fs::read_dir(dst.join("dep"))?.count(), 64);
    assert_eq!(fs::read(dst.join("dep/file0"))?, b"input");
    fs::remove_dir_all(dst)?;
    fs::remove_dir_all(home)?;
    Ok(())
}
