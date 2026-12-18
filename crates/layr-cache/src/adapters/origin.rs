//! Build evidence: what a save must show, and the sidecar that carries it in a saved tree and a
//! live directory.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::{adapter_for_name, PlatformKey};

/// What a save must show before it publishes (`CacheManager::admit`). Adapters that need any
/// evidence use the versioned namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// Plain outputs.
    None,
    /// A timestamp graph: a history verified at HEAD with no pending input (`CacheOriginMeta::origin`).
    History,
    /// A package install: its manager's record must show it was made from the current lockfile.
    Install,
}

pub fn adapter_evidence(adapter: &str) -> Evidence {
    adapter_for_name(adapter).evidence()
}

/// Sidecar metadata stored inside content-addressed cache trees so relocation adapters
/// know where the cache originated without mutating the SQLite schema.
pub const CACHE_META_FILE: &str = ".layr-cache-meta.json";

/// Version of the build evidence below. Rows, slots and sidecars of another version are never read as evidence.
pub const ORIGIN_VERSION: u32 = 3;

/// A file time in seconds and nanoseconds.
pub type Stamp = (i64, u32);

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheOriginMeta {
    pub origin_root: Option<String>,
    pub adapter: String,
    pub baseline_mtime: i64,
    #[serde(default)]
    pub lockfile_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<PlatformKey>,
    /// The source revision the outputs were built for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    /// Moving a graph within a checkout changes the meaning of its relative inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_path: Option<PathBuf>,
    #[serde(default)]
    pub version: u32,
    /// Inputs that changed after the outputs were built, with the time a restore gave them.
    /// Empty: the outputs were verified at `source_commit`. Absent: unknown history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub obligations: Option<BTreeMap<String, Stamp>>,
    /// Only on a live directory: when a restore installed this evidence. A later write to a
    /// tracked input is an unrecorded change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<Stamp>,
}

impl CacheOriginMeta {
    /// Evidence for the outputs: their revision and pending inputs. `None` means unknown.
    pub fn origin(&self) -> Option<(&str, &BTreeMap<String, Stamp>)> {
        Some((self.commit()?, self.obligations.as_ref()?))
    }

    /// The revision the outputs were built for, even when their history since is unknown.
    pub fn commit(&self) -> Option<&str> {
        self.source_commit.as_deref().filter(|_| self.version == ORIGIN_VERSION)
    }

    /// Identity of outputs selected for `adapter`, `platform` and the cache path `rel`.
    pub fn selected(adapter: &str, platform: Option<&PlatformKey>, rel: &Path) -> Self {
        Self {
            adapter: adapter.into(), platform: platform.filter(|p| p.known()).cloned(),
            graph_path: adapter_for_name(adapter).in_workspace().then(|| rel.to_owned()), ..Default::default()
        }
    }

    /// Outputs built clean at `commit` for this identity.
    pub fn verified(commit: &str, adapter: &str, platform: &PlatformKey, rel: &Path) -> Self {
        Self { version: ORIGIN_VERSION, source_commit: Some(commit.into()), obligations: Some(Default::default()), ..Self::selected(adapter, Some(platform), rel) }
    }

    /// Whether the outputs were selected for this identity. A missing part never matches.
    pub fn selected_for(&self, adapter: &str, platform: &PlatformKey, rel: &Path) -> bool {
        let handler = adapter_for_name(adapter);
        adapter_for_name(&self.adapter).name() == handler.name() && self.platform.as_ref() == Some(platform)
            && (!handler.in_workspace() || self.graph_path.as_deref() == Some(rel))
    }

    /// Add the `tracked` inputs written in the live checkout at `root` since `recorded_at`, when
    /// a restore installed this record. Without that time, the inputs, or a filesystem at `root`
    /// that keeps `ctime`, the history becomes unknown.
    pub(crate) fn add_unrecorded(&mut self, root: &Path, tracked: Option<Vec<String>>) {
        let since = self.recorded_at.filter(|_| layr_objects::fsutil::path_has_trusted_ctime(root));
        match since.zip(tracked).and_then(|(since, tracked)| Some(crate::inputs::InputScan::new(root, tracked)?.written_since(since))) {
            Some(written) => self.obligations.get_or_insert_default().extend(written),
            None => self.obligations = None,
        }
    }

    pub(crate) fn check_path(&self, path: &Path) -> Result<()> {
        if let Some(old) = &self.graph_path && old != path {
            bail!("cache_path_changed: {} moved to {}. Regenerate the build graph", old.display(), path.display());
        }
        Ok(())
    }

    pub fn load(cache_dir: &Path) -> Result<Option<Self>> {
        let p = cache_dir.join(CACHE_META_FILE);
        match p.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(m) if !m.is_file() => bail!("unsafe cache metadata {}", p.display()),
            Ok(_) => {}
        }
        let raw = fs::read_to_string(&p).with_context(|| format!("read {}", p.display()))?;
        let meta: Self =
            serde_json::from_str(&raw).with_context(|| format!("parse {}", p.display()))?;
        Ok(Some(meta))
    }

    pub fn save(&self, cache_dir: &Path) -> Result<()> {
        let p = cache_dir.join(CACHE_META_FILE);
        let bytes = serde_json::to_vec_pretty(self)?;
        if p.symlink_metadata().is_ok_and(|m| m.is_symlink()) { bail!("unsafe cache metadata link {}", p.display()); }
        let dir_mtime = std::fs::metadata(cache_dir).ok().and_then(|m| m.modified().ok());
        crate::cache_common::write_output_file_atomic(&p, &bytes, "meta")?;
        if let Some(t) = dir_mtime && let Ok(d) = std::fs::File::open(cache_dir) { let _ = d.set_modified(t); }
        Ok(())
    }
}
