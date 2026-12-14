//! Build-system relocation and hygiene adapters (`CargoAdapter`, `NodeAdapter`, `NinjaAdapter`)
//! per ADR-0006.
//!
//! Relocation runs on a private copy of each cache after materialization. If any adapter detects corrupted metadata or unsafe foreign
//! state, it returns `Err`, allowing `CacheManager` to degrade cleanly to a cold empty directory
//! with a single diagnostic rather than corrupting a build.

pub(crate) mod clang;
#[cfg(test)]
mod cargo_tests;

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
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
        !self.toolchain.ends_with("-unknown")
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

fn workspace_binary_at(bin: &str, root: &Path, path: &Path) -> Option<String> {
    let digest = crate::digest_cache::hash_file_blake3_cached(path).ok()?;
    Some(format!("{}:{digest}", workspace_version(bin, root)?))
}

fn workspace_version(bin: &str, root: &Path) -> Option<String> {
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
        Some(format!("{name}:{digest}:{stamp}:{}", version(probe)?))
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
        Some(workspace_binary(self.name(), root).unwrap_or_else(|| format!("{}-unknown", self.name())))
    }

    fn uses_mtime(&self) -> bool { false }
    fn in_workspace(&self) -> bool { false }

    /// Some adapters verify dependencies in the destination checkout after mount.
    fn needs_workspace(&self) -> bool { false }
    fn capture_inputs(&self, _root: &Path, _meta: &mut CacheOriginMeta) -> Result<()> { Ok(()) }

    /// Validate and (where needed) relocate build metadata in `ctx.cache_dir`.
    /// Returning `Err` signals `CacheManager` to fall back cleanly to a cold cache directory.
    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport>;

    /// Remove stale/orphaned artifacts inside `cache_dir` while preserving live units.
    fn sweep(&self, _cache_dir: &Path) -> Result<SweepReport> {
        Ok(SweepReport::default())
    }
}

const C_DRIVERS: [&str; 6] = ["clang", "clang++", "cc", "c++", "gcc", "g++"];

/// Resolve an adapter implementation by its `layr.toml` adapter name.
pub fn adapter_for_name(name: &str) -> Box<dyn CacheAdapter> {
    match name.to_ascii_lowercase().as_str() {
        "cargo" | "rust" => Box::new(CargoAdapter),
        "npm" | "pnpm" | "yarn" | "bun" | "node" => Box::new(NodeAdapter),
        "ninja" | "gn" | "siso" => Box::new(NinjaAdapter),
        key => match C_DRIVERS.into_iter().chain(["python", "python3", "vpython3",
                      "rustc", "tsc", "autoninja", "gclient"]).find(|&bin| bin == key) {
            Some(bin) => Box::new(ExecutableAdapter(bin)),
            None => Box::new(NoopAdapter),
        },
    }
}

// =============================================================================
// CargoAdapter
// =============================================================================

/// Relocates Cargo `.d` dep-info files and `.fingerprint/*/*.json` files when a warm
/// `target/` directory is materialized into a new line path, and sweeps stale units.
#[derive(Clone, Copy, Debug, Default)]
pub struct CargoAdapter;

