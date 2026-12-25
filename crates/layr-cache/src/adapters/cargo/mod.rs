//! Cargo build-cache relocation adapter.

mod bin_dep;
#[cfg(test)]
mod cargo_tests;
mod env_dep;
mod watch;

use bin_dep::{cargo_binary_dep_hits, relocate_cargo_binary_dep};
use env_dep::{relocate_dep_info_file, relocation_pairs, replace_pairs, DepRelocate};
use watch::{collect_cargo_unit_roots, fingerprint_json_hits, WatchCtx};

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

pub use super::clamp_baseline_mtime;

use super::{
    normalize_prefix, unknown_toolchain, workspace_version, CacheAdapter, MtimeUnavailable,
    RelocateContext, RelocateReport, CACHE_META_FILE, HOTNESS_TIER_ARTIFACT, HOTNESS_TIER_COLD,
    HOTNESS_TIER_DEPS, HOTNESS_TIER_METADATA,
};
use crate::cache_common::{dep_matches_unbumpable, for_each_makefile_prereq, norm_os_path};

pub(super) const CARGO_UNIT_HASH_LEN: usize = 16;
const MAX_INLINE_WARNINGS: usize = 3;

pub(super) fn is_cargo_unit_hash(s: &str) -> bool {
    s.len() == CARGO_UNIT_HASH_LEN && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Relocates Cargo `.d` dep-info files and `.fingerprint/*/*.json` files when a warm
/// `target/` directory is materialized into a new line path.
#[derive(Clone, Copy, Debug, Default)]
pub struct CargoAdapter;

fn remove_cargo_unit(cache_dir: &Path, unit: &Path, invalidated: &mut HashSet<PathBuf>) -> Result<String> {
    let name = unit.strip_prefix(cache_dir).unwrap_or(unit).display().to_string();
    if invalidated.insert(unit.to_path_buf()) {
        fs::remove_dir_all(unit).with_context(|| format!("invalidate Cargo unit {}", unit.display()))?;
    }
    Ok(name)
}

/// `counts` maps each named input (`unbumpable input '…'` or `retargeted link '…'`) to its units.
fn summarize_unbumpable_warnings(counts: &BTreeMap<String, usize>) -> Vec<String> {
    if counts.is_empty() { return Vec::new(); }
    if counts.len() <= MAX_INLINE_WARNINGS {
        return counts.iter().map(|(input, &n)| {
            let noun = if n == 1 { "unit" } else { "units" };
            format!("invalidated {n} {noun} ({input})")
        }).collect();
    }
    let total: usize = counts.values().sum();
    let sample: Vec<&str> = counts.keys().take(MAX_INLINE_WARNINGS).map(String::as_str).collect();
    vec![format!("invalidated {total} units ({}, +{} more)", sample.join(", "), counts.len() - MAX_INLINE_WARNINGS)]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CargoFileKind {
    DepInfo,
    FingerprintJson,
    TrimPathsJson,
    RootOutput,
    StaleBuildCache,
    Timestamp,
    Artifact,
    /// A directory or a link: only its time counts, the target's for a link.
    Entry,
    /// Non-comparison file or directory (Cargo lock/sentinel, `OUT_DIR`, `incremental/`).
    /// Checked for future/pre-1970 times, but never lowers the comparison baseline.
    Ignored,
}

impl CacheAdapter for CargoAdapter {
    fn executable<'a>(&self, name: &'a str) -> Option<&'a str> {
        Some(if name == "rust" { "rustc" } else { name })
    }

    fn identity(&self, _: &str, root: &Path) -> Option<String> {
        Some(workspace_version("rustc", root).unwrap_or_else(|| unknown_toolchain("rustc")))
    }

    fn floor_skip_files(&self) -> &'static [&'static str] {
        &["CACHEDIR.TAG", ".rustc_info.json", ".cargo-lock"]
    }

    fn input_floor(&self, cache_dir: &Path, root: Option<&Path>, cache_rel_path: &str) -> Result<Option<crate::inputs::InputFloor>> {
        watch::cargo_input_floor(cache_dir, root, cache_rel_path)
    }

    fn hotness_tier(&self, ancestors: &[&str], name: &str) -> u8 {
        if name == ".rustc_info.json"
            || name == ".cargo-lock"
            || ancestors.contains(&".fingerprint")
            || matches!(ancestors, ["fingerprint", h, _, "build", ..] if is_cargo_unit_hash(h))
        {
            return HOTNESS_TIER_METADATA;
        }
        if name.ends_with(".rmeta")
            || name.ends_with(".d")
            || (ancestors.contains(&"build")
                && matches!(name, "output" | "stdout" | "root-output" | "invoked.timestamp"))
        {
            return HOTNESS_TIER_DEPS;
        }
        if name.ends_with(".rlib")
            || name.ends_with(".a")
            || name.ends_with(".so")
            || name.ends_with(".dylib")
        {
            return HOTNESS_TIER_ARTIFACT;
        }
        HOTNESS_TIER_COLD
    }

    fn uses_mtime(&self) -> bool { true }
    fn allows_partial_work_cache(&self) -> bool { true }
    fn needs_workspace(&self) -> bool { true }

    fn is_build_active(&self, cache_dir: &Path) -> bool {
        let lock_path = cache_dir.join(".cargo-lock");
        match fs::symlink_metadata(&lock_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
            Ok(meta) if !meta.is_file() => return true,
            Ok(_) => {}
        }
        let mut opts = fs::OpenOptions::new();
        opts.read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        match opts.open(&lock_path) {
            Ok(f) => f.try_lock().is_err(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
        }
    }

    fn name(&self) -> &'static str {
        "cargo"
    }

    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> {
        if !ctx.cache_dir.is_dir() {
            bail!("cargo cache dir does not exist: {}", ctx.cache_dir.display());
        }

        let pairs = relocation_pairs(ctx.old_root.as_deref(), &ctx.new_root);

        let mut work: Vec<(PathBuf, CargoFileKind)> = Vec::new();
        collect_cargo_metadata_files(&ctx.cache_dir, CargoDirState::Root, &mut work)?;

        let (rewritten, checked) = (AtomicUsize::new(0), AtomicUsize::new(0));
        // Sources go no later than the oldest comparison output second, so every output keeps
        // its time and the order Cargo compared at build time.
        let init_cap = clamp_baseline_mtime(ctx.baseline_mtime);
        let oldest = std::sync::atomic::AtomicI64::new(init_cap);
        let all_oldest = std::sync::atomic::AtomicI64::new(init_cap);
        let has_comparison = std::sync::atomic::AtomicBool::new(false);
        let broken = std::sync::Mutex::new(Vec::new());
        let stale_env_deps = std::sync::Mutex::new(Vec::new());
        // Cargo 1.101 hard-links `<profile>/*.trim-paths.json` and `build/<pkg>/<hash>/out/*.trim-paths.json`
        // to the same inode; serialize sidecar stat/rewrite/set_mtime to avoid truncating races.
        let trim_paths_lock = std::sync::Mutex::new(());

        work.par_iter().try_for_each(|(path, kind)| -> Result<()> {
            let _trim_guard = (*kind == CargoFileKind::TrimPathsJson)
                .then(|| trim_paths_lock.lock().unwrap_or_else(|e| e.into_inner()));
            if !matches!(kind, CargoFileKind::Entry | CargoFileKind::Ignored) {
                checked.fetch_add(1, Ordering::Relaxed);
            }
            let secs = super::output_secs(path)?;
            all_oldest.fetch_min(secs, Ordering::Relaxed);
            if !matches!(kind, CargoFileKind::Ignored | CargoFileKind::StaleBuildCache) {
                oldest.fetch_min(secs, Ordering::Relaxed);
                has_comparison.store(true, Ordering::Relaxed);
            }
            match kind {
                CargoFileKind::DepInfo => {
                    match relocate_dep_info_file(path, &pairs)? {
                        Ok(DepRelocate::Unchanged) => {}
                        Ok(DepRelocate::Rewritten) => { rewritten.fetch_add(1, Ordering::Relaxed); }
                        Ok(DepRelocate::StaleEnvDep { rewritten: rw }) => {
                            if rw { rewritten.fetch_add(1, Ordering::Relaxed); }
                            stale_env_deps.lock().unwrap_or_else(|e| e.into_inner()).push(path.clone());
                        }
                        Err(problem) => broken.lock().unwrap_or_else(|e| e.into_inner()).push((path.clone(), *kind, problem)),
                    }
                }
                CargoFileKind::FingerprintJson => {
                    if relocate_fingerprint_json(path, &pairs)? {
                        rewritten.fetch_add(1, Ordering::Relaxed);
                    }
                }
                CargoFileKind::TrimPathsJson => {
                    if relocate_trim_paths_json(path, &pairs)? {
                        rewritten.fetch_add(1, Ordering::Relaxed);
                    }
                }
                CargoFileKind::RootOutput => {
                    if relocate_plain_path_file(path, &pairs)? {
                        rewritten.fetch_add(1, Ordering::Relaxed);
                    }
                }
                CargoFileKind::StaleBuildCache => {
                    let removed = !pairs.is_empty()
                        && fs::read_to_string(path).ok().is_some_and(|t| {
                            pairs.iter().any(|(old, _)| t.contains(old.as_str())) && fs::remove_file(path).is_ok()
                        });
                    if removed { rewritten.fetch_add(1, Ordering::Relaxed); }
                }
                CargoFileKind::Timestamp => {
                    if !pairs.is_empty() && path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("dep-")) {
                        match relocate_cargo_binary_dep(path, &pairs)? {
                            Ok(true) => { rewritten.fetch_add(1, Ordering::Relaxed); }
                            Ok(false) => {}
                            Err(problem) => broken.lock().unwrap_or_else(|e| e.into_inner()).push((path.clone(), *kind, problem)),
                        }
                    }
                }
                CargoFileKind::Artifact | CargoFileKind::Entry | CargoFileKind::Ignored => {}
            }
            Ok(())
        })?;

        let mut warnings = Vec::new();
        let mut broken = broken.into_inner().unwrap_or_else(|e| e.into_inner());
        broken.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
        let mut stale_env_deps = stale_env_deps.into_inner().unwrap_or_else(|e| e.into_inner());
        stale_env_deps.sort();
        let fp_map = (!broken.is_empty() || !stale_env_deps.is_empty()).then(|| index_classic_fingerprints(&work));
        let mut invalidated = HashSet::new();
        let mut corrupt_details = Vec::new();
        for (path, kind, problem) in broken {
            let file = path.strip_prefix(&ctx.cache_dir).unwrap_or(&path).display().to_string();
            let units = if kind == CargoFileKind::Timestamp {
                path.parent().filter(|p| p.starts_with(&ctx.cache_dir)).map(|p| vec![p.to_path_buf()]).unwrap_or_default()
            } else {
                cargo_unit_fingerprints(&ctx.cache_dir, &path, fp_map.as_ref().unwrap())
            };
            if units.is_empty() {
                warnings.push(format!("left {file} unchanged: {problem}"));
            } else {
                for unit in units {
                    let name = remove_cargo_unit(&ctx.cache_dir, &unit, &mut invalidated)?;
                    corrupt_details.push(format!("invalidated cargo unit {name}: {problem} in {file}"));
                }
            }
        }
        if corrupt_details.len() <= MAX_INLINE_WARNINGS {
            warnings.extend(corrupt_details);
        } else {
            let first = corrupt_details[0].split_once(": ").map(|(_, d)| d).unwrap_or(&corrupt_details[0]);
            warnings.push(format!("invalidated {} units (corrupted Cargo dep-info, e.g. {first})", invalidated.len()));
        }

        let mut env_invalidated = 0usize;
        for path in stale_env_deps {
            let units = cargo_unit_fingerprints(&ctx.cache_dir, &path, fp_map.as_ref().unwrap());
            if units.is_empty() && is_unit_dep_info_path(&path) {
                let file = path.strip_prefix(&ctx.cache_dir).unwrap_or(&path).display().to_string();
                let unmappable_unit_dep = path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str())
                    == Some("deps")
                    && path.file_stem().and_then(|s| s.to_str()).and_then(split_cargo_unit_hash).is_none();
                if unmappable_unit_dep {
                    bail!("cannot map Cargo unit dep-info {file} with compile-time env-dep referencing old root");
                }
                if !unit_already_invalidated(&path, &invalidated) {
                    warnings.push(format!("left {file} unmapped: compile-time env-dep referencing old root (no matching fingerprint dir)"));
                }
                continue;
            }
            for unit in units {
                if !invalidated.contains(&unit) && unit.is_dir() {
                    let _ = remove_cargo_unit(&ctx.cache_dir, &unit, &mut invalidated)?;
                    env_invalidated += 1;
                }
            }
        }

        let mut notes = Vec::new();
        if let Some((old, new)) = pairs.last() {
            notes.push(format!("relocated cargo metadata {old} -> {new}"));
        }
        if env_invalidated > 0 {
            let noun = if env_invalidated == 1 { "unit" } else { "units" };
            notes.push(format!("invalidated {env_invalidated} {noun} with compile-time env-dep referencing old root"));
        }
        let baseline = if has_comparison.load(Ordering::Relaxed) { oldest.into_inner() } else { all_oldest.into_inner() };
        notes.push(format!("sources at or before {baseline}"));
        Ok(RelocateReport {
            rewritten_files: rewritten.load(Ordering::Relaxed),
            checked_files: checked.load(Ordering::Relaxed),
            baseline_mtime: Some(baseline),
            notes,
            warnings,
        })
    }

    fn verify_unbumpable(&self, ctx: &RelocateContext, unbumpable: &[String], bumped_links: &[String]) -> Result<Vec<String>> {
        let mut all_links: Vec<String> = unbumpable.iter().chain(bumped_links).cloned().collect();
        all_links.sort();
        all_links.dedup();
        if all_links.is_empty() { return Ok(Vec::new()); }
        for u in &all_links {
            let base = u.rsplit('/').next().unwrap_or(u);
            if matches!(base, "Cargo.toml" | "Cargo.lock") || u.split('/').any(|c| c == ".cargo") {
                bail!(MtimeUnavailable(format!("cannot mark changed Cargo manifest '{u}' newer than cached outputs")));
            }
        }
        let old_prefix = ctx.old_root.as_deref().map(normalize_prefix);
        let new_prefix = normalize_prefix(&ctx.new_root);
        let canon_root = fs::canonicalize(&ctx.new_root).ok();
        let canon_cache = fs::canonicalize(&ctx.cache_dir).ok();
        let ws_rel = cargo_workspace_rel(&ctx.new_root, &ctx.cache_rel_path);
        let mut work = Vec::new();
        collect_cargo_metadata_files(&ctx.cache_dir, CargoDirState::Root, &mut work)?;
        let wctx = WatchCtx::new(
            &ctx.new_root, canon_root.as_deref(), canon_cache.as_deref(), &ctx.cache_rel_path,
            &new_prefix, old_prefix.as_deref(), ws_rel.as_deref(), &all_links,
        );
        let fp_by_profile_hash = index_classic_fingerprints(&work);
        let unit_roots = collect_cargo_unit_roots(&wctx, &ctx.cache_dir, &work, &fp_by_profile_hash);
        let mut dir_cache: HashMap<PathBuf, Option<String>> = HashMap::new();
        let mut checked_deps = 0usize;
        let mut hits: Vec<(Vec<PathBuf>, String, String, bool)> = Vec::new();
        for (path, kind) in &work {
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let unit_pkg = unit_pkg_and_hash_from_fingerprint(path).map(|(p, _)| p);
            let unit_root = path.parent().and_then(|d| unit_roots.get(d));
            match kind {
                CargoFileKind::DepInfo => {
                    checked_deps += 1;
                    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
                    if !unbumpable.is_empty() && let Some(u) = dep_info_hits(&text, &ctx.new_root, &new_prefix, old_prefix.as_deref(), ws_rel.as_deref(), unbumpable) {
                        hits.push((cargo_unit_fingerprints(&ctx.cache_dir, path, &fp_by_profile_hash), path.display().to_string(), u.to_owned(), false));
                    } else if !bumped_links.is_empty() && let Some(u) = dep_info_hits(&text, &ctx.new_root, &new_prefix, old_prefix.as_deref(), ws_rel.as_deref(), bumped_links) {
                        let target_in_dep = target_already_in_dep(&ctx.new_root, u, &text, &new_prefix, old_prefix.as_deref(), ws_rel.as_deref());
                        hits.push((cargo_unit_fingerprints(&ctx.cache_dir, path, &fp_by_profile_hash), path.display().to_string(), u.to_owned(), target_in_dep));
                    }
                }
                CargoFileKind::FingerprintJson => {
                    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
                    let val: Value = serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
                    let is_run_bs = fname.starts_with("run-build-script-");
                    if let Some(u) = fingerprint_json_hits(&val, &wctx, unit_root, is_run_bs, &mut dir_cache) {
                        let mut units = path.parent().map(|p| vec![p.to_path_buf()]).unwrap_or_default();
                        // Invalidating a build-script run unit must also invalidate its package's compiled units
                        // so updated `cargo:rustc-env` / cfg outputs are rebuilt on the very first build.
                        if is_run_bs && let Some(pkg) = unit_pkg.as_deref() {
                            units.extend(package_fingerprint_dirs(&ctx.cache_dir, path, pkg));
                        }
                        hits.push((units, path.display().to_string(), u, false));
                    }
                }
                CargoFileKind::Timestamp if fname.starts_with("dep-") => {
                    checked_deps += 1;
                    let data = fs::read(path).with_context(|| format!("read {}", path.display()))?;
                    if let Some(u) = cargo_binary_dep_hits(&data, &wctx, unit_root, &mut dir_cache).unwrap_or_else(|_| Some(all_links[0].clone())) {
                        let mut units = path.parent().map(|p| vec![p.to_path_buf()]).unwrap_or_default();
                        if fname.starts_with("dep-build-script-") && let Some(pkg) = unit_pkg.as_deref() {
                            units.extend(package_fingerprint_dirs(&ctx.cache_dir, path, pkg));
                        }
                        hits.push((units, path.display().to_string(), u, false));
                    }
                }
                _ => {}
            }
        }
        if checked_deps == 0 && !unbumpable.is_empty() {
            bail!(MtimeUnavailable(format!("cannot verify unbumpable input '{}' without Cargo dep-info", unbumpable[0])));
        }
        let mut invalidated = HashSet::new();
        let mut counts_by_input: BTreeMap<String, usize> = BTreeMap::new();
        for (units, file, input, target_in_dep) in hits {
            let valid: Vec<PathBuf> = units.into_iter().filter(|u| u.starts_with(&ctx.cache_dir)).collect();
            if valid.is_empty() {
                if target_in_dep { continue; }
                bail!(MtimeUnavailable(format!("cannot mark changed input '{input}' newer than cached outputs (referenced in {file})")));
            }
            for unit in valid {
                if invalidated.contains(&unit) { continue; }
                if !unit.is_dir() {
                    bail!(MtimeUnavailable(format!("cannot mark changed input '{input}' newer than cached outputs (referenced in {file})")));
                }
                let _ = remove_cargo_unit(&ctx.cache_dir, &unit, &mut invalidated)?;
                // A link whose target was bumped invalidates only because Cargo tracks the link itself.
                let named = if unbumpable.contains(&input) { format!("unbumpable input '{input}'") } else { format!("retargeted link '{input}'") };
                *counts_by_input.entry(named).or_default() += 1;
            }
        }
        Ok(summarize_unbumpable_warnings(&counts_by_input))
    }
}

