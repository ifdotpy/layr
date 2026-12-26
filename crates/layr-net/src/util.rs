//! Small helpers shared by the peer, policy and transport modules.

use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};

/// Location of a project's metadata database below `home`.
pub(crate) fn project_db_path(home: &Path, project: &str) -> PathBuf {
    home.join("projects").join(project).join("meta.sqlite")
}

/// Run `f` on the blocking pool; a panic becomes a `"{label} panicked"` error.
pub(crate) async fn run_blocking<T: Send + 'static>(label: &str, f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| anyhow!("{label} panicked: {e}"))?
}
