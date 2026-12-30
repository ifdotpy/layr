use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde::de::DeserializeOwned;

pub use layr_testkit::{Backend, Sandbox, Template};

pub fn layr_bin() -> PathBuf {
    layr_testkit::layr_bin!()
}

#[allow(dead_code)]
pub fn sandbox(label: &str) -> Sandbox {
    Sandbox::new(label).expect("create isolated test sandbox")
}

pub fn sandbox_for(label: &str, backend: Backend) -> Sandbox {
    Sandbox::new_for_backend(label, backend).expect("create backend test sandbox")
}

/// Wait until no detached `layr sys sweep --trash-only` worker of `home` runs. `layr close`
/// starts one and returns at once; it writes under `home/locks`, so a test that removes `home`
/// right after a close races with it. `spawn` returns after the exec, so a worker that close
/// started is already visible here.
pub fn wait_for_trash_reapers(home: &Path) {
    let pattern = format!("--home {} sys sweep --trash-only", home.display());
    let idle = layr_testkit::wait_until(std::time::Duration::from_secs(60), std::time::Duration::from_millis(20), || {
        let out = Command::new("pgrep").arg("-f").arg("--").arg(&pattern).output().expect("run pgrep");
        assert!(matches!(out.status.code(), Some(0 | 1)), "pgrep failed: {out:?}");
        out.status.code() == Some(1)
    });
    assert!(idle, "a trash reaper of {} still runs after 60s", home.display());
}

/// Legacy-compatible temporary directory under `$TMPDIR` with safety checks.
pub fn tmp_dir(name: &str) -> PathBuf {
    layr_testkit::sandbox::assert_safe_test_environment()
        .expect("unsafe layr test environment");
    let p = std::env::temp_dir().join(format!(
        "layr2-it-{}-{}-{}",
        name,
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Legacy-compatible `layr` invocation helper with hostile env scrubbing.
pub fn run_layr(home: &Path, cwd: Option<&Path>, args: &[&str]) -> Output {
    let mut cmd = Command::new(layr_bin());
    layr_testkit::sandbox::scrub_hostile_env(&mut cmd);
    cmd.arg("--home").arg(home);
    cmd.env("LAYR_HOME", home);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.output().expect("spawn layr")
}

pub fn assert_ok(out: &Output, label: &str) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "{label} failed (exit={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    stdout
}

/// Run `layr` and assert exit 0, returning stdout (auto-labeled with argv, cwd, and caller location).
#[track_caller]
#[allow(dead_code)]
pub fn layr_ok(home: &Path, cwd: Option<&Path>, args: &[&str]) -> String {
    let loc = std::panic::Location::caller();
    let out = run_layr(home, cwd, args);
    let label = format!("layr {} (cwd={:?} at {}:{})", args.join(" "), cwd, loc.file(), loc.line());
    assert_ok(&out, &label)
}

/// Run `layr`, assert exit 0, and deserialize JSON stdout into `T`.
#[track_caller]
#[allow(dead_code)]
pub fn layr_json<T: DeserializeOwned>(home: &Path, cwd: Option<&Path>, args: &[&str]) -> T {
    let loc = std::panic::Location::caller();
    let stdout = layr_ok(home, cwd, args);
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "parse JSON from `layr {}` (cwd={:?} at {}:{}): {e}\nstdout:\n{stdout}",
            args.join(" "),
            cwd,
            loc.file(),
            loc.line()
        )
    })
}