/// Explicit directory state machine for walking both classic (`1.85..1.99`) and
/// `build-dir` (`1.100+` / `1.101+`) Cargo target trees without fragile depth heuristics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CargoDirState {
    Root,
    /// `<target>/<profile>` (`level = 1`) or `<target>/<triple>/<profile>` (`level = 2`).
    Profile { level: u8 },
    ProfileSub,
    Fingerprint,
    BuildRoot,
    ClassicBuildUnit,
    BuildPkg,
    BuildHash { has_run: bool },
    BuildUnitOut,
    RunDir,
    Incremental,
    /// Build script `OUT_DIR` or deeper dir under `build/` (keeps `CMakeCache.txt` cleanup).
    Foreign,
}

fn is_cargo_profile_dir(dir: &Path) -> bool {
    [".fingerprint", "deps", "build", "examples", "incremental"]
        .iter()
        .any(|s| fs::symlink_metadata(dir.join(s)).is_ok_and(|m| m.is_dir()))
}

impl CargoDirState {
    fn is_ignored(self) -> bool { matches!(self, Self::Incremental | Self::Foreign) }

    fn in_build(self) -> bool {
        matches!(self, Self::BuildRoot | Self::ClassicBuildUnit | Self::BuildPkg | Self::BuildHash { .. } | Self::BuildUnitOut | Self::RunDir | Self::Foreign)
    }

