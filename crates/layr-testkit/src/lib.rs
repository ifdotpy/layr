#![allow(clippy::disallowed_methods)]
//! Shared dev-only test harness for Layr v2 integration and scenario suites.
//!
//! Design rules:
//! - Never calls `std::env::set_var` (all env vars go through `Command::env`).
//! - Never runs as root or with `$TMPDIR`/`$HOME` on shared VM host mounts (AGENTS.md).
//! - All harness configuration lives in `.config/testkit.toml` (`TestConfig`).
//! - Fixture templates live under `$TMPDIR` (or `TestConfig::template_cache_dir`),
//!   published via atomic rename and cloned via `layr_objects::reflink_dir_no_replace`.

pub mod backend;
pub mod config;
pub mod cost;
pub mod fixtures;
pub mod proc;
pub mod relay;
pub mod sandbox;
pub mod template;

pub use backend::{Backend, Caps};
pub use config::TestConfig;
pub use cost::{
    Bank, Cell, Cost, CostKind, CostSnapshot, HomeSnapshot, LedgerHandle, NetOp, NetOpCell, Requires, Want, WireCell, WireMetric,
    Witness,
};
pub use layr_api as api;
pub use proc::ChildGuard;
pub use relay::{CountingRelay, SubreaperGuard, WireStats};
pub use sandbox::{Cmd, Outcome, Sandbox};
pub use template::Template;

/// Atomically write UTF-8 text to `path` via an exclusively created unique sibling file +
/// `sync_all` + rename, cleaning up the temp file only after exclusive creation succeeds.
pub fn atomic_write_text(path: &std::path::Path, content: &str) -> anyhow::Result<()> {
    layr_objects::fsutil::write_file_atomic(path, content.as_bytes(), "test", None, true)
}

/// Poll `cond` every `interval` until it returns `true` or `timeout` elapses.
pub fn wait_until(timeout: std::time::Duration, interval: std::time::Duration, mut cond: impl FnMut() -> bool) -> bool {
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