/// Run `layr` and assert non-zero exit, returning the raw `Output`.
#[track_caller]
#[allow(dead_code)]
pub fn layr_err(home: &Path, cwd: Option<&Path>, args: &[&str]) -> Output {
    let loc = std::panic::Location::caller();
    let out = run_layr(home, cwd, args);
    assert!(
        !out.status.success(),
        "layr {} unexpectedly succeeded (cwd={:?} at {}:{})\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        cwd,
        loc.file(),
        loc.line(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    out
}

/// Isolated `Sandbox` paired with an initialized `layr` project and convenient line helpers.
#[allow(dead_code)]
pub struct RepoFixture {
    pub sb: Sandbox,
    pub project: String,
    pub main: PathBuf,
}

#[allow(dead_code)]
impl RepoFixture {
    pub fn init(label: &str, project: &str) -> Self {
        let sb = sandbox(label);
        sb.layr(layr_bin(), None, ["init", project]).ok().unwrap();
        let main = sb.home().join("projects").join(project).join("lines/main");
        Self { sb, project: project.to_string(), main }
    }

    pub fn line(&self, name: &str) -> PathBuf {
        self.sb.home().join("projects").join(&self.project).join("lines").join(name)
    }

    pub fn layr<I, S>(&self, cwd: &Path, args: I) -> layr_testkit::Cmd
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        self.sb.layr(layr_bin(), Some(cwd), args)
    }
}

/// Initialize a `"demo"` project inside `sb` with 2 commits (`@^` and `@`) and return `lines/main`.
#[allow(dead_code)]
pub fn init_cost_repo(sb: &Sandbox) -> PathBuf {
    sb.layr(layr_bin(), None, ["new", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    std::fs::write(main.join("a.txt"), "v1\nline2\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "c1"]).ok().unwrap();
    std::fs::write(main.join("a.txt"), "v2\nline2\n").unwrap();
    std::fs::write(main.join("b.txt"), "hello\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "c2"]).ok().unwrap();
    main
}

/// Create a bare Git remote `"origin"` for `main`, register it, and push `main`.
#[allow(dead_code)]
pub fn init_cost_origin(sb: &Sandbox, main: &Path) -> PathBuf {
    let bare = sb.dir().join("origin.git");
    sb.cmd("git", None, ["init", "--bare", &bare.to_string_lossy()]).ok().unwrap();
    let url = format!("file://{}", bare.display());
    sb.layr(layr_bin(), Some(main), ["trust", "remote", "add", "origin", &url]).ok().unwrap();
    sb.layr(layr_bin(), Some(main), ["push", "origin"]).ok().unwrap();
    bare
}

/// Seed a trusted peer record in `sb`'s home + `"demo"` project so `trust revoke` mutates real rows.
#[allow(dead_code)]
pub fn seed_cost_peer(sb: &Sandbox, peer_id: &str) {
    for db_path in [sb.home().join("peers.sqlite"), sb.home().join("projects/demo/meta.sqlite")] {
        let db = layr_core::ProjectDb::open(&db_path).unwrap();
        db.write(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO peers(peer_id, name, pub_sign, pub_box, caps_json, added_at)
                 VALUES (?1, 'cost-peer', '00', '00', '[\"read\",\"write\"]', 1)",
                [peer_id],
            )?;
            Ok(())
        }).unwrap();
    }
}

/// A `layr host` started for a test. On drop it stops the host and lazily
/// unmounts any LayrFS mount still left under its home, so a failed or
/// killed test never leaves an `ENOTCONN` mount behind.
pub struct Host(Option<std::process::Child>, PathBuf);

impl Host {
    pub fn start(mut cmd: Command, home: &Path) -> anyhow::Result<Self> {
        let mut child = cmd
            .args(["host", "start", "--listen", "127.0.0.1:0"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !home.join("host.json").is_file() {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("layr host exited early: {status}");
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("timed out waiting for host.json");
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        Ok(Self(Some(child), home.to_path_buf()))
    }

    /// A host for `sb` when `backend` needs one.
    #[allow(dead_code)]
    pub fn for_backend(sb: &Sandbox, backend: Backend) -> Option<Self> {
        backend.caps().contains(layr_testkit::Caps::NEEDS_DAEMON).then(|| {
            let mut cmd = Command::new(layr_bin());
            cmd.env("LAYR_HOME", sb.home()).env("LAYR_ROOT", sb.layr_root());
            Host::start(cmd, sb.home()).unwrap()
        })
    }

    /// Kill the host like a crash would. Its mounts stay behind until drop.
    pub fn kill_and_disarm(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = Command::new("kill").args(["-TERM", &child.id().to_string()]).status();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while child.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let home = std::fs::canonicalize(&self.1).unwrap_or_else(|_| self.1.clone());
        let rows = layr_objects::mountinfo::read().unwrap_or_default();
        // `fusermount3 -u` takes the topmost mount at a path, which can be a test's own over a line.
        let top: std::collections::BTreeMap<_, _> = rows.iter().filter(|r| r.mount_point.starts_with(&home)).map(|r| (&r.mount_point, r)).collect();
        for row in top.values().filter(|r| r.source.starts_with("layr:")) {
            let _ = Command::new("fusermount3").arg("-uz").arg(&row.mount_point).status();
        }
    }
}