    fn enter(self, child: &Path, name: &str) -> Self {
        match self {
            Self::Root => match name {
                ".fingerprint" => Self::Fingerprint,
                "build" => Self::BuildRoot,
                "incremental" if !is_cargo_profile_dir(child) => Self::Incremental,
                _ => Self::Profile { level: 1 },
            },
            Self::Profile { level } => match name {
                ".fingerprint" => Self::Fingerprint,
                "build" => Self::BuildRoot,
                "incremental" if level == 2 || !is_cargo_profile_dir(child) => Self::Incremental,
                "deps" | "examples" | "doc" | "package" | "tmp" => Self::ProfileSub,
                _ if level == 1 => Self::Profile { level: 2 },
                _ => Self::ProfileSub,
            },
            Self::ProfileSub => match name {
                ".fingerprint" => Self::Fingerprint,
                "build" => Self::BuildRoot,
                _ => Self::ProfileSub,
            },
            Self::Fingerprint => Self::Fingerprint,
            Self::BuildRoot => if is_classic_unit(child) { Self::ClassicBuildUnit } else { Self::BuildPkg },
            Self::ClassicBuildUnit => {
                if is_cargo_unit_hash(name) {
                    let has_run = child.join("run").is_dir();
                    if has_run || child.join("fingerprint").is_dir() || child.join("out").is_dir() {
                        return Self::BuildHash { has_run };
                    }
                }
                Self::Foreign
            }
            Self::BuildPkg => Self::BuildHash { has_run: child.join("run").is_dir() },
            Self::BuildHash { has_run } => match name {
                "fingerprint" => Self::Fingerprint,
                "run" => Self::RunDir,
                "out" if !has_run => Self::BuildUnitOut,
                _ => Self::Foreign,
            },
            Self::BuildUnitOut | Self::RunDir | Self::Foreign => Self::Foreign,
            Self::Incremental => Self::Incremental,
        }
    }

