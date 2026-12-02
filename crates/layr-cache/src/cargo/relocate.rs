//! The cargo units that name the place where they were built. A cache folder that a new line takes, or that a
//! merge brings, was built at another path. Cargo sees most of such a move itself: its fingerprints name the
//! sources relative to the package and to the target folder. It does not see a path that rustc compiled in: the
//! value of `env!("CARGO_BIN_EXE_<bin>")` or `env!("CARGO_MANIFEST_DIR")`, or a source out of the target folder
//! that the dep-info names by its absolute path. Such a unit stays fresh at the new place and names the old one:
//! a test runs the binary of the other line, or fails when that line is gone.
//! `relocate` removes the fingerprints of these units, so the next build makes them again. The other units stay.
//! A unit whose only old paths are sources out of its package (`include_str!("../../other/x.json")`, a workspace
//! `Cargo.toml`) that the new place has with the same bytes is moved instead: its dep-info names the new place, and
//! cargo checks the new files from then on. Cargo's binary dep-info is internal: it is rewritten only in the one
//! format that `file_fields` reads; a unit in any other format is made stale.

use super::layout::Layout;
use anyhow::{Context, Result};
use layr_adapter::{Cause, Problem, Relocated};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

/// Makes stale the units of the cargo `target` folder that name the place where they were built, when the folder
/// is used at `at` from now on, and moves the units whose old sources the new place has. Returns the number of units
/// moved (rewritten) and made stale; a unit with one dep-info that moves and one that does not is stale; and a note
/// when the units were built from a registry source folder that this machine does not have (`registry_note`).
pub fn relocate(target: &Path, at: &Path) -> Result<Relocated> {
    let (profiles, refused, links) = profiles(target)?;
    let copy = fs::canonicalize(target)?;
    if let Some(reason) = refused {
        anyhow::bail!(reason);
    }
    // A cargo whose layout this code does not know: its units cannot be checked, so none may be reused.
    anyhow::ensure!(!profiles.is_empty(), "no cargo profile folder that layr knows in {}", target.display());
    // The build script runs of every profile: their OUT_DIR and package.
    let mut runs: Vec<(PathBuf, String)> = Vec::new();
    for p in &profiles {
        runs.extend(Layout::units(p)?.into_iter().filter_map(|u| Some((run_out(p, &u)?, u.name))));
    }
    // The run whose output holds a path of the copy, relative to the target folder (`out/a b` of two paths: none).
    let run_of = |rel: &Path| {
        let path = target.join(rel);
        runs.iter().find(|(out, _)| path.starts_with(out) && path.symlink_metadata().is_ok())
    };
    // Whether the run of `package` holds `rel` and left no byte of the old place `old` in its output (`place`). Each
    // output is read once per old place.
    let scanned = RefCell::new(BTreeMap::new());
    let clean = |rel: &Path, package: &str, old: &Path| {
        let Some((out, _)) = run_of(rel).filter(|(_, run)| run == package) else { return false };
        *scanned.borrow_mut().entry((out, old.to_path_buf())).or_insert_with(|| free_of(out, old).unwrap_or(false))
    };
    let mut stale = 0;
    let (mut moved, mut built_again) = (Vec::new(), BTreeSet::new());
    let mut registry = None;
    for profile in &profiles {
        let rel = profile.strip_prefix(target).context("a profile out of the target folder")?;
        let at_profile = at.join(rel);
        let dirs = Layout::dep_info_dirs(profile)
            .with_context(|| format!("a dep-info folder in {} is a link or no folder", profile.display()))?;
        let units = Layout::units(profile)?;
        // A unit folder without its fingerprint is a unit that a relocation made stale (its output stays); one that
        // holds anything else has its fingerprint under a name that this code does not know.
        for unit in units.iter().filter(|u| u.layout == Layout::UnitDirectories && !u.fingerprint.exists()) {
            for entry in fs::read_dir(&unit.directory)? {
                let name = entry?.file_name();
                anyhow::ensure!(
                    name == "out" || name == "run",
                    "{} holds {name:?}, a unit file that layr does not know",
                    unit.directory.display()
                );
            }
        }
        // Per unit hash: its package and fingerprint folders.
        let mut fingerprints: BTreeMap<&str, (&str, Vec<PathBuf>)> = BTreeMap::new();
        for unit in &units {
            fingerprints.entry(&unit.hash).or_insert((&unit.name, Vec::new())).1.push(unit.fingerprint.clone());
        }
        // A hash with two fingerprints (one in each layout): its dep-info cannot tell which one it belongs to.
        let ambiguous: Vec<&str> = fingerprints.iter().filter(|(_, (_, paths))| paths.len() > 1).map(|(hash, _)| *hash).collect();
        for hash in ambiguous {
            stale += fingerprints.remove(hash).map_or(Ok(0), |(_, paths)| remove_fingerprints(&paths))?;
        }
        let mut seen = BTreeSet::new();
        for (dir, owner) in dirs {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = entry.file_name();
                let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".d")) else { continue };
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let hash = owner.as_deref().or_else(|| stem.rsplit_once('-').map(|(_, hash)| hash));
                let Some((hash, (package, paths))) = hash.and_then(|hash| fingerprints.get_key_value(hash)) else { continue };
                seen.insert(*hash);
                let d = entry.path();
                let artifact = d.strip_prefix(profile)?;
                let place = match fs::read(&d).ok().and_then(|b| String::from_utf8(b).ok()) {
                    Some(text) => {
                        registry = registry.or_else(|| registry_root(&text));
                        let encoded = unit_dep_files(paths)?;
                        place(&text, &d, &encoded, package, artifact, rel, &at_profile, &copy, &clean)
                    }
                    None => Place::Stale,
                };
                match place {
                    Place::Here => {}
                    Place::Moved(updates) => {
                        for (file, bytes) in updates {
                            rewrite(&file, bytes)?;
                        }
                        moved.push(paths.clone());
                    }
                    Place::Stale => stale += remove_fingerprints(paths)?,
                    // The runs build again, and their packages and this one with them (cargo builds what depends on
                    // them). A run that this copy does not hold cannot: the target is refused.
                    Place::Generated(paths) => {
                        built_again.insert(package.to_string());
                        for rel in paths {
                            let Some((_, run)) = run_of(&rel) else {
                                let why = format!("{} reads {}, output of no build script run here", d.display(), rel.display());
                                return Err(Problem::new(Cause::CargoForeignGeneratedOutput, why).into());
                            };
                            built_again.insert(run.clone());
                        }
                    }
                }
            }
        }
        // A unit that rustc built but whose dep-info is gone cannot say where it was built.
        for (hash, (_, paths)) in &fingerprints {
            if !seen.contains(hash) && !unit_dep_files(paths)?.is_empty() {
                stale += remove_fingerprints(paths)?;
            }
        }
    }
    for profile in &profiles {
        for unit in Layout::units(profile)?.iter().filter(|u| built_again.contains(&u.name)) {
            stale += remove_fingerprints(std::slice::from_ref(&unit.fingerprint))?;
            // A script that only writes what is missing makes it again. A link there that leads out of it keeps what
            // the run made at the old place: the target is refused.
            if let Some(out) = run_out(profile, unit) {
                let real = fs::canonicalize(&out)?;
                if let Some(link) =
                    links.iter().find(|l| l.starts_with(&out) && !fs::canonicalize(l).is_ok_and(|r| r.starts_with(&real)))
                {
                    let why = format!("{} leads out of the output of its build script run", link.display());
                    return Err(Problem::new(Cause::CargoForeignGeneratedOutput, why).into());
                }
                fs::remove_dir_all(&out).with_context(|| format!("remove {}", out.display()))?;
            }
        }
    }
    let rewritten = moved.iter().filter(|paths| paths.iter().any(|p| p.is_dir())).count();
    let note = registry.filter(|root| !root.is_dir()).map(|root| registry_note(&root));
    Ok(Relocated { rewritten, stale, note })
}

/// The `OUT_DIR` of `unit` of `profile` when it is a build script run: `build/<package>/<hash>/out` next to its `run`
/// folder, or `build/<package>-<hash>/out`.
fn run_out(profile: &Path, unit: &super::layout::Unit) -> Option<PathBuf> {
    let dir = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.is_dir());
    let out = match unit.layout {
        Layout::UnitDirectories => dir(&unit.directory.join("run")).then(|| unit.directory.join("out"))?,
        Layout::Legacy => profile.join("build").join(format!("{}-{}", unit.name, unit.hash)).join("out"),
    };
    dir(&out).then_some(out)
}

/// Whether `path` is in a package folder of Cargo Home, as cargo documents its layout: `<home>/registry/src/<index>/
/// <package>/...` or `<home>/git/checkouts/<repository>/<revision>/...`.
fn in_cargo_home(path: &Path) -> bool {
    let parts: Vec<_> = path.components().map(|c| c.as_os_str()).collect();
    parts.windows(5).any(|w| [["registry", "src"], ["git", "checkouts"]].iter().any(|[a, b]| w[0] == *a && w[1] == *b))
}

