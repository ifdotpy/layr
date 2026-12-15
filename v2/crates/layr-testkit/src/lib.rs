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
pub mod proc;
pub mod sandbox;
pub mod template;

pub use backend::{Backend, Caps};
pub use config::TestConfig;
pub use cost::{Cost, CostSnapshot, Scaling, assert_cost_golden};
pub use layr_api as api;
pub use proc::ChildGuard;
pub use sandbox::{Cmd, Outcome, Sandbox};
pub use template::Template;

/// Resolve the `layr` binary built by the calling crate's integration tests.
#[macro_export]
macro_rules! layr_bin {
    () => {
        ::std::path::PathBuf::from(env!("CARGO_BIN_EXE_layr"))
    };
}