    fn classify_file(self, path: &Path, fname: &str) -> CargoFileKind {
        if self.in_build() && fname == "CMakeCache.txt" { return CargoFileKind::StaleBuildCache; }
        if self.is_ignored()
            || (self == Self::Root && matches!(fname, "CACHEDIR.TAG" | ".rustc_info.json" | ".cargo-lock"))
            || (matches!(self, Self::Root | Self::Profile { .. } | Self::ProfileSub)
                && matches!(fname, ".cargo-lock" | ".cargo-build-lock" | ".cargo-artifact-lock"))
        {
            return CargoFileKind::Ignored;
        }
        if path.extension().and_then(|e| e.to_str()) == Some("d") { CargoFileKind::DepInfo }
        else if self == Self::Fingerprint && path.extension().and_then(|e| e.to_str()) == Some("json") { CargoFileKind::FingerprintJson }
        else if matches!(self, Self::Root | Self::Profile { .. } | Self::ProfileSub | Self::BuildUnitOut) && fname.ends_with(".trim-paths.json") { CargoFileKind::TrimPathsJson }
        else if matches!(self, Self::RunDir | Self::ClassicBuildUnit | Self::BuildHash { .. }) && matches!(fname, "root-output" | "output" | "stdout") { CargoFileKind::RootOutput }
        else if self == Self::Fingerprint || fname == "invoked.timestamp" { CargoFileKind::Timestamp }
        else { CargoFileKind::Artifact }
    }
}

