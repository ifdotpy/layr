//! Build evidence: what a save must show, and the sidecar that carries it in a saved tree and a
//! live directory.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{PlatformKey, adapter_for_name};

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

fn tracks_path(adapter: &str) -> bool {
    let h = adapter_for_name(adapter);
    h.in_workspace() || h.evidence() == Evidence::Install
}

/// Sidecar metadata stored inside content-addressed cache trees so relocation adapters
/// know where the cache originated without mutating the SQLite schema.
pub const CACHE_META_FILE: &str = ".layr-cache-meta.json";

/// Version of the build evidence below. Rows, slots and sidecars of another version are never read as evidence.
pub const ORIGIN_VERSION: u32 = 3;

/// A file time in seconds and nanoseconds (`nanos < 1_000_000_000`).
pub type Stamp = (i64, u32);

/// Convert a non-negative `Stamp` to a `SystemTime`, rejecting out-of-range nanoseconds or
/// `SystemTime` overflow instead of panicking.
pub(crate) fn stamp_to_system_time((secs, nanos): Stamp) -> Option<SystemTime> {
    if secs < 0 || nanos >= 1_000_000_000 {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::new(secs as u64, nanos))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheOriginMeta {
    pub origin_root: Option<String>,
    pub adapter: String,
    pub baseline_mtime: i64,
    #[serde(default)]
    pub lockfile_hash: Option<String>,
    /// Install identity (lockfiles, or manifests + manager when lockless). Ignored by 2.15.x
    /// peers, which continue reading `lockfile_hash`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_identity: Option<String>,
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
    /// Workspace filesystem `ctime` clock reading right after restore finished lowering clean
    /// sources, so a subsequent save distinguishes post-restore edits from restore lowering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_at: Option<Stamp>,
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
            adapter: adapter.into(),
            platform: platform.filter(|p| p.known()).map(PlatformKey::raw),
            graph_path: tracks_path(adapter).then(|| rel.to_owned()),
            ..Default::default()
        }
    }

    /// Outputs built clean at `commit` for this identity.
    pub fn verified(commit: &str, adapter: &str, platform: &PlatformKey, rel: &Path) -> Self {
        Self {
            version: ORIGIN_VERSION,
            source_commit: Some(commit.into()),
            obligations: Some(Default::default()),
            ..Self::selected(adapter, Some(platform), rel)
        }
    }

    /// Whether the outputs were selected for this identity. A missing part never matches.
    pub fn selected_for(&self, adapter: &str, platform: &PlatformKey, rel: &Path) -> bool {
        let handler = adapter_for_name(adapter);
        adapter_for_name(&self.adapter).name() == handler.name()
            && self.platform.as_ref().map(PlatformKey::raw) == Some(platform.raw())
            && (!tracks_path(adapter) || self.graph_path.as_deref() == Some(rel))
    }

    pub(crate) fn check_path(&self, path: &Path) -> Result<()> {
        if let Some(old) = &self.graph_path
            && old != path
        {
            bail!("cache_path_changed: {} moved to {}. Regenerate the build graph", old.display(), path.display());
        }
        Ok(())
    }

    pub fn load(cache_dir: &Path) -> Result<Option<Self>> {
        let p = cache_dir.join(CACHE_META_FILE);
        let Some(found) = layr_objects::fsutil::lstat_opt(&p)? else { return Ok(None) };
        if !found.is_file() {
            bail!("unsafe cache metadata {}", p.display());
        }
        let raw = fs::read_to_string(&p).with_context(|| format!("read {}", p.display()))?;
        let meta: Self = serde_json::from_str(&raw).with_context(|| format!("parse {}", p.display()))?;
        if let Some((k, _)) =
            meta.obligations.iter().flatten().find(|(_, s)| **s != (0, 0) && stamp_to_system_time(**s).is_none())
        {
            bail!("invalid obligation timestamp for '{k}' in {}", p.display());
        }
        if let Some(s) = meta.settled_at
            && stamp_to_system_time(s).is_none()
        {
            bail!("invalid settled_at timestamp in {}", p.display());
        }
        Ok(Some(meta))
    }

    pub fn save(&self, cache_dir: &Path) -> Result<()> {
        let p = cache_dir.join(CACHE_META_FILE);
        let bytes = serde_json::to_vec_pretty(self)?;
        if p.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
            bail!("unsafe cache metadata link {}", p.display());
        }
        let dir_mtime = fs::metadata(cache_dir).ok().and_then(|m| m.modified().ok());
        crate::cache_common::write_output_file_atomic(&p, &bytes, "meta")?;
        if let Some(t) = dir_mtime
            && let Ok(d) = fs::File::open(cache_dir)
        {
            let _ = d.set_modified(t);
        }
        Ok(())
    }
}
