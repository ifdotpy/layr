//! `layr sys archive` / `layr sys restore`: archived lines leave every line walk, keep every
//! byte (commits, uncommitted, untracked and ignored files, `.git` index and reflog) and come
//! back intact. GC and cache GC keep what only archived lines hold.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::support::{RepoFixture, layr_json, tmp_dir};

/// Path -> (kind, mode, mtime ns, content or link target) for every entry under `root`.
fn snapshot(root: &Path, skip_git: bool) -> BTreeMap<String, (char, u32, i128, Vec<u8>)> {
    use std::os::unix::fs::MetadataExt;
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if skip_git && (rel == ".git" || rel.starts_with(".git/")) {
                continue;
            }
            let m = fs::symlink_metadata(&p).unwrap();
            let mtime = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
            let entry = if m.file_type().is_symlink() {
                ('l', m.mode(), mtime, fs::read_link(&p).unwrap().into_os_string().into_encoded_bytes())
            } else if m.is_dir() {
                stack.push(p.clone());
                ('d', m.mode(), mtime, Vec::new())
            } else {
                ('f', m.mode(), mtime, fs::read(&p).unwrap())
            };
            out.insert(rel, entry);
        }
    }
    out
}

fn names(fx: &RepoFixture) -> Vec<String> {
    let lines: Vec<serde_json::Value> = layr_json(fx.sb.home(), Some(&fx.main), &["line", "list", "--json"]);
    let mut out: Vec<String> = lines.iter().filter_map(|l| l["name"].as_str().map(str::to_string)).collect();
    out.sort();
    out
}

fn status_files(fx: &RepoFixture, line: &Path) -> serde_json::Value {
    let st: serde_json::Value = layr_json(fx.sb.home(), Some(line), &["status", "--json"]);
    st["changes_by_layer"].clone()
}

fn repo(fx: &RepoFixture) -> layr_core::Repo {
    layr_core::Repo::open(fx.sb.home(), &fx.project).unwrap()
}

fn rev(fx: &RepoFixture, dir: &Path) -> String {
    fx.layr(dir, ["rev-parse", "@"]).ok().unwrap().stdout.trim().to_string()
}

/// Remove every root GC could use for `line` except the archive itself: its refs in all layers
/// and the whole op log.
fn drop_other_roots(fx: &RepoFixture, line: &str) {
    repo(fx)
        .db
        .write(|tx| {
            tx.execute(
                "DELETE FROM refs WHERE name = ?1 OR name LIKE 'refs/layers/%/heads/' || ?2",
                [format!("refs/heads/{line}"), line.to_string()],
            )?;
            tx.execute("DELETE FROM op_log", [])?;
            Ok(())
        })
        .unwrap();
}

fn git_has(dir: &Path, oid: &str) -> bool {
    std::process::Command::new("git").current_dir(dir).args(["cat-file", "-e", oid]).status().unwrap().success()
}

/// A commit only the line's `.git` reflog holds: snap, then amend it away.
fn reflog_only_commit(fx: &RepoFixture, dir: &Path, file: &str) -> String {
    fs::write(dir.join(file), "v1\n").unwrap();
    fx.layr(dir, ["snap", "-m", "before amend"]).ok().unwrap();
    let old = rev(fx, dir);
    fs::write(dir.join(file), "v2\n").unwrap();
    fx.layr(dir, ["snap", "--amend", "-m", "after amend"]).ok().unwrap();
    assert_ne!(rev(fx, dir), old);
    old
}

fn err_text(fx: &RepoFixture, dir: &Path, args: &[&str]) -> String {
    let e = fx.layr(dir, args).fails().unwrap();
    format!("{}{}", e.stdout, e.stderr)
}

/// Move `created_at` and every commit time of `line` back by `days`.
fn age_line(fx: &RepoFixture, line: &str, days: i64) {
    let old = layr_core::now_unix() - days * 86_400;
    repo(fx)
        .db
        .write(|tx| {
            tx.execute("UPDATE lines SET created_at = ?1 WHERE name = ?2", rusqlite::params![old, line])?;
            tx.execute("UPDATE commits SET timestamp = MIN(timestamp, ?1)", [old])?;
            Ok(())
        })
        .unwrap();
}