// `<pkg>-<16 hex digits>` as in `build/<pkg>-<hash>` and `.fingerprint/<pkg>-<hash>`.
pub(super) fn split_cargo_unit_hash(name: &str) -> Option<(&str, &str)> {
    let (prefix, hash) = name.rsplit_once('-')?;
    (!prefix.is_empty() && is_cargo_unit_hash(hash)).then_some((prefix, hash))
}

fn is_classic_unit(dir: &Path) -> bool {
    dir.file_name().and_then(|n| n.to_str()).and_then(split_cargo_unit_hash).is_some()
}

pub(super) fn collect_cargo_metadata_files(
    dir: &Path,
    state: CargoDirState,
    out: &mut Vec<(PathBuf, CargoFileKind)>,
) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            // A dangling link has no time a build tool reads.
            if path.exists() {
                let kind = if state.is_ignored() { CargoFileKind::Ignored } else { CargoFileKind::Entry };
                out.push((path, kind));
            }
            continue;
        }
        let fname = entry.file_name().to_string_lossy().to_string();
        // Only the root's sidecar is metadata; a nested file of that name is an output.
        if fname == CACHE_META_FILE && state == CargoDirState::Root {
            continue;
        }
        if ft.is_dir() {
            let next = state.enter(&path, &fname);
            collect_cargo_metadata_files(&path, next, out)?;
            let kind = if next.is_ignored() { CargoFileKind::Ignored } else { CargoFileKind::Entry };
            out.push((path, kind));
        } else if ft.is_file() {
            out.push((path.clone(), state.classify_file(&path, &fname)));
        }
    }
    Ok(())
}

