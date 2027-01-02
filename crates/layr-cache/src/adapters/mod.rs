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
mod origin;
pub mod registry;

/// Single source of truth pairing each built-in adapter's embedded `adapter.toml` with its
/// `CacheAdapter` constructor (module declarations above stay explicit for static reachability).
macro_rules! builtin_adapters {
    ($($id:ident => |$canon:ident| $ctor:expr),+ $(,)?) => {
        pub(crate) const BUILTIN_MANIFEST_SOURCES: &[(&str, &str)] = &[
            $((stringify!($id), include_str!(concat!(stringify!($id), "/adapter.toml"))),)+
        ];

        /// Resolve an adapter implementation by its `layr.toml` adapter name.
        /// Driven directly from `adapters/*/adapter.toml` via `registry::resolve_alias`.
        pub fn adapter_for_name(name: &str) -> Box<dyn CacheAdapter> {
            let key = name.to_ascii_lowercase();
            match registry::resolve_alias(&key) {
                $(Some((stringify!($id), $canon)) => Box::new($ctor),)+
                _ => Box::new(NoopAdapter),
            }
        }
    };
}

builtin_adapters! {
    cargo => |_c| CargoAdapter,
    exec => |canonical| ExecutableAdapter(canonical),
    ninja => |_c| NinjaAdapter,
    node => |canonical| NodeAdapter(canonical),
}

pub use cargo::CargoAdapter;
pub(crate) use exec::ExecutableAdapter;
pub use exec::NoopAdapter;
pub use ninja::NinjaAdapter;
pub use node::NodeAdapter;
pub(crate) use origin::stamp_to_system_time;
pub use origin::{CACHE_META_FILE, CacheOriginMeta, Evidence, ORIGIN_VERSION, Stamp, adapter_evidence};

const MTIME_SAFETY_MARGIN_SECS: i64 = 2;
const UNKNOWN_TOOLCHAIN_SUFFIX: &str = "-unknown";

/// EROFS placement hotness tiers (0 = hottest metadata, 3 = cold bulk outputs).
pub(crate) const HOTNESS_TIER_METADATA: u8 = 0;
pub(crate) const HOTNESS_TIER_DEPS: u8 = 1;
pub(crate) const HOTNESS_TIER_ARTIFACT: u8 = 2;
pub(crate) const HOTNESS_TIER_COLD: u8 = 3;

pub(crate) fn unknown_toolchain(name: &str) -> String {
    format!("{name}{UNKNOWN_TOOLCHAIN_SUFFIX}")
}

/// Clamp a cache's recorded baseline timestamp at least `MTIME_SAFETY_MARGIN_SECS` in the past
/// so newly edited files are strictly newer than cached build timestamps.
pub fn clamp_baseline_mtime(recorded_baseline: i64) -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let safe_cap = now.saturating_sub(MTIME_SAFETY_MARGIN_SECS).max(1);
    if recorded_baseline > 0 { recorded_baseline.min(safe_cap) } else { safe_cap }
}

/// Whole seconds of the output time of `path`. An output ahead of the local clock or before
/// 1970 cannot be ordered against sources, so the graph is not restored.
pub(crate) fn output_secs(path: &Path) -> Result<i64> {
    let time = fs::metadata(path)?.modified()?;
    if time > SystemTime::now() {
        bail!(MtimeUnavailable(format!("cached output {} is ahead of the local clock", path.display())));
    }
    Ok(time
        .duration_since(UNIX_EPOCH)
        .map_err(|_| MtimeUnavailable(format!("cached output {} predates 1970", path.display())))?
        .as_secs() as i64)
}

/// Cached output ahead of the clock or changed input whose mtime cannot be verified.
#[derive(Debug)]
pub(crate) struct MtimeUnavailable(pub(crate) String);
impl fmt::Display for MtimeUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for MtimeUnavailable {}

pub(crate) const CLANG_REVISION: &str = "third_party/llvm-build/Release+Asserts/cr_build_revision";
pub(crate) const RUST_REVISION: &str = "third_party/rust-toolchain/VERSION";
const MAX_REVISION_FILE_BYTES: u64 = 4096;

