//! Shared dev-only test harness for Layr v2 integration and scenario suites.
//!
//! Design rules:
//! - Never calls `std::env::set_var` (all env vars go through `Command::env`).
//! - Never runs as root or with `$TMPDIR`/`$HOME` on shared VM host mounts (AGENTS.md).
//! - All harness configuration lives in `v2/.config/testkit.toml` (`TestConfig`).
//! - Fixture templates live under `$TMPDIR` (or `TestConfig::template_cache_dir`),
//!   published via atomic rename and cloned via `layr_objects::reflink_dir_no_replace`.

pub mod backend;
pub mod config;
pub mod cost;
pub mod fixtures;
pub mod proc;
pub mod sandbox;
pub mod template;

pub use backend::{Backend, Caps};
pub use config::TestConfig;
pub use cost::{Cost, CostSnapshot, MeasuredCost, Scaling, assert_cost_golden};
pub use layr_api as api;
pub use proc::ChildGuard;
pub use sandbox::{Cmd, Outcome, Sandbox};
pub use template::Template;

/// Atomically write UTF-8 text to `path` via an exclusively created unique sibling file +
/// `sync_all` + rename, cleaning up the temp file only after exclusive creation succeeds.
pub fn atomic_write_text(path: &std::path::Path, content: &str) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create parent dir {}", parent.display()))?;
    let tmp = parent.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    ));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .with_context(|| format!("create temp file {}", tmp.display()))?;
    let res = (|| -> anyhow::Result<()> {
        f.write_all(content.as_bytes())
            .with_context(|| format!("write temp file {}", tmp.display()))?;
        f.sync_all()
            .with_context(|| format!("sync temp file {}", tmp.display()))?;
        drop(f);
        std::fs::rename(&tmp, path)
            .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Poll `cond` every `interval` until it returns `true` or `timeout` elapses.
pub fn wait_until(
    timeout: std::time::Duration,
    interval: std::time::Duration,
    mut cond: impl FnMut() -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(interval);
    }
}

/// Resolve the `layr` binary built by the calling crate's integration tests.
/// Prefers the runtime `CARGO_BIN_EXE_layr` set by `cargo-nextest --archive-file`
/// so archived tests run cleanly on machines without the original build target dir.
#[macro_export]
macro_rules! layr_bin {
    () => {
        ::std::env::var_os("CARGO_BIN_EXE_layr")
            .map(::std::path::PathBuf::from)
            .unwrap_or_else(|| ::std::path::PathBuf::from(env!("CARGO_BIN_EXE_layr")))
    };
}