pub(super) fn index_classic_fingerprints(work: &[(PathBuf, CargoFileKind)]) -> HashMap<(PathBuf, String), Vec<PathBuf>> {
    let mut map: HashMap<(PathBuf, String), Vec<PathBuf>> = HashMap::new();
    for (path, kind) in work {
        if *kind == CargoFileKind::Entry
            && let Some(parent) = path.parent()
            && parent.file_name().is_some_and(|n| n == ".fingerprint")
            && let Some(profile) = parent.parent()
            && let Some((_, h)) = path.file_name().and_then(|n| n.to_str()).and_then(split_cargo_unit_hash)
        {
            let entry = map.entry((profile.to_path_buf(), h.to_owned())).or_default();
            if !entry.contains(path) { entry.push(path.clone()); }
        }
    }
    map
}

fn is_unit_dep_info_path(path: &Path) -> bool {
    let Some(parent) = path.parent() else { return false };
    let Some(parent_name) = parent.file_name().and_then(|n| n.to_str()) else { return false };
    if matches!(parent_name, "out" | "deps") { return true; }
    if parent_name == "examples" {
        return path.file_stem().and_then(|s| s.to_str()).and_then(split_cargo_unit_hash).is_some();
    }
    parent.parent().and_then(|g| g.file_name()).is_some_and(|n| n == "build") && is_classic_unit(parent)
}

fn unit_already_invalidated(path: &Path, invalidated: &HashSet<PathBuf>) -> bool {
    let Some(parent) = path.parent() else { return false };
    let Some(parent_name) = parent.file_name().and_then(|n| n.to_str()) else { return false };
    if parent_name == "out" {
        return parent.parent().is_some_and(|p| invalidated.contains(&p.join("fingerprint")));
    }
    let Some(grandparent) = parent.parent() else { return false };
    if grandparent.file_name().is_some_and(|n| n == "build") && is_classic_unit(parent) {
        return grandparent.parent().is_some_and(|p| invalidated.contains(&p.join(".fingerprint").join(parent_name)));
    }
    false
}

/// The single fingerprint directory of a 1-to-1 unit dep-info file (`out/*.d`,
/// `build/<pkg>-<hash>/*.d`, `deps/*-<hash>.d`, `examples/*-<hash>.d`), excluding aggregate
/// profile `.d` files (`<profile>/lib<crate>.d`). Colliding classic hashes return `None`.
pub(super) fn unit_dep_fingerprint_dir_with_map(
    cache_dir: &Path, path: &Path, fp_by_profile_hash: &HashMap<(PathBuf, String), Vec<PathBuf>>,
) -> Option<PathBuf> {
    let parent = path.parent()?;
    let parent_name = parent.file_name()?.to_str()?;
    // Cargo 1.100+: build/<pkg>/<hash>/out/<crate>-<hash>.d
    if parent_name == "out" {
        return parent.parent().map(|p| p.join("fingerprint")).filter(|p| p.is_dir() && p.starts_with(cache_dir));
    }
    let grandparent = parent.parent()?;
    // Classic: build/<pkg>-<hash>/<script>-<hash>.d shares its unit name with .fingerprint/.
    if grandparent.file_name().is_some_and(|n| n == "build") && is_classic_unit(parent) {
        return grandparent.parent().map(|p| p.join(".fingerprint").join(parent_name)).filter(|p| p.is_dir() && p.starts_with(cache_dir));
    }
    // Classic: deps/<crate>-<hash>.d and examples/<name>-<hash>.d (unique 1-to-1 match only).
    if matches!(parent_name, "deps" | "examples")
        && let Some((_, hash)) = path.file_stem().and_then(|s| s.to_str()).and_then(split_cargo_unit_hash)
    {
        return fp_by_profile_hash.get(&(grandparent.to_path_buf(), hash.to_owned()))
            .filter(|v| v.len() == 1)
            .and_then(|v| v.first().cloned())
            .filter(|u| u.starts_with(cache_dir));
    }
    None
}