/// Clamp a cache's recorded baseline timestamp so it is never in the future relative
/// to the local clock (at least 2 seconds in the past). This guarantees that newly
/// checked-out or modified source files (`mtime >= effective_baseline + 2`) are always
/// strictly newer than every `invoked.timestamp` / artifact in the cache even under
/// same-second checkouts or cross-pod CI clock skew.
pub fn clamp_baseline_mtime(recorded_baseline: i64) -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let safe_cap = now.saturating_sub(2).max(1);
    if recorded_baseline > 0 {
        recorded_baseline.min(safe_cap)
    } else {
        safe_cap
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CargoFileKind {
    DepInfo,
    FingerprintJson,
    RootOutput,
    StaleBuildCache,
    Timestamp,
    Artifact,
}

/// Multi-feature / multi-target workspace builds legitimately emit multiple live
/// `.fingerprint/<crate>-<hash>` units for the same crate across build targets,
/// host vs target deps, and feature sets. When a sibling unit gets a 100% Cargo
/// cache hit, Cargo does NOT update its `mtime` — it remains at the previous warm
/// cache's `baseline_mtime` while newly-compiled sibling units get `now`.
/// Use a 7-day stale window (and always preserve units still at `origin_baseline`)
/// so `sweep` never ping-pong-evicts live cached sibling feature units.
const CARGO_SWEEP_LIVE_WINDOW: Duration = Duration::from_secs(7 * 86_400);

impl CacheAdapter for CargoAdapter {
    fn executable<'a>(&self, name: &'a str) -> Option<&'a str> {
        Some(if name == "rust" { "rustc" } else { name })
    }

    fn identity(&self, _: &str, root: &Path) -> Option<String> {
        Some(workspace_version("rustc", root).unwrap_or_else(|| "rustc-unknown".into()))
    }

    fn uses_mtime(&self) -> bool { true }
    fn needs_workspace(&self) -> bool { true }

    fn name(&self) -> &'static str {
        "cargo"
    }

    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> {
        if !ctx.cache_dir.is_dir() {
            bail!("cargo cache dir does not exist: {}", ctx.cache_dir.display());
        }

        let origin_meta = CacheOriginMeta::load(&ctx.cache_dir)?;
        let old_root = ctx
            .old_root
            .clone()
            .or_else(|| origin_meta.as_ref().and_then(|m| m.origin_root.as_deref().map(PathBuf::from)));

        let old_prefix = old_root.as_ref().map(|p| normalize_prefix(p));
        let new_prefix = normalize_prefix(&ctx.new_root);
        let need_rewrite = match &old_prefix {
            Some(old) => !old.is_empty() && old != &new_prefix,
            None => false,
        };

        let mut work: Vec<(PathBuf, CargoFileKind)> = Vec::new();
        collect_cargo_metadata_files(&ctx.cache_dir, CargoWalk::default(), &mut work)?;

        let rewritten = AtomicUsize::new(0);
        let checked = AtomicUsize::new(0);
        let baseline = clamp_baseline_mtime(ctx.baseline_mtime);
        let broken = std::sync::Mutex::new(Vec::new());

        work.par_iter().try_for_each(|(path, kind)| -> Result<()> {
            checked.fetch_add(1, Ordering::Relaxed);
            match kind {
                CargoFileKind::DepInfo => {
                    match relocate_dep_info_file(
                        path,
                        if need_rewrite { old_prefix.as_deref() } else { None },
                        &new_prefix,
                        baseline,
                    )? {
                        Ok(true) => {
                            rewritten.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(false) => {}
                        // Handled per unit below, so one bad file does not drop the cache.
                        Err(problem) => broken.lock().unwrap_or_else(|e| e.into_inner()).push((path.clone(), problem)),
                    }
                    clamp_file_mtime_to_baseline(path, baseline, true)?;
                }
                CargoFileKind::FingerprintJson => {
                    let changed = relocate_fingerprint_json(
                        path,
                        if need_rewrite { old_prefix.as_deref() } else { None },
                        &new_prefix,
                        baseline,
                    )?;
                    if changed {
                        rewritten.fetch_add(1, Ordering::Relaxed);
                    }
                    clamp_file_mtime_to_baseline(path, baseline, true)?;
                }
                CargoFileKind::RootOutput => {
                    let changed = relocate_plain_path_file(
                        path,
                        if need_rewrite { old_prefix.as_deref() } else { None },
                        &new_prefix,
                        baseline,
                    )?;
                    if changed {
                        rewritten.fetch_add(1, Ordering::Relaxed);
                    }
                    clamp_file_mtime_to_baseline(path, baseline, true)?;
                }
                CargoFileKind::StaleBuildCache => {
                    // CMake refuses to reconfigure if `CMakeCache.txt` records a different
                    // build directory (`old_root != new_root`). Removing stale `CMakeCache.txt`
                    // on relocation does not invalidate fresh Cargo fingerprints, while allowing
                    // any `*-sys` crate that legitimately re-runs `build.rs` to configure cleanly.
                    let mut removed = false;
                    if need_rewrite {
                        if let Some(old) = old_prefix.as_deref() {
                            if let Ok(text) = fs::read_to_string(path) {
                                if text.contains(old) && fs::remove_file(path).is_ok() {
                                    rewritten.fetch_add(1, Ordering::Relaxed);
                                    removed = true;
                                }
                            }
                        }
                    }
                    if !removed {
                        clamp_file_mtime_to_baseline(path, baseline, true)?;
                    }
                }
                CargoFileKind::Timestamp => {
                    // Always pin `invoked.timestamp` and fingerprint markers to `baseline`
                    // so Cargo never treats a newer/changed source file as `Fresh`.
                    clamp_file_mtime_to_baseline(path, baseline, true)?;
                }
                CargoFileKind::Artifact => {
                    // Pin artifacts uniformly to `baseline` alongside `.fingerprint/*` and
                    // `build/*/{output,invoked.timestamp}`. Leaving `deps/*.rmeta`/`*.rlib`
                    // at an earlier build-start mtime while pushing `build_script_build`
                    // outputs to `baseline` causes Cargo to mark every crate dirty with
                    // `dependency on 'build_script_build' is newer than we are`.
                    clamp_file_mtime_to_baseline(path, baseline, true)?;
                }
            }
            Ok(())
        })?;

        let mut warnings = Vec::new();
        let mut broken = broken.into_inner().unwrap_or_else(|e| e.into_inner());
        broken.sort();
        let mut invalidated = HashSet::new();
        for (path, problem) in broken {
            let file = path.strip_prefix(&ctx.cache_dir).unwrap_or(&path).display().to_string();
            match cargo_unit_fingerprint(&ctx.cache_dir, &path) {
                Some(unit) => {
                    let name = unit.strip_prefix(&ctx.cache_dir).unwrap_or(&unit).display().to_string();
                    if invalidated.insert(unit.clone()) {
                        fs::remove_dir_all(&unit).with_context(|| format!("invalidate Cargo unit {}", unit.display()))?;
                    }
                    warnings.push(format!("invalidated cargo unit {name}: {problem} in {file}"));
                }
                // Cargo reads its own fingerprint files to decide freshness, not this file.
                None => warnings.push(format!("left {file} unchanged: {problem}")),
            }
        }

        let mut notes = Vec::new();
        if let Some(old) = old_prefix {
            if need_rewrite {
                notes.push(format!("relocated cargo metadata {old} -> {new_prefix}"));
            }
        }
        notes.push(format!("clamped cargo cache timestamps to <= {baseline}"));
        Ok(RelocateReport {
            rewritten_files: rewritten.load(Ordering::Relaxed),
            checked_files: checked.load(Ordering::Relaxed),
            baseline_mtime: Some(baseline),
            notes,
            warnings,
        })
    }

    fn sweep(&self, cache_dir: &Path) -> Result<SweepReport> {
        if !cache_dir.is_dir() {
            return Ok(SweepReport::default());
        }
        let origin_baseline = CacheOriginMeta::load(cache_dir)
            .ok()
            .flatten()
            .filter(|m| m.baseline_mtime > 0)
            .map(|m| UNIX_EPOCH + Duration::from_secs(m.baseline_mtime as u64));
        let mut report = SweepReport::default();
        let mut profile_dirs = Vec::new();
        find_cargo_profile_dirs(cache_dir, 0, &mut profile_dirs)?;

        for profile_dir in profile_dirs {
            sweep_cargo_profile_dir(&profile_dir, origin_baseline, &mut report)?;
        }
        Ok(report)
    }
}

/// Position of the walk in a Cargo target directory.
#[derive(Clone, Copy, Debug, Default)]
struct CargoWalk {
    in_fingerprint: bool,
    in_run: bool,
    in_build: bool,
    /// Directory levels below a profile's `build/`.
    build_depth: Option<usize>,
    /// Inside a build script's `OUT_DIR`, or below a unit's `out/`. Cargo writes
    /// no metadata there: the files can be anything, including other `.d` formats.
    foreign: bool,
}

impl CargoWalk {
    fn enter(self, parent: &Path, name: &str) -> Self {
        let mut next = self;
        next.in_fingerprint |= name == ".fingerprint" || name == "fingerprint";
        next.in_run |= name == "run";
        next.in_build |= name == "build";
        if self.foreign {
            return next;
        }
        match self.build_depth {
            None if name == "build" && !self.in_fingerprint => next.build_depth = Some(0),
            None => {}
            Some(depth) => {
                next.build_depth = Some(depth + 1);
                // `build/<pkg>-<hash>/out` is always a build script's OUT_DIR. In the
                // Cargo 1.100 layout `build/<pkg>/<hash>/out` holds rustc's own outputs
                // for a compile unit, and is the OUT_DIR of a unit that has `run/`.
                let script_out = name == "out"
                    && (depth == 1 && is_classic_unit(parent) || depth == 2 && parent.join("run").is_dir());
                next.foreign = script_out || depth >= 3;
            }
        }
        next
    }
}

