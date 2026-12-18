//! Non-Linux stub implementation for `layr-vfs-fuse`.
//!
//! Keeps cross-platform workspace builds and tests clean with zero warnings while
//! returning a clear `Unsupported on this OS (Linux FUSE only)` error if called on
//! non-Linux hosts.

use crate::FuseMountConfig;
use anyhow::{anyhow, Result};
use layr_vfs_core::{LayerSpec, LineVfs, OverlapRegistry, TreeCache};
use std::sync::Arc;

const UNSUPPORTED_MSG: &str = "Unsupported on this OS (Linux FUSE only)";

/// Returns `false` on non-Linux operating systems.
pub fn fuse_uring_available() -> bool {
    false
}

/// Non-Linux stub for [`FuseHub`].
#[derive(Debug)]
pub struct FuseHub {
    tree_cache: Arc<TreeCache>,
    overlap_registry: Arc<OverlapRegistry>,
}

impl Default for FuseHub {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl FuseHub {
    /// Create a hub backed by a shared [`TreeCache`] and [`OverlapRegistry`].
    pub fn new(tree_cache: Arc<TreeCache>, overlap_registry: Arc<OverlapRegistry>) -> Self {
        Self {
            tree_cache,
            overlap_registry,
        }
    }

    /// Create a hub with fresh shared [`TreeCache`] and [`OverlapRegistry`] instances.
    pub fn with_defaults() -> Self {
        Self::new(Arc::new(TreeCache::new()), Arc::new(OverlapRegistry::new()))
    }

    pub fn tree_cache(&self) -> &Arc<TreeCache> {
        &self.tree_cache
    }

    pub fn overlap_registry(&self) -> &Arc<OverlapRegistry> {
        &self.overlap_registry
    }

    pub fn mount_line(
        &self,
        _name: impl Into<String>,
        _vfs: Arc<LineVfs>,
        _cfg: FuseMountConfig,
    ) -> Result<()> {
        Err(anyhow!(UNSUPPORTED_MSG))
    }

    pub fn unmount_line(&self, _name: &str) -> Result<()> {
        Err(anyhow!(UNSUPPORTED_MSG))
    }

    pub fn unmount_line_checked(
        &self,
        _name: &str,
        _expected_token: Option<&str>,
    ) -> Result<crate::UnmountStatus> {
        Err(anyhow!(UNSUPPORTED_MSG))
    }

    pub fn unmount_all(&self) -> Result<()> {
        Ok(())
    }

    pub fn list_mounted(&self) -> Vec<String> {
        Vec::new()
    }

    pub fn get_line(&self, _name: &str) -> Option<Arc<LineVfs>> {
        None
    }

    pub fn overlaps_for(&self, name: &str) -> Vec<(String, Vec<String>)> {
        self.overlap_registry.overlaps_for(name)
    }

    pub fn fsmonitor_since(&self, _name: &str, _token: u64) -> Result<(u64, Vec<String>)> {
        Err(anyhow!(UNSUPPORTED_MSG))
    }

    pub fn fsmonitor_query_v2(&self, _name: &str, _token: &str) -> Result<(String, Vec<String>)> {
        Err(anyhow!(UNSUPPORTED_MSG))
    }

    pub fn checkpoint_line(&self, _name: &str, _label: &str) -> Result<u64> {
        Err(anyhow!(UNSUPPORTED_MSG))
    }

    pub fn rollback_line(&self, _name: &str, _epoch: u64) -> Result<usize> {
        Err(anyhow!(UNSUPPORTED_MSG))
    }

    pub fn switch_base_line(
        &self,
        _name: &str,
        _layers: Vec<LayerSpec>,
        _baseline_mtime: Option<i64>,
        _reset_upper: bool,
        _clear_paths: &[String],
    ) -> Result<usize> {
        Err(anyhow!(UNSUPPORTED_MSG))
    }
}