/// The fingerprint directory(ies) of the Cargo unit(s) that wrote the dep-info file `path`.
/// Removing them makes Cargo rebuild those units (and their dependents) and nothing else.
fn cargo_unit_fingerprints(
    cache_dir: &Path, path: &Path, fp_by_profile_hash: &HashMap<(PathBuf, String), Vec<PathBuf>>,
) -> Vec<PathBuf> {
    if let Some(unit) = unit_dep_fingerprint_dir_with_map(cache_dir, path, fp_by_profile_hash) { return vec![unit]; }
    let Some(parent) = path.parent() else { return Vec::new() };
    // Classic deps/examples hash collision: invalidate every colliding `.fingerprint/*-<hash>` dir.
    if let Some(parent_name) = parent.file_name().and_then(|n| n.to_str())
        && matches!(parent_name, "deps" | "examples")
        && let Some(grandparent) = parent.parent()
        && let Some((_, hash)) = path.file_stem().and_then(|s| s.to_str()).and_then(split_cargo_unit_hash)
    {
        return fp_by_profile_hash.get(&(grandparent.to_path_buf(), hash.to_owned()))
            .map(|v| v.iter().filter(|u| u.starts_with(cache_dir)).cloned().collect())
            .unwrap_or_default();
    }
    if is_unit_dep_info_path(path) { return Vec::new(); }
    // Aggregate profile dep-info `<profile>/lib<crate>.d` or `<profile>/<bin>.d`: map to matching units.
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        let mut found = package_fingerprint_dirs_in(cache_dir, parent, &stem.replace('-', "_"));
        if let Some(stripped) = stem.strip_prefix("lib") {
            found.extend(package_fingerprint_dirs_in(cache_dir, parent, &stripped.replace('-', "_")));
        }
        return found;
    }
    Vec::new()
}

pub(super) fn read_with_mtime(path: &Path) -> Result<(Vec<u8>, SystemTime)> {
    let orig_mtime = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?.modified()?;
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok((bytes, orig_mtime))
}

/// Rewrite `path` in place and give it back its time, so Cargo compares it as before.
pub(super) fn write_relocated(path: &Path, bytes: &[u8], orig_mtime: SystemTime) -> Result<bool> {
    fs::write(path, bytes).with_context(|| format!("write {}", path.display()))?;
    layr_objects::fsutil::set_mtime(&fs::File::open(path)?, orig_mtime).with_context(|| format!("set mtime of {}", path.display()))?;
    Ok(true)
}

fn relocate_plain_path_file(path: &Path, pairs: &[(String, String)]) -> Result<bool> {
    let (bytes, orig_mtime) = read_with_mtime(path)?;
    let Ok(text) = std::str::from_utf8(&bytes) else { return Ok(false) };
    let updated = replace_pairs(text, pairs);
    if updated.as_ref() == text { return Ok(false); }
    write_relocated(path, updated.as_bytes(), orig_mtime)
}

fn relocate_json_file(
    path: &Path, pairs: &[(String, String)], label: &str,
    rewrite: impl FnOnce(&mut Value, &[(String, String)]) -> bool,
) -> Result<bool> {
    let (bytes, orig_mtime) = read_with_mtime(path)?;
    let mut val: Value = serde_json::from_slice(&bytes).with_context(|| format!("corrupted Cargo {label} JSON in {}", path.display()))?;
    if pairs.is_empty() || !rewrite(&mut val, pairs) { return Ok(false); }
    write_relocated(path, &serde_json::to_vec(&val)?, orig_mtime)
}

fn relocate_fingerprint_json(path: &Path, pairs: &[(String, String)]) -> Result<bool> {
    relocate_json_file(path, pairs, "fingerprint", rewrite_json_strings)
}

fn rewrite_json_strings(val: &mut Value, pairs: &[(String, String)]) -> bool {
    match val {
        Value::String(s) => match replace_pairs(s, pairs) {
            Cow::Owned(next) => { *s = next; true }
            Cow::Borrowed(_) => false,
        },
        Value::Array(items) => items.iter_mut().fold(false, |acc, v| acc | rewrite_json_strings(v, pairs)),
        Value::Object(map) => map.iter_mut().fold(false, |acc, (k, v)| {
            // Preserve recorded compile-time / build-script env values so Cargo detects changes natively.
            if matches!(k.as_str(), "RerunIfEnvChanged" | "env") { acc } else { acc | rewrite_json_strings(v, pairs) }
        }),
        _ => false,
    }
}

/// Rewrite a path only when it equals `old` or is a path-component descendant (`old/...`),
/// preserving sibling paths sharing a string prefix (e.g. `../main-other`).
fn rewrite_path_prefix(s: &mut String, old: &str, new: &str) -> bool {
    if old.is_empty() { return false; }
    let Some(rest) = s.strip_prefix(old) else { return false };
    if !rest.is_empty() && !rest.starts_with('/') && !(cfg!(windows) && rest.starts_with('\\')) { return false; }
    *s = format!("{new}{rest}");
    true
}