/// Whether the files below `out` (a run's output) hold no byte string of `old` and `out` holds only folders and files
/// (a link may lead elsewhere here).
fn free_of(out: &Path, old: &Path) -> std::io::Result<bool> {
    let finder = memchr::memmem::Finder::new(old.as_os_str().as_bytes());
    let (mut todo, mut bytes) = (vec![out.to_path_buf()], Vec::new());
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(dir)? {
            let (entry, kind) = entry.and_then(|e| Ok((e.path(), e.file_type()?)))?;
            if kind.is_dir() {
                todo.push(entry);
                continue;
            }
            if !kind.is_file() {
                return Ok(false);
            }
            bytes.clear();
            std::io::Read::read_to_end(&mut fs::File::open(entry)?, &mut bytes)?;
            if finder.find(&bytes).is_some() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// The registry source folder (`<CARGO_HOME>/registry/src`) that the first rule of a unit's dep-info `text` names.
fn registry_root(text: &str) -> Option<PathBuf> {
    const MARK: &str = "/registry/src/";
    let (_, list) = text.lines().next()?.split_once(": ")?;
    let path = paths(list).find(|p| p.contains(MARK))?;
    Some(PathBuf::from(&path[..path.find(MARK)? + MARK.len() - 1]))
}

/// Cargo keeps the absolute path of a registry source in the unit's fingerprint, so with another CARGO_HOME every
/// registry crate builds again.
fn registry_note(old: &Path) -> String {
    format!(
        "built with the cargo registry at {}, which this machine does not have: cargo builds every registry crate \
         again. Use one CARGO_HOME path on every machine (docs/cache-overlays.md)",
        old.display()
    )
}

/// Cargo's unit folders in a profile folder. Build scripts make file links there (generated sources), which
/// `relocate` checks unit by unit; a folder link there fails it.
const UNIT_PARTS: [&str; 4] = [".fingerprint", "build", "deps", "incremental"];

/// The profile folders below `target`, at any depth: the folders with units (`debug`, `release`, a custom profile,
/// below a target triple, or in a target folder of its own: `retest`, a sweep `target_dir`, even one in a profile
/// such as `debug/examples/checks`), and why the units cannot be checked in place, if they cannot:
/// - A folder link in a unit folder (or one that does not resolve) can be the way to output where the donor built: a
///   later cargo call can build through it (a sweep `target_dir`, Cargo's `build-dir`, a `--target-dir` of retest).
/// - A `deps` folder out of the unit folders with no `.fingerprint` folder next to it is cargo output in a layout that
///   this code does not know (a new cargo, or legacy units without their fingerprints, also in a profile whose other
///   units have the new layout).
///
/// A link out of the unit folders (`UNIT_PARTS`) fails the search: it can lead to a target folder where the donor
/// built (a linked `retest` or `target_dir`), whose units cannot be checked here. Links are not followed. A folder
/// that cannot be read fails the search.
fn profiles(target: &Path) -> Result<(Vec<PathBuf>, Option<String>, Vec<PathBuf>)> {
    let (mut out, mut refused, mut links) = (Vec::new(), None, Vec::new());
    // Each folder, and whether it is in a unit folder of a profile.
    let mut todo = vec![(target.to_path_buf(), false)];
    while let Some((dir, in_unit)) = todo.pop() {
        let (mut marked, mut deps, mut fingerprints, mut dirs) = (false, false, false, Vec::new());
        for entry in fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
            let entry = entry?;
            let (name, kind) = (entry.file_name(), entry.file_type()?);
            if kind.is_symlink() {
                anyhow::ensure!(in_unit, "{} is a link out of cargo's unit folders", entry.path().display());
                // A link that does not resolve here (a relative one, staged elsewhere) may lead to a folder later.
                if fs::metadata(entry.path()).map_or(true, |m| m.is_dir()) {
                    refused.get_or_insert_with(|| format!("a unit folder of {} holds a link to a folder", target.display()));
                }
                links.push(entry.path());
            }
            marked |= name == ".fingerprint" || name == "build";
            if kind.is_dir() {
                // Not a profile named `deps` (`[profile.deps]`).
                deps |= name == "deps" && !Layout::has_units(&entry.path());
                fingerprints |= name == ".fingerprint";
                dirs.push((name, entry.path()));
            }
        }
        // A folder with a `.fingerprint` or `build` folder is a profile when it has units; its unit folders are cargo's.
        let marked = marked && dir != target;
        todo.extend(dirs.into_iter().map(|(name, p)| (p, in_unit || (marked && UNIT_PARTS.iter().any(|u| name == *u)))));
        if deps && !fingerprints && !in_unit {
            refused.get_or_insert_with(|| format!("{} holds cargo output in a layout that layr does not know", dir.display()));
        }
        // Every unit folder of a candidate is read: one of an unknown shape refuses the relocation.
        if marked && (!Layout::units(&dir)?.is_empty() || Layout::has_units(&dir)) {
            out.push(dir);
        }
    }
    Ok((out, refused, links))
}

/// What a unit's dep-info says about the place where it was built.
#[derive(Debug, PartialEq)]
enum Place {
    /// It names no old place (or it was built here).
    Here,
    /// It names the old place in a way that only a new build fixes, or it cannot be read.
    Stale,
    /// It names only sources of the old place that the new place has with the same bytes: the new bytes of its text
    /// dep-info and of the binary dep-info files that name them, with the paths below the new place.
    Moved(Vec<(PathBuf, Vec<u8>)>),
    /// It read output of build script runs at the old place: these paths relative to the target folder.
    Generated(Vec<PathBuf>),
}

/// What the dep-info of a unit (its `text` file at `d` and its binary files `encoded`) says about the place where it
/// was built, when its profile folder (`rel` below the target folder, whose copy has the canonical path `copy`) is used
/// at `at_profile`.
/// A source or `env!` value in the output of a build script run of the old place is `Generated`. A compiled-in path of
/// the old place makes the unit stale: an `env!` value below the old line, or a `CARGO_BIN_EXE_<bin>` out of the
/// target folder where it was built. So does a source that rustc names by an absolute path of the old line
/// (`include_str!("/lines/a/x")` reads that file at every place). A source
/// that rustc names relative to the workspace and cargo by its absolute path (`include_str!("../../other/x.json")`)
/// moves when it is in the old workspace (the folder of the target folder), the new workspace has it with the same
/// bytes, and the old file is not newer than the unit's dep-info: cargo then checks the new file, as it would have
/// checked the old one. A source that cargo names relative to the workspace root (cargo 1.101) is checked the same way
/// and keeps its bytes. A dep-info that does not say where it was built is stale. Relocation assumes the target folder
/// belongs to the workspace rooted at its parent in each line, because Cargo's relative fingerprints can also match
/// units that another checkout wrote into that folder.
#[allow(clippy::too_many_arguments)]
fn place(
    text: &str,
    d: &Path,
    encoded: &[PathBuf],
    package: &str,
    artifact: &Path,
    rel: &Path,
    at_profile: &Path,
    copy: &Path,
    clean: &dyn Fn(&Path, &str, &Path) -> bool,
) -> Place {
    // The first rule names the dep-info file itself, at the place of the build: `<profile>/deps/<stem>.d: ...`.
    // rustc writes a target as it is, and a source with `\ ` for a space.
    let Some((rule, first_sources)) = text.lines().next().and_then(|l| l.split_once(": ")) else { return Place::Stale };
    let path = Path::new(rule);
    let up = rel.components().count();
    let built = path.ancestors().nth(artifact.components().count()).filter(|_| path.is_absolute() && path.ends_with(artifact));
    let (Some(built), Some(new_ws)) = (built, at_profile.ancestors().nth(up + 1)) else { return Place::Stale };
    let Some(old_target) = built.ancestors().nth(up) else { return Place::Stale };
    let moving = built != at_profile;
    // The sources of the first rule, read when the unit moves.
    let first: Vec<String> = if moving { paths(first_sources).collect() } else { Vec::new() };
    // The old line, as far as the two places differ: `<old line>` of `<old line>/target/debug`. Its paths make the
    // unit stale or move; only those in the old workspace can move.
    let old_root = without_common_end(built, at_profile);
    let old_ws = old_target.parent().filter(|ws| !moving || (ws.starts_with(&old_root) && old_root.parent().is_some()));
    let Some(old_ws) = old_ws else { return Place::Stale };
    // A path names the old line as written, or through `..` parts (`/lines/b/../a/x`).
    let old = |p: &Path| moving && p.is_absolute() && (p.starts_with(&old_root) || lexical(p).starts_with(&old_root));
    // A value can hold an old path in a longer text (`file:///lines/a/x`).
    let old_text = format!("{}/", old_root.display());
    // A source or `env!` value that names a file of the old target folder (`OUT_DIR`, a file there or one copied from
    // there) holds what a build script run made at the old place: `relocate` makes the runs and their packages build
    // again, and refuses the target when no run of the copy holds that file. Read first: other evidence must not hide
    // it. Paths are relative to the old target folder (a release unit can read a debug run's output); one out of
    // `build` counts where it leads in the copy (`copy`, canonical): into a run's output, or out of the copy (an
    // absolute path, which names no run).
    let in_target = |p: &Path| {
        let rel = lexical(p).strip_prefix(old_target).ok()?.to_path_buf();
        if rel.iter().any(|c| c == "build") {
            return Some(rel);
        }
        // Not in the copy (`asset?v=1`): the spelling names no run either.
        let Ok(real) = fs::canonicalize(copy.join(&rel)) else { return Some(rel) };
        Some(real.strip_prefix(copy).map(Path::to_path_buf).unwrap_or(real))
    };
    let mut generated: Vec<PathBuf> = first.iter().filter_map(|p| in_target(&old_ws.join(p))).collect();
    // Each path of a value (a list, `file:///…`), else the whole value (a folder named `a,b`); a value that names the
    // old target folder otherwise (`--asset=<path>`) names no run. Cargo's own binaries and temporary folder are build
    // script output only in a run's folder (checked below otherwise).
    // Each spelling of the target folder (`target/`, out of the old workspace's own path) must start one of these paths;
    // one that none starts (`a b`, `assets\ttarget/…`, `../../target/…`) names no run.
    let (spelled, ws_text) =
        (format!("{}/", old_target.file_name().unwrap_or_default().to_string_lossy()), format!("{}/", old_ws.display()));
    for line in text.lines().filter(|_| moving) {
        let Some((name, value)) = line.strip_prefix("# env-dep:").and_then(|env| env.split_once('=')) else { continue };
        let Some(value) = unescape_env(value) else { continue };
        let cargo = name.starts_with("CARGO_BIN_EXE_") || name == "CARGO_TARGET_TMPDIR";
        let named = |p: &str| in_target(&old_ws.join(p));
        let mut paths: Vec<PathBuf> = value.split([':', ';', ',']).filter_map(named).collect();
        paths.extend(paths.is_empty().then(|| named(&value)).flatten());
        let unaccounted = paths.len() < value.replace(&ws_text, "").matches(&spelled).count();
        generated.extend((unaccounted && !cargo).then(|| PathBuf::from(&value)));
        generated.extend(paths.into_iter().filter(|r| !cargo || r.iter().any(|c| c == "build")));
    }
    // A file that cargo watched in the target folder is generated output, wherever it is: one out of a run's OUT_DIR
    // (`target/debug/once`, through a link there) names no run, and the target is refused.
    for bytes in encoded.iter().filter(|_| moving).filter_map(|f| fs::read(f).ok()) {
        let fields = file_fields(&bytes).unwrap_or_default().into_iter().filter(|(kind, _)| *kind == Kind::Target);
        generated.extend(fields.map(|(_, r)| lexical(Path::new(std::ffi::OsStr::from_bytes(&bytes[r])))));
    }
    // A registry or git dependency (every other source leads into a package folder of Cargo Home, `in_cargo_home`, and
    // not into the old line) runs its build script in that folder, the same for every line: its own run's output with no
    // byte of the old place reads the same here (`clean`; owner decision, a script that writes only a part of its
    // OUT_DIR path is an accepted limit). Cargo checks that output in the copy, so its sources and `OUT_DIR` say nothing
    // more. Any other package, or any other value that names the output (a compiled-in path), builds again.
    let first: Vec<String> = first.into_iter().filter(|p| in_target(&old_ws.join(p)).is_none()).collect();
    let real = |p: &Path| p.is_absolute().then(|| fs::canonicalize(p).ok()).flatten();
    let outside = !first.is_empty() && first.iter().all(|p| real(Path::new(p)).is_some_and(|r| !old(&r) && in_cargo_home(&r)));
    if !generated.is_empty() && !(outside && generated.iter().all(|rel| clean(rel, package, &old_root))) {
        return Place::Generated(generated);
    }
    for line in text.lines() {
        if let Some(env) = line.strip_prefix("# env-dep:") {
            let Some((name, value)) = env.split_once('=') else { continue };
            let Some(value) = unescape_env(value) else { return Place::Stale };
            if name == "OUT_DIR" && in_target(Path::new(&value)).is_some() {
                continue;
            }
            let mentions_old = moving && value.contains(&old_text);
            let value = Path::new(&value);
            let foreign_bin = name.starts_with("CARGO_BIN_EXE_")
                && !value.starts_with(old_target)
                && !value.to_str().is_some_and(|v| v.starts_with("placeholder:"));
            if foreign_bin || old(value) || mentions_old {
                return Place::Stale;
            }
        }
    }
    // Cargo reads the sources of the first rule. One that rustc names by an absolute path of the old line is read
    // there at every place.
    if !moving {
        // At its own place a unit keeps its bytes, in a format that this reader knows only.
        let known = |f: &PathBuf| fs::read(f).ok().is_some_and(|b| file_fields(&b).is_some());
        return if encoded.iter().all(known) { Place::Here } else { Place::Stale };
    }
    if first.iter().any(|p| old(Path::new(p))) {
        return Place::Stale;
    }
    // Cargo gives each binary dep-info the time when the build started, and compares the sources with it.
    let Ok(mut since) = fs::metadata(d).and_then(|m| m.modified()) else { return Place::Stale };
    let mut sources = Vec::new();
    let mut fields_of_package = Vec::new();
    let mut absolute = Vec::new();
    let mut moved = Vec::new();
    for file in encoded {
        let Ok((bytes, time)) = read_with_time(file) else { return Place::Stale };
        since = since.min(time);
        let Some(fields) = file_fields(&bytes) else { return Place::Stale };
        let mut splices = Vec::new();
        for (kind, field) in fields {
            let path = Path::new(std::ffi::OsStr::from_bytes(&bytes[field.clone()]));
            if kind == Kind::Target {
                continue;
            }
            if kind == Kind::Package {
                fields_of_package.push(path.to_path_buf());
                continue;
            }
            // Cargo checks a workspace file in the new workspace: the bytes stay, the checks below apply.
            if kind == Kind::Workspace {
                sources.push((old_ws.join(path), new_ws.join(path)));
                continue;
            }
            if !old(path) {
                absolute.push(path.to_path_buf());
                continue;
            }
            // The spelling stays (`<package>/src/../../other/x.json`); its parts must not leave the workspace.
            let (Ok(rest), true) = (path.strip_prefix(old_ws), lexical(path).starts_with(old_ws)) else {
                return Place::Stale;
            };
            sources.push((path.to_path_buf(), new_ws.join(rest)));
            splices.push((field, new_ws.join(rest)));
        }
        if !splices.is_empty() {
            // Written only in the format that it was read in.
            let Some(bytes) = splice(&bytes, &splices).filter(|b| file_fields(b).is_some()) else {
                return Place::Stale;
            };
            moved.push((file.clone(), bytes));
        }
    }
    // Cargo watches each source where it led when the unit was built (through a link: `left.txt` for `active.txt`), rustc
    // reads it as written. Each source as written must lead here where cargo watches, as many times; with two sources
    // through links, no list tells which one led where.
    let relative: Vec<&Path> = first.iter().map(Path::new).filter(|p| p.is_relative()).collect();
    if !relative.is_empty()
        && !encoded.is_empty()
        && !watches_as_written(&first, new_ws, package, &fields_of_package, &sources, &absolute)
    {
        return Place::Stale;
    }
    if sources.is_empty() {
        return Place::Here;
    }
    // The new place is written to the first rule, where the next move reads it back. A source named by an absolute
    // path is read there at every place (`/work/current/x`, a link into the old line): no move.
    if !new_ws.to_str().is_some_and(|s| !s.contains('\n') && !s.contains(": ")) || relative.len() < first.len() {
        return Place::Stale;
    }
    let same = |(old, new): &(PathBuf, PathBuf)| {
        read_with_time(old).is_ok_and(|(a, t)| t <= since && fs::read(new).is_ok_and(|b| a == b))
    };
    // The package's own inputs, too: an ignored local file can differ between the lines.
    let local = relative.iter().map(|p| (old_ws.join(p), new_ws.join(p)));
    if sources.iter().all(same) && local.into_iter().all(|f| same(&f)) {
        moved.insert(0, (d.to_path_buf(), move_text(text, old_ws, new_ws).into_bytes()));
        Place::Moved(moved)
    } else {
        Place::Stale
    }
}

/// Whether each source that rustc names (`first`: relative to the workspace `ws`, or absolute) leads here where cargo
/// watches it (through links: cargo watched `left.txt` for `active.txt`), as many times: package fields (`package`'s
/// folder is the nearest one whose manifest names the package), workspace sources (`sources`, as moved), absolute
/// files out of the workspace. With two sources through links no list tells which one led where.
fn watches_as_written(
    first: &[String],
    ws: &Path,
    package: &str,
    fields_of_package: &[PathBuf],
    sources: &[(PathBuf, PathBuf)],
    absolute: &[PathBuf],
) -> bool {
    let named = |root: &Path| {
        let table = fs::read_to_string(ws.join(root).join("Cargo.toml")).ok().and_then(|t| t.parse::<toml::Table>().ok());
        table.as_ref().and_then(|t| t.get("package")?.get("name")?.as_str()) == Some(package)
    };
    let crate_root = first.iter().map(Path::new).find(|p| p.is_relative()).map(lexical).unwrap_or_default();
    let root = crate_root.ancestors().skip(1).find(|r| named(r)).map(Path::to_path_buf);
    let (Ok(real_ws), Some(root)) = (fs::canonicalize(ws), root.or_else(|| fields_of_package.is_empty().then(PathBuf::new)))
    else {
        return false;
    };
    // Cargo also watches files that rustc does not name (the workspace manifest): each source uses up one entry.
    let mut watched: Vec<PathBuf> = fields_of_package.iter().map(|f| root.join(f)).chain(absolute.iter().cloned()).collect();
    watched.extend(sources.iter().filter_map(|(_, new)| new.strip_prefix(ws).ok().map(lexical)));
    let mut linked = 0;
    for p in first.iter().map(Path::new) {
        let Ok(real) = fs::canonicalize(ws.join(p)) else { return false };
        linked += usize::from(real != real_ws.join(lexical(p)));
        let now = real.strip_prefix(&real_ws).map_or(real.clone(), Path::to_path_buf);
        let Some(at) = watched.iter().position(|w| *w == now) else { return false };
        watched.swap_remove(at);
    }
    linked < 2
}

/// The bytes of a file and its modification time, from one open file: after the read, so a file replaced while it is
/// read gives the time of the bytes read or a newer one.
fn read_with_time(path: &Path) -> std::io::Result<(Vec<u8>, SystemTime)> {
    let mut file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes)?;
    Ok((bytes, file.metadata()?.modified()?))
}