// `<pkg>-<16 hex digits>` as in `build/<pkg>-<hash>` and `.fingerprint/<pkg>-<hash>`.
fn unit_hash(name: &str) -> Option<&str> {
    let (_, hash) = name.rsplit_once('-')?;
    (hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hash)
}

fn is_classic_unit(dir: &Path) -> bool {
    dir.file_name().and_then(|n| n.to_str()).and_then(unit_hash).is_some()
}

fn collect_cargo_metadata_files(
    dir: &Path,
    walk: CargoWalk,
    out: &mut Vec<(PathBuf, CargoFileKind)>,
) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().to_string();
        if fname == CACHE_META_FILE {
            continue;
        }
        if ft.is_dir() {
            // Support both classic Cargo `.fingerprint/` / `build/<crate>-<hash>/`
            // and Cargo 1.100 `build/<crate>/<hash>/fingerprint/` / `run/`.
            collect_cargo_metadata_files(&path, walk.enter(dir, &fname), out)?;
        } else if ft.is_file() {
            let kind = if walk.in_build && fname == "CMakeCache.txt" {
                CargoFileKind::StaleBuildCache
            } else if walk.foreign {
                CargoFileKind::Artifact
            } else if path.extension().and_then(|e| e.to_str()) == Some("d") {
                CargoFileKind::DepInfo
            } else if walk.in_fingerprint && path.extension().and_then(|e| e.to_str()) == Some("json") {
                CargoFileKind::FingerprintJson
            } else if (walk.in_run || walk.in_build) && (fname == "root-output" || fname == "output") {
                CargoFileKind::RootOutput
            } else if walk.in_fingerprint || fname == "invoked.timestamp" {
                CargoFileKind::Timestamp
            } else {
                CargoFileKind::Artifact
            };
            out.push((path, kind));
        }
    }
    Ok(())
}

/// The fingerprint directory of the Cargo unit that wrote the dep-info file `path`.
/// Removing it makes Cargo rebuild that unit (and its dependents) and nothing else.
fn cargo_unit_fingerprint(cache_dir: &Path, path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let parent_name = parent.file_name()?.to_str()?;
    // Cargo 1.100: build/<pkg>/<hash>/out/<crate>-<hash>.d
    if parent_name == "out" {
        let fingerprint = parent.parent()?.join("fingerprint");
        return fingerprint.is_dir().then_some(fingerprint);
    }
    // Classic: build/<pkg>-<hash>/<script>-<hash>.d shares its unit name with .fingerprint/.
    let grandparent = parent.parent()?;
    if grandparent.file_name()? == "build" && is_classic_unit(parent) {
        let fingerprint = grandparent.parent()?.join(".fingerprint").join(parent_name);
        return fingerprint.is_dir().then_some(fingerprint);
    }
    // Classic: deps/<crate>-<hash>.d and examples/<name>-<hash>.d. The unit is the
    // one fingerprint directory with the same hash.
    if matches!(parent_name, "deps" | "examples") {
        let hash = unit_hash(path.file_stem()?.to_str()?)?;
        let mut units = fs::read_dir(grandparent.join(".fingerprint")).ok()?.filter_map(|e| {
            let e = e.ok()?;
            (e.file_name().to_str().and_then(unit_hash) == Some(hash)).then(|| e.path())
        });
        let unit = units.next()?;
        return (units.next().is_none() && unit.starts_with(cache_dir)).then_some(unit);
    }
    None
}

fn relocate_plain_path_file(
    path: &Path,
    old_prefix: Option<&str>,
    new_prefix: &str,
    baseline_mtime: i64,
) -> Result<bool> {
    let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let orig_mtime = meta.modified().ok();
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(false);
    };
    let Some(old) = old_prefix else {
        return Ok(false);
    };
    if !text.contains(old) {
        return Ok(false);
    }
    let updated = text.replace(old, new_prefix);
    fs::write(path, updated.as_bytes()).with_context(|| format!("write {}", path.display()))?;
    set_clean_mtime(path, orig_mtime, baseline_mtime)?;
    Ok(true)
}

fn clamp_file_mtime_to_baseline(path: &Path, baseline_mtime: i64, force: bool) -> Result<()> {
    if baseline_mtime <= 0 {
        return Ok(());
    }
    let target = UNIX_EPOCH + Duration::from_secs(baseline_mtime as u64);
    if !force {
        if let Ok(meta) = fs::metadata(path) {
            if let Ok(cur) = meta.modified() {
                if cur <= target {
                    return Ok(());
                }
            }
        }
    }
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .or_else(|_| fs::File::open(path));
    if let Ok(f) = file {
        let _ = f.set_modified(target);
    }
    Ok(())
}

fn relocate_dep_info_file(
    path: &Path,
    old_prefix: Option<&str>,
    new_prefix: &str,
    baseline_mtime: i64,
) -> Result<Result<bool, String>> {
    let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let orig_mtime = meta.modified().ok();
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    if bytes.contains(&0) {
        return Ok(Err("corrupted Cargo dep-info (NUL byte)".into()));
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(Err("corrupted Cargo dep-info (invalid UTF-8)".into()));
    };

    // Validate basic dep-info structure: non-empty `.d` files must contain a `target: deps` header.
    let first_non_empty = text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#'));
    if let Some(line) = first_non_empty {
        if !line.contains(':') {
            return Ok(Err("corrupted Cargo dep-info (missing ':' separator)".into()));
        }
    }

    let Some(old) = old_prefix else {
        return Ok(Ok(false));
    };

    let old_escaped = old.replace(' ', "\\ ");
    let new_escaped = new_prefix.replace(' ', "\\ ");

    let mut updated = if old_escaped != old {
        text.replace(&old_escaped, &new_escaped)
    } else {
        text.to_string()
    };
    updated = updated.replace(old, new_prefix);

    if updated == text {
        return Ok(Ok(false));
    }

    fs::write(path, updated.as_bytes()).with_context(|| format!("write {}", path.display()))?;
    set_clean_mtime(path, orig_mtime, baseline_mtime)?;
    Ok(Ok(true))
}