fn relocate_trim_paths_json(path: &Path, pairs: &[(String, String)]) -> Result<bool> {
    relocate_json_file(path, pairs, "trim-paths", |val, pairs| {
        let mut changed = val.get_mut("workspace_root")
            .and_then(|v| match v { Value::String(s) => Some(s), _ => None })
            .is_some_and(|ws| pairs.iter().any(|(old, new)| rewrite_path_prefix(ws, old, new)));
        for item in val.get_mut("remaps").and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(Value::String(to)) = item.get_mut("to") {
                changed |= pairs.iter().any(|(old, new)| rewrite_path_prefix(to, old, new));
            }
        }
        changed
    })
}

pub(super) fn cargo_workspace_rel(root: &Path, cache_rel_path: &str) -> Option<String> {
    let mut dir = Path::new(cache_rel_path.trim_matches('/')).parent();
    while let Some(d) = dir {
        let key = norm_os_path(d);
        if (if key.is_empty() { root.join("Cargo.toml") } else { root.join(&key).join("Cargo.toml") }).is_file() {
            return (!key.is_empty()).then_some(key);
        }
        dir = d.parent();
    }
    None
}

fn dep_info_hits<'a>(text: &str, root: &Path, new_prefix: &str, old_prefix: Option<&str>, ws_rel: Option<&str>, unbumpable: &'a [String]) -> Option<&'a str> {
    let mut matched = None;
    for_each_makefile_prereq(text, false, false, |tok| {
        matched = dep_matches_unbumpable(tok, root, new_prefix, old_prefix, ws_rel, unbumpable, false);
        matched.is_some()
    });
    matched
}

fn target_already_in_dep(root: &Path, link_rel: &str, text: &str, new_prefix: &str, old_prefix: Option<&str>, ws_rel: Option<&str>) -> bool {
    let Ok(raw) = fs::read_link(root.join(link_rel)) else { return false; };
    let base = Path::new(link_rel).parent().unwrap_or(Path::new("")).join(raw);
    let Some(rel) = layr_objects::fsutil::normalize_rel_path(&base, true) else { return false; };
    dep_info_hits(text, root, new_prefix, old_prefix, ws_rel, &[rel]).is_some()
}

pub(super) fn unit_pkg_and_hash_from_fingerprint(path: &Path) -> Option<(String, String)> {
    let parent = path.parent()?;
    let pname = parent.file_name()?.to_str()?;
    // Cargo 1.100+: build/<pkg>/<hash>/fingerprint/<file> or build/<pkg>/<hash>/out/<file>
    if matches!(pname, "fingerprint" | "out") {
        let hash_dir = parent.parent()?;
        let hash = hash_dir.file_name()?.to_str()?;
        let pkg = hash_dir.parent()?.file_name()?.to_str()?;
        return is_cargo_unit_hash(hash).then(|| (pkg.to_owned(), hash.to_owned()));
    }
    // Classic: .fingerprint/<pkg>-<hash>/<file> or build/<pkg>-<hash>/<file>
    split_cargo_unit_hash(pname).map(|(p, h)| (p.to_owned(), h.to_owned()))
}

fn package_fingerprint_dirs(cache_dir: &Path, fp_file: &Path, pkg: &str) -> Vec<PathBuf> {
    let Some(parent) = fp_file.parent() else { return Vec::new() };
    let profile = if parent.file_name().is_some_and(|n| n == "fingerprint") {
        parent.parent().and_then(Path::parent).and_then(Path::parent).and_then(Path::parent)
    } else {
        parent.parent().and_then(Path::parent)
    };
    profile.map(|p| package_fingerprint_dirs_in(cache_dir, p, pkg)).unwrap_or_default()
}

fn package_fingerprint_dirs_in(cache_dir: &Path, profile: &Path, pkg: &str) -> Vec<PathBuf> {
    let norm = |s: &str| s.replace('-', "_");
    let want = norm(pkg);
    let mut found = Vec::new();
    if let Ok(rd) = fs::read_dir(profile.join("build")) {
        for entry in rd.flatten() {
            if norm(&entry.file_name().to_string_lossy()) == want && let Ok(hashes) = fs::read_dir(entry.path()) {
                for h in hashes.flatten() {
                    let fp = h.path().join("fingerprint");
                    if fp.is_dir() && fp.starts_with(cache_dir) { found.push(fp); }
                }
            }
        }
    }
    if let Ok(rd) = fs::read_dir(profile.join(".fingerprint")) {
        for entry in rd.flatten() {
            if let Some((p, _)) = split_cargo_unit_hash(&entry.file_name().to_string_lossy()) && norm(p) == want && entry.path().is_dir() && entry.path().starts_with(cache_dir) {
                found.push(entry.path());
            }
        }
    }
    found
}

// Cargo binary dep-info helpers live in `bin_dep.rs`; package-root & watch helpers live in `watch.rs`.

