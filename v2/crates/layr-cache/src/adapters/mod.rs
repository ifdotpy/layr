//! Build-system relocation and hygiene adapters (`CargoAdapter`, `NodeAdapter`, `NinjaAdapter`)
//! per ADR-0006.
//!
//! Relocation runs on a private copy of each cache after materialization. If any adapter detects corrupted metadata or unsafe foreign
//! state, it returns `Err`, allowing `CacheManager` to degrade cleanly to a cold empty directory
//! with a single diagnostic rather than corrupting a build.

pub mod cargo;
pub mod exec;
pub mod ninja;
pub mod node;
pub mod registry;

pub use cargo::CargoAdapter;
pub use exec::NoopAdapter;
pub use ninja::NinjaAdapter;
pub use node::NodeAdapter;
pub(crate) use exec::ExecutableAdapter;

const MTIME_SAFETY_MARGIN_SECS: i64 = 2;
const UNKNOWN_TOOLCHAIN_SUFFIX: &str = "-unknown";

pub(crate) fn unknown_toolchain(name: &str) -> String {
    format!("{name}{UNKNOWN_TOOLCHAIN_SUFFIX}")
}

/// Clamp a cache's recorded baseline timestamp at least `MTIME_SAFETY_MARGIN_SECS` in the past
/// so newly edited files are strictly newer than cached build timestamps.
pub fn clamp_baseline_mtime(recorded_baseline: i64) -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let safe_cap = now.saturating_sub(MTIME_SAFETY_MARGIN_SECS).max(1);
    if recorded_baseline > 0 { recorded_baseline.min(safe_cap) } else { safe_cap }
}

pub(crate) fn clamp_file_mtime_to_baseline(path: &Path, baseline_mtime: i64, force: bool) -> Result<()> {
    if baseline_mtime <= 0 { return Ok(()); }
    let target = UNIX_EPOCH + Duration::from_secs(baseline_mtime as u64);
    if !force && fs::metadata(path).ok().and_then(|m| m.modified().ok()).is_some_and(|cur| cur <= target) {
        return Ok(());
    }
    if let Ok(f) = fs::OpenOptions::new().write(true).open(path).or_else(|_| fs::File::open(path)) {
        let _ = f.set_modified(target);
    }
    Ok(())
}

/// Cached output ahead of the clock or changed input whose mtime cannot be verified.
#[derive(Debug)]
pub(crate) struct MtimeUnavailable(pub(crate) String);
impl std::fmt::Display for MtimeUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}
impl std::error::Error for MtimeUnavailable {}

pub(crate) const CLANG_REVISION: &str = "third_party/llvm-build/Release+Asserts/cr_build_revision";
pub(crate) const RUST_REVISION: &str = "third_party/rust-toolchain/VERSION";

pub(crate) fn checkout_revisions(root: &Path, paths: &[&str]) -> Option<String> {
    let mut hash = blake3::Hasher::new();
    for rel in paths {
        let path = root.join(rel);
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(meta) if meta.is_file() && (1..=4096).contains(&meta.len()) => {}
            _ => return None,
        }
        hash.update(rel.as_bytes()).update(blake3::hash(&fs::read(path).ok()?).as_bytes());
    }
    Some(hash.finalize().to_hex().to_string())
}


use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Platform + toolchain index key for cache entries (ADR-0006).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct PlatformKey {
    pub os: String,
    pub arch: String,
    pub toolchain: String,
}

impl PlatformKey {
    pub fn current(toolchain: impl Into<String>) -> Self {
        let raw = toolchain.into();
        let key = adapter_for_name(&raw).identity(&raw, Path::new(".")).unwrap_or(raw);
        Self::exact(std::env::consts::OS, std::env::consts::ARCH, key)
    }

    pub fn for_adapter(adapter: &str) -> Self {
        Self::for_workspace(adapter, Path::new("."))
    }

    pub fn for_workspace(adapter: &str, root: &Path) -> Self {
        let key = adapter_for_name(adapter).identity(adapter, root)
            .unwrap_or_else(|| if adapter.is_empty() { "none".into() } else { adapter.to_ascii_lowercase() });
        Self::exact(std::env::consts::OS, std::env::consts::ARCH, key)
    }

    pub fn exact(os: impl Into<String>, arch: impl Into<String>, toolchain: impl Into<String>) -> Self {
        Self { os: os.into(), arch: arch.into(), toolchain: toolchain.into() }
    }

    pub fn known(&self) -> bool {
        !self.toolchain.ends_with(UNKNOWN_TOOLCHAIN_SUFFIX)
    }

    pub fn probe_toolchain(adapter: &str) -> String {
        Self::for_adapter(adapter).toolchain
    }
}

/// Compatibility default for Git workspaces without a cache declaration.
pub fn workspace_cache(name: Option<&str>) -> layr_core::CacheDecl {
    layr_core::CacheDecl {
        path: name.unwrap_or("target").into(), adapter: "cargo".into(), history: None, limit_gb: None,
    }
}