fn relocate_fingerprint_json(
    path: &Path,
    old_prefix: Option<&str>,
    new_prefix: &str,
    baseline_mtime: i64,
) -> Result<bool> {
    let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let orig_mtime = meta.modified().ok();
    let raw = fs::read_to_string(path)
        .with_context(|| format!("read Cargo fingerprint {}", path.display()))?;
    let mut val: Value = serde_json::from_str(&raw)
        .with_context(|| format!("corrupted Cargo fingerprint JSON in {}", path.display()))?;

    let Some(old) = old_prefix else {
        return Ok(false);
    };

    let changed = rewrite_json_strings(&mut val, old, new_prefix);
    if !changed {
        return Ok(false);
    }

    let out = serde_json::to_vec(&val)?;
    fs::write(path, out).with_context(|| format!("write {}", path.display()))?;
    set_clean_mtime(path, orig_mtime, baseline_mtime)?;
    Ok(true)
}

fn rewrite_json_strings(val: &mut Value, old_prefix: &str, new_prefix: &str) -> bool {
    match val {
        Value::String(s) => {
            if s.contains(old_prefix) {
                *s = s.replace(old_prefix, new_prefix);
                true
            } else {
                false
            }
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                if rewrite_json_strings(item, old_prefix, new_prefix) {
                    changed = true;
                }
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            for v in map.values_mut() {
                if rewrite_json_strings(v, old_prefix, new_prefix) {
                    changed = true;
                }
            }
            changed
        }
        _ => false,
    }
}

fn find_cargo_profile_dirs(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> Result<()> {
    if depth > 2 {
        return Ok(());
    }
    if dir.join(".fingerprint").is_dir() {
        out.push(dir.to_path_buf());
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with('.') {
                find_cargo_profile_dirs(&entry.path(), depth + 1, out)?;
            }
        }
    }
    Ok(())
}

struct FingerprintUnit {
    dir_path: PathBuf,
    dir_name: String,
    crate_name: String,
    hash: String,
    marker_key: String,
    mtime: SystemTime,
}

fn sweep_cargo_profile_dir(
    profile_dir: &Path,
    origin_baseline: Option<SystemTime>,
    report: &mut SweepReport,
) -> Result<()> {
    let fp_root = profile_dir.join(".fingerprint");
    if !fp_root.is_dir() {
        return Ok(());
    }

    let mut by_unit: BTreeMap<(String, String), Vec<FingerprintUnit>> = BTreeMap::new();
    let mut live_hashes: HashSet<String> = HashSet::new();
    let mut evicted_hashes: HashSet<String> = HashSet::new();
    let mut newest_live_mtime = UNIX_EPOCH;

    for entry in fs::read_dir(&fp_root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir_path = entry.path();
        let dir_name = entry.file_name().to_string_lossy().to_string();
        let Some((crate_name_s, hash_s)) = split_cargo_unit_hash(&dir_name) else {
            continue;
        };
        let crate_name = crate_name_s.to_string();
        let hash = hash_s.to_string();

        let mut json_markers = Vec::new();
        let mut max_file_mtime: Option<SystemTime> = None;
        let mut entry_count = 0usize;
        for sub in fs::read_dir(&dir_path)? {
            let sub = sub?;
            entry_count += 1;
            let sname = sub.file_name().to_string_lossy().to_string();
            if sname.ends_with(".json") {
                json_markers.push(sname);
            }
            if let Ok(m) = sub.metadata().and_then(|m| m.modified()) {
                max_file_mtime = Some(max_file_mtime.map_or(m, |cur| cur.max(m)));
            }
        }
        let max_mtime = max_file_mtime.unwrap_or_else(|| {
            fs::metadata(&dir_path)
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH)
        });

        if entry_count == 0 {
            let (files, bytes) = dir_disk_usage(&dir_path);
            if fs::remove_dir_all(&dir_path).is_ok() {
                report.removed_files += files.max(1);
                report.freed_bytes += bytes;
                evicted_hashes.insert(hash);
            }
            continue;
        }

        json_markers.sort();
        let marker_key = json_markers.join(",");
        by_unit
            .entry((crate_name.clone(), marker_key.clone()))
            .or_default()
            .push(FingerprintUnit {
                dir_path,
                dir_name,
                crate_name,
                hash,
                marker_key,
                mtime: max_mtime,
            });
    }

    let build_dir = profile_dir.join("build");
    for (_group, mut units) in by_unit {
        units.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| b.dir_name.cmp(&a.dir_name)));
        let Some(newest) = units.first() else {
            continue;
        };
        let group_cutoff = newest.mtime.checked_sub(CARGO_SWEEP_LIVE_WINDOW);
        for (idx, unit) in units.into_iter().enumerate() {
            let matches_origin_baseline = origin_baseline
                .map(|base| {
                    let delta = unit
                        .mtime
                        .duration_since(base)
                        .or_else(|_| base.duration_since(unit.mtime))
                        .unwrap_or(Duration::MAX);
                    delta <= Duration::from_secs(2)
                })
                .unwrap_or(false);
            let keep = idx == 0
                || matches_origin_baseline
                || group_cutoff
                    .map(|cutoff| unit.mtime >= cutoff)
                    .unwrap_or(true);
            if keep {
                live_hashes.insert(unit.hash);
                if unit.mtime > newest_live_mtime {
                    newest_live_mtime = unit.mtime;
                }
            } else {
                let (files, bytes) = dir_disk_usage(&unit.dir_path);
                let _ = (&unit.crate_name, &unit.marker_key);
                if fs::remove_dir_all(&unit.dir_path).is_ok() {
                    report.removed_files += files.max(1);
                    report.freed_bytes += bytes;
                    evicted_hashes.insert(unit.hash);
                    // Also remove any matching build-script output dir so stale CMakeCache.txt /
                    // build artifacts never linger after their fingerprint is evicted.
                    let matching_build = build_dir.join(&unit.dir_name);
                    if matching_build.is_dir() {
                        let (bfiles, bbytes) = dir_disk_usage(&matching_build);
                        if fs::remove_dir_all(&matching_build).is_ok() {
                            report.removed_files += bfiles.max(1);
                            report.freed_bytes += bbytes;
                        }
                    }
                }
            }
        }
    }

    // Sweep stale/orphaned artifacts in `<profile>/deps/`
    let deps_dir = profile_dir.join("deps");
    let orphan_cutoff = newest_live_mtime.checked_sub(CARGO_SWEEP_LIVE_WINDOW);
    if deps_dir.is_dir() && !live_hashes.is_empty() {
        for entry in fs::read_dir(&deps_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file() {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().to_string();
            let Some(hash) = extract_cargo_artifact_hash(&fname) else {
                continue;
            };
            if live_hashes.contains(hash) {
                continue;
            }
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            let is_evicted = evicted_hashes.contains(hash);
            let is_stale_orphan = orphan_cutoff.map(|cutoff| mtime < cutoff).unwrap_or(false);
            if is_evicted || is_stale_orphan {
                let len = meta.len();
                if fs::remove_file(&path).is_ok() {
                    report.removed_files += 1;
                    report.freed_bytes += len;
                }
            }
        }
    }

    sweep_cargo_incremental_dir(profile_dir, origin_baseline, report)?;
    Ok(())
}

