//! Integration tests for FUSE3 close, dead-mount cleanup, `land --close`, and `--expect-tip`.
// # ci: macos overlayfs
use anyhow::Result;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Host(Option<Child>);

impl Host {
    fn start(mut cmd: Command, home: &Path) -> Result<Self> {
        let mut child = cmd
            .args(["host", "start", "--listen", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let state = home.join("host.json");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !state.is_file() {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("layr host exited early: {status}");
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("timed out waiting for host.json");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(Self(Some(child)))
    }

    fn kill_hard(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            #[cfg(unix)]
            unsafe { libc::kill(c.id() as libc::pid_t, libc::SIGTERM); }
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if c.try_wait().ok().flatten().is_some() { return; }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn layr_cmd(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(crate::support::layr_bin());
    cmd.current_dir(cwd)
        .env("LAYR_HOME", home)
        .env("LAYR_ROOT", home.join("root"));
    cmd
}

fn run_ok(home: &Path, cwd: &Path, args: &[&str]) -> String {
    let out = layr_cmd(home, cwd).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?} failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct TmpHome(PathBuf);

impl TmpHome {
    fn new(tag: &str) -> Self {
        Self(std::env::temp_dir().join(format!("layr-fuse-close-{tag}-{}", uuid::Uuid::now_v7())))
    }
}

impl AsRef<Path> for TmpHome {
    fn as_ref(&self) -> &Path { &self.0 }
}

impl std::ops::Deref for TmpHome {
    type Target = Path;
    fn deref(&self) -> &Path { &self.0 }
}

impl TmpHome {
    fn remove_inner(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        if let Ok(rows) = layr_objects::mountinfo::read() {
            for r in rows.iter().rev().filter(|r| r.mount_point.starts_with(&self.0)) {
                let _ = Command::new("fusermount3").args(["-u", "-q", "-z", "--"]).arg(&r.mount_point).status();
            }
        }
        // The detached trash reaper may still create its lock while the home is removed.
        for attempt in 0..50 {
            match fs::remove_dir_all(&self.0) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty && attempt + 1 < 50 => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn cleanup(self) -> Result<()> {
        self.remove_inner()
    }
}

impl Drop for TmpHome {
    fn drop(&mut self) {
        if self.0.exists() && let Err(e) = self.remove_inner() {
            eprintln!("TmpHome cleanup failed for {}: {e}", self.0.display());
        }
    }
}

#[test]
#[cfg(target_os = "linux")]
fn dead_host_force_close_detaches_enotconn_mount_and_core_guard_blocks_raw_delete() -> Result<()> {
    if !Path::new("/dev/fuse").exists()
        || !Command::new("fusermount3").arg("-V").output().is_ok_and(|o| o.status.success())
    {
        return Ok(());
    }
    let home = TmpHome::new("dead-host");
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    fs::write(main.join("a.txt"), "base\n")?;
    run_ok(&home, &main, &["snap", "-m", "base"]);

    let mut host = Host::start(layr_cmd(&home, &main), &home)?;
    run_ok(&home, &main, &["fork", "dead-line"]);
    let dead_dir = repo.project_dir.join("lines/dead-line");
    if repo.get_line("dead-line")?.unwrap().mount_kind != "fuse" {
        return Ok(());
    }

    // Hard-kill host so the kernel FUSE mount stays behind returning ENOTCONN.
    host.kill_hard();

    // 1. Raw core `line_delete(force=true)` must refuse to delete DB row while ENOTCONN mount exists.
    assert!(repo.line_delete("dead-line", true).is_err());
    assert!(repo.get_line("dead-line")?.is_some());

    // 2. Non-forced `layr close` must refuse and leave line + mount intact.
    let refused = layr_cmd(&home, &main).args(["close", "dead-line"]).output()?;
    assert!(!refused.status.success(), "{refused:?}");
    assert!(repo.get_line("dead-line")?.is_some());

    // 3. Forced `layr close --force` must detach the ENOTCONN mount cleanly and delete the line.
    run_ok(&home, &main, &["close", "--force", "dead-line"]);
    assert!(repo.get_line("dead-line")?.is_none());
    assert!(!dead_dir.exists());
    let rows = layr_objects::mountinfo::read()?;
    assert!(
        !rows.iter().any(|r| r.is_layr_source("demo/dead-line")),
        "stale mount remained in mountinfo: {rows:?}"
    );
    drop(host);
    home.cleanup()?;
    Ok(())
}

#[test]
fn land_close_preserves_merge_success_on_close_failure_and_close_expect_tip_guards() -> Result<()> {
    let home = TmpHome::new("land-close-tip");
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    fs::write(main.join("f.txt"), "v1\n")?;
    run_ok(&home, &main, &["snap", "-m", "v1"]);

    // 1. `layr close --expect-tip` rejects invalid/short OIDs and mismatched tips, succeeds on exact tip.
    run_ok(&home, &main, &["fork", "tip-line"]);
    let tip_oid = repo.get_line("tip-line")?.unwrap().layer_heads["main"].clone();
    let bad_short = layr_cmd(&home, &main).args(["close", "tip-line", "--expect-tip", &tip_oid[..10]]).output()?;
    assert!(!bad_short.status.success());
    let wrong_oid = "0".repeat(40);
    let wrong = layr_cmd(&home, &main).args(["close", "tip-line", "--expect-tip", &wrong_oid]).output()?;
    assert!(!wrong.status.success());
    assert!(repo.get_line("tip-line")?.is_some());
    run_ok(&home, &main, &["close", "tip-line", "--expect-tip", &tip_oid]);
    assert!(repo.get_line("tip-line")?.is_none());

    // 2. `layr land --close --json` exits 0 and reports `kept_open_reason` if close fails after landing.
    run_ok(&home, &main, &["fork", "stash-line"]);
    let stash_dir = repo.project_dir.join("lines/stash-line");
    fs::write(stash_dir.join("f.txt"), "v2\n")?;
    run_ok(&home, &stash_dir, &["snap", "-m", "v2"]);
    // Create a native Git stash so `check_line_clean_for_delete_unlocked` refuses unforced close.
    fs::write(stash_dir.join("f.txt"), "wip\n")?;
    let st = Command::new("git")
        .current_dir(&stash_dir)
        .args(["-c", "user.name=Test", "-c", "user.email=t@t", "stash", "push", "-m", "keep"])
        .output()?;
    assert!(st.status.success(), "{st:?}");

    let raw_out = run_ok(&home, &stash_dir, &["--json", "land", "--close"]);
    let out: Value = serde_json::from_str(&raw_out)
        .unwrap_or_else(|e| panic!("failed to parse land --json output: {e}; raw={raw_out:?}"));
    assert_eq!(fs::read_to_string(main.join("f.txt"))?, "v2\n");
    assert!(
        out["kept_open_reason"].as_str().is_some_and(|s| s.contains("close failed after landing")),
        "expected kept_open_reason in {out}"
    );
    assert!(repo.get_line("stash-line")?.is_some());
    home.cleanup()?;
    Ok(())
}

#[test]
fn legacy_null_storage_id_fuse_line_reports_clear_error_and_retires_dirs_on_force() -> Result<()> {
    let home = TmpHome::new("legacy-null-sid");
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    fs::write(main.join("a.txt"), "base\n")?;
    run_ok(&home, &main, &["snap", "-m", "base"]);

    repo.line_new("legacy-fuse", None, None)?;
    repo.db.write(|tx| {
        tx.execute(
            "UPDATE lines SET mount_kind = 'fuse', storage_id = NULL WHERE name = 'legacy-fuse'",
            [],
        )?;
        Ok(())
    })?;
    for rel in ["vfs-state/legacy-fuse", "git/legacy-fuse.git", "checkpoints/legacy-fuse"] {
        let p = repo.project_dir.join(rel);
        fs::create_dir_all(&p)?;
        fs::write(p.join("marker"), b"x")?;
    }

    // Unforced close must give a clear legacy diagnostic rather than a recovery error.
    let unforced = layr_cmd(&home, &main).args(["close", "legacy-fuse"]).output()?;
    assert!(!unforced.status.success());
    let stderr = String::from_utf8_lossy(&unforced.stderr);
    assert!(stderr.contains("legacy LayrFS line"), "{stderr}");

    // Forced close must delete the row AND retire legacy vfs-state/git/checkpoints dirs.
    run_ok(&home, &main, &["close", "--force", "legacy-fuse"]);
    assert!(repo.get_line("legacy-fuse")?.is_none());
    for rel in ["lines/legacy-fuse", "vfs-state/legacy-fuse", "git/legacy-fuse.git", "checkpoints/legacy-fuse"] {
        assert!(!repo.project_dir.join(rel).exists(), "{rel} should have been retired");
    }
    home.cleanup()?;
    Ok(())
}
