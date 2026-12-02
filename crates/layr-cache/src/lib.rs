//! The cache adapters: the cargo, pnpm and npm adapters that build a cache folder of a line and prune it to the
//! live set of that build. They implement the interface of `layr-adapter`. The binary registers `adapters()` at
//! startup. A failing build removes nothing. See docs/cache-overlays.md, section 19.

mod cargo;
mod fs;
mod node;
mod proc;

use anyhow::{bail, Result};
use layr_adapter::{observe, resolve, CacheAdapter};
use std::path::Path;
use std::time::Duration;

pub use cargo::retest_host;
pub use layr_adapter::{Cause, Finding, Outcome, Problem, Restore};
pub use proc::{output, LocalHost};

/// Cargo operations used by the Rust test selector.
pub mod retest {
    pub use super::cargo::{
        cargo_cmd, cargo_profile_file, config_files,
        doctor::{
            absolute_rerun_paths, compiled_path_findings, compiled_path_hits, dot_git_rerun_paths, no_compiled_paths,
            outside_source_findings, profile_dirs, prune_findings, rerun_checks, rust_files, shell_env_findings, test_part,
        },
        layout::{Layout, Unit},
        list_units, live_units, metadata, option_of, profile_of, profile_scratch, settings, settings_from_metadata,
        sweep::{unit_hash, Plans, Swept},
        sweep_permit, sweep_plans, Listed, OtherDir, Settings, KEY_ENV,
    };
}

/// The adapters of this crate, for the binary to register.
pub fn adapters() -> Vec<Box<dyn CacheAdapter>> {
    vec![Box::new(cargo::Cargo), Box::new(node::Node(&node::PNPM)), Box::new(node::Node(&node::NPM))]
}

/// A prune by hand (`layr retest prune`): the adapter's `warm`, with the same folder resolution as the cache worker. The
/// hook off (`none`) and a folder that no adapter detects are no-ops; an unknown adapter name is an error.
pub fn prune(setting: Option<&str>, folder: &Path) -> Result<(&'static str, Outcome)> {
    if setting == Some("none") {
        return Ok(("none", Outcome::Disabled("the hook is off".into())));
    }
    match resolve(&adapters(), setting, folder) {
        Ok(adapter) => {
            let host = LocalHost::new(Duration::from_secs(3600));
            Ok((adapter.spec().name, adapter.warm(&host, folder, &observe(&host, adapter, folder))))
        }
        Err(reason) if setting.is_none() => Ok(("-", Outcome::Disabled(reason))),
        Err(reason) => bail!("{reason}"),
    }
}