struct IncrementalCrateDir {
    dir_path: PathBuf,
    dir_name: String,
    mtime: SystemTime,
}

/// Sweep `target/<profile>/incremental/`:
/// - Remove interrupted `s-*-working` session directories unconditionally.
/// - Keep only the single newest finalized `s-*` session directory (and its matching
///   `.lock` file(s)) inside each `<crate>-<hash>/` directory; `rustc` otherwise retains
///   previous sessions alongside the newest one, nearly doubling `incremental/`.
/// - Remove orphaned `<crate>-<hash>/` directories left with no finalized sessions.
/// - Evict stale `<crate>-<hash>/` directories per crate stem older than
///   `CARGO_SWEEP_LIVE_WINDOW` relative to that crate's newest directory (preserving any
///   sibling still at `origin_baseline` within 2s).
fn sweep_cargo_incremental_dir(
    profile_dir: &Path,
    origin_baseline: Option<SystemTime>,
    report: &mut SweepReport,
) -> Result<()> {
    let inc_root = profile_dir.join("incremental");
    if !inc_root.is_dir() {
        return Ok(());
    }

    let mut by_crate: BTreeMap<String, Vec<IncrementalCrateDir>> = BTreeMap::new();

    for entry in fs::read_dir(&inc_root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let crate_dir = entry.path();
        let dir_name = entry.file_name().to_string_lossy().to_string();

        let mut sessions: Vec<(PathBuf, String, SystemTime)> = Vec::new();
        let mut locks: Vec<(PathBuf, String, u64)> = Vec::new();
        let mut has_other_entries = false;

        for child in fs::read_dir(&crate_dir)? {
            let child = child?;
            let child_path = child.path();
            let ft = child.file_type()?;
            let cname = child.file_name().to_string_lossy().to_string();

            if ft.is_dir() && cname.starts_with("s-") {
                if cname.ends_with("-working") {
                    let (files, bytes) = dir_disk_usage(&child_path);
                    if fs::remove_dir_all(&child_path).is_ok() {
                        report.removed_files += files.max(1);
                        report.freed_bytes += bytes;
                    }
                    continue;
                }
                let mtime = max_dir_entry_mtime(&child_path);
                sessions.push((child_path, cname, mtime));
            } else if ft.is_file() && cname.ends_with(".lock") {
                let len = child.metadata().map(|m| m.len()).unwrap_or(0);
                locks.push((child_path, cname, len));
            } else {
                has_other_entries = true;
            }
        }

        if sessions.is_empty() {
            for (lock_path, _, len) in locks {
                if fs::remove_file(&lock_path).is_ok() {
                    report.removed_files += 1;
                    report.freed_bytes += len;
                }
            }
            if !has_other_entries {
                let _ = fs::remove_dir(&crate_dir);
            }
            continue;
        }

        sessions.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)));
        let newest_name = sessions[0].1.clone();
        let newest_mtime = sessions[0].2;

        for (stale_path, _, _) in sessions.into_iter().skip(1) {
            let (files, bytes) = dir_disk_usage(&stale_path);
            if fs::remove_dir_all(&stale_path).is_ok() {
                report.removed_files += files.max(1);
                report.freed_bytes += bytes;
            }
        }

        let mut keep_locks: HashSet<String> = HashSet::new();
        keep_locks.insert(format!("{newest_name}.lock"));
        if newest_name.matches('-').count() >= 3 {
            if let Some((prefix, _)) = newest_name.rsplit_once('-') {
                keep_locks.insert(format!("{prefix}.lock"));
            }
        }

        for (lock_path, lock_name, len) in locks {
            if !keep_locks.contains(&lock_name) && fs::remove_file(&lock_path).is_ok() {
                report.removed_files += 1;
                report.freed_bytes += len;
            }
        }

        if let Some(crate_name) = split_rustc_incremental_crate(&dir_name) {
            by_crate
                .entry(crate_name.to_string())
                .or_default()
                .push(IncrementalCrateDir {
                    dir_path: crate_dir,
                    dir_name,
                    mtime: newest_mtime,
                });
        }
    }

    for (_crate_name, mut dirs) in by_crate {
        dirs.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| b.dir_name.cmp(&a.dir_name)));
        let Some(newest) = dirs.first() else {
            continue;
        };
        let group_cutoff = newest.mtime.checked_sub(CARGO_SWEEP_LIVE_WINDOW);
        for (idx, dir) in dirs.into_iter().enumerate() {
            let matches_origin_baseline = origin_baseline
                .map(|base| {
                    let delta = dir
                        .mtime
                        .duration_since(base)
                        .or_else(|_| base.duration_since(dir.mtime))
                        .unwrap_or(Duration::MAX);
                    delta <= Duration::from_secs(2)
                })
                .unwrap_or(false);
            let keep = idx == 0
                || matches_origin_baseline
                || group_cutoff
                    .map(|cutoff| dir.mtime >= cutoff)
                    .unwrap_or(true);
            if !keep {
                let (files, bytes) = dir_disk_usage(&dir.dir_path);
                if fs::remove_dir_all(&dir.dir_path).is_ok() {
                    report.removed_files += files.max(1);
                    report.freed_bytes += bytes;
                }
            }
        }
    }

    Ok(())
}

fn max_dir_entry_mtime(dir: &Path) -> SystemTime {
    let mut best = fs::metadata(dir).and_then(|m| m.modified()).ok();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Ok(m) = entry.metadata().and_then(|m| m.modified()) {
                best = Some(best.map_or(m, |cur| cur.max(m)));
            }
        }
    }
    best.unwrap_or(UNIX_EPOCH)
}

fn split_rustc_incremental_crate(name: &str) -> Option<&str> {
    let (crate_name, hash) = name.rsplit_once('-')?;
    if !crate_name.is_empty()
        && (8..=20).contains(&hash.len())
        && hash
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        Some(crate_name)
    } else {
        None
    }
}

fn split_cargo_unit_hash(name: &str) -> Option<(&str, &str)> {
    let idx = name.rfind('-')?;
    let (prefix, rest) = name.split_at(idx);
    let hash = &rest[1..];
    if !prefix.is_empty() && hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some((prefix, hash))
    } else {
        None
    }
}

