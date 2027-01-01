//! Lifecycle checks with a real, private local daemon.
// # ci: macos overlayfs
#![cfg(unix)]

use anyhow::{Result, ensure};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const START: &[&str] = &["daemon", "start", "--listen", "127.0.0.1:0"];

struct Host {
    home: PathBuf,
    child: Option<Child>,
}

impl Host {
    fn new() -> Result<Self> {
        let home = std::env::temp_dir().join(format!("layr-daemon-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&home)?;
        Ok(Self { home, child: None })
    }

    fn cli(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(crate::support::layr_bin());
        cmd.current_dir(&self.home)
            .env("LAYR_HOME", &self.home)
            .env("LAYR_ROOT", self.home.join("root"))
            .env_remove("LAYR_AUTOUPDATE")
            .env_remove("LAYR_PROJECT")
            .env_remove("LAYR_LINE")
            .arg("--json")
            .args(args);
        cmd
    }

    fn ok(&self, args: &[&str]) -> Result<Value> {
        let out = self.cli(args).output()?;
        ensure!(out.status.success(), "{args:?} failed: {out:?}");
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    fn start(&mut self) -> Result<Value> {
        self.child = Some(self.cli(START).stdout(Stdio::null()).spawn()?);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let child = self.child.as_mut().unwrap();
            ensure!(child.try_wait()?.is_none(), "daemon failed to start");
            let pid = child.id();
            if let Ok(status) = self.ok(&["daemon", "status"])
                && status["live"]["pid"] == pid
            {
                return Ok(status);
            }
            ensure!(Instant::now() < deadline, "daemon not ready");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn stop(&mut self) -> Result<()> {
        let out = self.cli(&["daemon", "stop"]).output()?;
        ensure!(out.status.success(), "daemon stop failed: {out:?}");
        if let Some(mut child) = self.child.take() {
            ensure!(child.wait()?.success());
        }
        Ok(())
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if self.stop().is_ok() {
            let _ = fs::remove_dir_all(&self.home);
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn restart_verifies_ownership_and_reports_the_running_version() -> Result<()> {
    let mut host = Host::new()?;
    assert!(!host.cli(&["daemon", "restart"]).output()?.status.success());
    let first = host.start()?;
    assert_eq!(first["live"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(!host.cli(START).output()?.status.success());
    let second = host.ok(&["daemon", "restart"])?;
    assert_ne!(first["live"]["pid"], second["live"]["pid"]);
    assert_eq!(first["state"]["listen_addr"], second["state"]["listen_addr"]);
    assert_eq!(second["live"]["version"], env!("CARGO_PKG_VERSION"));
    host.stop()?;
    assert!(!host.home.join("host.json").exists());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn land_respects_exact_write_policy() -> Result<()> {
    if !layr_testkit::Backend::Fuse.require_or_skip() {
        return Ok(());
    }
    let mut host = Host::new()?;
    let lines = layr_core::Repo::init(&host.home, "demo")?.project_dir.join("lines");
    fs::write(lines.join("main/saved"), "lower")?;
    host.ok(&["snap", "-m", "initial"])?;
    host.start()?;
    host.ok(&["ref", "set", "refs/heads/topic/nested", "@"])?;
    host.ok(&["fork", "topic", "--allow-write", "saved"])?;
    host.ok(&["fork", "edit", "--allow-write", "saved"])?;
    let branch = |path: &str| -> std::io::Result<String> {
        let (line, file) = path.split_once("/.git/").unwrap();
        let dg = layr_core::resolve_line_git_dir(&lines.join(line)).unwrap();
        let dir = if file.starts_with("refs/") { dg.join("../..") } else { dg };
        fs::read_to_string(dir.join(file))
    };
    let before = branch("edit/.git/refs/heads/edit")?;
    assert_eq!(fs::read_to_string(lines.join("edit/.git/HEAD"))?, "ref: refs/heads/edit\n");
    fs::write(lines.join("main/saved"), "updated")?;
    host.ok(&["snap", "-m", "update"])?;
    assert_eq!(branch("edit/.git/refs/heads/edit")?, before);
    for line in ["topic", "edit"] {
        assert_eq!(branch(&format!("{line}/.git/refs/heads/main"))?, branch("main/.git/refs/heads/main")?);
    }
    assert_eq!(branch("topic/.git/HEAD")?, before);
    assert_eq!(branch("topic/.git/refs/heads/topic/nested")?, before);
    fs::write(lines.join("topic/saved"), "topic")?;
    host.ok(&["--line", "topic", "snap", "-m", "topic update"])?;
    host.ok(&["snap", "--amend", "-m", "update main"])?;
    assert_eq!(branch("main/.git/refs/heads/topic/nested")?, before);
    host.ok(&["land", "main", "--target", "edit"])?;
    assert_eq!(fs::read(lines.join("edit/saved"))?, b"updated");
    assert!(fs::write(lines.join("edit/other"), "denied").is_err());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn recover_registered_fuse_lines_after_stop_and_crash() -> Result<()> {
    if !layr_testkit::Backend::Fuse.require_or_skip() {
        return Ok(());
    }
    let mut host = Host::new()?;
    let repo = layr_core::Repo::init(&host.home, "demo")?;
    let lines = repo.project_dir.join("lines");
    let edit = lines.join("edit");
    let fork = lines.join("copy");
    fs::write(lines.join("main/saved"), "lower")?;
    fs::write(lines.join("main/layr.toml"), "[caches.target]\npath = 'target'\nadapter = 'none'\n")?;
    host.ok(&["snap", "-m", "initial"])?;
    host.start()?;
    host.ok(&["fork", "edit", "--deny-write", "sealed"])?;
    host.ok(&["fork", "locked", "--read-only"])?;
    fs::write(edit.join("saved"), "updated")?;
    host.ok(&["--line", "edit", "snap", "-m", "update lower"])?;
    fs::write(edit.join("dirty"), "draft")?;
    host.ok(&["fork", "copy", "--from-line", "edit"])?;
    let link = fs::read_link(edit.join("target"))?;
    let git = fs::read_link(fork.join(".git"))?;
    assert_eq!(fs::read_to_string(edit.join("dirty"))?, "draft");
    host.stop()?;
    // Exercise a cache baseline older than the commit, independently of
    // kernel attributes cached before the in-place switch to the new head.
    let baseline = 1_000_000_000_u64;
    let mtime = std::time::UNIX_EPOCH + Duration::from_secs(baseline);
    let initial_head = repo.get_commit(&repo.get_line("main")?.unwrap().layer_heads["main"])?.unwrap();
    for name in ["edit", "copy"] {
        let line = repo.get_line(name)?.unwrap();
        let path = repo.project_dir.join("vfs-state").join(line.storage_key()).join("mount.json");
        let mut metadata: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let recorded = metadata["baseline_mtime"].as_i64().unwrap();
        assert!(recorded > baseline as i64 && recorded <= initial_head.timestamp, "recorded={recorded}");
        metadata["baseline_mtime"] = serde_json::json!(baseline);
        fs::write(path, serde_json::to_vec(&metadata)?)?;
    }
    for crash in [true, false] {
        let status = host.start()?;
        assert_eq!(status["live"]["mounted_lines"].as_array().unwrap().len(), 3, "{status}");
        for path in [&edit, &fork] {
            assert_eq!(fs::read_to_string(path.join("saved"))?, "updated");
            assert_eq!(path.join("layr.toml").metadata()?.modified()?, mtime);
            assert!(path.join("saved").metadata()?.modified()? > mtime);
            assert_eq!(fs::read_to_string(path.join("dirty"))?, "draft");
            assert!(fs::write(path.join("sealed"), b"x").is_err());
        }
        assert!(fs::write(lines.join("locked/write"), b"x").is_err());
        assert_eq!(fs::read_link(edit.join("target"))?, link);
        assert_eq!(fs::read_link(fork.join(".git"))?, git);
        if crash {
            // Prime the kernel readdir cache before disconnecting FUSE.
            for path in [&edit, &fork] {
                fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
            }
            host.child.as_mut().unwrap().kill()?;
            host.child.take().unwrap().wait()?;
        } else {
            host.stop()?;
        }
    }
    fs::write(edit.join("unrelated"), "keep")?;
    let state = repo.project_dir.join("vfs-state").join(repo.get_line("locked")?.unwrap().storage_key());
    fs::remove_file(state.join("mount.json"))?;
    let status = host.start()?;
    assert_eq!(status["live"]["mounted_lines"], serde_json::json!(["demo/copy"]), "{status}");
    assert!(status["state"]["recovery_errors"]["demo/locked"].as_str().unwrap().contains("write policy"));
    assert_eq!(status["recovery"]["demo/locked"], "unmounted");
    assert_eq!(fs::read_to_string(edit.join("unrelated"))?, "keep");
    host.stop()?;

    fs::remove_file(edit.join("unrelated"))?;
    fs::rename(&fork, lines.join("original"))?;
    fs::create_dir(&fork)?;
    let _busy = repo.lock_line_workspace("edit")?;
    let status = host.start()?;
    assert_eq!(status["live"]["mounted_lines"], serde_json::json!([]));
    let errors = &status["state"]["recovery_errors"];
    assert!(errors["demo/copy"].as_str().unwrap().contains("replaced"));
    assert!(errors["demo/edit"].as_str().unwrap().contains("busy"));
    host.stop()
}

#[cfg(target_os = "linux")]
#[test]
fn live_restart_keeps_open_files_and_routes_new_mounts_to_the_successor() -> Result<()> {
    use std::io::Write;
    if !layr_testkit::Backend::Fuse.require_or_skip() {
        return Ok(());
    }
    let mut host = Host::new()?;
    let repo = layr_core::Repo::init(&host.home, "demo")?;
    let lines = repo.project_dir.join("lines");
    let old = lines.join("old");
    fs::write(lines.join("main/saved"), "lower")?;
    host.ok(&["snap", "-m", "initial"])?;
    let first = host.start()?;
    host.ok(&["fork", "old", "--deny-write", "sealed"])?;
    let mut held = fs::File::create(old.join("work"))?;
    held.write_all(b"before")?;
    let second = host.ok(&["daemon", "restart"])?;
    assert_eq!(second["draining"]["pid"], first["live"]["pid"], "{second}");
    assert_ne!(second["live"]["pid"], first["live"]["pid"]);
    assert!(!host.cli(&["daemon", "restart"]).output()?.status.success());
    held.write_all(b" after")?;
    held.sync_all()?;
    assert_eq!(fs::read_to_string(old.join("work"))?, "before after");

    host.ok(&["fork", "fresh"])?;
    host.ok(&["fork", "copied", "--from-line", "old"])?;
    assert_eq!(fs::read_to_string(lines.join("copied/work"))?, "before after");
    assert!(fs::write(lines.join("copied/sealed"), b"x").is_err());
    let status = host.ok(&["daemon", "status"])?;
    assert_eq!(status["draining"]["mounted_lines"], serde_json::json!(["demo/old"]));
    assert_eq!(status["live"]["mounted_lines"], serde_json::json!(["demo/copied", "demo/fresh", "demo/old"]));
    // Startup errors outlive a remount. The old line belongs to the draining host.
    let path = host.home.join("host.json");
    let original = fs::read(&path)?;
    let mut state = status["state"].clone();
    state["recovery_errors"] = serde_json::json!({
        "demo/old": "past", "demo/fresh": "old error", "demo/removed": "deleted",
        "projects": "global", "peer": "peer", "demo": "project",
    });
    let meta = repo.project_dir.join("vfs-state").join(repo.get_line("fresh")?.unwrap().storage_key()).join("mount.json");
    let policy = fs::read(&meta)?;
    fs::remove_file(&meta)?;
    let bytes = serde_json::to_vec(&state)?;
    fs::write(&path, &bytes)?;
    let now = host.ok(&["daemon", "status"])?;
    assert_eq!(now["state"], state);
    assert_eq!(
        now["recovery"],
        serde_json::json!({
            "demo/old": "historical", "demo/fresh": "restart_risk", "demo/removed": "historical",
            "projects": "startup", "peer": "startup", "demo": "startup",
        })
    );
    assert_eq!(fs::read(&path)?, bytes);
    fs::write(&meta, policy)?;
    let id = repo.get_line("fresh")?.unwrap().storage_id;
    repo.db.write(|tx| {
        tx.execute("UPDATE lines SET storage_id=NULL WHERE name='fresh'", [])?;
        Ok(())
    })?;
    assert_eq!(host.ok(&["daemon", "status"])?["recovery"]["demo/fresh"], "restart_risk");
    repo.db.write(|tx| {
        tx.execute("UPDATE lines SET storage_id=?1 WHERE name='fresh'", [id])?;
        Ok(())
    })?;
    state["pid"] = serde_json::json!(0);
    fs::write(&path, serde_json::to_vec(&state)?)?;
    let partial = host.ok(&["daemon", "status"])?;
    assert_eq!(partial["recovery"]["demo/old"], "historical");
    assert_eq!(partial["recovery"]["demo/fresh"], "unknown");
    fs::write(&path, original)?;
    drop(held);
    host.ok(&["--line", "old", "snap", "-m", "commit on predecessor"])?;
    host.ok(&["close", "old"])?;
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let status = host.ok(&["daemon", "status"])?;
        if status["state"]["predecessor"].is_null() {
            assert_eq!(status["state"]["listen_addr"], first["state"]["listen_addr"]);
            assert_eq!(status["live"]["pid"], second["live"]["pid"]);
            assert_eq!(status["live"]["mounted_lines"], serde_json::json!(["demo/copied", "demo/fresh"]));
            break;
        }
        ensure!(Instant::now() < deadline, "predecessor failed to retire: {status}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fs::read_to_string(lines.join("copied/work"))?, "before after");
    let third = host.ok(&["daemon", "restart"])?;
    assert_eq!(third["draining"]["pid"], second["live"]["pid"]);
    host.stop()?;
    assert!(!host.home.join("host.json").exists());
    Ok(())
}

#[test]
fn stop_refuses_stale_pid_and_exiting_host_preserves_a_replacement_record() -> Result<()> {
    let mut host = Host::new()?;
    let status = host.start()?;
    let path = host.home.join("host.json");
    let mut replacement = status["state"].clone();
    replacement["pid"] = serde_json::json!(0);
    fs::write(&path, serde_json::to_vec(&replacement)?)?;
    assert!(!host.cli(&["daemon", "stop"]).output()?.status.success());
    let mut child = host.child.take().unwrap();
    assert!(child.try_wait()?.is_none());
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    assert!(child.wait()?.success());
    assert_eq!(serde_json::from_slice::<Value>(&fs::read(&path)?)?, replacement);
    fs::remove_file(path)?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn predecessor_recovers_after_successor_crash() -> Result<()> {
    check_successor_exit(libc::SIGKILL)
}

#[cfg(target_os = "linux")]
#[test]
fn predecessor_recovers_after_successor_sigterm() -> Result<()> {
    check_successor_exit(libc::SIGTERM)
}

#[cfg(target_os = "linux")]
fn check_successor_exit(signal: i32) -> Result<()> {
    if !layr_testkit::Backend::Fuse.require_or_skip() {
        return Ok(());
    }
    let mut host = Host::new()?;
    let repo = layr_core::Repo::init(&host.home, "demo")?;
    let lines = repo.project_dir.join("lines");
    let first = host.start()?;
    host.ok(&["fork", "old"])?;
    fs::write(lines.join("old/draft"), "old")?;
    let second = host.ok(&["daemon", "restart"])?;
    host.ok(&["fork", "fresh", "--deny-write", "sealed"])?;
    fs::write(lines.join("fresh/draft"), "new")?;
    let pid = second["live"]["pid"].as_u64().unwrap() as i32;
    assert!(pid > 1 && second["draining"]["pid"] == first["live"]["pid"]);
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Ok(status) = host.ok(&["daemon", "status"])
            && status["live"]["pid"] == first["live"]["pid"]
        {
            assert_eq!(status["live"]["mounted_lines"], serde_json::json!(["demo/fresh", "demo/old"]), "{status}");
            break;
        }
        ensure!(Instant::now() < deadline, "predecessor failed to reclaim the home");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fs::read_to_string(lines.join("old/draft"))?, "old");
    assert_eq!(fs::read_to_string(lines.join("fresh/draft"))?, "new");
    assert_eq!(fs::write(lines.join("fresh/sealed"), b"denied").unwrap_err().raw_os_error(), Some(libc::EROFS));
    host.stop()
}

#[cfg(target_os = "linux")]
#[test]
fn restart_racing_predecessor_exit_preserves_both_generations() -> Result<()> {
    if !layr_testkit::Backend::Fuse.require_or_skip() {
        return Ok(());
    }
    let mut host = Host::new()?;
    let repo = layr_core::Repo::init(&host.home, "demo")?;
    let lines = repo.project_dir.join("lines");
    host.start()?;
    host.ok(&["fork", "old", "--deny-write", "sealed"])?;
    fs::write(lines.join("old/draft"), "old")?;
    let successor = host.ok(&["daemon", "restart"])?;
    host.ok(&["fork", "fresh", "--deny-write", "sealed"])?;
    fs::write(lines.join("fresh/draft"), "fresh")?;

    // The successor polls the owner's lock. At this boundary restart can
    // either defer until promotion is published or start a new handoff.
    let first = host.child.as_ref().unwrap();
    assert_eq!(unsafe { libc::kill(first.id() as i32, libc::SIGTERM) }, 0);
    assert!(host.child.take().unwrap().wait()?.success());
    let raced = host.cli(&["daemon", "restart"]).output()?;
    let expected = if raced.status.success() {
        let third: Value = serde_json::from_slice(&raced.stdout)?;
        assert_eq!(third["draining"]["pid"], successor["live"]["pid"], "{third}");
        third
    } else {
        ensure!(String::from_utf8_lossy(&raced.stderr).contains("restart deferred"), "{raced:?}");
        successor
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let status = host.ok(&["daemon", "status"])?;
        if status["live"]["mounted_lines"] == serde_json::json!(["demo/fresh", "demo/old"]) {
            assert_eq!(status["live"]["pid"], expected["live"]["pid"]);
            assert!(status["state"]["recovery_errors"].is_null(), "{status}");
            break;
        }
        ensure!(Instant::now() < deadline, "failed to promote the remaining daemon: {status}");
        std::thread::sleep(Duration::from_millis(50));
    }
    for line in ["old", "fresh"] {
        assert_eq!(fs::read_to_string(lines.join(line).join("draft"))?, line);
        assert_eq!(fs::write(lines.join(line).join("sealed"), b"denied").unwrap_err().raw_os_error(), Some(libc::EROFS));
    }
    host.stop()?;
    assert!(!host.home.join("host.json").exists());
    Ok(())
}