/// An `env-dep` value as rustc escapes it (`\n`, `\r`, `\\`), decoded as cargo does; `None` for another escape.
fn unescape_env(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\\' => match chars.next()? {
                '\\' => '\\',
                'n' => '\n',
                'r' => '\r',
                _ => return None,
            },
            c => c,
        });
    }
    Some(out)
}

/// The dep-info `text` with the targets of its rules (the dep-info file and the outputs) moved from `old` to `new`,
/// as rustc writes them: as they are. The sources and comments stay: `place` moves a unit only when its text names
/// no source of the old line, and an `env-dep` value is what rustc compiled in.
fn move_text(text: &str, old: &Path, new: &Path) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        match line.split_once(": ").filter(|_| !line.starts_with('#')).map(|(t, rest)| (Path::new(t).strip_prefix(old), rest)) {
            Some((Ok(tail), rest)) => {
                out.push_str(&new.join(tail).display().to_string());
                out.push_str(": ");
                out.push_str(rest);
            }
            _ => out.push_str(line),
        }
    }
    out
}

/// Writes `bytes` to `path` and gives the file its old modification time back: cargo still finds a source that is
/// newer than the dep-info, or missing, and builds the unit again.
fn rewrite(path: &Path, bytes: Vec<u8>) -> Result<()> {
    let time = fs::metadata(path)?.modified()?;
    fs::write(path, bytes).with_context(|| format!("write {}", path.display()))?;
    fs::File::options().write(true).open(path)?.set_modified(time)?;
    Ok(())
}

/// Files that cargo or clippy name by an absolute path in every unit of a workspace (the workspace manifest, the
/// clippy config). A project cannot change that; `outside_sources` leaves them out.
const TOOL_FILES: [&str; 4] = ["Cargo.toml", "Cargo.lock", "clippy.toml", ".clippy.toml"];

