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
