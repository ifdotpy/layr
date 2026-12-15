use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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
