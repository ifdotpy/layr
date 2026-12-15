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

use super::{
    dir_disk_usage, normalize_prefix, set_clean_mtime, workspace_version, CacheAdapter,
    CacheOriginMeta, RelocateContext, RelocateReport, SweepReport, CACHE_META_FILE,
};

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

pub(crate) fn clamp_file_mtime_to_baseline(path: &Path, baseline_mtime: i64, force: bool) -> Result<()> {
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

