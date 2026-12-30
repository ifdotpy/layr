#![allow(clippy::disallowed_methods)]
//! Unified `layr-core` property & stateful model integration binary.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

pub(crate) struct CleanupDir(pub PathBuf);
impl Drop for CleanupDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn isolated_git_cmd() -> Command {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_str().is_some_and(|s| s.starts_with("GIT_")) {
            cmd.env_remove(&k);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd
}

mod model_conflict;
mod model_repo;