fn extract_cargo_artifact_hash(file_name: &str) -> Option<&str> {
    // Handles `libfoo-0123456789abcdef.rlib`, `foo-0123456789abcdef.d`, `foo-0123456789abcdef.rcgu.o`
    let base = file_name.split('.').next()?;
    let (_prefix, hash) = split_cargo_unit_hash(base)?;
    Some(hash)
}

// =============================================================================
// NodeAdapter
// =============================================================================

/// Verifies `node_modules` symlinks and lockfile freshness (ADR-0006).
#[derive(Clone, Copy, Debug, Default)]
pub struct NodeAdapter;

const NODE_LOCKFILES: &[&str] = &[
    "pnpm-lock.yaml",
    "package-lock.json",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
];

impl NodeAdapter {
    /// Compute a deterministic BLAKE3 fingerprint of any recognized JS/TS lockfile in `repo_root`.
    pub fn compute_lockfile_hash(repo_root: &Path) -> Result<Option<String>> {
        let mut hasher = blake3::Hasher::new();
        let mut found = false;
        for name in NODE_LOCKFILES {
            let p = repo_root.join(name);
            if p.is_file() {
                found = true;
                let bytes = fs::read(&p).with_context(|| format!("read {}", p.display()))?;
                hasher.update(name.as_bytes());
                hasher.update(&[0u8]);
                hasher.update(&(bytes.len() as u64).to_le_bytes());
                hasher.update(&bytes);
            }
        }
        if found {
            Ok(Some(hex::encode(hasher.finalize().as_bytes())))
        } else {
            Ok(None)
        }
    }
}

impl CacheAdapter for NodeAdapter {
    fn identity(&self, _: &str, root: &Path) -> Option<String> {
        Some(workspace_version("node", root).unwrap_or_else(|| "node-unknown".into()))
    }

    fn name(&self) -> &'static str {
        "npm"
    }

    fn needs_workspace(&self) -> bool { true }

    fn capture_inputs(&self, root: &Path, meta: &mut CacheOriginMeta) -> Result<()> {
        if meta.lockfile_hash.is_none() {
            meta.lockfile_hash = Self::compute_lockfile_hash(root)?;
        }
        Ok(())
    }

    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> {
        if !ctx.cache_dir.is_dir() {
            bail!("node cache dir does not exist: {}", ctx.cache_dir.display());
        }

        let origin_meta = CacheOriginMeta::load(&ctx.cache_dir)?;
        let old_root = ctx
            .old_root
            .clone()
            .or_else(|| origin_meta.as_ref().and_then(|m| m.origin_root.as_deref().map(PathBuf::from)));

        // 1. Verify lockfile freshness if a lockfile hash was recorded
        let recorded_lock_hash = origin_meta
            .as_ref()
            .and_then(|m| m.lockfile_hash.clone())
            .or_else(|| {
                let sidecar = ctx.cache_dir.join(".layr-lockfile.blake3");
                fs::read_to_string(sidecar).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
            });
        let current_lock_hash = Self::compute_lockfile_hash(&ctx.new_root)?;
        if let Some(expected) = recorded_lock_hash {
            match current_lock_hash.as_deref() {
                Some(actual) if actual == expected => {}
                Some(actual) => {
                    bail!(
                        "node_modules lockfile stale (cached={}, workspace={})",
                        &expected[..expected.len().min(12)],
                        &actual[..actual.len().min(12)]
                    );
                }
                None => {
                    bail!("node_modules cache expects lockfile, but none found in {}", ctx.new_root.display());
                }
            }
        }

        // 2. Re-point links that leave the cache, then verify every link resolves. Absolute links
        //    under the old root move to the new root. Relative links that climb out of the cache
        //    (pnpm workspace links such as `node_modules/demo -> ../packages/demo`) resolve from
        //    the workspace path, not from the native cache dir, so they become absolute links to
        //    the destination workspace's own package.
        let mut symlinks = Vec::new();
        collect_symlinks(&ctx.cache_dir, &mut symlinks)?;
        let logical_root = ctx.new_root.join(&ctx.cache_rel_path);
        // `Some(was_relative)` for each rewritten link.
        let rewrites = symlinks
            .par_iter()
            .map(|link| -> Result<Option<bool>> {
                let target = fs::read_link(link).with_context(|| format!("read_link {}", link.display()))?;
                let new_target = if target.is_absolute() {
                    old_root
                        .as_deref()
                        .filter(|old| normalize_prefix(old) != normalize_prefix(&ctx.new_root))
                        .and_then(|old| target.strip_prefix(old).ok())
                        .map(|rest| ctx.new_root.join(rest))
                } else {
                    let rel_dir = link.parent().and_then(|p| p.strip_prefix(&ctx.cache_dir).ok());
                    let logical = lexical_join(&logical_root.join(rel_dir.unwrap_or(Path::new(""))), &target);
                    if !logical.starts_with(&ctx.new_root) {
                        bail!("broken relative link {} escapes workspace", link.display());
                    }
                    (!logical.starts_with(&logical_root)).then_some(logical)
                };
                let Some(new_target) = new_target else { return Ok(None) };
                fs::remove_file(link)?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(&new_target, link)?;
                Ok(Some(target.is_relative()))
            })
            .collect::<Result<Vec<_>>>()?;
        symlinks.par_iter().zip(&rewrites).try_for_each(|(link, rewrite)| -> Result<()> {
            let target = fs::read_link(link)?;
            // Paths inside the destination cache are checked in `cache_dir`, which may not be
            // linked into the workspace yet.
            let resolved = match target.strip_prefix(&logical_root) {
                Ok(rest) if target.is_absolute() => ctx.cache_dir.join(rest),
                _ => link.parent().unwrap_or(&ctx.cache_dir).join(&target),
            };
            if !resolved.exists() {
                let relative = rewrite.unwrap_or(target.is_relative());
                bail!(
                    "broken {}link {} -> {}",
                    if relative { "relative " } else { "" },
                    Path::new(&ctx.cache_rel_path).join(link.strip_prefix(&ctx.cache_dir).unwrap_or(link)).display(),
                    resolved.display()
                );
            }
            Ok(())
        })?;

        Ok(RelocateReport {
            rewritten_files: rewrites.iter().flatten().count(),
            checked_files: symlinks.len(),
            baseline_mtime: Some(ctx.baseline_mtime),
            notes: vec!["node_modules symlinks and lockfile verified".to_string()],
            warnings: Vec::new(),
        })
    }
}

