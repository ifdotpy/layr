//! Cargo build-cache relocation and sweep adapter.

#[cfg(test)]
mod cargo_tests;

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use super::clamp_baseline_mtime;

use super::{
    clamp_file_mtime_to_baseline, dir_disk_usage, normalize_prefix,
    set_clean_mtime, unknown_toolchain, workspace_version, CacheAdapter, CacheOriginMeta,
    MtimeUnavailable, RelocateContext, RelocateReport, SweepReport, CACHE_META_FILE,
};
use crate::cache_common::{dep_matches_unbumpable, find_makefile_rule_colon, symlink_chain_hits, tokenize_makefile_prereqs};

/// Relocates Cargo `.d` dep-info files and `.fingerprint/*/*.json` files when a warm
/// `target/` directory is materialized into a new line path, and sweeps stale units.
#[derive(Clone, Copy, Debug, Default)]
pub struct CargoAdapter;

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
        Some(workspace_version("rustc", root).unwrap_or_else(|| unknown_toolchain("rustc")))
    }

    fn hotness_tier(&self, ancestors: &[&str], name: &str) -> u8 {
        if name == ".rustc_info.json" || name == ".cargo-lock" || ancestors.contains(&".fingerprint") {
            return 0;
        }
        if name.ends_with(".rmeta")
            || name.ends_with(".d")
            || (ancestors.contains(&"build")
                && matches!(name, "output" | "root-output" | "invoked.timestamp"))
        {
            return 1;
        }
        if name.ends_with(".rlib")
            || name.ends_with(".a")
            || name.ends_with(".so")
            || name.ends_with(".dylib")
        {
            return 2;
        }
        3
    }

    fn uses_mtime(&self) -> bool { true }
    fn allows_partial_work_cache(&self) -> bool { true }
    fn needs_workspace(&self) -> bool { true }

    fn name(&self) -> &'static str {
        "cargo"
    }

    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> {
        if !ctx.cache_dir.is_dir() {
            bail!("cargo cache dir does not exist: {}", ctx.cache_dir.display());
        }

        let origin_meta = CacheOriginMeta::load(&ctx.cache_dir)?;
        let old_prefix = ctx.old_root.as_deref()
            .or_else(|| origin_meta.as_ref()?.origin_root.as_deref().map(Path::new))
            .map(normalize_prefix);
        let new_prefix = normalize_prefix(&ctx.new_root);
        let old_rewrite = old_prefix.as_deref().filter(|old| !old.is_empty() && *old != new_prefix);

        let mut work: Vec<(PathBuf, CargoFileKind)> = Vec::new();
        collect_cargo_metadata_files(&ctx.cache_dir, CargoWalk::default(), &mut work)?;

        let (rewritten, checked) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let baseline = clamp_baseline_mtime(ctx.baseline_mtime);
        let broken = std::sync::Mutex::new(Vec::new());

        work.par_iter().try_for_each(|(path, kind)| -> Result<()> {
            checked.fetch_add(1, Ordering::Relaxed);
            match kind {
                CargoFileKind::DepInfo => {
                    match relocate_dep_info_file(path, old_rewrite, &new_prefix, baseline)? {
                        Ok(true) => { rewritten.fetch_add(1, Ordering::Relaxed); }
                        Ok(false) => {}
                        Err(problem) => broken.lock().unwrap_or_else(|e| e.into_inner()).push((path.clone(), *kind, problem)),
                    }
                    clamp_file_mtime_to_baseline(path, baseline, true)?;
                }
                CargoFileKind::FingerprintJson => {
                    if relocate_fingerprint_json(path, old_rewrite, &new_prefix, baseline)? {
                        rewritten.fetch_add(1, Ordering::Relaxed);
                    }
                    clamp_file_mtime_to_baseline(path, baseline, true)?;
                }
                CargoFileKind::RootOutput => {
                    if relocate_plain_path_file(path, old_rewrite, &new_prefix, baseline)? {
                        rewritten.fetch_add(1, Ordering::Relaxed);
                    }
                    clamp_file_mtime_to_baseline(path, baseline, true)?;
                }
                CargoFileKind::StaleBuildCache => {
                    let removed = old_rewrite.is_some_and(|old| {
                        fs::read_to_string(path).ok().is_some_and(|t| t.contains(old) && fs::remove_file(path).is_ok())
                    });
                    if removed { rewritten.fetch_add(1, Ordering::Relaxed); }
                    else { clamp_file_mtime_to_baseline(path, baseline, true)?; }
                }
                CargoFileKind::Timestamp => {
                    if let Some(old) = old_rewrite && path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("dep-")) {
                        match relocate_cargo_binary_dep(path, old, &new_prefix, baseline)? {
                            Ok(true) => { rewritten.fetch_add(1, Ordering::Relaxed); }
                            Ok(false) => {}
                            Err(problem) => broken.lock().unwrap_or_else(|e| e.into_inner()).push((path.clone(), *kind, problem)),
                        }
                    }
                    clamp_file_mtime_to_baseline(path, baseline, true)?;
                }
                CargoFileKind::Artifact => {
                    clamp_file_mtime_to_baseline(path, baseline, true)?;
                }
            }
            Ok(())
        })?;

        let mut warnings = Vec::new();
        let mut broken = broken.into_inner().unwrap_or_else(|e| e.into_inner());
        broken.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
        let mut invalidated = HashSet::new();
        for (path, kind, problem) in broken {
            let file = path.strip_prefix(&ctx.cache_dir).unwrap_or(&path).display().to_string();
            let units = if kind == CargoFileKind::Timestamp {
                path.parent().filter(|p| p.starts_with(&ctx.cache_dir)).map(|p| vec![p.to_path_buf()]).unwrap_or_default()
            } else {
                cargo_unit_fingerprints(&ctx.cache_dir, &path)
            };
            if units.is_empty() {
                warnings.push(format!("left {file} unchanged: {problem}"));
            } else {
                for unit in units {
                    let name = unit.strip_prefix(&ctx.cache_dir).unwrap_or(&unit).display().to_string();
                    if invalidated.insert(unit.clone()) {
                        fs::remove_dir_all(&unit).with_context(|| format!("invalidate Cargo unit {}", unit.display()))?;
                    }
                    warnings.push(format!("invalidated cargo unit {name}: {problem} in {file}"));
                }
            }
        }

        let mut notes = Vec::new();
        if let Some(old) = old_rewrite { notes.push(format!("relocated cargo metadata {old} -> {new_prefix}")); }
        notes.push(format!("clamped cargo cache timestamps to <= {baseline}"));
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
        let origin_meta = CacheOriginMeta::load(&ctx.cache_dir)?;
        let old_prefix = ctx.old_root.as_deref().or_else(|| origin_meta.as_ref()?.origin_root.as_deref().map(Path::new)).map(normalize_prefix);
        let new_prefix = normalize_prefix(&ctx.new_root);
        let ws_rel = cargo_workspace_rel(&ctx.new_root, &ctx.cache_rel_path);
        let mut work = Vec::new();
        collect_cargo_metadata_files(&ctx.cache_dir, CargoWalk::default(), &mut work)?;
        let pkg_dirs = collect_cargo_pkg_dirs(&ctx.new_root, ws_rel.as_deref(), &work, &new_prefix, old_prefix.as_deref());
        let mut checked_deps = 0usize;
        let mut hits: Vec<(Vec<PathBuf>, String, String, bool)> = Vec::new();
        for (path, kind) in &work {
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let unit_pkg = unit_pkg_from_fingerprint(path);
            let bases = unit_pkg.as_deref().and_then(|p| pkg_dirs.get(p)).map(Vec::as_slice).unwrap_or(&[]);
            match kind {
                CargoFileKind::DepInfo => {
                    checked_deps += 1;
                    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
                    if let Some(u) = dep_info_hits(&text, &ctx.new_root, &new_prefix, old_prefix.as_deref(), ws_rel.as_deref(), unbumpable) {
                        hits.push((cargo_unit_fingerprints(&ctx.cache_dir, path), path.display().to_string(), u.to_owned(), false));
                    } else if let Some(u) = dep_info_hits(&text, &ctx.new_root, &new_prefix, old_prefix.as_deref(), ws_rel.as_deref(), bumped_links) {
                        let target_in_dep = target_already_in_dep(&ctx.new_root, u, &text, &new_prefix, old_prefix.as_deref(), ws_rel.as_deref());
                        hits.push((cargo_unit_fingerprints(&ctx.cache_dir, path), path.display().to_string(), u.to_owned(), target_in_dep));
                    }
                }
                CargoFileKind::FingerprintJson => {
                    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
                    let val: Value = serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
                    if let Some(u) = fingerprint_json_hits(&val, &ctx.new_root, &new_prefix, old_prefix.as_deref(), bases, &all_links) {
                        let mut units = path.parent().map(|p| vec![p.to_path_buf()]).unwrap_or_default();
                        // Invalidating a build-script run unit must also invalidate its package's compiled units
                        // so updated `cargo:rustc-env` / cfg outputs are rebuilt on the very first build.
                        if fname.starts_with("run-build-script-") && let Some(pkg) = unit_pkg.as_deref() {
                            units.extend(package_fingerprint_dirs(&ctx.cache_dir, path, pkg));
                        }
                        hits.push((units, path.display().to_string(), u, false));
                    }
                }
                CargoFileKind::Timestamp if fname.starts_with("dep-") => {
                    checked_deps += 1;
                    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
                    let hit = match cargo_binary_dep_hits(&raw, &ctx.new_root, &new_prefix, old_prefix.as_deref(), ws_rel.as_deref(), bases, &all_links) {
                        Ok(Some(u)) => Some(u.to_owned()),
                        Ok(None) => None,
                        Err(_) => Some(all_links[0].clone()),
                    };
                    if let Some(u) = hit {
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
        let mut warnings = Vec::new();
        for (units, file, input, target_in_dep) in hits {
            let valid: Vec<PathBuf> = units.into_iter().filter(|u| u.starts_with(&ctx.cache_dir)).collect();
            if valid.is_empty() {
                if target_in_dep { continue; }
                bail!(MtimeUnavailable(format!("cannot mark changed input '{input}' newer than cached outputs (referenced in {file})")));
            }
            for unit in valid {
                if !invalidated.insert(unit.clone()) { continue; }
                if !unit.is_dir() {
                    bail!(MtimeUnavailable(format!("cannot mark changed input '{input}' newer than cached outputs (referenced in {file})")));
                }
                let name = unit.strip_prefix(&ctx.cache_dir).unwrap_or(&unit).display().to_string();
                fs::remove_dir_all(&unit).with_context(|| format!("invalidate Cargo unit {}", unit.display()))?;
                warnings.push(format!("invalidated cargo unit {name}: unbumpable input '{input}'"));
            }
        }
        Ok(warnings)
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
fn split_cargo_unit_hash(name: &str) -> Option<(&str, &str)> {
    let (prefix, hash) = name.rsplit_once('-')?;
    (!prefix.is_empty() && hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some((prefix, hash))
}

fn is_classic_unit(dir: &Path) -> bool {
    dir.file_name().and_then(|n| n.to_str()).and_then(split_cargo_unit_hash).is_some()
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

/// The fingerprint directory(ies) of the Cargo unit(s) that wrote the dep-info file `path`.
/// Removing them makes Cargo rebuild those units (and their dependents) and nothing else.
fn cargo_unit_fingerprints(cache_dir: &Path, path: &Path) -> Vec<PathBuf> {
    let Some(parent) = path.parent() else { return Vec::new() };
    let Some(parent_name) = parent.file_name().and_then(|n| n.to_str()) else { return Vec::new() };
    // Cargo 1.100: build/<pkg>/<hash>/out/<crate>-<hash>.d
    if parent_name == "out" {
        return parent.parent().map(|p| p.join("fingerprint")).filter(|p| p.is_dir()).into_iter().collect();
    }
    let Some(grandparent) = parent.parent() else { return Vec::new() };
    // Classic: build/<pkg>-<hash>/<script>-<hash>.d shares its unit name with .fingerprint/.
    if grandparent.file_name().is_some_and(|n| n == "build") && is_classic_unit(parent) {
        return grandparent.parent().map(|p| p.join(".fingerprint").join(parent_name)).filter(|p| p.is_dir()).into_iter().collect();
    }
    // Classic: deps/<crate>-<hash>.d and examples/<name>-<hash>.d.
    if matches!(parent_name, "deps" | "examples") {
        let Some((_, hash)) = path.file_stem().and_then(|s| s.to_str()).and_then(split_cargo_unit_hash) else { return Vec::new() };
        let Ok(rd) = fs::read_dir(grandparent.join(".fingerprint")) else { return Vec::new() };
        let mut units = rd.filter_map(|e| {
            let e = e.ok()?;
            (e.file_name().to_str().and_then(split_cargo_unit_hash).map(|(_, h)| h) == Some(hash)).then(|| e.path())
        });
        let Some(unit) = units.next() else { return Vec::new() };
        return (units.next().is_none() && unit.starts_with(cache_dir)).then_some(unit).into_iter().collect();
    }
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

fn write_relocated(path: &Path, bytes: &[u8], orig_mtime: Option<SystemTime>, baseline: i64) -> Result<bool> {
    fs::write(path, bytes).with_context(|| format!("write {}", path.display()))?;
    set_clean_mtime(path, orig_mtime, baseline)?;
    Ok(true)
}

fn relocate_plain_path_file(path: &Path, old_prefix: Option<&str>, new_prefix: &str, baseline_mtime: i64) -> Result<bool> {
    let orig_mtime = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?.modified().ok();
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let (Ok(text), Some(old)) = (std::str::from_utf8(&bytes), old_prefix) else { return Ok(false) };
    if !text.contains(old) { return Ok(false); }
    write_relocated(path, text.replace(old, new_prefix).as_bytes(), orig_mtime, baseline_mtime)
}

fn relocate_dep_info_file(path: &Path, old_prefix: Option<&str>, new_prefix: &str, baseline_mtime: i64) -> Result<Result<bool, String>> {
    let orig_mtime = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?.modified().ok();
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    if bytes.contains(&0) { return Ok(Err("corrupted Cargo dep-info (NUL byte)".into())); }
    let Ok(text) = std::str::from_utf8(&bytes) else { return Ok(Err("corrupted Cargo dep-info (invalid UTF-8)".into())); };
    if text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).is_some_and(|l| !l.contains(':')) {
        return Ok(Err("corrupted Cargo dep-info (missing ':' separator)".into()));
    }
    let Some(old) = old_prefix else { return Ok(Ok(false)); };
    let (old_esc, new_esc) = (old.replace(' ', "\\ "), new_prefix.replace(' ', "\\ "));
    let updated = if old_esc != old { text.replace(&old_esc, &new_esc) } else { text.to_owned() }.replace(old, new_prefix);
    if updated == text { return Ok(Ok(false)); }
    Ok(Ok(write_relocated(path, updated.as_bytes(), orig_mtime, baseline_mtime)?))
}

fn relocate_fingerprint_json(path: &Path, old_prefix: Option<&str>, new_prefix: &str, baseline_mtime: i64) -> Result<bool> {
    let orig_mtime = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?.modified().ok();
    let raw = fs::read_to_string(path).with_context(|| format!("read Cargo fingerprint {}", path.display()))?;
    let mut val: Value = serde_json::from_str(&raw).with_context(|| format!("corrupted Cargo fingerprint JSON in {}", path.display()))?;
    let Some(old) = old_prefix else { return Ok(false); };
    if !rewrite_json_strings(&mut val, old, new_prefix) { return Ok(false); }
    write_relocated(path, &serde_json::to_vec(&val)?, orig_mtime, baseline_mtime)
}

fn rewrite_json_strings(val: &mut Value, old: &str, new: &str) -> bool {
    match val {
        Value::String(s) if s.contains(old) => { *s = s.replace(old, new); true }
        Value::Array(items) => items.iter_mut().fold(false, |acc, v| acc | rewrite_json_strings(v, old, new)),
        Value::Object(map) => map.values_mut().fold(false, |acc, v| acc | rewrite_json_strings(v, old, new)),
        _ => false,
    }
}

fn find_cargo_profile_dirs(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> Result<()> {
    if depth > 2 { return Ok(()); }
    if dir.join(".fingerprint").is_dir() { out.push(dir.to_path_buf()); return Ok(()); }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && !entry.file_name().to_string_lossy().starts_with('.') {
            find_cargo_profile_dirs(&entry.path(), depth + 1, out)?;
        }
    }
    Ok(())
}

struct FingerprintUnit {
    dir_path: PathBuf,
    dir_name: String,
    hash: String,
    mtime: SystemTime,
}

fn remove_file_accounting(path: &Path, len: u64, report: &mut SweepReport) {
    if fs::remove_file(path).is_ok() { report.removed_files += 1; report.freed_bytes += len; }
}

fn remove_dir_accounting(path: &Path, report: &mut SweepReport) -> bool {
    let (files, bytes) = dir_disk_usage(path);
    if fs::remove_dir_all(path).is_ok() {
        report.removed_files += files.max(1);
        report.freed_bytes += bytes;
        true
    } else { false }
}

fn is_live_unit(idx: usize, mtime: SystemTime, origin_baseline: Option<SystemTime>, group_cutoff: Option<SystemTime>) -> bool {
    idx == 0
        || group_cutoff.is_none_or(|c| mtime >= c)
        || origin_baseline.is_some_and(|b| {
            mtime.duration_since(b).or_else(|_| b.duration_since(mtime)).unwrap_or(Duration::MAX) <= Duration::from_secs(2)
        })
}

fn cargo_workspace_rel(root: &Path, cache_rel_path: &str) -> Option<String> {
    let mut dir = Path::new(cache_rel_path.trim_matches('/')).parent();
    while let Some(d) = dir {
        let key = d.to_string_lossy().replace('\\', "/");
        if (if key.is_empty() { root.join("Cargo.toml") } else { root.join(&key).join("Cargo.toml") }).is_file() {
            return (!key.is_empty()).then_some(key);
        }
        dir = d.parent();
    }
    None
}

fn dep_info_hits<'a>(text: &str, root: &Path, new_prefix: &str, old_prefix: Option<&str>, ws_rel: Option<&str>, unbumpable: &'a [String]) -> Option<&'a str> {
    let (mut matched, mut cont) = (None, String::new());
    for raw_line in text.lines().chain(std::iter::once("")) {
        let trimmed = raw_line.trim_end_matches('\r');
        if let Some(stripped) = trimmed.strip_suffix('\\') { cont.push_str(stripped); cont.push(' '); continue; }
        let line = if cont.is_empty() { trimmed.to_owned() } else { cont.push_str(trimmed); std::mem::take(&mut cont) };
        if let Some(colon) = find_makefile_rule_colon(&line) {
            tokenize_makefile_prereqs(&line[colon + 1..], false, |tok| { if matched.is_none() { matched = dep_matches_unbumpable(&tok, root, new_prefix, old_prefix, ws_rel, unbumpable, false); } });
            if matched.is_some() { return matched; }
        }
    }
    matched
}

fn target_already_in_dep(root: &Path, link_rel: &str, text: &str, new_prefix: &str, old_prefix: Option<&str>, ws_rel: Option<&str>) -> bool {
    let Ok(raw) = fs::read_link(root.join(link_rel)) else { return false; };
    let base = Path::new(link_rel).parent().unwrap_or(Path::new("")).join(raw);
    let mut parts: Vec<String> = Vec::new();
    for c in base.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => if parts.pop().is_none() { return false; },
            std::path::Component::Normal(s) => if let Some(s) = s.to_str() { parts.push(s.to_owned()); } else { return false; },
            _ => return false,
        }
    }
    if parts.is_empty() { return false; }
    dep_info_hits(text, root, new_prefix, old_prefix, ws_rel, &[parts.join("/")]).is_some()
}

fn unit_pkg_from_fingerprint(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    let pname = parent.file_name()?.to_str()?;
    // Cargo 1.100: build/<pkg>/<hash>/fingerprint/<file> or build/<pkg>/<hash>/out/<file>
    if matches!(pname, "fingerprint" | "out") {
        return parent.parent()?.parent()?.file_name()?.to_str().map(|s| s.replace('-', "_"));
    }
    // Classic: .fingerprint/<pkg>-<hash>/<file>
    split_cargo_unit_hash(pname).map(|(p, _)| p.replace('-', "_"))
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
    let mut found = Vec::new();
    if let Ok(rd) = fs::read_dir(profile.join("build")) {
        for entry in rd.flatten() {
            if norm(&entry.file_name().to_string_lossy()) == pkg && let Ok(hashes) = fs::read_dir(entry.path()) {
                for h in hashes.flatten() {
                    let fp = h.path().join("fingerprint");
                    if fp.is_dir() && fp.starts_with(cache_dir) { found.push(fp); }
                }
            }
        }
    }
    if let Ok(rd) = fs::read_dir(profile.join(".fingerprint")) {
        for entry in rd.flatten() {
            if let Some((p, _)) = split_cargo_unit_hash(&entry.file_name().to_string_lossy()) && norm(p) == pkg && entry.path().is_dir() && entry.path().starts_with(cache_dir) {
                found.push(entry.path());
            }
        }
    }
    found
}

fn collect_cargo_pkg_dirs(root: &Path, ws_rel: Option<&str>, work: &[(PathBuf, CargoFileKind)], new_prefix: &str, old_prefix: Option<&str>) -> BTreeMap<String, Vec<String>> {
    let (mut map, mut has_pkg) = (BTreeMap::<String, Vec<String>>::new(), BTreeMap::<String, bool>::new());
    for (path, kind) in work {
        if *kind != CargoFileKind::DepInfo { continue; }
        let pkg = unit_pkg_from_fingerprint(path).or_else(|| {
            let stem = path.file_stem()?.to_str()?;
            let s = split_cargo_unit_hash(stem).map_or(stem, |(p, _)| p);
            Some(s.strip_prefix("lib").unwrap_or(s).replace('-', "_"))
        });
        let (Some(pkg), Ok(text)) = (pkg, fs::read_to_string(path)) else { continue };
        for line in text.lines() {
            let Some(colon) = find_makefile_rule_colon(line) else { continue };
            tokenize_makefile_prereqs(&line[colon + 1..], false, |tok| {
                let rel = tok.strip_prefix(new_prefix).and_then(|r| r.strip_prefix('/')).map(str::to_owned)
                    .or_else(|| old_prefix.and_then(|o| tok.strip_prefix(o)).and_then(|r| r.strip_prefix('/')).map(str::to_owned))
                    .or_else(|| (!tok.starts_with('/')).then(|| match ws_rel { Some(w) => format!("{w}/{tok}"), None => tok.clone() }));
                let Some(rel) = rel else { return };
                let mut dir = Path::new(&rel).parent();
                while let Some(d) = dir {
                    let key = d.to_string_lossy().replace('\\', "/");
                    let is_pkg = *has_pkg.entry(key.clone()).or_insert_with(|| {
                        let m = if key.is_empty() { root.join("Cargo.toml") } else { root.join(&key).join("Cargo.toml") };
                        fs::read_to_string(m).is_ok_and(|s| s.contains("[package]") || s.contains("package."))
                    });
                    if is_pkg {
                        let entry = map.entry(pkg.clone()).or_default();
                        if !entry.iter().any(|x| x == &key) { entry.push(key); }
                        break;
                    }
                    dir = d.parent();
                }
            });
        }
    }
    map
}

fn fingerprint_json_hits(
    val: &Value, root: &Path, new_prefix: &str, old_prefix: Option<&str>, bases: &[String], unbumpable: &[String],
) -> Option<String> {
    for item in val.get("local")?.as_array()? {
        if item.get("Precalculated").and_then(Value::as_str).is_some_and(|s| s.contains("s (")) {
            return Some(unbumpable[0].clone());
        }
        let Some(paths) = item.get("RerunIfChanged").and_then(|r| r.get("paths")).and_then(Value::as_array) else { continue };
        for p in paths.iter().filter_map(Value::as_str) {
            if p.is_empty() || p == "." { return Some(unbumpable[0].clone()); }
            if !p.starts_with('/') && !bases.is_empty() {
                for b in bases { if let Some(u) = dep_matches_unbumpable(p, root, new_prefix, old_prefix, Some(b), unbumpable, false) { return Some(u.to_owned()); } }
                continue;
            }
            if let Some(u) = dep_matches_unbumpable(p, root, new_prefix, old_prefix, None, unbumpable, true) { return Some(u.to_owned()); }
            if !p.starts_with('/') {
                for u in unbumpable {
                    let mut anc = u.as_str();
                    while let Some((dir, _)) = anc.rsplit_once('/') {
                        if let Some(hit) = symlink_chain_hits(root, &format!("{dir}/{p}"), unbumpable) { return Some(hit.to_owned()); }
                        anc = dir;
                    }
                }
            }
        }
    }
    None
}

/// Cargo binary dep-info entry kind (`EncodedDepInfo::serialize` format 1).
#[derive(Clone, Copy, PartialEq, Eq)]
enum BinDepKind { Package, Target, Absolute, Workspace }

fn parse_cargo_binary_dep(data: &[u8]) -> Option<Vec<(BinDepKind, std::ops::Range<usize>)>> {
    let mut at = 0usize;
    let take = |at: &mut usize, n: usize| -> Option<std::ops::Range<usize>> {
        let end = at.checked_add(n).filter(|&e| e <= data.len())?;
        let r = *at..end; *at = end; Some(r)
    };
    let u8_ = |at: &mut usize| take(at, 1).map(|r| data[r.start]);
    let u32_ = |at: &mut usize| take(at, 4).and_then(|r| Some(u32::from_le_bytes(data[r].try_into().ok()?) as usize));
    let flag = |at: &mut usize| match u8_(at)? { 0 => Some(false), 1 => Some(true), _ => None };
    let bytes = |at: &mut usize| { let n = u32_(at)?; take(at, n) };
    if (u32_(&mut at)?, u8_(&mut at)?, u8_(&mut at)?) != (1, 0xff, 1) { return None; }
    let mut out = Vec::new();
    for _ in 0..u32_(&mut at)? {
        let kind = u8_(&mut at)?;
        let path = bytes(&mut at)?;
        if flag(&mut at)? { take(&mut at, 8)?; let c = bytes(&mut at)?; std::str::from_utf8(&data[c]).ok()?; }
        let abs = data[path.clone()].starts_with(b"/");
        let k = match (kind, abs) {
            (0, false) => BinDepKind::Package,
            (1, false) => BinDepKind::Target,
            (1, true) => BinDepKind::Absolute,
            (2, false) => BinDepKind::Workspace,
            _ => return None,
        };
        out.push((k, path));
    }
    for _ in 0..u32_(&mut at)? {
        let k = bytes(&mut at)?; std::str::from_utf8(&data[k]).ok()?;
        if flag(&mut at)? { let v = bytes(&mut at)?; std::str::from_utf8(&data[v]).ok()?; }
    }
    (at == data.len()).then_some(out)
}

fn relocate_cargo_binary_dep(path: &Path, old: &str, new: &str, baseline: i64) -> Result<Result<bool, String>> {
    let orig_mtime = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?.modified().ok();
    let data = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    if !data.windows(old.len()).any(|w| w == old.as_bytes()) { return Ok(Ok(false)); }
    let Some(entries) = parse_cargo_binary_dep(&data) else {
        return Ok(Err("unsupported Cargo binary dep-info format".into()));
    };
    let mut out = Vec::with_capacity(data.len());
    let (mut cursor, mut changed) = (0usize, false);
    for (kind, range) in entries {
        if kind == BinDepKind::Absolute
            && let Ok(s) = std::str::from_utf8(&data[range.clone()])
            && let Some(rest) = s.strip_prefix(old)
            && (rest.is_empty() || rest.starts_with('/'))
        {
            let replaced = format!("{new}{rest}");
            out.extend_from_slice(&data[cursor..range.start - 4]);
            out.extend_from_slice(&(replaced.len() as u32).to_le_bytes());
            out.extend_from_slice(replaced.as_bytes());
            cursor = range.end;
            changed = true;
        }
    }
    if !changed { return Ok(Ok(false)); }
    out.extend_from_slice(&data[cursor..]);
    Ok(Ok(write_relocated(path, &out, orig_mtime, baseline)?))
}

fn cargo_binary_dep_hits<'a>(
    data: &[u8], root: &Path, new_prefix: &str, old_prefix: Option<&str>, ws_rel: Option<&str>, bases: &[String], unbumpable: &'a [String],
) -> Result<Option<&'a str>> {
    let entries = parse_cargo_binary_dep(data).ok_or_else(|| anyhow::anyhow!("unsupported Cargo binary dep-info"))?;
    for (kind, range) in entries {
        if kind == BinDepKind::Target { continue; }
        let p = std::str::from_utf8(&data[range])?;
        if kind == BinDepKind::Package && !bases.is_empty() {
            for b in bases { if let Some(u) = dep_matches_unbumpable(p, root, new_prefix, old_prefix, Some(b), unbumpable, false) { return Ok(Some(u)); } }
        } else if let Some(u) = dep_matches_unbumpable(p, root, new_prefix, old_prefix, ws_rel, unbumpable, kind == BinDepKind::Package) {
            return Ok(Some(u));
        }
    }
    Ok(None)
}