/// The sources below `root` that the units of the cargo `target` folder name by an absolute path, as package →
/// paths relative to `root`. Cargo names a source of the unit's own package relative to the package, and a source in
/// the target folder relative to that folder; from 1.101 one in the workspace relative to its root; any other source
/// by its absolute path. So with an older cargo a unit that includes a file
/// of another folder of the workspace (`include_str!("../../other/x.json")`) names this place: a copy of the
/// workspace at another path keeps it warm only while the file there has the same bytes.
/// Paths in `target` and the files of `TOOL_FILES` are left out, and a dep-info that `file_fields` cannot read.
/// A folder of `target` that cannot be read fails the scan.
pub fn outside_sources(target: &Path, root: &Path) -> Result<BTreeMap<String, BTreeSet<String>>> {
    // Cargo writes the path that it was given: the root as named, or its canonical form (`/tmp` is `/private/tmp`).
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let spellings = [root, canonical.as_path()];
    let roots = if canonical == root { &spellings[..1] } else { &spellings[..] };
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for profile in profiles(target)?.0 {
        for unit in Layout::units(&profile)? {
            for file in fs::read_dir(&unit.fingerprint).into_iter().flatten().flatten() {
                if !file.file_name().to_str().is_some_and(|n| n.starts_with("dep-")) {
                    continue;
                }
                let Ok(bytes) = fs::read(file.path()) else { continue };
                let Some(fields) = file_fields(&bytes) else { continue };
                for (_, field) in fields.into_iter().filter(|(kind, _)| *kind == Kind::Absolute) {
                    // rustc names an include as written: `<package>/src/../../other/x.json`.
                    let path = lexical(Path::new(std::ffi::OsStr::from_bytes(&bytes[field])));
                    for rel in roots.iter().filter_map(|root| path.strip_prefix(root).ok()) {
                        let tool = rel.file_name().and_then(|n| n.to_str()).is_some_and(|n| TOOL_FILES.contains(&n));
                        if !rel.as_os_str().is_empty() && !rel.starts_with("target") && !tool {
                            out.entry(unit.name.clone()).or_default().insert(rel.display().to_string());
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

/// `path` without `.` parts, and with each `..` part taken back with the part before it. Reads no file.
pub(super) fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// The binary dep-info files in the unit's fingerprints.
fn unit_dep_files(fingerprints: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for fingerprint in fingerprints {
        let files = match fs::read_dir(fingerprint) {
            Ok(files) => files,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        for file in files {
            let file = file?;
            if file.file_name().to_str().is_some_and(|n| n.starts_with("dep-")) {
                // A dep-info entry that is no file is a damaged unit: the relocation fails, and the line starts cold.
                anyhow::ensure!(file.file_type()?.is_file(), "{} is not a file", file.path().display());
                out.push(file.path());
            }
        }
    }
    Ok(out)
}

/// The file paths of a binary dep-info of cargo that are relative to the package or the workspace root, or absolute, as
/// byte ranges, or `None` when the bytes are not what cargo's writer of format 1 makes
/// (`EncodedDepInfo::serialize` in cargo's `src/compiler/fingerprint/dep_info.rs`): a marker (u32 1, u8 0xff) and the
/// version (u8 1); the files, each a kind (0: relative to the package, 1: relative to the build folder or absolute,
/// 2: relative to the workspace root, from cargo 1.101), a path and a checksum flag (1: a u64 size and a checksum); the
/// environment, each a name and a value flag (1: a value). A count, and the length of a byte string before its bytes,
/// is a u32; numbers are little-endian. Another version, another flag or kind, a length past the end, or bytes after
/// the end give `None`.
fn file_fields(bytes: &[u8]) -> Option<Vec<(Kind, Range<usize>)>> {
    let mut r = Reader { bytes, at: 0 };
    if (r.u32()?, r.u8()?, r.u8()?) != (1, 0xff, 1) {
        return None;
    }
    let mut out = Vec::new();
    for _ in 0..r.u32()? {
        let kind = r.u8()?;
        let path = r.string()?;
        if r.flag()? {
            r.take(8)?;
            r.text()?;
        }
        // Cargo joins a path of kind 0 to the package and of kind 2 to the workspace root: an absolute one would name
        // the old place unseen, and one of kind 2 stays in the workspace.
        let normal = || {
            let p = Path::new(std::ffi::OsStr::from_bytes(&bytes[path.clone()]));
            p.components().next().is_some() && p.components().all(|c| matches!(c, Component::Normal(_)))
        };
        match (kind, bytes[path.clone()].starts_with(b"/")) {
            (0, false) => out.push((Kind::Package, path)),
            (1, false) => out.push((Kind::Target, path)),
            (2, false) if normal() => out.push((Kind::Workspace, path)),
            (1, true) => out.push((Kind::Absolute, path)),
            _ => return None,
        }
    }
    for _ in 0..r.u32()? {
        r.text()?;
        if r.flag()? {
            r.text()?;
        }
    }
    (r.at == bytes.len()).then_some(out)
}

/// A file path field of a binary dep-info (`file_fields`): relative to the package, absolute, or relative to the
/// workspace root.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Package,
    Absolute,
    Workspace,
    /// Relative to the target folder: generated output.
    Target,
}

/// A reader of cargo's binary dep-info (`file_fields`). Each read checks the end first.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<Range<usize>> {
        let end = self.at.checked_add(n).filter(|&end| end <= self.bytes.len())?;
        let range = self.at..end;
        self.at = end;
        Some(range)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|r| self.bytes[r.start])
    }
    fn u32(&mut self) -> Option<usize> {
        let r = self.take(4)?;
        Some(u32::from_le_bytes(self.bytes[r].try_into().ok()?) as usize)
    }
    fn flag(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
    fn string(&mut self) -> Option<Range<usize>> {
        let n = self.u32()?;
        self.take(n)
    }
    fn text(&mut self) -> Option<Range<usize>> {
        let r = self.string()?;
        std::str::from_utf8(&self.bytes[r.clone()]).ok().map(|_| r)
    }
}

/// `bytes` with each path field (a range from `file_fields`) replaced by its new path, and its length with it.
fn splice(bytes: &[u8], fields: &[(Range<usize>, PathBuf)]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len() + fields.iter().map(|(_, p)| p.as_os_str().len()).sum::<usize>());
    let mut at = 0;
    for (field, path) in fields {
        let path = path.as_os_str().as_bytes();
        out.extend_from_slice(&bytes[at..field.start - 4]);
        out.extend(u32::try_from(path.len()).ok()?.to_le_bytes());
        out.extend_from_slice(path);
        at = field.end;
    }
    out.extend_from_slice(&bytes[at..]);
    Some(out)
}

/// `a` without the trailing components that it shares with `b`.
fn without_common_end(a: &Path, b: &Path) -> PathBuf {
    let (ac, bc): (Vec<_>, Vec<_>) = (a.components().collect(), b.components().collect());
    let same = ac.iter().rev().zip(bc.iter().rev()).take_while(|(x, y)| x == y).count();
    ac[..ac.len() - same].iter().collect()
}

/// The paths of a make rule's dependency list: separated by a space that is not escaped, with `\ ` for a space in a path.
fn paths(list: &str) -> impl Iterator<Item = String> + '_ {
    let mut rest = Some(list);
    std::iter::from_fn(move || {
        let r = rest?;
        let cut = r.match_indices(' ').map(|(i, _)| i).find(|&i| !r[..i].ends_with('\\'));
        rest = cut.map(|i| &r[i + 1..]);
        Some(&r[..cut.unwrap_or(r.len())])
    })
    .filter(|t| !t.is_empty())
    .map(|t| t.replace("\\ ", " "))
}

/// Removes the unit's fingerprint folders and returns the number removed.
fn remove_fingerprints(fingerprints: &[PathBuf]) -> Result<usize> {
    let mut removed = 0;
    for fingerprint in fingerprints {
        if fingerprint.is_dir() {
            fs::remove_dir_all(fingerprint).with_context(|| format!("remove {}", fingerprint.display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod lexical_tests {
    #[test]
    fn parent_parts_take_back_the_part_before() {
        assert_eq!(
            super::lexical(std::path::Path::new("/w/crates/a/src/../../b/./x.json")),
            std::path::PathBuf::from("/w/crates/b/x.json")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("layr-relocate-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        p
    }

    /// A unit of `target` built at `built` (the old target folder): its dep-info `text` and its fingerprint.
    fn unit(target: &Path, stem: &str, package: &str, text: &str) {
        let profile = target.join("debug");
        fs::create_dir_all(profile.join("deps")).unwrap();
        let hash = stem.rsplit_once('-').unwrap().1;
        fs::create_dir_all(profile.join(".fingerprint").join(format!("{package}-{hash}"))).unwrap();
        fs::write(profile.join("deps").join(format!("{stem}.d")), text).unwrap();
    }

    fn fresh(target: &Path, package: &str, hash: &str) -> bool {
        target.join("debug/.fingerprint").join(format!("{package}-{hash}")).is_dir()
    }

    #[test]
    fn output_in_a_layout_that_layr_does_not_know_fails() -> Result<()> {
        let root = scratch("unknown-layout");
        let target = root.join("target");
        let old = "/lines/old/target/debug/deps";
        let text = format!("{old}/x-aaaaaaaaaaaaaaaa.d: src/lib.rs\n# env-dep:CARGO_MANIFEST_DIR=/lines/old\n");
        unit(&target, "x-aaaaaaaaaaaaaaaa", "x", &text);
        // A unit without its fingerprint (gone stale in an earlier move) leaves its dep-info: no layout change.
        fs::write(target.join("debug/deps/y-bbbbbbbbbbbbbbbb.d"), format!("{old}/y-bbbbbbbbbbbbbbbb.d: src/lib.rs\n"))?;
        assert_eq!(relocate(&target, &target)?.stale, 1);
        // Another profile whose fingerprints are in a folder of another name: its units cannot be checked.
        unit(&target, "x-aaaaaaaaaaaaaaaa", "x", &text);
        let release = target.join("release");
        fs::create_dir_all(release.join("deps"))?;
        fs::create_dir_all(release.join(".fingerprints/x-cccccccccccccccc"))?;
        fs::create_dir_all(release.join("build/x-cccccccccccccccc"))?;
        fs::write(release.join("deps/x-cccccccccccccccc.d"), text.replace("debug/deps/x-aaaaaaaaaaaaaaaa", "release/deps/x-cccccccccccccccc"))?;
        let e = relocate(&target, &target).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(e.contains("release holds cargo output in a layout that layr does not know"), "{e}");
        assert!(fresh(&target, "x", "aaaaaaaaaaaaaaaa"), "a refused relocation changes nothing");
        // A profile named `deps` is a profile.
        fs::rename(&release, target.join("deps"))?;
        fs::rename(target.join("deps/.fingerprints"), target.join("deps/.fingerprint"))?;
        assert!(relocate(&target, &target).is_ok(), "[profile.deps]");
        fs::remove_dir_all(target.join("deps"))?;
        // A profile with units of the new layout and legacy units whose fingerprints are in a folder of another name.
        fs::create_dir_all(target.join("debug/build/z/0123456789abcdef/fingerprint"))?;
        fs::rename(target.join("debug/.fingerprint"), target.join("debug/.fingerprints"))?;
        let e = relocate(&target, &target).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(e.contains("debug holds cargo output in a layout that layr does not know"), "{e}");
        fs::rename(target.join("debug/.fingerprints"), target.join("debug/.fingerprint"))?;
        fs::remove_dir_all(target.join("debug/build"))?;
        // A unit folder of the new layout without its fingerprint: made stale before (its output stays), or with
        // the fingerprint under another name.
        let unit = target.join("debug/build/z/0123456789abcdef");
        fs::create_dir_all(unit.join("out"))?;
        fs::create_dir_all(unit.join("run"))?;
        assert!(relocate(&target, &target).is_ok(), "a unit that is stale already");
        fs::create_dir_all(unit.join("fingerprints"))?;
        let e = relocate(&target, &target).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(e.contains("\"fingerprints\", a unit file that layr does not know"), "{e}");
        fs::remove_dir_all(unit.join("fingerprints"))?;
        fs::write(unit.join("fingerprint"), "")?;
        assert!(relocate(&target, &target).is_err(), "a fingerprint that is no folder");
        fs::remove_dir_all(target.join("debug/build"))?;
        // A unit folder whose name is no hash of 16 digits (another cargo), next to a known unit: none is read.
        let other = target.join(format!("debug/build/demo/{}", "0123456789abcdef".repeat(2)));
        fs::create_dir_all(other.join("out"))?;
        fs::create_dir_all(other.join("fingerprint"))?;
        fs::write(other.join("fingerprint/dep-bin-demo"), "")?;
        let e = relocate(&target, &target).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(e.contains("a unit of an unknown shape"), "{e}");
        // Also as the only unit of another profile.
        fs::rename(target.join("debug/build"), target.join("release-build"))?;
        fs::create_dir_all(target.join("release"))?;
        fs::rename(target.join("release-build"), target.join("release/build"))?;
        let e = relocate(&target, &target).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(e.contains("a unit of an unknown shape"), "another profile: {e}");
        fs::remove_dir_all(target.join("release"))?;
        // A legacy fingerprint folder without a hash of 16 digits.
        for name in ["demo".to_owned(), format!("demo-{}", "0123456789abcdef".repeat(2))] {
            fs::create_dir_all(target.join("debug/.fingerprint").join(&name))?;
            let e = relocate(&target, &target).err().map(|e| e.to_string()).unwrap_or_default();
            assert!(e.contains("a unit of an unknown shape"), "{name}: {e}");
            fs::remove_dir_all(target.join("debug/.fingerprint").join(&name))?;
        }
        // A build script's output folder of the legacy layout is no unit.
        fs::create_dir_all(target.join("debug/build/demo-0123456789abcdef/out/gen"))?;
        assert!(relocate(&target, &target).is_ok(), "a legacy build script output");
        fs::remove_dir_all(target.join("debug/build"))?;
        // No profile at all.
        fs::remove_dir_all(target.join("debug/.fingerprint"))?;
        assert!(relocate(&target, &target).is_err());
        fs::remove_dir_all(target.join("debug"))?;
        fs::write(target.join("out"), "built")?;
        let e = relocate(&target, &target).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(e.contains("no cargo profile folder that layr knows"), "{e}");
        let _ = fs::remove_dir_all(root);
        Ok(())
    }

    #[test]
    fn new_layout_stales_a_unit_with_an_old_compiled_path() {
        let root = scratch("new-layout");
        let target = root.join("new/target");
        let unit = target.join("debug/build/foo/0123456789abcdef");
        fs::create_dir_all(unit.join("out")).unwrap();
        fs::create_dir_all(unit.join("fingerprint")).unwrap();
        fs::write(unit.join("fingerprint/dep-lib-foo"), b"dep").unwrap();
        fs::write(unit.join("out/foo-0123456789abcdef.d"),
            "/old/target/debug/build/foo/0123456789abcdef/out/foo-0123456789abcdef.d: src/lib.rs\n# env-dep:CARGO_MANIFEST_DIR=/old\n").unwrap();
        assert_eq!(relocate(&target, &target).unwrap(), Relocated { rewritten: 0, stale: 1, note: None });
        assert!(!unit.join("fingerprint").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn output_of_a_build_script_run_builds_its_packages_again() -> Result<()> {
        let root = scratch("generated");
        let target = root.join("new/target");
        let debug = target.join("debug");
        let old = "/lines/old/target/debug";
        // A run of package mg (legacy layout) and of package nm (unit folders), each with its OUT_DIR.
        for dir in [".fingerprint/mg-1111111111111111", "build/mg-1111111111111111/out", "build/nm/2222222222222222/run"] {
            fs::create_dir_all(debug.join(dir))?;
        }
        for dir in ["fingerprint", "out"] {
            fs::create_dir_all(debug.join("build/nm/2222222222222222").join(dir))?;
        }
        let legacy = format!("{old}/build/mg-1111111111111111/out");
        // A unit of mg reads its OUT_DIR; one of b reads a file there by another variable; nm's unit by `env!` only.
        unit(
            &target,
            "mg-aaaaaaaaaaaaaaaa",
            "mg",
            &format!("{old}/deps/mg-aaaaaaaaaaaaaaaa.d: /reg/mg/lib.rs {legacy}/gen.rs\n\n# env-dep:OUT_DIR={legacy}\n"),
        );
        unit(
            &target,
            "b-bbbbbbbbbbbbbbbb",
            "b",
            &format!("{old}/deps/b-bbbbbbbbbbbbbbbb.d: /reg/b/lib.rs {legacy}/gen.rs\n\n# env-dep:GEN={legacy}/gen.rs\n"),
        );
        // A unit of w reads mg's output through a link: cargo watched it in the target folder (a binary dep-info field).
        unit(&target, "w-0000000000000067", "w", &format!("{old}/deps/w-0000000000000067.d: src/lib.rs src/../asset\n"));
        let field = encoded(&[(1, "debug/build/mg-1111111111111111/out/gen.rs", None)], &[]);
        fs::write(debug.join(".fingerprint/w-0000000000000067/dep-lib-w"), field)?;
        // A unit of r reads mg's output by a path relative to the workspace (`src/../target/...`).
        let relative = "src/../target/debug/build/mg-1111111111111111/out/gen.rs";
        unit(&target, "r-eeeeeeeeeeeeeeee", "r", &format!("{old}/deps/r-eeeeeeeeeeeeeeee.d: src/lib.rs {relative}\n"));
        // A release unit reads the debug run's output by `env!` (relative to the workspace).
        let asset = "ASSET=target/debug/build/mg-1111111111111111/out/asset";
        fs::create_dir_all(target.join("release/.fingerprint/rel-0000000000000068"))?;
        fs::create_dir_all(target.join("release/deps"))?;
        let text = format!("/lines/old/target/release/deps/rel-0000000000000068.d: /reg/rel/lib.rs\n\n# env-dep:{asset}\n");
        fs::write(target.join("release/deps/rel-0000000000000068.d"), text)?;
        // A unit of u opens a file URI of mg's output at run time, and a search path of mg's and nm's output by a
        // variable that the build script named `CARGO_*`.
        let list = "target/debug/build/nm/2222222222222222/out";
        let uri = format!("U=file://{legacy}/gen.rs\n# env-dep:CARGO_U={legacy}:{list}");
        // A unit of v reads mg's output by a variable that its build script named like cargo's binaries.
        let named = format!("CARGO_BIN_EXE_v_x={legacy}/gen.rs");
        unit(&target, "v-000000000000006b", "v", &format!("{old}/deps/v-000000000000006b.d: /reg/v/lib.rs\n\n# env-dep:{named}\n"));
        unit(&target, "u-000000000000006a", "u", &format!("{old}/deps/u-000000000000006a.d: /reg/u/lib.rs\n\n# env-dep:{uri}\n"));
        // A unit of l reads mg's output at run time through a link of the copy (`target/debug/incremental/asset`).
        fs::create_dir_all(debug.join("incremental"))?;
        for file in
            ["build/mg-1111111111111111/out/gen.rs", "build/mg-1111111111111111/out/asset", "build/nm/2222222222222222/out/asset"]
        {
            // What the runs made names the old place.
            fs::write(debug.join(file), old)?;
        }
        std::os::unix::fs::symlink("../build/mg-1111111111111111/out/gen.rs", debug.join("incremental/asset"))?;
        let linked = "ASSET=target/debug/incremental/asset";
        unit(&target, "l-0000000000000069", "l", &format!("{old}/deps/l-0000000000000069.d: /reg/l/lib.rs\n\n# env-dep:{linked}\n"));
        // nm's unit names its run by `env!` only, also relative to the workspace.
        let env = "ASSET=target/debug/build/nm/2222222222222222/out/asset";
        unit(&target, "nm-cccccccccccccccc", "nm", &format!("{old}/deps/nm-cccccccccccccccc.d: /reg/nm/lib.rs\n\n# env-dep:{env}\n"));
        unit(&target, "other-dddddddddddddddd", "other", &format!("{old}/deps/other-dddddddddddddddd.d: /reg/other/lib.rs\n"));
        let at = Path::new("/lines/new/target");
        assert_eq!(relocate(&target, at)?, Relocated { rewritten: 0, stale: 11, note: None });
        assert!(!fresh(&target, "u", "000000000000006a"), "a file URI of a run's output");
        assert!(!fresh(&target, "v", "000000000000006b"), "a run's output by a name like cargo's binaries");
        assert!(!fresh(&target, "l", "0000000000000069"), "a run's output through a link of the copy");
        fs::remove_file(debug.join("incremental/asset"))?;
        assert!(!target.join("release/.fingerprint/rel-0000000000000068").exists(), "a release unit of the debug run's output");
        let built_again = [("mg", "aaaaaaaaaaaaaaaa"), ("b", "bbbbbbbbbbbbbbbb"), ("nm", "cccccccccccccccc"), ("mg", "1111111111111111"), ("r", "eeeeeeeeeeeeeeee"), ("w", "0000000000000067")];
        for (package, hash) in built_again {
            assert!(!fresh(&target, package, hash), "{package}-{hash}");
        }
        assert!(!debug.join("build/nm/2222222222222222/fingerprint").exists(), "nm's run");
        assert!(!debug.join("build/mg-1111111111111111/out").exists() && !debug.join("build/nm/2222222222222222/out").exists());
        assert!(fresh(&target, "other", "dddddddddddddddd"), "an unrelated unit stays");
        // A path in no run's OUT_DIR of this copy (a compile unit's folder, a file next to the OUT_DIR) refuses the target.
        fs::create_dir_all(debug.join("build/lib/3333333333333333/out"))?;
        fs::create_dir_all(debug.join("build/mg-1111111111111111/out"))?;
        for path in ["build/lib/3333333333333333/out/x.rs", "build/mg-1111111111111111/asset"] {
            unit(&target, "c-ffffffffffffffff", "c", &format!("{old}/deps/c-ffffffffffffffff.d: {old}/{path}\n"));
            let refused = relocate(&target, at).err().and_then(|e| e.downcast::<Problem>().ok()).map(|p| p.cause);
            assert_eq!(refused, Some(Cause::CargoForeignGeneratedOutput), "{path}");
        }
        // A copy of a run's output elsewhere in the target folder names no run (nothing makes it again), also in a
        // file URI with a query.
        fs::write(debug.join("incremental/copied"), "old place")?;
        let values = ["target/debug/incremental/copied".to_string(), format!("file://{old}/incremental/copied?v=1")];
        // A value that names the old target folder in a way that no path of it accounts for (an option, two paths in one
        // piece) names no run either.
        let (mg, nm) = ("target/debug/build/mg-1111111111111111/out", "build/nm/2222222222222222/out");
        let more = [
            format!("--asset={legacy}/gen.rs"),
            format!("{legacy}/gen.rs {old}/{nm}"),
            format!("{mg} {old}/{nm}"),
            format!("{mg} target/debug/{nm}"),
            format!("assets {mg}"),
            format!("assets\t{mg}"),
            format!("../../{mg}"),
        ];
        for value in values.into_iter().chain(more) {
            unit(&target, "c-ffffffffffffffff", "c", &format!("{old}/deps/c-ffffffffffffffff.d: /reg/c/lib.rs\n\n# env-dep:A={value}\n"));
            let refused = relocate(&target, at).err().and_then(|e| e.downcast::<Problem>().ok()).map(|p| p.cause);
            assert_eq!(refused, Some(Cause::CargoForeignGeneratedOutput), "a copied asset: {value}");
        }
        fs::remove_file(debug.join("incremental/copied"))?;
        // A link of the copy that leads out of it (back to the old place) names no run.
        fs::write(root.join("donor-asset"), "old place")?;
        std::os::unix::fs::symlink(root.join("donor-asset"), debug.join("incremental/far"))?;
        unit(&target, "c-ffffffffffffffff", "c", &format!("{old}/deps/c-ffffffffffffffff.d: /reg/c/lib.rs\n\n# env-dep:A=target/debug/incremental/far\n"));
        let refused = relocate(&target, at).err().and_then(|e| e.downcast::<Problem>().ok()).map(|p| p.cause);
        assert_eq!(refused, Some(Cause::CargoForeignGeneratedOutput), "a link out of the copy");
        fs::remove_file(debug.join("incremental/far"))?;
        // Cargo watched a file of the target folder out of every OUT_DIR (a link in OUT_DIR led there): the binary
        // dep-info alone names it.
        unit(&target, "c-ffffffffffffffff", "c", &format!("{old}/deps/c-ffffffffffffffff.d: src/lib.rs\n"));
        fs::write(debug.join(".fingerprint/c-ffffffffffffffff/dep-lib-c"), encoded(&[(1, "debug/once", None)], &[]))?;
        let refused = relocate(&target, at).err().and_then(|e| e.downcast::<Problem>().ok()).map(|p| p.cause);
        assert_eq!(refused, Some(Cause::CargoForeignGeneratedOutput), "a watched file out of OUT_DIR");
        fs::remove_file(debug.join("deps/c-ffffffffffffffff.d"))?;
        // A link in a run's OUT_DIR that leads out of it (what the run made at the old place stays).
        std::os::unix::fs::symlink("../../../once", debug.join("build/mg-1111111111111111/out/asset"))?;
        fs::write(debug.join("once"), "old place")?;
        fs::create_dir_all(debug.join(".fingerprint/mg-1111111111111111"))?;
        unit(&target, "mg-aaaaaaaaaaaaaaaa", "mg", &format!("{old}/deps/mg-aaaaaaaaaaaaaaaa.d: /reg/mg/lib.rs\n\n# env-dep:OUT_DIR={legacy}\n"));
        let refused = relocate(&target, at).err().and_then(|e| e.downcast::<Problem>().ok()).map(|p| p.cause);
        assert_eq!(refused, Some(Cause::CargoForeignGeneratedOutput), "a link out of OUT_DIR");
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// Each source as written must lead where cargo watched it, as many times (a link and a direct reader of one file).
    #[test]
    fn output_without_the_old_place_keeps_its_run_and_readers() -> Result<()> {
        let root = scratch("clean-out");
        let target = root.join("new/target");
        let debug = target.join("debug");
        let old = "/lines/old/target/debug";
        // Runs of s and x whose output holds no byte of the old place, and a run of d whose output names it.
        let runs = [("s", "1111111111111111", "fn f() {}"), ("d", "2222222222222222", "/lines/old/x")];
        for (package, hash, text) in runs.into_iter().chain([("x", "3333333333333333", "")]) {
            let run = debug.join("build").join(package).join(hash);
            for dir in ["run", "fingerprint", "out"] {
                fs::create_dir_all(run.join(dir))?;
            }
            fs::write(run.join("out/gen.rs"), text)?;
        }
        let out = |package: &str, hash: &str| format!("{old}/build/{package}/{hash}/out");
        let (s, d, x) = (out("s", "1111111111111111"), out("d", "2222222222222222"), out("x", "3333333333333333"));
        // Registry packages s and d in Cargo Home; x's source is out of the line but no package there (a `[[bin]] path`
        // of a package of the line, whose script runs in the line).
        let registry = root.join("home/registry/src/index");
        for (package, file) in [("s", "lib.rs"), ("s", "main.rs"), ("d", "lib.rs")] {
            fs::create_dir_all(registry.join(package))?;
            fs::write(registry.join(package).join(file), "")?;
        }
        fs::write(root.join("main.rs"), "")?;
        let (reg, ext) = (registry.display(), root.join("main.rs").display().to_string());
        // s's library includes its output by `OUT_DIR`; s's binary names a file there by another variable (a compiled-in
        // path), and s's test includes that file by it: the variable can name the donor's file, which cargo does not
        // watch here; d's library reads output that names the old place.
        unit(&target, "s-aaaaaaaaaaaaaaaa", "s", &format!("{old}/deps/s-aaaaaaaaaaaaaaaa.d: {reg}/s/lib.rs {s}/gen.rs\n\n# env-dep:OUT_DIR={s}\n"));
        unit(&target, "s-bbbbbbbbbbbbbbbb", "s", &format!("{old}/deps/s-bbbbbbbbbbbbbbbb.d: {reg}/s/main.rs\n\n# env-dep:GEN={s}/gen.rs\n"));
        unit(&target, "s-0000000000000067", "s", &format!("{old}/deps/s-0000000000000067.d: {reg}/s/main.rs {s}/gen.rs\n\n# env-dep:GEN={s}/gen.rs\n"));
        unit(&target, "d-cccccccccccccccc", "d", &format!("{old}/deps/d-cccccccccccccccc.d: {reg}/d/lib.rs {d}/gen.rs\n\n# env-dep:OUT_DIR={d}\n"));
        unit(&target, "x-ffffffffffffffff", "x", &format!("{old}/deps/x-ffffffffffffffff.d: {ext} {x}/gen.rs\n\n# env-dep:OUT_DIR={x}\n"));
        let at = Path::new("/lines/new/target");
        relocate(&target, at)?;
        assert!(fresh(&target, "s", "aaaaaaaaaaaaaaaa"), "a reader of output without the old place stays");
        assert!(debug.join("build/s/1111111111111111/fingerprint").exists(), "and its run");
        assert!(!fresh(&target, "s", "bbbbbbbbbbbbbbbb"), "a path into the output in another variable is compiled in");
        assert!(!fresh(&target, "s", "0000000000000067"), "also when the unit includes that file (mime_guess)");
        let gone = |run: &str| !debug.join("build").join(run).join("out").exists();
        assert!(!fresh(&target, "d", "cccccccccccccccc") && gone("d/2222222222222222"), "output naming the old place");
        assert!(!fresh(&target, "x", "ffffffffffffffff") && gone("x/3333333333333333"), "a package out of Cargo Home");
        // A package of the line (a relative source) reads s's output: it and s build again.
        unit(&target, "w-eeeeeeeeeeeeeeee", "w", &format!("{old}/deps/w-eeeeeeeeeeeeeeee.d: src/lib.rs {s}/gen.rs\n\n# env-dep:OUT_DIR={s}\n"));
        relocate(&target, at)?;
        assert!(!fresh(&target, "w", "eeeeeeeeeeeeeeee") && gone("s/1111111111111111"), "a package of the line");
        // A link in the output may lead elsewhere here: its run builds again.
        fs::create_dir_all(debug.join("build/s/1111111111111111/out"))?;
        fs::write(debug.join("build/s/1111111111111111/out/gen.rs"), "fn f() {}")?;
        fs::remove_file(debug.join("deps/w-eeeeeeeeeeeeeeee.d"))?;
        unit(&target, "s-aaaaaaaaaaaaaaaa", "s", &format!("{old}/deps/s-aaaaaaaaaaaaaaaa.d: {reg}/s/lib.rs {s}/gen.rs\n\n# env-dep:OUT_DIR={s}\n"));
        std::os::unix::fs::symlink("gen.rs", debug.join("build/s/1111111111111111/out/again.rs"))?;
        relocate(&target, at)?;
        assert!(!fresh(&target, "s", "aaaaaaaaaaaaaaaa") && gone("s/1111111111111111"), "a link in the output");
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_source_through_a_link_must_lead_where_cargo_watched_it() -> Result<()> {
        let root = scratch("watched");
        let ws = root.join("ws");
        fs::create_dir_all(ws.join("src"))?;
        fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n")?;
        for f in ["src/main.rs", "left", "right", "other", "local"] {
            fs::write(ws.join(f), f)?;
        }
        let outside = root.join("b");
        fs::write(&outside, "b")?;
        std::os::unix::fs::symlink("left", ws.join("alias"))?;
        let first = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let fields: Vec<PathBuf> = ["src/main.rs", "left", "left", "right"].iter().map(PathBuf::from).collect();
        let check = |names: &[&str]| watches_as_written(&first(names), &ws, "demo", &fields, &[], &[]);
        assert!(check(&["src/main.rs", "src/../alias", "left", "right"]), "as cargo watched it");
        fs::remove_file(ws.join("alias"))?;
        std::os::unix::fs::symlink("right", ws.join("alias"))?;
        assert!(!check(&["src/main.rs", "src/../alias", "left", "right"]), "the same files, another count");
        std::os::unix::fs::symlink("other", ws.join("second"))?;
        assert!(!check(&["src/main.rs", "src/../alias", "second", "left"]), "two links");
        assert!(!watches_as_written(&first(&["src/main.rs"]), &ws, "other", &fields, &[], &[]), "no folder of the package");
        // An absolute source uses up its own entry: a link to it cannot stand for another watched file.
        fs::remove_file(ws.join("alias"))?;
        std::os::unix::fs::symlink(&outside, ws.join("alias"))?;
        let b = outside.display().to_string();
        let local = [PathBuf::from("src/main.rs"), PathBuf::from("local")];
        assert!(!watches_as_written(&first(&["src/main.rs", "alias", &b]), &ws, "demo", &local, &[], &[outside.clone()]));
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn profile_and_package_names_can_match_layout_components() {
        let root = scratch("profile-components");
        let target = root.join("new/target");
        for (profile, package, hash) in
            [("debug", "debug", "0123456789abcdef"), ("out", "foo", "fedcba9876543210"), ("build", "foo", "1111111111111111")]
        {
            let unit = target.join(profile).join("build").join(package).join(hash);
            fs::create_dir_all(unit.join("out")).unwrap();
            fs::create_dir_all(unit.join("fingerprint")).unwrap();
            fs::write(unit.join("fingerprint/dep-bin"), b"dep").unwrap();
            fs::write(
                unit.join("out/foo.d"),
                format!(
                    "/old/target/{profile}/build/{package}/{hash}/out/foo.d: src/main.rs\n# env-dep:CARGO_MANIFEST_DIR=/old\n"
                ),
            )
            .unwrap();
        }
        assert_eq!(relocate(&target, &target).unwrap(), Relocated { rewritten: 0, stale: 3, note: None });
        for (profile, package, hash) in
            [("debug", "debug", "0123456789abcdef"), ("out", "foo", "fedcba9876543210"), ("build", "foo", "1111111111111111")]
        {
            assert!(!target.join(profile).join("build").join(package).join(hash).join("fingerprint").exists());
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unhashed_binary_and_build_script_are_made_stale() {
        let root = scratch("unhashed");
        let target = root.join("new/target");
        for (stem, hash) in [("foo", "0123456789abcdef"), ("build_script_build", "fedcba9876543210")] {
            let unit = target.join("debug/build/foo").join(hash);
            fs::create_dir_all(unit.join("out")).unwrap();
            fs::create_dir_all(unit.join("fingerprint")).unwrap();
            fs::write(unit.join("fingerprint/dep-bin"), b"dep").unwrap();
            fs::write(
                unit.join("out").join(format!("{stem}.d")),
                format!("/old/target/debug/build/foo/{hash}/out/{stem}.d: src/main.rs\n# env-dep:CARGO_MANIFEST_DIR=/old\n"),
            )
            .unwrap();
        }
        assert_eq!(relocate(&target, &target).unwrap(), Relocated { rewritten: 0, stale: 2, note: None });
        for hash in ["0123456789abcdef", "fedcba9876543210"] {
            assert!(!target.join("debug/build/foo").join(hash).join("fingerprint").exists());
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn symlinked_package_cannot_relocate_external_units() {
        use std::os::unix::fs::symlink;
        let root = scratch("external-symlink");
        let target = root.join("target");
        let external = root.join("external");
        let unit = external.join("0123456789abcdef");
        fs::create_dir_all(unit.join("out")).unwrap();
        fs::create_dir_all(unit.join("fingerprint")).unwrap();
        fs::write(unit.join("fingerprint/dep-bin"), b"dep").unwrap();
        fs::write(
            unit.join("out/foo.d"),
            "/old/target/debug/build/foo/0123456789abcdef/out/foo.d: src/main.rs\n# env-dep:CARGO_MANIFEST_DIR=/old\n",
        )
        .unwrap();
        fs::create_dir_all(target.join("debug/build")).unwrap();
        symlink(&external, target.join("debug/build/foo")).unwrap();
        assert!(relocate(&target, &target).is_err(), "a linked package folder can lead a cargo call to the donor's output");
        assert!(unit.join("fingerprint/dep-bin").is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_registry_that_this_machine_does_not_have_is_named() {
        let root = scratch("registry");
        let target = root.join("target");
        let old = "/lines/old/target/debug/deps";
        let note = |target: &Path| relocate(target, target).ok().map(|r| r.note);
        unit(&target, "own-aaaaaaaaaaaaaaaa", "own", &format!("{old}/own-aaaaaaaaaaaaaaaa.d: src/lib.rs\n"));
        assert_eq!(note(&target), Some(None), "no registry crate: nothing to say");
        unit(&target, "serde-eeeeeeeeeeeeeeee", "serde", &format!("{old}/serde-eeeeeeeeeeeeeeee.d: /nowhere/u/.cargo/registry/src/idx/serde/lib.rs\n"));
        assert_eq!(note(&target), Some(Some(registry_note(Path::new("/nowhere/u/.cargo/registry/src")))));
        let here = root.join("home/registry/src");
        fs::create_dir_all(&here).unwrap();
        fs::write(target.join("debug/deps/serde-eeeeeeeeeeeeeeee.d"), format!("{old}/serde-eeeeeeeeeeeeeeee.d: {}/idx/serde/lib.rs\n", here.display()))
            .unwrap();
        assert_eq!(note(&target), Some(None), "this machine has that registry");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_units_with_a_compiled_in_old_path_go_stale() {
        let root = scratch("units");
        let target = root.join("new/target");
        let old = "/lines/old/target/debug/deps";
        unit(
            &target,
            "it-aaaaaaaaaaaaaaaa",
            "my-x",
            &format!("{old}/it-aaaaaaaaaaaaaaaa.d: tests/it.rs\n\n{old}/it-aaaaaaaaaaaaaaaa: tests/it.rs\n\ntests/it.rs:\n\n# env-dep:CARGO_BIN_EXE_x=/lines/old/target/debug/x\n"),
        );
        unit(
            &target,
            "dir-bbbbbbbbbbbbbbbb",
            "my-y",
            &format!("{old}/dir-bbbbbbbbbbbbbbbb.d: src/lib.rs\n\nsrc/lib.rs:\n\n# env-dep:CARGO_MANIFEST_DIR=/lines/old/y\n"),
        );
        unit(
            &target,
            "shared-cccccccccccccccc",
            "shared",
            &format!("{old}/shared-cccccccccccccccc.d: /lines/old/shared/src/lib.rs\n\n/lines/old/shared/src/lib.rs:\n"),
        );
        // A registry crate names no line path.
        unit(&target, "serde-eeeeeeeeeeeeeeee", "serde", &format!("{old}/serde-eeeeeeeeeeeeeeee.d: /home/u/.cargo/registry/src/serde/lib.rs\n"));
        // A file of the old line that rustc names through the new one (`include_str!("/lines/new/../old/x")`).
        unit(&target, "dot-0000000000000068", "dot", &format!("{old}/dot-0000000000000068.d: src/lib.rs /lines/new/../old/Cargo.toml\n"));
        // An old path in a longer value (`cargo:rustc-env=SCHEMA_URL=file:///lines/old/x`).
        unit(
            &target,
            "url-0000000000000069",
            "url",
            &format!("{old}/url-0000000000000069.d: src/lib.rs\n\n# env-dep:SCHEMA_URL=file:///lines/old/s.json\n"),
        );
        let note = Some(registry_note(Path::new("/home/u/.cargo/registry/src")));
        assert_eq!(
            relocate(&target, Path::new("/lines/new/target")).unwrap(),
            Relocated { rewritten: 0, stale: 5, note: note.clone() }
        );
        assert!(!fresh(&target, "url", "0000000000000069"), "a file URL names the old line");
        assert!(!fresh(&target, "dot", "0000000000000068"), "its parts name the old line");
        assert!(!fresh(&target, "my-x", "aaaaaaaaaaaaaaaa") && !fresh(&target, "my-y", "bbbbbbbbbbbbbbbb") && !fresh(&target, "shared", "cccccccccccccccc"));
        assert!(fresh(&target, "serde", "eeeeeeeeeeeeeeee"));
        // At the place where it was built nothing is stale.
        unit(
            &target,
            "it-ffffffffffffffff",
            "my-x",
            &format!("{old}/it-ffffffffffffffff.d: tests/it.rs\n\n# env-dep:CARGO_BIN_EXE_x=/lines/old/target/debug/x\n"),
        );
        assert_eq!(relocate(&target, Path::new("/lines/old/target")).unwrap(), Relocated { rewritten: 0, stale: 0, note });
        assert!(fresh(&target, "my-x", "ffffffffffffffff"));
        fs::remove_dir_all(&root).unwrap();
    }

    /// A target folder of its own at any depth (a sweep `target_dir`, `retest` with a triple, one inside a profile):
    /// its units are checked as those of `target/debug` are.
    #[test]
    fn a_nested_target_folder_is_relocated_too() {
        let root = scratch("nested");
        let target = root.join("new/target");
        let profiles = ["debug", "debug/checks/api/debug", "checks/api/debug", "retest/x86_64-unknown-linux-gnu/debug"];
        for (n, rel) in profiles.iter().enumerate() {
            let profile = target.join(rel);
            fs::create_dir_all(profile.join("deps")).unwrap();
            for (hash, env) in [(format!("{n}{:a>15}", ""), "\n# env-dep:CARGO_MANIFEST_DIR=/lines/old\n"), (format!("{n}{:b>15}", ""), "\n")] {
                fs::create_dir_all(profile.join(".fingerprint").join(format!("x-{hash}"))).unwrap();
                let text = format!("/lines/old/target/{rel}/deps/x-{hash}.d: src/main.rs\n{env}");
                fs::write(profile.join("deps").join(format!("x-{hash}.d")), text).unwrap();
            }
        }
        assert_eq!(relocate(&target, Path::new("/lines/new/target")).unwrap(), Relocated { rewritten: 0, stale: 4, note: None });
        for (n, rel) in profiles.iter().enumerate() {
            let fingerprint = |hash: &str| target.join(rel).join(".fingerprint").join(format!("x-{n}{hash}")).is_dir();
            assert!(!fingerprint(&"a".repeat(15)), "{rel}: the unit that names the old line is stale");
            assert!(fingerprint(&"b".repeat(15)), "{rel}: the other unit stays");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// A copied link to a target folder of its own (a sweep `target_dir`, `retest`) fails the relocation (the line
    /// starts cold), and the output behind it stays; a build script's file link in a unit folder does not.
    #[test]
    fn a_link_to_a_target_folder_fails_the_relocation() {
        let root = scratch("linked-root");
        let outside = root.join("outside/api/debug/.fingerprint/x-1");
        fs::create_dir_all(&outside).unwrap();
        let target = root.join("new/target");
        let out = target.join("debug/build/x/1111111111111111/out");
        fs::create_dir_all(&out).unwrap();
        fs::write(root.join("outside/gen.rs"), "").unwrap();
        std::os::unix::fs::symlink(root.join("outside/gen.rs"), out.join("gen.rs")).unwrap();
        for link in ["checks", "retest", "debug/examples"] {
            std::os::unix::fs::symlink(root.join("outside"), target.join(link)).unwrap();
            let err = relocate(&target, &target).unwrap_err();
            assert!(format!("{err:#}").contains(link), "{link}: {err:#}");
            assert!(outside.is_dir());
            fs::remove_file(target.join(link)).unwrap();
        }
        assert_eq!(relocate(&target, &target).unwrap(), Relocated { rewritten: 0, stale: 0, note: None });
        fs::remove_dir_all(&root).unwrap();
    }

    /// A link to a folder in a unit folder fails the relocation (a later cargo call can build through it), also one
    /// that does not resolve where a merge stages the copy; a link to a file does not. The output behind the link
    /// stays.
    #[test]
    fn a_folder_link_in_a_unit_folder_fails_the_relocation() {
        let root = scratch("unit-link");
        let (ws, outside) = (root.join("new"), root.join("outside"));
        fs::create_dir_all(outside.join("debug/.fingerprint/x-1")).unwrap();
        fs::write(outside.join("gen.rs"), "").unwrap();
        let out = "debug/build/x/1111111111111111/out";
        // The copy at its place (a new line), and staged alone one folder deeper (a merge).
        for target in [ws.join("target"), root.join("stage/take/target")] {
            for (link, to, fails) in [
                ("debug/deps/checks", outside.clone(), true),
                ("ci/build/api", PathBuf::from("../../../../outside"), true),
                ("debug/build/x/1111111111111111/out/gen.rs", outside.join("gen.rs"), false),
            ] {
                let _ = fs::remove_dir_all(&target);
                fs::create_dir_all(target.join(out)).unwrap();
                fs::create_dir_all(target.join("debug/.fingerprint")).unwrap();
                fs::create_dir_all(target.join(link).parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(&to, target.join(link)).unwrap();
                let got = relocate(&target, &ws.join("target"));
                let refused = got.as_ref().is_err_and(|e| format!("{e:#}").contains("holds a link to a folder"));
                assert!(if fails { refused } else { got.is_ok() }, "{} {link}: {got:?}", target.display());
            }
        }
        assert!(outside.join("debug/.fingerprint/x-1").is_dir());
        fs::remove_dir_all(&root).unwrap();
    }

    /// A binary dep-info as cargo's writer of format 1 makes it: files (kind, path, size and checksum) and env.
    fn encoded(files: &[(u8, &str, Option<(u64, &str)>)], env: &[(&str, Option<&str>)]) -> Vec<u8> {
        let mut b = vec![1, 0, 0, 0, 0xff, 1];
        let string = |b: &mut Vec<u8>, s: &str| {
            b.extend((s.len() as u32).to_le_bytes());
            b.extend(s.as_bytes());
        };
        b.extend((files.len() as u32).to_le_bytes());
        for (kind, path, checksum) in files {
            b.push(*kind);
            string(&mut b, path);
            b.push(u8::from(checksum.is_some()));
            if let Some((size, sum)) = checksum {
                b.extend(size.to_le_bytes());
                string(&mut b, sum);
            }
        }
        b.extend((env.len() as u32).to_le_bytes());
        for (key, value) in env {
            string(&mut b, key);
            b.push(u8::from(value.is_some()));
            if let Some(value) = value {
                string(&mut b, value);
            }
        }
        b
    }

    fn set_time(path: &Path, time: std::time::SystemTime) -> std::io::Result<()> {
        fs::File::options().write(true).open(path)?.set_modified(time)
    }

    #[test]
    fn the_reader_takes_only_cargos_format_1() -> anyhow::Result<()> {
        let digest = format!("blake3={}", "0".repeat(64));
        let sum = Some((3, digest.as_str()));
        let files = [(0, "src/lib.rs", None), (1, "/w/x.json", sum), (1, "deps/x.rmeta", None), (2, "data/x.json", None)];
        let valid = encoded(&files, &[("K", Some("/w/v"))]);
        let fields = file_fields(&valid).context("a valid dep-info")?;
        let fields: Vec<_> = fields.iter().map(|(kind, r)| (*kind, &valid[r.clone()])).collect();
        let kinds = [Kind::Package, Kind::Absolute, Kind::Target, Kind::Workspace];
        let paths = [&b"src/lib.rs"[..], b"/w/x.json", b"deps/x.rmeta", b"data/x.json"];
        assert_eq!(fields, kinds.into_iter().zip(paths).collect::<Vec<_>>());
        let mut version = valid.clone();
        version[5] = 2;
        assert_eq!(file_fields(&version), None, "another version");
        for end in 0..valid.len() {
            assert_eq!(file_fields(&valid[..end]), None, "cut at {end}");
        }
        let mut trailing = valid.clone();
        trailing.push(0);
        assert_eq!(file_fields(&trailing), None, "bytes after the end");
        let mut past = encoded(&[(1, "/w/x.json", None)], &[]);
        past[11..15].copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(file_fields(&past), None, "a length past the end");
        for path in ["/w/x.json", "w/x.json"] {
            let mut kind = encoded(&[(1, path, None)], &[]);
            kind[10] = 3;
            assert_eq!(file_fields(&kind), None, "another kind: {path}");
        }
        for kind in [0, 2] {
            assert_eq!(file_fields(&encoded(&[(kind, "/w/x.json", None)], &[])), None, "an absolute path of kind {kind}");
        }
        for path in ["", "../x.json", "data/../../x.json", "./x.json"] {
            assert_eq!(file_fields(&encoded(&[(2, path, None)], &[])), None, "a workspace path that is not plain: {path}");
        }
        let mut flag = encoded(&[(1, "/w/x.json", None)], &[]);
        flag[24] = 2;
        assert_eq!(file_fields(&flag), None, "another checksum flag");
        Ok(())
    }

    #[test]
    fn a_unit_whose_old_sources_the_new_line_has_moves_and_stays_fresh() -> anyhow::Result<()> {
        let root = scratch("moved");
        let (old_line, new_line) = (root.join("old"), root.join("new"));
        let target = new_line.join("target");
        let files = [
            "Cargo.toml",
            "tools/clippy.toml",
            "tools/late.toml",
            "crates/http/openapi.json",
            "crates/http/Cargo.toml",
            "CHANGELOG.md",
            "outside.json",
            "src/lib.rs",
            "crates/a/src/lib.rs",
            "crates/a/src/v1.bin",
        ];
        for line in [&old_line, &new_line] {
            fs::create_dir_all(line.join("tools"))?;
            fs::create_dir_all(line.join("crates/http"))?;
            fs::create_dir_all(line.join("crates/a/src"))?;
            fs::create_dir_all(line.join("src"))?;
            for file in files {
                fs::write(line.join(file), "same")?;
            }
        }
        fs::write(root.join("outside.json"), "same")?;
        fs::write(old_line.join("tools/other.toml"), "b\n")?;
        fs::write(new_line.join("tools/other.toml"), "a\n")?;
        let (o, n) = (old_line.display().to_string(), new_line.display().to_string());
        let d = format!("{o}/target/debug/deps");
        let digest = format!("blake3={}", "0".repeat(64));
        let lib = (0, "src/lib.rs", None);
        // unit <stem> <package> <text sources> <binary paths>: a package folder `<package>` in both lines; rustc names
        // a sibling include relative to the workspace, cargo by its absolute path.
        let add = |stem: &str, package: &str, sources: &str, binary: &[String]| {
            for line in [&old_line, &new_line] {
                fs::create_dir_all(line.join(package).join("src"))?;
                fs::write(line.join(package).join("Cargo.toml"), format!("[package]\nname = \"{package}\"\n"))?;
                fs::write(line.join(package).join("src/lib.rs"), "")?;
                set_time(&line.join(package).join("src/lib.rs"), std::time::SystemTime::UNIX_EPOCH)?;
            }
            unit(&target, stem, package, &format!("{d}/{stem}.d: {package}/src/lib.rs {sources}\n\n{package}/src/lib.rs:\n"));
            let hash = stem.rsplit_once('-').map_or(stem, |(_, h)| h);
            let dep = target.join(format!("debug/.fingerprint/{package}-{hash}/dep-lib-{package}"));
            let kind = |p: &str| if p.starts_with('/') { 1 } else { 0 };
            let mut fields: Vec<(u8, &str, Option<(u64, &str)>)> = binary.iter().map(|p| (kind(p), p.as_str(), None)).collect();
            fields.push(lib);
            fs::write(&dep, encoded(&fields, &[]))?;
            anyhow::Ok(dep)
        };
        let include = |root: &str| format!("{root}/crates/a/src/../../http/openapi.json");
        // Moves: a sibling include with a checksum and an env record with the old path (both stay); the workspace
        // manifest and the clippy config that clippy names by their absolute path.
        let mut deps = Vec::new();
        let store_dep = add("store-dddddddddddddddd", "store", "crates/a/src/../../http/openapi.json", &[])?;
        let env_value = format!("{o}/kept");
        let store =
            |root: &str| encoded(&[(1, &include(root), Some((2, digest.as_str()))), lib], &[("K", Some(env_value.as_str()))]);
        fs::write(&store_dep, store(&o))?;
        let tools = |root: &str| vec![format!("{root}/tools/clippy.toml"), format!("{root}/Cargo.toml")];
        let dep = add("json-aaaaaaaaaaaaaaaa", "json", "", &tools(&o))?;
        // Stale: other bytes there, or none; an old file newer than the dep-info (cargo would have built it again at
        // the old place); a path that rustc compiled in as written; a `..` out of the workspace; a compiled-in path
        // next to a source that could move; a value of a build script in the old target folder; another format.
        deps.push(add("lint-bbbbbbbbbbbbbbbb", "lint", "tools/other.toml", &[format!("{o}/tools/other.toml")])?);
        deps.push(add("gone-cccccccccccccccc", "gone", "tools/missing.toml", &[format!("{o}/tools/missing.toml")])?);
        deps.push(add("late-eeeeeeeeeeeeeeee", "late", "tools/late.toml", &[format!("{o}/tools/late.toml")])?);
        for (stem, path) in [
            ("abs-0000000000000069", "crates/http/openapi.json"),
            ("abs-000000000000006b", "crates/http/Cargo.toml"),
            ("abs-000000000000006c", "target/../CHANGELOG.md"),
        ] {
            deps.push(add(stem, "abs", &format!("{o}/{path}"), &[format!("{o}/{path}")])?);
        }
        // An absolute include through a link into the old line, next to a sibling include that could move.
        std::os::unix::fs::symlink(&old_line, root.join("alias"))?;
        let aliased = format!("crates/a/src/../../http/openapi.json {}/alias/crates/http/openapi.json", root.display());
        deps.push(add("alias-000000000000006d", "alias", &aliased, &[include(&o)])?);
        // A source that was a link to the package's `schema.bin` when cargo built the unit (it watches `schema.bin`)
        // and is a file now.
        for line in [&old_line, &new_line] {
            fs::write(line.join("crates/a/src/schema.bin"), "same")?;
        }
        let linked = "crates/a/src/../../http/openapi.json crates/a/src/schema.bin";
        // A crate root that was a link to the package's `lib.rs` (cargo watches `lib.rs`) and is a file now: the only
        // package folder that fits has no manifest.
        for line in [&old_line, &new_line] {
            fs::create_dir_all(line.join("inc/src"))?;
            fs::write(line.join("inc/Cargo.toml"), "")?;
            fs::write(line.join("inc/src/lib.rs"), "")?;
        }
        unit(&target, "root-000000000000006f", "root", &format!("{d}/root-000000000000006f.d: inc/src/lib.rs crates/a/src/../../http/openapi.json\n"));
        let root_dep = target.join("debug/.fingerprint/root-000000000000006f/dep-lib-root");
        fs::write(&root_dep, encoded(&[(0, "lib.rs", None), (1, &include(&o), None)], &[]))?;
        deps.push(root_dep);
        // A crate root in a folder of another package (`[lib] path = "compat/lib.rs"`, once a link to `lib.rs`).
        for line in [&old_line, &new_line] {
            fs::create_dir_all(line.join("nest/compat"))?;
            fs::write(line.join("nest/Cargo.toml"), "[package]\nname = \"nest\"\n")?;
            fs::write(line.join("nest/compat/Cargo.toml"), "[package]\nname = \"compat\"\n")?;
            fs::write(line.join("nest/compat/lib.rs"), "")?;
        }
        unit(&target, "nest-0000000000000070", "nest", &format!("{d}/nest-0000000000000070.d: nest/compat/lib.rs crates/a/src/../../http/openapi.json\n"));
        let nest_dep = target.join("debug/.fingerprint/nest-0000000000000070/dep-lib-nest");
        fs::write(&nest_dep, encoded(&[(0, "lib.rs", None), (1, &include(&o), None)], &[]))?;
        deps.push(nest_dep);
        // A package input that differs between the lines (an ignored local file), next to a movable sibling.
        let local = "local/local-settings.txt crates/a/src/../../http/openapi.json";
        deps.push(add("local-0000000000000071", "local", local, &[include(&o), "local-settings.txt".into()])?);
        for (line, value) in [(&old_line, "a"), (&new_line, "b")] {
            fs::write(line.join("local/local-settings.txt"), value)?;
            set_time(&line.join("local/local-settings.txt"), std::time::SystemTime::UNIX_EPOCH)?;
        }
        deps.push(add("link-000000000000006e", "link", linked, &[include(&o), "schema.bin".into()])?);
        deps.push(add(
            "out-000000000000006a",
            "out",
            "crates/a/src/../../../../outside.json",
            &[format!("{o}/crates/a/src/../../../../outside.json")],
        )?);
        deps.push(add("both-ffffffffffffffff", "both", "", &tools(&o))?);
        fs::write(
            target.join("debug/deps/both-ffffffffffffffff.d"),
            format!("{d}/both-ffffffffffffffff.d: src/lib.rs\n\n# env-dep:CARGO_MANIFEST_DIR={o}/both\n"),
        )?;
        let bad = add("bad-0000000000000068", "bad", "", &tools(&o))?;
        let mut other = fs::read(&bad)?;
        other[5] = 2;
        fs::write(&bad, other)?;
        // Cargo gives the dep-info the time when the build started; the old files are older, but one.
        let build = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        for file in files.iter().chain(&["tools/other.toml"]) {
            set_time(&old_line.join(file), build - std::time::Duration::from_secs(60))?;
        }
        set_time(&old_line.join("tools/late.toml"), build + std::time::Duration::from_secs(1))?;
        set_time(&root.join("outside.json"), build - std::time::Duration::from_secs(60))?;
        for entry in fs::read_dir(target.join("debug/deps"))? {
            set_time(&entry?.path(), build)?;
        }
        for dep in deps.iter().chain([&dep, &store_dep, &bad]) {
            set_time(&dep, build)?;
        }
        assert_eq!(relocate(&target, &target)?, Relocated { rewritten: 2, stale: 14, note: None });
        assert!(fresh(&target, "json", "aaaaaaaaaaaaaaaa"), "json");
        assert!(fresh(&target, "store", "dddddddddddddddd"), "store");
        let stale = [
            "lint-bbbbbbbbbbbbbbbb",
            "gone-cccccccccccccccc",
            "late-eeeeeeeeeeeeeeee",
            "abs-0000000000000069",
            "abs-000000000000006b",
            "abs-000000000000006c",
            "alias-000000000000006d",
            "link-000000000000006e",
            "root-000000000000006f",
            "nest-0000000000000070",
            "local-0000000000000071",
            "out-000000000000006a",
            "both-ffffffffffffffff",
            "bad-0000000000000068",
        ];
        for (package, hash) in stale.iter().filter_map(|s| s.split_once('-')) {
            assert!(!fresh(&target, package, hash), "{package} is stale");
        }
        assert_eq!(fs::read(&dep)?, encoded(&[(1, &tools(&n)[0], None), (1, &tools(&n)[1], None), lib], &[]));
        assert_eq!(fs::metadata(&dep)?.modified()?, build, "the time stays");
        assert_eq!(fs::read(&store_dep)?, store(&n), "only the file path moves");
        let moved = fs::read_to_string(target.join("debug/deps/json-aaaaaaaaaaaaaaaa.d"))?;
        assert_eq!(
            moved,
            format!("{n}/target/debug/deps/json-aaaaaaaaaaaaaaaa.d: json/src/lib.rs \n\njson/src/lib.rs:\n"),
            "the target moves"
        );
        // At the new place the unit names no old place.
        assert_eq!(relocate(&target, &target)?, Relocated { rewritten: 0, stale: 0, note: None });
        assert!(fresh(&target, "json", "aaaaaaaaaaaaaaaa"));
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_second_move_starts_where_the_first_one_put_the_unit() -> anyhow::Result<()> {
        let root = scratch("two-moves");
        let lines = [root.join("a"), root.join("b c"), root.join("d")];
        for line in &lines {
            fs::create_dir_all(line.join("shared"))?;
            fs::create_dir_all(line.join("u/src"))?;
            fs::write(line.join("u/src/lib.rs"), "")?;
            fs::write(line.join("u/Cargo.toml"), "[package]\nname = \"u\"\n")?;
            fs::write(line.join("shared/v.txt"), "v")?;
            set_time(&line.join("shared/v.txt"), std::time::SystemTime::UNIX_EPOCH)?;
        }
        let target = root.join("target");
        let a = lines[0].display();
        unit(&target, "u-aaaaaaaaaaaaaaaa", "u", &format!("{a}/target/debug/deps/u-aaaaaaaaaaaaaaaa.d: u/src/lib.rs u/src/../../shared/v.txt\n"));
        let dep = target.join("debug/.fingerprint/u-aaaaaaaaaaaaaaaa/dep-lib-u");
        let file = |line: &Path| {
            encoded(&[(0, "src/lib.rs", None), (1, &format!("{}/u/src/../../shared/v.txt", line.display()), None)], &[])
        };
        fs::write(&dep, file(&lines[0]))?;
        assert_eq!(relocate(&target, &lines[1].join("target"))?, Relocated { rewritten: 1, stale: 0, note: None });
        assert!(fresh(&target, "u", "aaaaaaaaaaaaaaaa"));
        assert_eq!(fs::read(&dep)?, file(&lines[1]));
        let text = fs::read_to_string(target.join("debug/deps/u-aaaaaaaaaaaaaaaa.d"))?;
        let b = lines[1].display();
        assert_eq!(text, format!("{b}/target/debug/deps/u-aaaaaaaaaaaaaaaa.d: u/src/lib.rs u/src/../../shared/v.txt\n"));
        // The next move reads the place where the first one put the unit: a changed file there makes it stale.
        fs::write(lines[2].join("shared/v.txt"), "w")?;
        assert_eq!(relocate(&target, &lines[2].join("target"))?, Relocated { rewritten: 0, stale: 1, note: None });
        assert!(!fresh(&target, "u", "aaaaaaaaaaaaaaaa"));
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_unit_with_a_workspace_relative_file_stays_while_the_new_line_has_it_as_cargo_saw_it() -> anyhow::Result<()> {
        // Cargo 1.101 writes `include_str!("../../data/<name>")` as kind 2 (the real file, relative to the workspace).
        let root = scratch("workspace-relative");
        for (case, name, theirs, fresh_after) in [
            ("the same file", "v", "v", true),
            ("other bytes", "v", "w", false),
            ("a link to another file", "current", "v", false),
        ] {
            let lines = [root.join("a"), root.join("b")];
            for (line, bytes) in lines.iter().zip(["v", theirs]) {
                fs::create_dir_all(line.join("data"))?;
                fs::create_dir_all(line.join("u/src"))?;
                fs::write(line.join("u/src/lib.rs"), "")?;
                fs::write(line.join("u/Cargo.toml"), "[package]\nname = \"u\"\n")?;
                fs::write(line.join("data/v"), bytes)?;
                fs::write(line.join("data/w"), "w")?;
                set_time(&line.join("data/v"), std::time::SystemTime::UNIX_EPOCH)?;
                set_time(&line.join("data/w"), std::time::SystemTime::UNIX_EPOCH)?;
            }
            std::os::unix::fs::symlink("v", lines[0].join("data/current"))?;
            std::os::unix::fs::symlink("w", lines[1].join("data/current"))?;
            let target = root.join("target");
            let a = lines[0].display();
            unit(&target, "u-aaaaaaaaaaaaaaaa", "u", &format!("{a}/target/debug/deps/u-aaaaaaaaaaaaaaaa.d: u/src/lib.rs u/src/../../data/{name}\n"));
            let dep = target.join("debug/.fingerprint/u-aaaaaaaaaaaaaaaa/dep-lib-u");
            let file = encoded(&[(0, "src/lib.rs", None), (2, "data/v", None)], &[]);
            fs::write(&dep, &file)?;
            // Whoever wrote it: the bytes decide. At its own place the unit stays as it is.
            let here = Relocated { rewritten: 0, stale: 0, note: None };
            assert_eq!(relocate(&target, &lines[0].join("target"))?, here, "{case}: at its own place");
            assert!(fresh(&target, "u", "aaaaaaaaaaaaaaaa") && fs::read(&dep)? == file, "{case}: at its own place");
            let moved = Relocated { rewritten: fresh_after.into(), stale: (!fresh_after).into(), note: None };
            assert_eq!(relocate(&target, &lines[1].join("target"))?, moved, "{case}");
            assert_eq!(fresh(&target, "u", "aaaaaaaaaaaaaaaa"), fresh_after, "{case}");
            if fresh_after {
                assert_eq!(fs::read(&dep)?, file, "{case}: cargo's bytes stay");
            }
            fs::remove_dir_all(&root)?;
        }
        Ok(())
    }

    #[test]
    fn a_unit_that_cannot_tell_its_old_line_apart_goes_stale() -> anyhow::Result<()> {
        let root = scratch("same-name");
        let (one, two) = (root.join("one"), root.join("two"));
        for store in [&one, &two] {
            fs::create_dir_all(store.join("shared"))?;
            fs::create_dir_all(store.join("main"))?;
            fs::write(store.join("shared/v.txt"), "v")?;
            set_time(&store.join("shared/v.txt"), std::time::SystemTime::UNIX_EPOCH)?;
        }
        // Line `main` of another store: the shared file is out of that line, even with the same bytes here.
        let target = two.join("main/target");
        let (o, t) = (one.display(), two.display());
        unit(&target, "u-aaaaaaaaaaaaaaaa", "u", &format!("{o}/main/target/debug/deps/u-aaaaaaaaaaaaaaaa.d: src/lib.rs\n"));
        let dep = target.join("debug/.fingerprint/u-aaaaaaaaaaaaaaaa/dep-lib-u");
        fs::write(&dep, encoded(&[(1, &format!("{o}/shared/v.txt"), None)], &[]))?;
        // An old place that is the end of the new one, or relative: no line to tell apart.
        unit(&target, "w-bbbbbbbbbbbbbbbb", "w", "/target/debug/deps/w-bbbbbbbbbbbbbbbb.d: src/lib.rs\n\n# env-dep:CARGO_MANIFEST_DIR=/w\n");
        unit(&target, "r-eeeeeeeeeeeeeeee", "r", "main/target/debug/deps/r-eeeeeeeeeeeeeeee.d: src/lib.rs\n\n# env-dep:CARGO_MANIFEST_DIR=main/r\n");
        // A compiled-in path of an old line whose name has a backslash, which rustc escapes.
        unit(&target, "e-cccccccccccccccc", "e", &format!("{o}/ma\\in/target/debug/deps/e-cccccccccccccccc.d: src/lib.rs\n\n# env-dep:K={o}/ma\\\\in/a\n"));
        // A dep-info that does not name where it was built.
        unit(&target, "m-dddddddddddddddd", "m", "");
        // Built here, but its test runs the binary of another line.
        unit(
            &target,
            "x-ffffffffffffffff",
            "x",
            &format!("{t}/main/target/debug/deps/x-ffffffffffffffff.d: tests/it.rs\n\n# env-dep:CARGO_BIN_EXE_x={o}/main/target/debug/x\n"),
        );
        unit(
            &target,
            "p-0000000000000067",
            "p",
            &format!("{t}/main/target/debug/deps/p-0000000000000067.d: tests/it.rs\n\n# env-dep:CARGO_BIN_EXE_x=placeholder:x\n"),
        );
        assert_eq!(relocate(&target, &target)?, Relocated { rewritten: 0, stale: 6, note: None });
        for (package, hash) in [("u", "aaaaaaaaaaaaaaaa"), ("w", "bbbbbbbbbbbbbbbb"), ("r", "eeeeeeeeeeeeeeee"), ("e", "cccccccccccccccc"), ("m", "dddddddddddddddd"), ("x", "ffffffffffffffff")] {
            assert!(!fresh(&target, package, hash), "{package} is stale");
        }
        assert!(fresh(&target, "p", "0000000000000067"), "a check build names a placeholder");
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn legacy_build_scripts_and_examples_are_checked() -> anyhow::Result<()> {
        let root = scratch("legacy");
        let target = root.join("new/target");
        let old = root.join("old").display().to_string();
        let profile = target.join("debug");
        for (package, hash) in [("s", "aaaaaaaaaaaaaaaa"), ("ex", "bbbbbbbbbbbbbbbb"), ("gone", "cccccccccccccccc")] {
            fs::create_dir_all(profile.join(".fingerprint").join(format!("{package}-{hash}")))?;
            fs::write(profile.join(".fingerprint").join(format!("{package}-{hash}/dep-x")), encoded(&[], &[]))?;
        }
        fs::create_dir_all(profile.join("deps"))?;
        let script = profile.join("build/s-aaaaaaaaaaaaaaaa");
        fs::create_dir_all(&script)?;
        fs::write(
            script.join("build_script_build-aaaaaaaaaaaaaaaa.d"),
            format!("{old}/target/debug/build/s-aaaaaaaaaaaaaaaa/build_script_build-aaaaaaaaaaaaaaaa.d: build.rs\n\n# env-dep:CARGO_MANIFEST_DIR={old}/s\n"),
        )
        ?;
        fs::create_dir_all(profile.join("examples"))?;
        fs::write(
            profile.join("examples/e-bbbbbbbbbbbbbbbb.d"),
            format!("{old}/target/debug/examples/e-bbbbbbbbbbbbbbbb.d: examples/e.rs\n\n# env-dep:CARGO_MANIFEST_DIR={old}/ex\n"),
        )?;
        // `gone` has a binary dep-info but no text one.
        assert_eq!(relocate(&target, &target)?, Relocated { rewritten: 0, stale: 3, note: None });
        assert!(!profile.join(".fingerprint").exists() || fs::read_dir(profile.join(".fingerprint"))?.next().is_none());
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_linked_folder_is_not_read_and_a_hash_in_both_layouts_goes_stale() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;
        let root = scratch("linked-legacy");
        let (old, new, external) = (root.join("old"), root.join("new"), root.join("external"));
        for line in [&old, &new] {
            fs::create_dir_all(line.join("shared"))?;
            fs::write(line.join("shared/v"), "v")?;
            set_time(&line.join("shared/v"), std::time::SystemTime::UNIX_EPOCH)?;
        }
        let profile = new.join("target/debug");
        let hash = "aaaaaaaaaaaaaaaa";
        fs::create_dir_all(profile.join(format!(".fingerprint/ex-{hash}")))?;
        fs::write(
            profile.join(format!(".fingerprint/ex-{hash}/dep-x")),
            encoded(&[(1, &format!("{}/shared/v", old.display()), None)], &[]),
        )?;
        // A movable unit whose dep-info is behind a linked `examples` folder.
        fs::create_dir_all(&external)?;
        let text = format!("{}/target/debug/examples/ex-{hash}.d: src/lib.rs\n", old.display());
        fs::write(external.join(format!("ex-{hash}.d")), &text)?;
        symlink(&external, profile.join("examples"))?;
        fs::create_dir_all(profile.join("deps"))?;
        // A hash in both layouts, with the dep-info of one of them.
        let both = "bbbbbbbbbbbbbbbb";
        fs::create_dir_all(profile.join(format!(".fingerprint/two-{both}")))?;
        fs::create_dir_all(profile.join(format!("build/two/{both}/fingerprint")))?;
        fs::create_dir_all(profile.join(format!("build/two/{both}/out")))?;
        fs::write(
            profile.join(format!("deps/two-{both}.d")),
            format!("{}/target/debug/deps/two-{both}.d: src/lib.rs\n", old.display()),
        )?;
        assert!(relocate(&new.join("target"), &new.join("target")).is_err(), "a linked examples folder");
        assert_eq!(fs::read_to_string(external.join(format!("ex-{hash}.d")))?, text, "the linked dep-info stays");
        fs::remove_file(profile.join("examples"))?;
        assert_eq!(relocate(&new.join("target"), &new.join("target"))?, Relocated { rewritten: 0, stale: 3, note: None });
        assert!(!profile.join(format!(".fingerprint/ex-{hash}")).exists(), "the unit without its dep-info is stale");
        assert!(!profile.join(format!(".fingerprint/two-{both}")).exists());
        assert!(!profile.join(format!("build/two/{both}/fingerprint")).exists());
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_linked_dep_info_folder_fails_the_relocation() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;
        let root = scratch("linked-out");
        let (target, external) = (root.join("new/target"), root.join("external"));
        fs::create_dir_all(&external)?;
        fs::create_dir_all(target.join("debug/.fingerprint"))?;
        symlink(&external, target.join("debug/deps"))?;
        assert!(relocate(&target, &target).is_err(), "a linked deps folder");
        fs::remove_file(target.join("debug/deps"))?;
        let unit = target.join("debug/build/foo/0123456789abcdef");
        fs::create_dir_all(unit.join("fingerprint"))?;
        symlink(&external, unit.join("out"))?;
        assert!(relocate(&target, &target).is_err(), "a linked unit output folder");
        assert!(unit.join("fingerprint").is_dir() && fs::read_dir(&external)?.next().is_none());
        // A profile whose only layout folder is linked: legacy fingerprints, or the unit folders.
        fs::remove_dir_all(target.join("debug"))?;
        fs::create_dir_all(target.join("debug/deps"))?;
        symlink(&external, target.join("debug/.fingerprint"))?;
        assert!(relocate(&target, &target).is_err(), "a linked .fingerprint folder");
        fs::remove_dir_all(target.join("debug"))?;
        fs::create_dir_all(target.join("debug"))?;
        symlink(&external, target.join("debug/build"))?;
        assert!(relocate(&target, &target).is_err(), "a linked build folder");
        assert!(fs::read_dir(&external)?.next().is_none(), "the link target stays");
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_moved_text_moves_only_the_targets() {
        let text = "/o/t/x.d: src/a\\ b.rs /o/c\\ d.rs\n\n/o/t/x: src/a\\ b.rs\n\n/o/c\\ d.rs:\n# env-dep:K=/o/k\n";
        assert_eq!(
            move_text(text, Path::new("/o"), Path::new("/n m")),
            "/n m/t/x.d: src/a\\ b.rs /o/c\\ d.rs\n\n/n m/t/x: src/a\\ b.rs\n\n/o/c\\ d.rs:\n# env-dep:K=/o/k\n"
        );
    }

    #[test]
    fn a_path_with_a_space_is_one_path() {
        assert_eq!(paths(r"a/b\ c.rs d.rs").collect::<Vec<_>>(), vec!["a/b c.rs", "d.rs"]);
    }
}