pub(crate) fn checkout_revisions(root: &Path, paths: &[&str]) -> Option<String> {
    let mut hash = blake3::Hasher::new();
    for rel in paths {
        let path = root.join(rel);
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(meta) if meta.is_file() && (1..=MAX_REVISION_FILE_BYTES).contains(&meta.len()) => {}
            _ => return None,
        }
        hash.update(rel.as_bytes()).update(blake3::hash(&fs::read(path).ok()?).as_bytes());
    }
    Some(hash.finalize().to_hex().to_string())
}

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env, fmt, fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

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
        Self::exact(env::consts::OS, env::consts::ARCH, key)
    }

    pub fn for_adapter(adapter: &str) -> Self {
        Self::for_workspace(adapter, Path::new("."))
    }

    pub fn for_workspace(adapter: &str, root: &Path) -> Self {
        let key = adapter_for_name(adapter)
            .identity(adapter, root)
            .unwrap_or_else(|| if adapter.is_empty() { "none".into() } else { adapter.to_ascii_lowercase() });
        Self::exact(env::consts::OS, env::consts::ARCH, key)
    }

    pub fn exact(os: impl Into<String>, arch: impl Into<String>, toolchain: impl Into<String>) -> Self {
        Self { os: os.into(), arch: arch.into(), toolchain: toolchain.into() }
    }

    pub fn known(&self) -> bool {
        !self.toolchain.ends_with(UNKNOWN_TOOLCHAIN_SUFFIX)
    }

    /// Toolchain key under the `v<ORIGIN_VERSION>/` namespace for rows carrying obligations.
    pub fn versioned_toolchain(&self) -> String {
        format!("v{ORIGIN_VERSION}/{}", raw_toolchain(&self.toolchain))
    }

    /// Strip any `v<ORIGIN_VERSION>/` prefix so sidecar identities match 2.15.x peers.
    pub fn raw(&self) -> Self {
        let tc = raw_toolchain(&self.toolchain);
        if tc.len() == self.toolchain.len() { self.clone() } else { Self::exact(&self.os, &self.arch, tc) }
    }
}

/// Strip the `v<ORIGIN_VERSION>/` prefix from a toolchain key, returning the raw 2.15.x spelling.
pub fn raw_toolchain(tc: &str) -> &str {
    const _: () = assert!(ORIGIN_VERSION == 3);
    tc.strip_prefix("v3/").unwrap_or(tc)
}

pub fn legacy_rows_enabled() -> bool {
    !matches!(env::var("LAYR_CACHE_LEGACY_ROWS").ok().as_deref(), Some("0" | "false"))
}

/// Compatibility default for Git workspaces without a cache declaration.
pub fn workspace_cache(name: Option<&str>) -> layr_core::CacheDecl {
    layr_core::CacheDecl { path: name.unwrap_or("target").into(), adapter: "cargo".into(), history: None, limit_gb: None }
}

fn version(mut command: Command) -> Option<String> {
    let output = command.arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    std::str::from_utf8(&output.stdout).ok()?.lines().map(str::trim).find(|s| !s.is_empty()).map(str::to_owned)
}

pub(crate) fn executable_path(bin: &str, search: &str, root: &Path) -> Option<PathBuf> {
    env::split_paths(search).map(|p| root.join(p).join(bin)).find_map(|p| {
        #[cfg(windows)]
        let p = if !p.is_file() && p.extension().is_none() { p.with_extension("exe") } else { p };
        let meta = p.metadata().ok()?;
        #[cfg(unix)]
        if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 == 0 {
            return None;
        }
        meta.is_file().then_some(p)
    })
}

fn executable_digest(bin: &str, search: &str, root: &Path) -> Option<String> {
    crate::digest_cache::hash_file_blake3_cached(&executable_path(bin, search, root)?).ok()
}

fn workspace_binary(bin: &str, root: &Path) -> Option<String> {
    let path = executable_path(bin, &env::var("PATH").ok()?, root)?;
    workspace_binary_at(bin, root, &path)
}

pub(crate) fn workspace_binary_at(bin: &str, root: &Path, path: &Path) -> Option<String> {
    let digest = crate::digest_cache::hash_file_blake3_cached(path).ok()?;
    Some(format!("{}:{digest}", workspace_version(bin, root)?))
}

pub(crate) fn workspace_version(bin: &str, root: &Path) -> Option<String> {
    #[expect(clippy::disallowed_methods)]
    let mut command = layr_objects::fsutil::user_exec_cmd(bin);
    command.current_dir(root);
    version(command)
}

/// Probe only explicitly declared tools. An unverified identity never permits reuse.
pub fn check_tools(
    tools: &[String],
    env: &BTreeMap<String, String>,
    mut command: impl FnMut(&str) -> Option<Command>,
) -> Option<Vec<String>> {
    if tools.is_empty() {
        return Some(vec![]);
    }
    let path = env.get("PATH").cloned().or_else(|| env::var("PATH").ok())?;
    tools
        .iter()
        .map(|name| {
            if name != &name.to_ascii_lowercase() {
                return None;
            }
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
        })
        .collect()
}

pub fn adapter_is_mtime_based(adapter: &str) -> bool {
    adapter_for_name(adapter).uses_mtime()
}