/// Join `rel` onto `base` and fold `.`/`..` components lexically (no filesystem access).
fn lexical_join(base: &Path, rel: &Path) -> PathBuf {
    let mut out = base.to_path_buf();
    for c in rel.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

fn collect_symlinks(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            out.push(path);
        } else if ft.is_dir() {
            collect_symlinks(&path, out)?;
        }
    }
    Ok(())
}

// =============================================================================
// NinjaAdapter
// =============================================================================

/// Verifies `build.ninja` and `.ninja_deps` contain zero foreign absolute paths and
/// reports `baseline_mtime` for `LayrFS` deterministic `mtime` (ADR-0005, ADR-0006).
#[derive(Clone, Copy, Debug, Default)]
pub struct NinjaAdapter;

const NINJA_DEPS_MAGIC: &[u8; 12] = b"# ninjadeps\n";

impl CacheAdapter for NinjaAdapter {
    fn uses_mtime(&self) -> bool { true }
    fn in_workspace(&self) -> bool { true }

    fn checkout_identity(&self, _: &str, root: &Path) -> Option<String> {
        checkout_revisions(root, &[CLANG_REVISION, RUST_REVISION])
    }

    fn identity(&self, name: &str, root: &Path) -> Option<String> {
        let name = &*name.to_ascii_lowercase();
        let probe = || {
            let revisions = self.checkout_identity(name, root)?;
            // A graph can mix drivers. Neither clang++ nor c++ has to be an
            // alias of the C compiler, even in a checkout with pinned tools.
            let search = std::env::var("PATH").ok()?;
            let drivers = C_DRIVERS.par_iter().filter_map(|&bin| {
                let path = executable_path(bin, &search, root)?;
                Some(workspace_binary_at(bin, root, &path).map(|id| (bin, id)))
            }).collect::<Option<Vec<_>>>()?;
            if drivers.is_empty() && !root.join(CLANG_REVISION).is_file() { return None; }
            let compiler = blake3::hash(&serde_json::to_vec(&drivers).ok()?);
            let builder = match name {
                "siso" => workspace_version("siso", root)?,
                "gn" => workspace_version("gn", root).unwrap_or_default(),
                _ => workspace_version("ninja", root).unwrap_or_default(),
            };
            Some(format!("{name}:{compiler}:{revisions}:{builder}"))
        };
        Some(probe().unwrap_or_else(|| format!("{name}-unknown")))
    }

    fn name(&self) -> &'static str { "ninja" }

    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> {
        let meta = CacheOriginMeta::load(&ctx.cache_dir)?;
        let old = ctx.old_root.as_deref().or_else(|| meta.as_ref()?.origin_root.as_deref().map(Path::new));
        let baseline = clamp_baseline_mtime(ctx.baseline_mtime);
        let mut rep = RelocateReport { baseline_mtime: Some(baseline), ..Default::default() };
        verify_graph(&ctx.cache_dir, old, ctx, baseline, &mut rep)?;
        if rep.checked_files == 0 && fs::read_dir(&ctx.cache_dir)?.any(|e| e.is_ok_and(|e| e.file_name() != CACHE_META_FILE)) {
            bail!("unsupported_format: no build graph in {}", ctx.cache_rel_path);
        }
        Ok(rep)
    }
}

// Chromium writes these revision files when installing its hermetic compilers.
// Read them as data. Never execute a binary just because it is in a checkout.
const CLANG_REVISION: &str = "third_party/llvm-build/Release+Asserts/cr_build_revision";
const RUST_REVISION: &str = "third_party/rust-toolchain/VERSION";

fn checkout_revisions(root: &Path, paths: &[&str]) -> Option<String> {
    let mut hash = blake3::Hasher::new();
    for rel in paths {
        let path = root.join(rel);
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(meta) if meta.is_file() && (1..=4096).contains(&meta.len()) => {}
            _ => return None,
        }
        let bytes = fs::read(path).ok()?;
        hash.update(rel.as_bytes()).update(blake3::hash(&bytes).as_bytes());
    }
    Some(hash.finalize().to_hex().to_string())
}

/// An output ahead of the local clock could mask even a newly edited input.
#[derive(Debug)]
pub(crate) struct FutureOutput(PathBuf);

impl std::fmt::Display for FutureOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cached output {} is ahead of the local clock", self.0.display())
    }
}

impl std::error::Error for FutureOutput {}

fn verify_graph(dir: &Path, old: Option<&Path>, ctx: &RelocateContext, baseline: i64, report: &mut RelocateReport) -> Result<()> {
    let root = &ctx.new_root;
    let old_prefix = old.map(normalize_prefix);
    let new_prefix = normalize_prefix(root);
    let mut siso = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // The freshly written origin record follows the FUSE upper clock.
        // It is owned by Layr, never an output of the build graph.
        if dir == ctx.cache_dir && entry.file_name() == CACHE_META_FILE { continue; }
        let path = entry.path();
        let meta = entry.metadata()?;
        let kind = meta.file_type();
        if kind.is_file() && meta.modified()? > SystemTime::now() {
            bail!(FutureOutput(path));
        }
        if kind.is_dir() {
            verify_graph(&path, old, ctx, baseline, report)?;
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == ".siso_deps" && !dir.join(".siso_fs_state").is_file() {
            bail!("unsupported_format: Siso dependencies without filesystem state");
        }
        if name.ends_with(".ninja") || matches!(&*name, "build.ninja.d" | "args.gn" | ".ninja_deps" | ".siso_fs_state") {
            if !kind.is_file() { bail!("unsafe build metadata {}", path.display()); }
            match &*name {
                ".ninja_deps" => verify_ninja_deps(&path, old_prefix.as_deref(), &new_prefix)?,
                ".siso_fs_state" => siso = true,
                _ => verify_ninja_file(&path, old_prefix.as_deref(), &new_prefix)?,
            }
            report.checked_files += 1;
        }
        if kind.is_file() && matches!(&*name, ".ninja_log" | ".ninja_deps" | "build.ninja") {
            clamp_file_mtime_to_baseline(&path, baseline, false)?;
        }
    }
    // Relocation consumes Siso's journal. Finish verifying this directory
    // before allowing Siso to modify its entries at their final paths.
    if siso {
        let from = old.context("missing original Siso workspace")?;
        if from != root {
            let output = Command::new("siso").current_dir(root).args(["fs", "relocate", "-C"])
                .arg(dir).arg("-from").arg(from).output().context("siso fs relocate")?;
            if !output.status.success() {
                bail!("siso fs relocate: {}", String::from_utf8_lossy(&output.stderr).lines().next().unwrap_or("failed"));
            }
            report.rewritten_files += 1;
        }
    }
    Ok(())
}