fn sweep_cargo_profile_dir(profile_dir: &Path, origin_baseline: Option<SystemTime>, report: &mut SweepReport) -> Result<()> {
    let fp_root = profile_dir.join(".fingerprint");
    if !fp_root.is_dir() { return Ok(()); }

    let mut by_unit: BTreeMap<(String, String), Vec<FingerprintUnit>> = BTreeMap::new();
    let (mut live_hashes, mut evicted_hashes, mut newest_live_mtime) = (HashSet::new(), HashSet::new(), UNIX_EPOCH);

    for entry in fs::read_dir(&fp_root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let dir_path = entry.path();
        let dir_name = entry.file_name().to_string_lossy().to_string();
        let Some((crate_name_s, hash_s)) = split_cargo_unit_hash(&dir_name) else { continue; };
        let (mut json_markers, mut max_file_mtime, mut entry_count) = (Vec::new(), None::<SystemTime>, 0usize);
        for sub in fs::read_dir(&dir_path)? {
            let sub = sub?;
            entry_count += 1;
            let sname = sub.file_name().to_string_lossy().to_string();
            if sname.ends_with(".json") { json_markers.push(sname); }
            if let Ok(m) = sub.metadata().and_then(|m| m.modified()) {
                max_file_mtime = Some(max_file_mtime.map_or(m, |cur| cur.max(m)));
            }
        }
        if entry_count == 0 {
            if remove_dir_accounting(&dir_path, report) { evicted_hashes.insert(hash_s.to_owned()); }
            continue;
        }
        let max_mtime = max_file_mtime.unwrap_or_else(|| fs::metadata(&dir_path).and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH));
        json_markers.sort();
        let key = (crate_name_s.to_owned(), json_markers.join(","));
        let hash = hash_s.to_owned();
        by_unit.entry(key).or_default().push(FingerprintUnit { dir_path, dir_name, hash, mtime: max_mtime });
    }

    let build_dir = profile_dir.join("build");
    for mut units in by_unit.into_values() {
        units.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| b.dir_name.cmp(&a.dir_name)));
        let Some(newest) = units.first() else { continue; };
        let group_cutoff = newest.mtime.checked_sub(CARGO_SWEEP_LIVE_WINDOW);
        for (idx, unit) in units.into_iter().enumerate() {
            if is_live_unit(idx, unit.mtime, origin_baseline, group_cutoff) {
                live_hashes.insert(unit.hash);
                newest_live_mtime = newest_live_mtime.max(unit.mtime);
            } else if remove_dir_accounting(&unit.dir_path, report) {
                evicted_hashes.insert(unit.hash);
                let matching_build = build_dir.join(&unit.dir_name);
                if matching_build.is_dir() { remove_dir_accounting(&matching_build, report); }
            }
        }
    }

    // Sweep stale/orphaned artifacts in `<profile>/deps/`.
    let deps_dir = profile_dir.join("deps");
    let orphan_cutoff = newest_live_mtime.checked_sub(CARGO_SWEEP_LIVE_WINDOW);
    if deps_dir.is_dir() && !live_hashes.is_empty() {
        for entry in fs::read_dir(&deps_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() { continue; }
            let fname = entry.file_name().to_string_lossy().to_string();
            let Some(hash) = extract_cargo_artifact_hash(&fname) else { continue; };
            if live_hashes.contains(hash) { continue; }
            let Ok(meta) = entry.metadata() else { continue; };
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            if evicted_hashes.contains(hash) || orphan_cutoff.is_some_and(|c| mtime < c) {
                remove_file_accounting(&entry.path(), meta.len(), report);
            }
        }
    }

    sweep_cargo_incremental_dir(profile_dir, origin_baseline, report)
}