/// Archive and restore a clean line and a dirty line (modified, untracked, ignored, staged,
/// symlink, executable, nested folder, a private-layer head and a commit only its reflog holds).
/// Its refs and the op log are deleted while it is archived, so only the archive keeps those
/// commits through `sys gc`. After restore the workspace, `.git/index` and status are identical.
#[test]
fn archive_and_restore_are_byte_identical_and_gc_keeps_archived_history() {
    let fx = RepoFixture::init("line-archive", "app");
    fs::write(fx.main.join(".gitignore"), "*.log\n").unwrap();
    fs::write(fx.main.join("app.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    fx.layr(&fx.main, ["layer", "create", "private", "--paths", ".env*"]).ok().unwrap();
    fx.layr(&fx.main, ["fork", "clean"]).ok().unwrap();
    fx.layr(&fx.main, ["fork", "dirty"]).ok().unwrap();
    let (clean, dirty) = (fx.line("clean"), fx.line("dirty"));

    fs::write(dirty.join(".env"), "TOKEN=only-dirty\n").unwrap();
    fx.layr(&dirty, ["snap", "--layer", "private", "-m", "private on dirty"]).ok().unwrap();
    let reflog_only = reflog_only_commit(&fx, &dirty, "only_here.rs");
    let dirty_head = rev(&fx, &dirty);
    fs::write(dirty.join("app.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
    fs::write(dirty.join("untracked.txt"), "new file\n").unwrap();
    fs::write(dirty.join("build.log"), "ignored but kept\n").unwrap();
    fs::create_dir_all(dirty.join("nested/deep")).unwrap();
    fs::write(dirty.join("nested/deep/x.bin"), [0u8, 1, 2, 255]).unwrap();
    std::os::unix::fs::symlink("app.rs", dirty.join("link.rs")).unwrap();
    fs::write(dirty.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(dirty.join("run.sh"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::process::Command::new("git").current_dir(&dirty).args(["add", "untracked.txt"]).status().unwrap();

    let before_ws = snapshot(&dirty, true);
    let before_index = fs::read(layr_core::resolve_line_git_dir(&dirty).unwrap().join("index")).unwrap();
    let before_status = status_files(&fx, &dirty);
    let before_clean = snapshot(&clean, true);
    assert!(before_status.to_string().contains("untracked.txt"), "{before_status}");

    let out = fx.layr(&fx.main, ["sys", "archive", "clean", "dirty"]).ok().unwrap().stdout;
    assert!(out.contains("Archived line 'dirty'") && out.contains("changed files kept"), "{out}");
    assert!(!dirty.exists() && !clean.exists());
    assert_eq!(names(&fx), ["main"]);
    let listed: Vec<serde_json::Value> = layr_json(fx.sb.home(), Some(&fx.main), &["sys", "archive", "--list", "--json"]);
    assert_eq!(listed.iter().map(|a| a["name"].as_str().unwrap()).collect::<Vec<_>>(), ["clean", "dirty"]);

    assert!(err_text(&fx, &fx.main, &["fork", "dirty"]).contains("is archived"));
    assert!(err_text(&fx, &fx.main, &["sys", "archive", "dirty"]).contains("already archived"));

    // Only the archive roots dirty's history now.
    drop_other_roots(&fx, "dirty");
    fs::write(fx.main.join("main_moves.rs"), "pub const M: u8 = 1;\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "main moves on"]).ok().unwrap();
    fx.layr(&fx.main, ["sys", "gc", "--grace-secs", "0"]).ok().unwrap();

    fx.layr(&fx.main, ["sys", "restore", "dirty", "clean"]).ok().unwrap();
    assert_eq!(snapshot(&dirty, true), before_ws, "dirty workspace must be byte-identical after restore");
    assert_eq!(snapshot(&clean, true), before_clean, "clean workspace must be byte-identical after restore");
    assert_eq!(
        fs::read(layr_core::resolve_line_git_dir(&dirty).unwrap().join("index")).unwrap(),
        before_index,
        ".git/index must survive"
    );
    assert_eq!(status_files(&fx, &dirty), before_status);
    assert_eq!(rev(&fx, &dirty), dirty_head);
    assert!(git_has(&dirty, &dirty_head), "archived head must survive GC");
    assert!(git_has(&dirty, &reflog_only), "a commit only the archived reflog holds must survive GC");
    let private = fx.layr(&dirty, ["git", "show", "@", "--layer", "private"]).ok().unwrap().stdout;
    assert!(private.contains("private on dirty"), "archived private head must survive GC: {private}");
    let git_log =
        std::process::Command::new("git").current_dir(&dirty).args(["log", "--oneline", "-1", "main"]).output().unwrap();
    assert!(String::from_utf8_lossy(&git_log.stdout).contains("main moves on"), "restored mirror must see the new main");
    assert_eq!(names(&fx), ["clean", "dirty", "main"]);
    let listed: Vec<serde_json::Value> = layr_json(fx.sb.home(), Some(&fx.main), &["sys", "archive", "--list", "--json"]);
    assert!(listed.is_empty());
    fx.layr(&dirty, ["snap", "-m", "after restore"]).ok().unwrap();
}

/// A crash after the DB update and before the rename leaves the folder in `lines/`. GC must
/// scan that folder's `.git`, and restore must accept it in place.
#[test]
fn crash_between_db_update_and_rename_keeps_objects_and_restores() {
    let fx = RepoFixture::init("line-archive-crash", "app");
    fs::write(fx.main.join("a.txt"), "a\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    fx.layr(&fx.main, ["fork", "feat"]).ok().unwrap();
    let feat = fx.line("feat");
    let reflog_only = reflog_only_commit(&fx, &feat, "f.txt");
    fs::write(feat.join("wip.txt"), "unsaved\n").unwrap();
    let before = snapshot(&feat, true);

    fx.layr(&fx.main, ["sys", "archive", "feat"]).ok().unwrap();
    let archived = repo(&fx).get_archived_line("feat").unwrap().unwrap();
    fs::rename(&archived.archive_dir, &feat).unwrap(); // the state a crash leaves behind
    drop_other_roots(&fx, "feat");
    fx.layr(&fx.main, ["sys", "gc", "--grace-secs", "0"]).ok().unwrap();

    fx.layr(&fx.main, ["sys", "restore", "feat"]).ok().unwrap();
    assert_eq!(snapshot(&feat, true), before);
    assert!(git_has(&feat, &reflog_only), "GC must scan the folder left in lines/");
}

/// `undo` refuses while the line it would bring back is archived and works again after restore.
#[test]
fn undo_is_refused_while_archived_and_works_after_restore() {
    let fx = RepoFixture::init("line-archive-undo", "app");
    fs::write(fx.main.join("a.txt"), "a\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    fx.layr(&fx.main, ["fork", "feat"]).ok().unwrap();
    fs::write(fx.main.join("b.txt"), "b\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "second"]).ok().unwrap();
    let second = rev(&fx, &fx.main);
    fx.layr(&fx.main, ["sys", "archive", "feat"]).ok().unwrap();
    assert!(err_text(&fx, &fx.main, &["undo"]).contains("diverged"));
    assert_eq!(rev(&fx, &fx.main), second);
    fx.layr(&fx.main, ["sys", "restore", "feat"]).ok().unwrap();
    fx.layr(&fx.main, ["undo"]).ok().unwrap();
    assert_ne!(rev(&fx, &fx.main), second, "undo must work again after restore");
}

/// `layr cache gc` keeps the cache entries and the work-slot store of an archived line.
#[test]
fn cache_gc_keeps_archived_caches_and_work_slots() {
    let fx = RepoFixture::init("line-archive-cache", "app");
    fs::write(fx.main.join("layr.toml"), "[caches.sdk]\npath = \".sdk\"\nadapter = \"none\"\n").unwrap();
    fs::create_dir_all(fx.main.join(".sdk")).unwrap();
    for i in 0..4 {
        fs::write(fx.main.join("ver.txt"), format!("{i}\n")).unwrap();
        fx.layr(&fx.main, ["snap", "-m", &format!("c{i}")]).ok().unwrap();
        fs::write(fx.main.join(".sdk/ver"), format!("sdk-{i}")).unwrap();
        fx.layr(&fx.main, ["cache", "save", "sdk"]).ok().unwrap();
    }
    let c1 = fx.layr(&fx.main, ["git", "rev-parse", "HEAD~2"]).ok().unwrap().stdout.trim().to_string();
    fx.layr(&fx.main, ["fork", "open-feat", "--from", &c1]).ok().unwrap();
    let r = repo(&fx);
    let sid = r.get_line("open-feat").unwrap().unwrap().storage_id.unwrap();
    let slot = fx.sb.home().join("projects/app/caches").join(layr_core::WORK_SLOTS_DIR).join(&sid);
    fs::create_dir_all(&slot).unwrap();
    fs::write(slot.join("0.lock"), "").unwrap();
    let old_ts = layr_core::now_unix() - layr_cache::EVICT_PROTECT_RECENT_SECS - 120;
    r.db.write(|tx| {
        tx.execute("UPDATE cache_entries SET created_at = ?1, last_used_at = ?1", [old_ts])?;
        Ok(())
    })
    .unwrap();

    let move_lock = fx.sb.home().join("projects/app/locks/archive-move.lock");
    fx.layr(&fx.main, ["cache", "gc", "--dry-run", "--json"]).ok().unwrap();
    assert!(!move_lock.exists(), "a dry run must not create the archive-move lock");
    fx.layr(&fx.main, ["sys", "archive", "open-feat"]).ok().unwrap();
    let gc: serde_json::Value = fx.layr(&fx.main, ["cache", "gc", "--json"]).json().unwrap();
    assert_eq!(gc["kept_cache_entries"].as_u64(), Some(3), "C1 is held by the archived line: {gc}");
    assert_eq!(gc["evicted_cache_entries"].as_u64(), Some(1), "{gc}");
    assert!(slot.join("0.lock").exists(), "work slot of an archived line must stay");
}

/// The policy archives an aged line from `sys sweep`, keeps a line whose only recent change is a
/// deletion, shows plans without changing anything, and never takes a line in use.
#[test]
fn archive_policy_is_dry_run_by_default_and_fails_closed() {
    let fx = RepoFixture::init("line-archive-policy", "app");
    fs::write(fx.main.join("a.txt"), "a\n").unwrap();
    fs::create_dir_all(fx.main.join("docs")).unwrap();
    fs::write(fx.main.join("docs/old.md"), "old\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    for n in ["idle", "busy", "here", "deleted", "fresh"] {
        fx.layr(&fx.main, ["fork", n]).ok().unwrap();
    }

    assert!(err_text(&fx, &fx.main, &["sys", "archive"]).contains("--inactive-days"));

    let mut sleeper = std::process::Command::new("sleep").arg("60").current_dir(fx.line("busy")).spawn().unwrap();
    let plan = fx.layr(&fx.line("here"), ["sys", "archive", "--inactive-days", "0"]).ok().unwrap().stdout;
    assert!(plan.contains("would archive") && plan.contains("idle"), "{plan}");
    assert!(plan.contains("busy") && plan.contains(&format!("process {}", sleeper.id())), "{plan}");
    assert!(plan.contains("here") && plan.contains("current line"), "{plan}");
    assert_eq!(names(&fx).len(), 6, "a plan changes nothing");
    let _ = sleeper.kill();
    let _ = sleeper.wait();

    // Age everything except `fresh`; `deleted` then deletes a tracked file now.
    for n in ["idle", "busy", "here", "deleted"] {
        age_line(&fx, n, 10);
    }
    fs::remove_file(fx.line("deleted").join("docs/old.md")).unwrap();
    let plan = fx.layr(&fx.main, ["sys", "archive", "--inactive-days", "5"]).ok().unwrap().stdout;
    assert!(plan.contains("idle") && !plan.contains("deleted") && !plan.contains("fresh"), "a deletion is activity: {plan}");

    fx.layr(&fx.main, ["sys", "config", "set", "lines.archive_after_days", "5"]).ok().unwrap();
    let listed = fx.layr(&fx.main, ["sys", "config", "list"]).ok().unwrap().stdout;
    assert!(listed.contains("lines.archive_after_days=5"), "{listed}");
    let r = repo(&fx);
    r.db.write(|tx| {
        tx.execute("UPDATE lines SET write_activity_at = NULL, write_activity_gen = 41 WHERE name = 'idle'", [])?;
        Ok(())
    })
    .unwrap();
    let dry = fx.layr(&fx.main, ["sys", "sweep", "--dry-run"]).ok().unwrap().stdout;
    assert!(dry.contains("would archive") && dry.contains("idle"), "{dry}");
    assert_eq!(names(&fx).len(), 6, "sweep --dry-run changes nothing");
    let idle = r.get_line("idle").unwrap().unwrap();
    assert_eq!((idle.write_activity, idle.write_activity_gen), (layr_core::WriteActivity::Unrecorded, 41));
    let swept: serde_json::Value = fx.layr(&fx.main, ["sys", "sweep", "--json"]).json().unwrap();
    assert!(swept["line_activity"]["recorded"].as_array().unwrap().iter().any(|v| v == "idle"), "{swept}");
    let saved = r.get_archived_line("idle").unwrap().unwrap().record;
    assert_eq!((saved.write_activity, saved.write_activity_gen), (layr_core::WriteActivity::Recorded(0), 42));
    assert!(!saved.pending_workspace_op);
    let archived: Vec<&str> = swept["lines"]["archived"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(archived, ["busy", "here", "idle"], "{swept}");
    assert_eq!(names(&fx), ["deleted", "fresh", "main"]);
    let cache_sweep: serde_json::Value = fx.layr(&fx.main, ["cache", "sweep", "--json"]).json().unwrap();
    assert!(cache_sweep.get("line_activity").is_none());
    assert!(cache_sweep.get("lines").is_none(), "cache sweep never runs the policy: {cache_sweep}");
    fx.layr(&fx.main, ["sys", "restore", "idle", "busy", "here"]).ok().unwrap();
    let restored = r.get_line("idle").unwrap().unwrap();
    assert_eq!((restored.write_activity, restored.write_activity_gen), (layr_core::WriteActivity::Unrecorded, 43));
}

/// Archive refuses `main`, attached folders, pending updates, legacy FSKit views, linked Git
/// worktrees, a command running inside the line, and (on macOS) a mount inside the line.
#[test]
fn archive_refuses_lines_it_cannot_move_safely() {
    let fx = RepoFixture::init("line-archive-refuse", "app");
    fs::write(fx.main.join("a.txt"), "a\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    for n in ["pend", "fskit", "wt", "cwd", "mnt"] {
        fx.layr(&fx.main, ["fork", n]).ok().unwrap();
    }
    let attach_dir: PathBuf = tmp_dir("archive-attach").join("att");
    fx.layr(&fx.main, ["fork", "att", "--attach", attach_dir.to_str().unwrap()]).ok().unwrap();

    assert!(err_text(&fx, &fx.main, &["sys", "archive", "main"]).contains("'main' is never archived"));
    assert!(err_text(&fx, &fx.main, &["sys", "archive", "att"]).contains("attached"));

    repo(&fx)
        .db
        .write(|tx| {
            tx.execute("UPDATE lines SET pending_from_heads_json = layer_heads_json WHERE name = 'pend'", [])?;
            Ok(())
        })
        .unwrap();
    assert!(err_text(&fx, &fx.main, &["sys", "archive", "pend"]).contains("pending"));

    let sid = repo(&fx).get_line("fskit").unwrap().unwrap().storage_id.unwrap();
    fs::create_dir_all(fx.sb.home().join("projects/app/vfs-state").join(&sid)).unwrap();
    assert!(err_text(&fx, &fx.main, &["sys", "archive", "fskit"]).contains("legacy FSKit view"));

    let other = fx.line("wt").join("other");
    assert!(
        std::process::Command::new("git")
            .current_dir(&fx.main)
            .args(["worktree", "add", "--detach"])
            .arg(&other)
            .status()
            .unwrap()
            .success()
    );
    assert!(repo(&fx).common_git().join("worktrees/other/gitdir").is_file());
    assert!(err_text(&fx, &fx.main, &["sys", "archive", "wt"]).contains("linked Git worktrees"));

    assert!(err_text(&fx, &fx.line("cwd"), &["--line", "main", "sys", "archive", "cwd"]).contains("runs inside it"));

    #[cfg(target_os = "macos")]
    {
        let img = tmp_dir("archive-dmg").join("t.dmg");
        let made = std::process::Command::new("hdiutil")
            .args(["create", "-size", "2m", "-fs", "HFS+", "-volname", "layrt", "-quiet"])
            .arg(&img)
            .status();
        let mp = fx.line("mnt").join("vol");
        fs::create_dir_all(&mp).unwrap();
        let attached = made.is_ok_and(|s| s.success())
            && std::process::Command::new("hdiutil")
                .args(["attach", "-nobrowse", "-quiet", "-mountpoint"])
                .arg(&mp)
                .arg(&img)
                .status()
                .is_ok_and(|s| s.success());
        if attached {
            let msg = err_text(&fx, &fx.main, &["sys", "archive", "mnt"]);
            let _ = std::process::Command::new("hdiutil").args(["detach", "-quiet"]).arg(&mp).status();
            assert!(msg.contains("mounted at"), "{msg}");
        } else {
            eprintln!("skipping the mount refusal check: hdiutil could not attach an image");
        }
    }

    // Every refused line is still active and in place.
    assert_eq!(names(&fx), ["att", "cwd", "fskit", "main", "mnt", "pend", "wt"]);
}

fn set_schema_version(fx: &RepoFixture, delta: i32) {
    let db = fx.sb.home().join("projects").join(&fx.project).join("meta.sqlite");
    let conn = rusqlite::Connection::open(db).unwrap();
    let v: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
    conn.pragma_update(None, "user_version", v + delta).unwrap();
}

/// A project database written by a newer Layr may hold roots this binary cannot read. Every
/// sweeper leaves it alone: `sys gc` skips it with a warning, the project-scoped sweeps refuse.
#[test]
fn sweepers_leave_a_project_from_a_newer_layr_alone() {
    let fx = RepoFixture::init("line-archive-newer", "app");
    fs::write(fx.main.join("a.txt"), "a\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    let caches = fx.sb.home().join("projects/app/caches");
    for d in ["run-gone", "orphan-scope"] {
        fs::create_dir_all(caches.join(d)).unwrap();
        fs::write(caches.join(d).join("x"), "x").unwrap();
    }
    // Not `runs/run-gone`: `caches/run-gone` is swept only while that run dir is absent.
    let run_dir = fx.sb.home().join("projects/app/runs/run-stale");
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(run_dir.join("x"), "x").unwrap();
    set_schema_version(&fx, 1);

    let gc = fx.layr(&fx.main, ["sys", "gc", "--grace-secs", "0", "--max-cache-gb", "1"]).ok().unwrap();
    assert!(gc.stderr.contains("written by a newer Layr"), "{}", gc.stderr);
    for d in ["run-gone", "orphan-scope"] {
        assert!(caches.join(d).exists(), "sys gc removed caches/{d}");
    }
    assert!(run_dir.exists(), "sys gc removed runs/run-stale of a newer project");
    for args in [&["cache", "sweep"][..], &["cache", "gc", "--max-gb", "1"], &["cache", "gc"]] {
        assert!(err_text(&fx, &fx.main, args).contains("newer Layr"), "{args:?} must refuse");
    }
    assert!(caches.join("run-gone").exists());

    set_schema_version(&fx, -1);
    fx.layr(&fx.main, ["sys", "gc", "--grace-secs", "0"]).ok().unwrap();
    for d in ["run-gone", "orphan-scope"] {
        assert!(!caches.join(d).exists(), "control: caches/{d} is an orphan");
    }
    assert!(!run_dir.exists(), "control: runs/run-stale is stale");
}

/// Restore after a crash adopts `lines/<name>` only when it is the line's own workspace: a plain
/// `.git` mirror on the same file system. A symlinked or broken `archive/` is an error, not "absent".
#[test]
fn restore_refuses_a_stray_folder_and_a_tampered_archive() {
    let fx = RepoFixture::init("line-archive-stray", "app");
    fs::write(fx.main.join("a.txt"), "a\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    fx.layr(&fx.main, ["fork", "feat"]).ok().unwrap();
    let feat = fx.line("feat");
    fx.layr(&fx.main, ["sys", "archive", "feat"]).ok().unwrap();
    let archived = repo(&fx).get_archived_line("feat").unwrap().unwrap();
    let aside = tmp_dir("line-archive-aside");
    let parked = aside.join("feat");

    // A folder without its own .git in lines/, the archived one gone.
    fs::rename(&archived.archive_dir, &parked).unwrap();
    fs::create_dir_all(&feat).unwrap();
    fs::write(feat.join("note.txt"), "not a workspace\n").unwrap();
    assert!(err_text(&fx, &fx.main, &["sys", "restore", "feat"]).contains("is not the archived workspace"));
    fs::remove_dir_all(&feat).unwrap();

    // archive/ is a symlink and a copy with a valid .git sits in lines/.
    let archive_root = archived.archive_dir.parent().unwrap().to_path_buf();
    let real_root = aside.join("archive-real");
    fs::rename(&archive_root, &real_root).unwrap();
    std::os::unix::fs::symlink(&real_root, &archive_root).unwrap();
    assert!(std::process::Command::new("cp").arg("-R").arg(&parked).arg(&feat).status().unwrap().success());
    assert!(err_text(&fx, &fx.main, &["sys", "restore", "feat"]).contains("is not a plain project folder"));
    assert!(repo(&fx).get_archived_line("feat").unwrap().is_some(), "row must stay archived");

    fs::remove_file(&archive_root).unwrap();
    fs::rename(&real_root, &archive_root).unwrap();
    fs::remove_dir_all(&feat).unwrap();
    fs::rename(&parked, &archived.archive_dir).unwrap();

    // The archived folder itself must hold a .git with a plain HEAD file.
    let head = layr_core::resolve_line_git_dir(&archived.archive_dir).unwrap().join("HEAD");
    let head_bytes = fs::read(&head).unwrap();
    fs::remove_file(&head).unwrap();
    assert!(err_text(&fx, &fx.main, &["sys", "restore", "feat"]).contains("is not the archived workspace"));
    assert!(repo(&fx).get_archived_line("feat").unwrap().is_some(), "row must stay archived");
    fs::write(&head, head_bytes).unwrap();
    fx.layr(&fx.main, ["sys", "restore", "feat"]).ok().unwrap();
}

/// `[lines]` is project-local: a tracked layr.toml cannot set it, even with no local file.
#[test]
fn tracked_layr_toml_cannot_set_the_archive_policy() {
    let fx = RepoFixture::init("line-archive-tracked", "app");
    fs::write(fx.main.join("layr.toml"), "[lines]\narchive_after_days = 1\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "tracked policy"]).ok().unwrap();
    assert!(!fx.sb.home().join("projects/app/layr.toml").exists());
    let listed = fx.layr(&fx.main, ["sys", "config", "list"]).ok().unwrap().stdout;
    assert!(!listed.contains("archive_after_days"), "{listed}");
    let json: serde_json::Value = layr_json(fx.sb.home(), Some(&fx.main), &["sys", "config", "list", "--json"]);
    assert!(json["lines"]["archive_after_days"].is_null(), "{json}");
}