fn version(mut command: Command) -> Option<String> {
    let output = command.arg("--version").output().ok()?;
    if !output.status.success() { return None; }
    std::str::from_utf8(&output.stdout).ok()?.lines().map(str::trim).find(|s| !s.is_empty()).map(str::to_owned)
}

pub(crate) fn executable_path(bin: &str, search: &str, root: &Path) -> Option<PathBuf> {
    std::env::split_paths(search).map(|p| root.join(p).join(bin)).find(|p| {
        let Ok(meta) = p.metadata() else { return false };
        #[cfg(unix)]
        if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 == 0 { return false; }
        meta.is_file()
    })
}

fn executable_digest(bin: &str, search: &str, root: &Path) -> Option<String> {
    crate::digest_cache::hash_file_blake3_cached(&executable_path(bin, search, root)?).ok()
}

fn workspace_binary(bin: &str, root: &Path) -> Option<String> {
    let path = executable_path(bin, &std::env::var("PATH").ok()?, root)?;
    workspace_binary_at(bin, root, &path)
}

pub(crate) fn workspace_binary_at(bin: &str, root: &Path, path: &Path) -> Option<String> {
    let digest = crate::digest_cache::hash_file_blake3_cached(path).ok()?;
    Some(format!("{}:{digest}", workspace_version(bin, root)?))
}

pub(crate) fn workspace_version(bin: &str, root: &Path) -> Option<String> {
    let mut command = Command::new(bin);
    command.current_dir(root);
    version(command)
}

/// Probe only explicitly declared tools. An unverified identity never permits reuse.
pub fn check_tools(tools: &[String], env: &BTreeMap<String, String>,
                   mut command: impl FnMut(&str) -> Option<Command>) -> Option<Vec<String>> {
    if tools.is_empty() { return Some(Vec::new()); }
    let path = env.get("PATH").cloned().or_else(|| std::env::var("PATH").ok())?;
    tools.iter().map(|name| {
        if name != &name.to_ascii_lowercase() { return None; }
        let adapter = adapter_for_name(name);
        let bin = adapter.executable(name)?;
        let mut probe = command(bin)?;
        probe.envs(env);
        let cwd = probe.get_current_dir().unwrap_or(Path::new("."));
        let digest = executable_digest(bin, &path, cwd)?;
        let stamp = adapter.checkout_identity(name, cwd)?;
        let ver = version(probe)?;
        registry::check_version_output(name, "identity", &ver).ok()?;
        Some(format!("{name}:{digest}:{stamp}:{ver}"))
    }).collect()
}

pub fn adapter_is_mtime_based(adapter: &str) -> bool {
    adapter_for_name(adapter).uses_mtime()
}

/// Sidecar metadata stored inside content-addressed cache trees so relocation adapters
/// know where the cache originated without mutating the SQLite schema.
pub const CACHE_META_FILE: &str = ".layr-cache-meta.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheOriginMeta {
    pub origin_root: Option<String>,
    pub adapter: String,
    pub baseline_mtime: i64,
    #[serde(default)]
    pub lockfile_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<PlatformKey>,
    /// Source revision of a saved build, retained when copying a live directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    /// Moving a graph within a checkout changes the meaning of its relative inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_path: Option<PathBuf>,
}

impl CacheOriginMeta {
    /// Never label an existing build with a different compiler or graph location.
    pub fn check_save(dir: &Path, path: Option<&Path>, platform: &PlatformKey) -> Result<()> {
        let Some(saved) = Self::load(dir)? else { return Ok(()); };
        if let Some(path) = path { saved.check_path(path)?; }
        if saved.platform.is_some_and(|p| p != *platform) {
            bail!("toolchain_changed: start a clean build before saving {}", dir.display());
        }
        Ok(())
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
        crate::cache_common::write_output_file_atomic(&p, &bytes, "meta", false)
    }
}