/// Sweep `target/<profile>/incremental/`: remove interrupted `s-*-working` dirs, keep only
/// the newest finalized `s-*` session (and matching `.lock`) per `<crate>-<hash>/`, drop
/// empty dirs, and evict stale crate dirs older than `CARGO_SWEEP_LIVE_WINDOW`.
fn sweep_cargo_incremental_dir(profile_dir: &Path, origin_baseline: Option<SystemTime>, report: &mut SweepReport) -> Result<()> {
    let inc_root = profile_dir.join("incremental");
    if !inc_root.is_dir() { return Ok(()); }
    let mut by_crate: BTreeMap<String, Vec<(PathBuf, String, SystemTime)>> = BTreeMap::new();

    for entry in fs::read_dir(&inc_root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let crate_dir = entry.path();
        let dir_name = entry.file_name().to_string_lossy().to_string();
        let (mut sessions, mut locks, mut has_other) = (Vec::new(), Vec::new(), false);
        for child in fs::read_dir(&crate_dir)? {
            let child = child?;
            let (child_path, ft, cname) = (child.path(), child.file_type()?, child.file_name().to_string_lossy().to_string());
            if ft.is_dir() && cname.starts_with("s-") {
                if cname.ends_with("-working") { remove_dir_accounting(&child_path, report); continue; }
                let m = max_dir_entry_mtime(&child_path);
                sessions.push((child_path, cname, m));
            } else if ft.is_file() && cname.ends_with(".lock") {
                locks.push((child_path, cname, child.metadata().map(|m| m.len()).unwrap_or(0)));
            } else {
                has_other = true;
            }
        }
        if sessions.is_empty() {
            for (p, _, len) in locks { remove_file_accounting(&p, len, report); }
            if !has_other { let _ = fs::remove_dir(&crate_dir); }
            continue;
        }
        sessions.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)));
        let (newest_name, newest_mtime) = (sessions[0].1.clone(), sessions[0].2);
        for (stale_path, _, _) in sessions.into_iter().skip(1) { remove_dir_accounting(&stale_path, report); }
        let mut keep_locks = HashSet::from([format!("{newest_name}.lock")]);
        if newest_name.matches('-').count() >= 3 && let Some((prefix, _)) = newest_name.rsplit_once('-') {
            keep_locks.insert(format!("{prefix}.lock"));
        }
        for (p, name, len) in locks {
            if !keep_locks.contains(&name) { remove_file_accounting(&p, len, report); }
        }
        if let Some(crate_name) = split_rustc_incremental_crate(&dir_name) {
            by_crate.entry(crate_name.to_owned()).or_default().push((crate_dir, dir_name, newest_mtime));
        }
    }

    for mut dirs in by_crate.into_values() {
        dirs.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)));
        let Some(newest) = dirs.first() else { continue; };
        let group_cutoff = newest.2.checked_sub(CARGO_SWEEP_LIVE_WINDOW);
        for (idx, (dir_path, _, mtime)) in dirs.into_iter().enumerate() {
            if !is_live_unit(idx, mtime, origin_baseline, group_cutoff) { remove_dir_accounting(&dir_path, report); }
        }
    }
    Ok(())
}

fn max_dir_entry_mtime(dir: &Path) -> SystemTime {
    let mut best = fs::metadata(dir).and_then(|m| m.modified()).ok();
    if let Ok(entries) = fs::read_dir(dir) {
        for m in entries.flatten().filter_map(|e| e.metadata().and_then(|m| m.modified()).ok()) {
            best = Some(best.map_or(m, |cur| cur.max(m)));
        }
    }
    best.unwrap_or(UNIX_EPOCH)
}

fn split_rustc_incremental_crate(name: &str) -> Option<&str> {
    let (crate_name, hash) = name.rsplit_once('-')?;
    (!crate_name.is_empty() && (8..=20).contains(&hash.len())
        && hash.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())).then_some(crate_name)
}

fn extract_cargo_artifact_hash(file_name: &str) -> Option<&str> {
    split_cargo_unit_hash(file_name.split('.').next()?).map(|(_, h)| h)
}