fn verify_ninja_file(path: &Path, old_prefix: Option<&str>, new_prefix: &str) -> Result<()> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    if bytes.contains(&0) {
        bail!("corrupted ninja file (NUL byte) in {}", path.display());
    }
    let text = std::str::from_utf8(&bytes)
        .with_context(|| format!("corrupted ninja file (invalid UTF-8) in {}", path.display()))?;

    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(old) = old_prefix {
            if !old.is_empty() && old != new_prefix && trimmed.contains(old) {
                bail!(
                    "foreign absolute path '{}' found in {}:{}",
                    old,
                    path.display(),
                    idx + 1
                );
            }
        }
        // Check path tokens in `build`, `include`, `subninja`, and `default` directives
        if trimmed.starts_with("build ")
            || trimmed.starts_with("include ")
            || trimmed.starts_with("subninja ")
            || trimmed.starts_with("default ")
        {
            for token in trimmed.split_whitespace().skip(1) {
                let clean = token.trim_end_matches(':');
                if is_foreign_abs_path(clean, old_prefix, new_prefix) {
                    bail!(
                        "foreign absolute path '{}' in {}:{}",
                        clean,
                        path.display(),
                        idx + 1
                    );
                }
            }
        }
    }
    Ok(())
}

fn verify_ninja_deps(path: &Path, old_prefix: Option<&str>, new_prefix: &str) -> Result<()> {
    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    if raw.len() < 16 || &raw[..12] != NINJA_DEPS_MAGIC {
        bail!("unsupported_format: corrupted .ninja_deps header in {}", path.display());
    }
    let version = u32::from_le_bytes(raw[12..16].try_into()?);
    if version != 3 && version != 4 {
        bail!("unsupported_format: unsupported .ninja_deps version {version} in {}", path.display());
    }

    let mut pos = 16usize;
    while pos + 4 <= raw.len() {
        let header = u32::from_le_bytes(raw[pos..pos + 4].try_into()?);
        pos += 4;
        let is_deps = (header & 0x8000_0000) != 0;
        let size = (header & 0x7fff_ffff) as usize;
        if size == 0 || pos + size > raw.len() {
            bail!("truncated .ninja_deps record at offset {pos} in {}", path.display());
        }
        let payload = &raw[pos..pos + size];
        pos += size;

        if !is_deps {
            if payload.len() < 4 {
                bail!("malformed .ninja_deps path record in {}", path.display());
            }
            // Path string is padded with trailing NUL bytes, followed by 4-byte checksum
            let mut str_end = payload.len() - 4;
            while str_end > 0 && payload[str_end - 1] == 0 {
                str_end -= 1;
            }
            let dep_path = std::str::from_utf8(&payload[..str_end])
                .with_context(|| format!("invalid UTF-8 path in {}", path.display()))?;
            if is_foreign_abs_path(dep_path, old_prefix, new_prefix) {
                bail!("foreign absolute path '{}' in {}", dep_path, path.display());
            }
        }
    }
    Ok(())
}

fn is_foreign_abs_path(p: &str, old_prefix: Option<&str>, new_prefix: &str) -> bool {
    if !p.starts_with('/') {
        return false;
    }
    if let Some(old) = old_prefix {
        if !old.is_empty() && old != new_prefix && p.starts_with(old) {
            return true;
        }
    }
    if !new_prefix.is_empty() && p.starts_with(new_prefix) {
        return false;
    }
    // Allow standard read-only system toolchain/SDK paths
    const ALLOWED_SYSTEM_PREFIXES: &[&str] = &[
        "/usr/",
        "/lib/",
        "/lib64/",
        "/Library/",
        "/System/",
        "/Applications/",
        "/opt/",
        "/nix/",
    ];
    !ALLOWED_SYSTEM_PREFIXES.iter().any(|sys| p.starts_with(sys))
}

// =============================================================================
// NoopAdapter
// =============================================================================

#[derive(Clone, Copy, Debug, Default)]
pub struct NoopAdapter;

struct ExecutableAdapter(&'static str);

impl CacheAdapter for ExecutableAdapter {
    fn needs_workspace(&self) -> bool { true }
    fn checkout_identity(&self, name: &str, root: &Path) -> Option<String> {
        match name {
            "clang" | "clang++" => checkout_revisions(root, &[CLANG_REVISION]),
            "rustc" => checkout_revisions(root, &[RUST_REVISION]),
            _ => Some(String::new()),
        }
    }
    fn name(&self) -> &'static str { self.0 }
    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> { NoopAdapter.relocate(ctx) }
}

impl CacheAdapter for NoopAdapter {
    fn executable<'a>(&self, _: &'a str) -> Option<&'a str> { None }
    fn identity(&self, _: &str, _: &Path) -> Option<String> { None }

    fn name(&self) -> &'static str {
        "none"
    }

    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> {
        Ok(RelocateReport {
            rewritten_files: 0,
            checked_files: 0,
            baseline_mtime: Some(ctx.baseline_mtime),
            notes: Vec::new(),
            warnings: Vec::new(),
        })
    }
}

// =============================================================================
// Helpers
// =============================================================================

fn normalize_prefix(path: &Path) -> String {
    let s = path.to_string_lossy().to_string();
    s.trim_end_matches('/').to_string()
}

fn set_clean_mtime(path: &Path, orig_mtime: Option<SystemTime>, baseline_mtime: i64) -> Result<()> {
    let target_time = if baseline_mtime > 0 {
        UNIX_EPOCH + Duration::from_secs(baseline_mtime as u64)
    } else if let Some(t) = orig_mtime {
        t
    } else {
        return Ok(());
    };
    let f = fs::OpenOptions::new().write(true).open(path)?;
    let _ = f.set_modified(target_time);
    Ok(())
}

pub(crate) fn dir_disk_usage(path: &Path) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for e in entries.flatten() {
            let p = e.path();
            if let Ok(ft) = e.file_type() {
                if ft.is_dir() {
                    let (sf, sb) = dir_disk_usage(&p);
                    files += sf;
                    bytes += sb;
                } else {
                    files += 1;
                    if let Ok(m) = fs::symlink_metadata(&p) {
                        bytes += m.len();
                    }
                }
            }
        }
    }
    (files, bytes)
}