/// Context passed to a `CacheAdapter` when materializing a warm cache into a line.
#[derive(Clone, Debug)]
pub struct RelocateContext {
    /// Absolute path of the checkout where the cache was originally produced (if known).
    pub old_root: Option<PathBuf>,
    /// Absolute path of the destination line root.
    pub new_root: PathBuf,
    /// Absolute path of the native materialized cache directory (`<project>/caches/<line>/<name>`).
    pub cache_dir: PathBuf,
    /// Relative path inside the line (e.g. `"target"`, `"out"`, `"node_modules"`).
    pub cache_rel_path: String,
    /// Baseline mtime (unix seconds) recorded when the cache was saved.
    pub baseline_mtime: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelocateReport {
    pub rewritten_files: usize,
    pub checked_files: usize,
    pub baseline_mtime: Option<i64>,
    pub notes: Vec<String>,
    /// Problems the restore worked around, such as an invalidated Cargo unit.
    /// The fork output shows them next to the cache outcome.
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SweepReport {
    pub removed_files: usize,
    pub freed_bytes: u64,
}

/// Build-system-specific relocation and maintenance contract (ADR-0006).
pub trait CacheAdapter: Send + Sync {
    fn name(&self) -> &'static str;

    /// Only registered executable names are eligible for check reuse.
    fn executable<'a>(&self, name: &'a str) -> Option<&'a str> { Some(name) }

    fn checkout_identity(&self, _name: &str, _root: &Path) -> Option<String> { Some(String::new()) }

    /// Probe the destination, since tool selection may depend on the checkout.
    /// No identity means a plain directory without a toolchain requirement.
    fn identity(&self, _: &str, root: &Path) -> Option<String> {
        Some(workspace_binary(self.name(), root).unwrap_or_else(|| unknown_toolchain(self.name())))
    }

    /// Classify a file inside a cache directory into an EROFS placement hotness tier (0 = hottest, 3 = cold).
    fn hotness_tier(&self, _ancestors: &[&str], _name: &str) -> u8 { 3 }

    fn uses_mtime(&self) -> bool { false }
    fn allows_partial_work_cache(&self) -> bool { false }
    fn in_workspace(&self) -> bool { false }

    /// Some adapters verify dependencies in the destination checkout after mount.
    fn needs_workspace(&self) -> bool { false }
    fn capture_inputs(&self, _root: Option<&Path>, _cache_rel_path: Option<&Path>, _meta: &mut CacheOriginMeta) -> Result<()> { Ok(()) }

    /// Validate and (where needed) relocate build metadata in `ctx.cache_dir`.
    /// Returning `Err` signals `CacheManager` to fall back cleanly to a cold cache directory.
    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport>;

    /// Handle changed inputs whose mtime could not be bumped (e.g. directory, dangling, or
    /// external symlinks) plus changed direct symlinks (`bumped_links`) whose canonical dep-info
    /// path may still point at the pre-retarget file. Default fails closed for `unbumpable`.
    fn verify_unbumpable(&self, _ctx: &RelocateContext, unbumpable: &[String], _bumped_links: &[String]) -> Result<Vec<String>> {
        if !unbumpable.is_empty() && self.uses_mtime() {
            bail!(MtimeUnavailable(format!("cannot mark changed input '{}' newer than cached outputs", unbumpable[0])));
        }
        Ok(Vec::new())
    }

    /// Remove stale/orphaned artifacts inside `cache_dir` while preserving live units.
    fn sweep(&self, _cache_dir: &Path) -> Result<SweepReport> { Ok(SweepReport::default()) }
}

pub(crate) const C_DRIVERS: [&str; 6] = ["clang", "clang++", "cc", "c++", "gcc", "g++"];

/// Classify a cache file for EROFS block placement (metadata = tier 0, rest owned by adapter).
pub fn cache_hotness_tier(adapter: &dyn CacheAdapter, ancestors: &[&str], name: &str) -> u8 {
    if name == CACHE_META_FILE || name == "CACHEDIR.TAG" { 0 } else { adapter.hotness_tier(ancestors, name) }
}

/// Resolve the `CacheAdapter` owning a materialized cache directory from its sidecar metadata.
pub fn adapter_for_cache_dir(dir: &Path) -> Box<dyn CacheAdapter> {
    let name = CacheOriginMeta::load(dir).ok().flatten().map(|m| m.adapter).unwrap_or_else(|| "cargo".into());
    adapter_for_name(&name)
}

/// Resolve an adapter implementation by its `layr.toml` adapter name.
/// Driven directly from `adapters/*/adapter.toml` via `registry::resolve_alias`.
pub fn adapter_for_name(name: &str) -> Box<dyn CacheAdapter> {
    let key = name.to_ascii_lowercase();
    match registry::resolve_alias(&key) {
        Some(("cargo", _)) => Box::new(CargoAdapter),
        Some(("node", _)) => Box::new(NodeAdapter),
        Some(("ninja", _)) => Box::new(NinjaAdapter),
        Some(("exec", canonical)) => Box::new(ExecutableAdapter(canonical)),
        _ => Box::new(NoopAdapter),
    }
}


pub(crate) fn normalize_prefix(path: &Path) -> String {
    path.to_string_lossy().trim_end_matches('/').to_string()
}

pub(crate) fn set_clean_mtime(path: &Path, orig_mtime: Option<SystemTime>, baseline_mtime: i64) -> Result<()> {
    let target = if baseline_mtime > 0 { UNIX_EPOCH + Duration::from_secs(baseline_mtime as u64) }
        else if let Some(t) = orig_mtime { t } else { return Ok(()); };
    let _ = fs::OpenOptions::new().write(true).open(path)?.set_modified(target);
    Ok(())
}

pub(crate) fn dir_disk_usage(path: &Path) -> (usize, u64) {
    let (mut files, mut bytes) = (0usize, 0u64);
    for e in fs::read_dir(path).into_iter().flatten().flatten() {
        let p = e.path();
        if let Ok(ft) = e.file_type() {
            if ft.is_dir() {
                let (sf, sb) = dir_disk_usage(&p);
                files += sf;
                bytes += sb;
            } else {
                files += 1;
                bytes += fs::symlink_metadata(&p).map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    (files, bytes)
}