/// True only for a registered adapter known not to compare file modification times.
/// Unrecognized or empty names return `false` so sibling mtime protection fails closed.
pub(crate) fn adapter_known_non_mtime(adapter: &str) -> bool {
    let key = adapter.to_ascii_lowercase();
    registry::resolve_alias(&key).is_some() && !adapter_is_mtime_based(&key)
}

/// Private `run --work` slots keep managed timestamp graphs. One predicate gates the mutation
/// scan, the slot restore and the slot save.
pub fn work_slot_eligible(adapter: &str) -> bool {
    let handler = adapter_for_name(adapter);
    handler.uses_mtime() && !handler.in_workspace()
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
    /// The cache's record as the caller read it before relocation.
    pub origin: Option<CacheOriginMeta>,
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

/// Build-system-specific relocation contract (ADR-0006).
pub trait CacheAdapter: Send + Sync {
    fn name(&self) -> &'static str;

    /// Only registered executable names are eligible for check reuse.
    fn executable<'a>(&self, name: &'a str) -> Option<&'a str> {
        Some(name)
    }

    fn checkout_identity(&self, _name: &str, _root: &Path) -> Option<String> {
        Some(String::new())
    }

    /// Probe the destination, since tool selection may depend on the checkout.
    /// No identity means a plain directory without a toolchain requirement.
    fn identity(&self, _: &str, root: &Path) -> Option<String> {
        Some(workspace_binary(self.name(), root).unwrap_or_else(|| unknown_toolchain(self.name())))
    }

    /// Classify a file inside a cache directory into an EROFS placement hotness tier (0 = hottest, 3 = cold).
    /// `ancestors` is ordered parent-first (immediate parent at index `0`, walking up to cache root).
    fn hotness_tier(&self, _ancestors: &[&str], _name: &str) -> u8 {
        HOTNESS_TIER_COLD
    }

    fn uses_mtime(&self) -> bool {
        false
    }
    fn evidence(&self) -> Evidence {
        if self.uses_mtime() { Evidence::History } else { Evidence::None }
    }
    fn allows_partial_work_cache(&self) -> bool {
        false
    }
    fn in_workspace(&self) -> bool {
        false
    }
    /// Root-level sentinel files that never act as compiled outputs in the comparison floor.
    fn floor_skip_files(&self) -> &'static [&'static str] {
        &[]
    }

    /// Directories omitted when saving a cache tree (e.g. non-relocatable `incremental/`).
    fn skip_dir(&self, _dir: &Path) -> bool {
        false
    }

    /// Exact per-input comparison floor for obligation capture at save time.
    /// `Ok(None)` means the graph holds no comparison outputs.
    fn input_floor(
        &self,
        cache_dir: &Path,
        _root: Option<&Path>,
        _cache_rel_path: &str,
    ) -> Result<Option<crate::inputs::InputFloor>> {
        Ok(crate::store::comparison_floor_stamp(cache_dir, self.floor_skip_files())?.map(crate::inputs::InputFloor::uniform))
    }

    /// Some adapters verify dependencies in the destination checkout after mount.
    fn needs_workspace(&self) -> bool {
        false
    }

    /// Return true if an external build tool currently holds an active lock in `cache_dir`.
    fn is_build_active(&self, _cache_dir: &Path) -> bool {
        false
    }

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
        Ok(vec![])
    }
}

pub(crate) const C_DRIVERS: [&str; 6] = ["clang", "clang++", "cc", "c++", "gcc", "g++"];

/// Classify a cache file for EROFS block placement (metadata = tier 0, rest owned by adapter).
pub fn cache_hotness_tier(adapter: &dyn CacheAdapter, ancestors: &[&str], name: &str) -> u8 {
    if name == CACHE_META_FILE || name == "CACHEDIR.TAG" { HOTNESS_TIER_METADATA } else { adapter.hotness_tier(ancestors, name) }
}

/// Resolve the `CacheAdapter` owning a materialized cache directory from its sidecar metadata.
pub fn adapter_for_cache_dir(dir: &Path) -> Box<dyn CacheAdapter> {
    let name = CacheOriginMeta::load(dir).ok().flatten().map(|m| m.adapter).unwrap_or_else(|| "cargo".into());
    adapter_for_name(&name)
}

pub(crate) fn normalize_prefix(path: &Path) -> String {
    path.to_string_lossy().trim_end_matches('/').to_string()
}

pub fn dir_disk_usage(path: &Path) -> u64 {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.file_type() {
            Ok(ft) if ft.is_dir() => dir_disk_usage(&e.path()),
            Ok(_) => fs::symlink_metadata(e.path()).map_or(0, |m| m.len()),
            Err(_) => 0,
        })
        .sum()
}
