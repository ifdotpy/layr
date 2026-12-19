//! Cargo build-cache relocation adapter.

mod bin_dep;
#[cfg(test)]
mod cargo_tests;

use bin_dep::{cargo_binary_dep_hits, relocate_cargo_binary_dep};

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

pub use super::clamp_baseline_mtime;

use super::{
    normalize_prefix,
    unknown_toolchain, workspace_version, CacheAdapter,
    MtimeUnavailable, RelocateContext, RelocateReport, CACHE_META_FILE,
};
use crate::cache_common::{dep_matches_unbumpable, find_makefile_rule_colon, symlink_chain_hits, tokenize_makefile_prereqs};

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
    if counts.len() <= 3 {
        return counts.iter().map(|(input, &n)| {
            let noun = if n == 1 { "unit" } else { "units" };
            format!("invalidated {n} {noun} ({input})")
        }).collect();
    }
    let total: usize = counts.values().sum();
    let sample: Vec<&str> = counts.keys().take(3).map(String::as_str).collect();
    vec![format!("invalidated {total} units ({}, +{} more)", sample.join(", "), counts.len() - 3)]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CargoFileKind {
    DepInfo,
    FingerprintJson,
    RootOutput,
    StaleBuildCache,
    Timestamp,
    Artifact,
    /// A directory or a link: only its time counts, the target's for a link.
    Entry,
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

        let old_prefix = ctx.old_root.as_deref().map(normalize_prefix);
        let new_prefix = normalize_prefix(&ctx.new_root);
        let old_rewrite = old_prefix.as_deref().filter(|old| !old.is_empty() && *old != new_prefix);

        let mut work: Vec<(PathBuf, CargoFileKind)> = Vec::new();
        collect_cargo_metadata_files(&ctx.cache_dir, CargoWalk::default(), &mut work)?;

        let (rewritten, checked) = (AtomicUsize::new(0), AtomicUsize::new(0));
        // Sources go no later than the oldest output second, so every output keeps its time and
        // the order Cargo compared at build time.
        let oldest = std::sync::atomic::AtomicI64::new(clamp_baseline_mtime(ctx.baseline_mtime));
        let broken = std::sync::Mutex::new(Vec::new());

        work.par_iter().try_for_each(|(path, kind)| -> Result<()> {
            if *kind != CargoFileKind::Entry { checked.fetch_add(1, Ordering::Relaxed); }
            oldest.fetch_min(super::output_secs(path)?, Ordering::Relaxed);
            match kind {
                CargoFileKind::DepInfo => {
                    match relocate_dep_info_file(path, old_rewrite, &new_prefix)? {
                        Ok(true) => { rewritten.fetch_add(1, Ordering::Relaxed); }
                        Ok(false) => {}
                        Err(problem) => broken.lock().unwrap_or_else(|e| e.into_inner()).push((path.clone(), *kind, problem)),
                    }
                }
                CargoFileKind::FingerprintJson => {
                    if relocate_fingerprint_json(path, old_rewrite, &new_prefix)? {
                        rewritten.fetch_add(1, Ordering::Relaxed);
                    }
                }
                CargoFileKind::RootOutput => {
                    if relocate_plain_path_file(path, old_rewrite, &new_prefix)? {
                        rewritten.fetch_add(1, Ordering::Relaxed);
                    }
                }
                CargoFileKind::StaleBuildCache => {
                    let removed = old_rewrite.is_some_and(|old| {
                        fs::read_to_string(path).ok().is_some_and(|t| t.contains(old) && fs::remove_file(path).is_ok())
                    });
                    if removed { rewritten.fetch_add(1, Ordering::Relaxed); }
                }
                CargoFileKind::Timestamp => {
                    if let Some(old) = old_rewrite && path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("dep-")) {
                        match relocate_cargo_binary_dep(path, old, &new_prefix)? {
                            Ok(true) => { rewritten.fetch_add(1, Ordering::Relaxed); }
                            Ok(false) => {}
                            Err(problem) => broken.lock().unwrap_or_else(|e| e.into_inner()).push((path.clone(), *kind, problem)),
                        }
                    }
                }
                CargoFileKind::Artifact | CargoFileKind::Entry => {}
            }
            Ok(())
        })?;

        let mut warnings = Vec::new();
        let mut broken = broken.into_inner().unwrap_or_else(|e| e.into_inner());
        broken.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
        let mut invalidated = HashSet::new();
        let mut corrupt_details = Vec::new();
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
                    let name = remove_cargo_unit(&ctx.cache_dir, &unit, &mut invalidated)?;
                    corrupt_details.push(format!("invalidated cargo unit {name}: {problem} in {file}"));
                }
            }
        }
        if corrupt_details.len() <= 3 {
            warnings.extend(corrupt_details);
        } else {
            let first = corrupt_details[0].split_once(": ").map(|(_, d)| d).unwrap_or(&corrupt_details[0]);
            warnings.push(format!("invalidated {} units (corrupted Cargo dep-info, e.g. {first})", invalidated.len()));
        }

        let mut notes = Vec::new();
        if let Some(old) = old_rewrite { notes.push(format!("relocated cargo metadata {old} -> {new_prefix}")); }
        let baseline = oldest.into_inner();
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
        let ws_rel = cargo_workspace_rel(&ctx.new_root, &ctx.cache_rel_path);
        let mut work = Vec::new();
        collect_cargo_metadata_files(&ctx.cache_dir, CargoWalk::default(), &mut work)?;
        let pkg_dirs = collect_cargo_pkg_dirs(&ctx.new_root, ws_rel.as_deref(), &work, &new_prefix, old_prefix.as_deref());
        let mut checked_deps = 0usize;
        let mut hits: Vec<(Vec<PathBuf>, String, String, bool)> = Vec::new();
        for (path, kind) in &work {
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let unit_pkg = unit_pkg_from_fingerprint(path);
            let pkg_scope = unit_pkg.as_deref().and_then(|p| pkg_dirs.get(p)).map(Vec::as_slice);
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
                    if let Some(u) = fingerprint_json_hits(&val, &ctx.new_root, &new_prefix, old_prefix.as_deref(), pkg_scope, &all_links) {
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
                    let hit = match cargo_binary_dep_hits(&raw, &ctx.new_root, &new_prefix, old_prefix.as_deref(), ws_rel.as_deref(), pkg_scope, &all_links) {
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
    /// Below the cache root.
    nested: bool,
}

impl CargoWalk {
    fn enter(self, parent: &Path, name: &str) -> Self {
        let mut next = Self { nested: true, ..self };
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
            // A dangling link has no time a build tool reads.
            if path.exists() { out.push((path, CargoFileKind::Entry)); }
            continue;
        }
        let fname = entry.file_name().to_string_lossy().to_string();
        // Only the root's sidecar is metadata; a nested file of that name is an output.
        if fname == CACHE_META_FILE && !walk.nested {
            continue;
        }
        if ft.is_dir() {
            // Support both classic Cargo `.fingerprint/` / `build/<crate>-<hash>/`
            // and Cargo 1.100 `build/<crate>/<hash>/fingerprint/` / `run/`.
            collect_cargo_metadata_files(&path, walk.enter(dir, &fname), out)?;
            out.push((path, CargoFileKind::Entry));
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

fn read_with_mtime(path: &Path) -> Result<(Vec<u8>, SystemTime)> {
    let orig_mtime = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?.modified()?;
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok((bytes, orig_mtime))
}

/// Rewrite `path` in place and give it back its time, so Cargo compares it as before.
fn write_relocated(path: &Path, bytes: &[u8], orig_mtime: SystemTime) -> Result<bool> {
    fs::write(path, bytes).with_context(|| format!("write {}", path.display()))?;
    layr_objects::fsutil::set_mtime(&fs::File::open(path)?, orig_mtime).with_context(|| format!("set mtime of {}", path.display()))?;
    Ok(true)
}

fn relocate_plain_path_file(path: &Path, old_prefix: Option<&str>, new_prefix: &str) -> Result<bool> {
    let (bytes, orig_mtime) = read_with_mtime(path)?;
    let (Ok(text), Some(old)) = (std::str::from_utf8(&bytes), old_prefix) else { return Ok(false) };
    if !text.contains(old) { return Ok(false); }
    write_relocated(path, text.replace(old, new_prefix).as_bytes(), orig_mtime)
}

fn relocate_dep_info_file(path: &Path, old_prefix: Option<&str>, new_prefix: &str) -> Result<Result<bool, String>> {
    let (bytes, orig_mtime) = read_with_mtime(path)?;
    if bytes.contains(&0) { return Ok(Err("corrupted Cargo dep-info (NUL byte)".into())); }
    let Ok(text) = std::str::from_utf8(&bytes) else { return Ok(Err("corrupted Cargo dep-info (invalid UTF-8)".into())); };
    if text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).is_some_and(|l| !l.contains(':')) {
        return Ok(Err("corrupted Cargo dep-info (missing ':' separator)".into()));
    }
    let Some(old) = old_prefix else { return Ok(Ok(false)); };
    let (old_esc, new_esc) = (old.replace(' ', "\\ "), new_prefix.replace(' ', "\\ "));
    let updated = if old_esc != old { text.replace(&old_esc, &new_esc) } else { text.to_owned() }.replace(old, new_prefix);
    if updated == text { return Ok(Ok(false)); }
    Ok(Ok(write_relocated(path, updated.as_bytes(), orig_mtime)?))
}

fn relocate_fingerprint_json(path: &Path, old_prefix: Option<&str>, new_prefix: &str) -> Result<bool> {
    let (bytes, orig_mtime) = read_with_mtime(path)?;
    let mut val: Value = serde_json::from_slice(&bytes).with_context(|| format!("corrupted Cargo fingerprint JSON in {}", path.display()))?;
    let Some(old) = old_prefix else { return Ok(false); };
    if !rewrite_json_strings(&mut val, old, new_prefix) { return Ok(false); }
    write_relocated(path, &serde_json::to_vec(&val)?, orig_mtime)
}

fn rewrite_json_strings(val: &mut Value, old: &str, new: &str) -> bool {
    match val {
        Value::String(s) if s.contains(old) => { *s = s.replace(old, new); true }
        Value::Array(items) => items.iter_mut().fold(false, |acc, v| acc | rewrite_json_strings(v, old, new)),
        Value::Object(map) => map.values_mut().fold(false, |acc, v| acc | rewrite_json_strings(v, old, new)),
        _ => false,
    }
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
    let Some(rel) = layr_objects::fsutil::normalize_rel_path(&base, true) else { return false; };
    dep_info_hits(text, root, new_prefix, old_prefix, ws_rel, &[rel]).is_some()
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
    let (mut saw_ws, mut saw_ext) = (HashSet::<String>::new(), HashSet::<String>::new());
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
                let is_abs = tok.starts_with('/') || (tok.len() >= 3 && tok.as_bytes()[0].is_ascii_alphabetic() && tok.as_bytes()[1] == b':');
                let rel = tok.strip_prefix(new_prefix).and_then(|r| r.strip_prefix('/')).map(str::to_owned)
                    .or_else(|| old_prefix.and_then(|o| tok.strip_prefix(o)).and_then(|r| r.strip_prefix('/')).map(str::to_owned))
                    .or_else(|| (!is_abs).then(|| match ws_rel { Some(w) => format!("{w}/{tok}"), None => tok.clone() }));
                let Some(rel) = rel else {
                    if is_abs { saw_ext.insert(pkg.clone()); }
                    return;
                };
                saw_ws.insert(pkg.clone());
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
    for pkg in saw_ext {
        if !saw_ws.contains(&pkg) { map.entry(pkg).or_default(); }
    }
    map
}

fn fingerprint_json_hits(
    val: &Value, root: &Path, new_prefix: &str, old_prefix: Option<&str>, pkg_scope: Option<&[String]>, unbumpable: &[String],
) -> Option<String> {
    for item in val.get("local")?.as_array()? {
        if item.get("Precalculated").and_then(Value::as_str).is_some_and(|s| s.contains("s (")) {
            match pkg_scope {
                Some([]) => continue,
                Some(bases) => {
                    for b in bases {
                        if let Some(u) = dep_matches_unbumpable(".", root, new_prefix, old_prefix, Some(b), unbumpable, false) {
                            return Some(u.to_owned());
                        }
                    }
                    continue;
                }
                None => return Some(unbumpable[0].clone()),
            }
        }
        let Some(paths) = item.get("RerunIfChanged").and_then(|r| r.get("paths")).and_then(Value::as_array) else { continue };
        for p in paths.iter().filter_map(Value::as_str) {
            let rel_p = !p.starts_with('/') && !(p.len() >= 3 && p.as_bytes()[0].is_ascii_alphabetic() && p.as_bytes()[1] == b':');
            match pkg_scope {
                Some([]) if rel_p && !p.split(['/', '\\']).any(|s| s == "..") => continue,
                Some(bases) if !bases.is_empty() && rel_p => {
                    let q = if p.is_empty() { "." } else { p };
                    for b in bases {
                        if let Some(u) = dep_matches_unbumpable(q, root, new_prefix, old_prefix, Some(b), unbumpable, false) {
                            return Some(u.to_owned());
                        }
                    }
                    continue;
                }
                None if p.is_empty() || p == "." => return Some(unbumpable[0].clone()),
                _ => {}
            }
            if let Some(u) = dep_matches_unbumpable(p, root, new_prefix, old_prefix, None, unbumpable, true) { return Some(u.to_owned()); }
            if rel_p {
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

// Cargo binary dep-info helpers live in `bin_dep.rs`.

