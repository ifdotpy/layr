//! Remove the build output of a profile folder (`target/<...>/<profile>`) that no standard command
//! needs. The rule is an allowlist: an entry stays only when a listed unit needs it. See docs/retest.md,
//! "Sweeping stale build output".

use super::layout::{entries as read_dir, Layout};
use anyhow::{bail, Context, Result};
use layr_adapter::transaction::visit_inodes;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Cargo's build lock in a profile folder.
const LOCK: &str = ".cargo-lock";
/// Folders of a profile folder with one entry per unit: `<package>-<hash>`.
const UNIT_FOLDERS: [&str; 2] = [".fingerprint", "build"];
/// Folders with the output files of the units.
const OUTPUT_FOLDERS: [&str; 2] = ["deps", "examples"];
/// Folder of the incremental sessions: one folder per crate, named `<crate>-<stable id>`.
const INCREMENTAL: &str = "incremental";
/// Crate types whose outputs cargo names without a unit hash (`deps/libcrate.rlib`).
const LIB_KINDS: [&str; 6] = ["lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"];

/// The cargo hash of a file or folder name: the 16 hex digits after the last `-` of the name before
/// its first `.`. `None` for a name without one, such as `incremental/<crate>-<base 36>`.
pub fn unit_hash(name: &str) -> Option<&str> {
    let stem = name.split('.').next()?;
    stem.rsplit_once('-').map(|(_, hash)| hash).filter(|hash| super::layout::hash(hash))
}

/// The outputs that one listing needs in one profile folder.
#[derive(Debug, Default, PartialEq)]
pub struct Live {
    /// Unit hashes whose entries stay: `.fingerprint`, `build`, hashed `deps` and `examples` files.
    pub hashes: BTreeSet<String>,
    /// Outputs that cargo names, relative to the profile folder (`app`, `deps/libx-<hash>.rlib`).
    pub paths: BTreeSet<PathBuf>,
    /// Crates whose library outputs have no hash in their names (`deps/libx.rlib`, `libx.dylib`).
    pub crates: BTreeSet<String>,
    /// The crate names (`-` as `_`) of every target that a message names: their incremental folders stay.
    pub targets: BTreeSet<String>,
}

impl Live {
    fn merge(&mut self, other: Live) {
        self.hashes.extend(other.hashes);
        self.paths.extend(other.paths);
        self.crates.extend(other.crates);
        self.targets.extend(other.targets);
    }
}

/// The live set of each profile folder, keyed by the folder's path.
pub type Plans = BTreeMap<PathBuf, Live>;

/// Whether removing `path` keeps every profile folder of `plans` (it is none of them and holds none: the target folder
/// of another command can be in a profile's `incremental` folder, or be a top folder that only cargo's settings name)
/// and every folder of `keep` with what is in it.
pub fn holds_no_profile(plans: &Plans, keep: &[PathBuf], path: &Path) -> bool {
    !plans.keys().any(|profile| profile.starts_with(path)) && !keep.iter().any(|k| k.starts_with(path) || path.starts_with(k))
}

/// Merges the live sets of several listings.
pub fn merge(into: &mut Plans, plans: Plans) {
    for (profile, live) in plans {
        into.entry(profile).or_default().merge(live);
    }
}

/// The target name of a `--message-format json` line that is a unit which is not fresh (`fresh: false`).
/// A listing that reports one has built that unit, so its live set is not a fact about the build.
pub fn not_fresh(line: &str) -> Option<String> {
    let v: Value = serde_json::from_str(line).ok()?;
    let stale = v["reason"] == "compiler-artifact" && v["fresh"].as_bool() == Some(false);
    stale.then(|| v["target"]["name"].as_str().unwrap_or("?").to_string())
}

/// The live set of each profile folder under `target`, from the `--message-format json` lines of a build or a
/// listing. Every output that cargo names is live, in the profile folder that holds it. One message is one unit: its
/// hash is in the name (or the folder) of a file it names. A message that names only files without a hash (an
/// uplifted bin) names the unit whose hashed output is the same file (cargo uplifts by a hard link); without one,
/// every unit of that target stays, and with none the plan fails. Unknown messages are left out; a line that is no JSON,
/// or a folder that cannot be read, fails the plan.
pub fn plan(target: &Path, messages: &str) -> Result<Plans> {
    let mut plans = Plans::new();
    let mut links: BTreeMap<PathBuf, BTreeMap<(u64, u64), String>> = BTreeMap::new();
    for line in messages.lines().filter(|line| !line.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).context("invalid Cargo JSON output")?;
        match v["reason"].as_str() {
            Some("compiler-artifact") => {
                let name = v["target"]["name"].as_str().unwrap_or_default().to_string();
                let kinds: Vec<&str> = v["target"]["kind"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                let lib = kinds.iter().any(|k| LIB_KINDS.contains(k));
                let marker = if lib {
                    "lib"
                } else if kinds.contains(&"example") {
                    "example"
                } else {
                    "bin"
                };
                let files: Vec<PathBuf> = v["filenames"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .chain(v["executable"].as_str().map(|_| &v["executable"]))
                    .filter_map(Value::as_str)
                    .map(PathBuf::from)
                    .collect();
                let mut hashes = BTreeSet::new();
                let mut unhashed = Vec::new();
                for p in &files {
                    let profile = profile_of(target, p, &plans)?;
                    let live = plans.entry(profile.clone()).or_default();
                    let rel = p.strip_prefix(&profile)?;
                    live.paths.insert(rel.to_path_buf());
                    live.targets.insert(name.replace('-', "_"));
                    // An uplifted copy (a bin, an example) has the target's name, which may end like a hash.
                    let uplifted = file_name(p).and_then(|f| f.split('.').next()) == Some(name.as_str());
                    // Below the profile folder: a profile's own name can end like a hash too.
                    match hash_of_output(rel).filter(|_| !uplifted) {
                        Some(h) => {
                            hashes.insert(h);
                        }
                        None => {
                            if lib {
                                live.crates.insert(name.clone());
                            }
                            unhashed.push((profile, p));
                        }
                    }
                }
                for (profile, p) in unhashed.into_iter().filter(|_| hashes.is_empty()) {
                    if !links.contains_key(&profile) {
                        links.insert(profile.clone(), hashed_inodes(&profile)?);
                    }
                    let linked = ino(p)?.and_then(|i| links[&profile].get(&i).cloned());
                    let live = plans.entry(profile.clone()).or_default();
                    let units = match linked {
                        Some(h) => vec![h],
                        None => marked(&profile, marker, &name)?,
                    };
                    // An output whose unit cannot be found is no fact about the folder: no plan.
                    anyhow::ensure!(!units.is_empty(), "no unit for the output {}", p.display());
                    live.hashes.extend(units);
                }
                if let Some(profile) = files.first().and_then(|p| plans.keys().find(|k| p.starts_with(k)).cloned()) {
                    plans.entry(profile).or_default().hashes.extend(hashes);
                }
            }
            Some("build-script-executed") => {
                let out = v["out_dir"].as_str().map(PathBuf::from).context("Cargo build script has no output folder")?;
                let profile = profile_of(target, &out, &plans)?;
                let live = plans.entry(profile.clone()).or_default();
                let rel = out.strip_prefix(&profile)?;
                live.paths.insert(rel.to_path_buf());
                let unit = Layout::build_script_unit(&rel.to_string_lossy());
                live.hashes.insert(unit.with_context(|| format!("no unit for the build script output {}", out.display()))?);
            }
            _ => {}
        }
    }
    Ok(plans)
}

/// The profile folder of an output path under `target`: the first folder that holds `.fingerprint`.
fn profile_of(target: &Path, p: &Path, plans: &Plans) -> Result<PathBuf> {
    let rel = p.strip_prefix(target).with_context(|| format!("output outside the target folder: {}", p.display()))?;
    if let Some(profile) = plans.keys().find(|profile| p.starts_with(profile)) {
        return Ok(profile.clone());
    }
    let n = rel.components().count();
    let mut dir = target.to_path_buf();
    for c in rel.components().take(n.saturating_sub(1)) {
        dir.push(c);
        if Layout::has_units(&dir) {
            return Ok(dir);
        }
    }
    bail!("no profile folder for the output {}", p.display())
}

fn file_name(p: &Path) -> Option<&str> {
    p.file_name()?.to_str()
}

/// The unit hash of an output: in its file name, or in the name of its folder (`build/<package>-<hash>/out`).
fn hash_of_output(p: &Path) -> Option<String> {
    let file = file_name(p)?;
    let folder = p.parent().and_then(file_name);
    unit_hash(file).or_else(|| folder.and_then(unit_hash)).map(String::from)
}

/// The unit hash of each output file of a profile folder by its inode: the hashed files of `deps` and `examples`, and
/// every file of a unit directory (`build/<package>/<hash>/out`).
fn hashed_inodes(profile: &Path) -> std::io::Result<BTreeMap<(u64, u64), String>> {
    let mut out = BTreeMap::new();
    for folder in OUTPUT_FOLDERS {
        // An uplifted copy shares its unit's inode under a name that the hashed one extends: the longer name wins.
        let mut entries = read_dir(&profile.join(folder))?;
        entries.sort_by_key(|e| std::cmp::Reverse(e.file_name().len()));
        for e in entries {
            if let (Some(h), Some(i)) = (unit_hash(&name_of(&e)), ino(&e.path())?) {
                out.entry(i).or_insert_with(|| h.to_string());
            }
        }
    }
    for unit in Layout::units(profile)?.into_iter().filter(|u| u.layout == Layout::UnitDirectories) {
        for e in read_dir(&unit.outputs)? {
            if let Some(i) = ino(&e.path())? {
                out.insert(i, unit.hash.clone());
            }
        }
    }
    Ok(out)
}

/// The units whose fingerprint folder holds the marker `<kind>-<name>` (with `-` or `_` in the name).
fn marked(profile: &Path, kind: &str, name: &str) -> std::io::Result<Vec<String>> {
    let markers = [format!("{kind}-{name}"), format!("{kind}-{}", name.replace('-', "_"))];
    let mut out = Vec::new();
    for unit in Layout::units(profile)? {
        for m in &markers {
            match unit.fingerprint.join(m).symlink_metadata() {
                Ok(meta) if meta.is_file() => {
                    out.push(unit.hash.clone());
                    break;
                }
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
    }
    Ok(out)
}

/// Everything that a sweep of `profile` removes, as whole entries that do not overlap. The live set decides
/// what stays: the listed outputs, cargo's lock, the entries of the live units and the unhashed files of live
/// libraries. An incremental folder (`incremental/<crate>-<id>`) stays whole while a message names a target of its
/// crate: its sessions name no unit. An empty live set removes nothing: a build that names no output is not a fact about the
/// folder. A folder that cannot be read fails the plan.
pub fn doomed(profile: &Path, live: &Live) -> std::io::Result<Vec<PathBuf>> {
    if live.paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for e in read_dir(profile)? {
        let (name, path) = (name_of(&e), e.path());
        // A folder at the top of a profile is cargo's own or unknown (the target folder of another command): it stays.
        let dep_info = name.strip_suffix(".d").is_some_and(|b| live.paths.contains(Path::new(b)));
        if e.file_type()?.is_dir() || is_cargo_lock(&name) || dep_info || live.paths.contains(Path::new(&name)) {
            continue;
        }
        out.push(path);
    }
    let units = Layout::units(profile)?;
    for folder in UNIT_FOLDERS {
        for e in read_dir(&profile.join(folder))? {
            let path = e.path();
            if folder == "build" && e.file_type()?.is_dir() {
                let nested: Vec<_> = units
                    .iter()
                    .filter(|u| u.layout == Layout::UnitDirectories && u.directory.parent() == Some(path.as_path()))
                    .collect();
                if !nested.is_empty() || unit_hash(&name_of(&e)).is_none() {
                    for unit in nested {
                        if !live.hashes.contains(&unit.hash) {
                            out.push(unit.directory.clone());
                        }
                    }
                    continue;
                }
            }
            if !unit_hash(&name_of(&e)).is_some_and(|h| live.hashes.contains(h)) {
                out.push(path);
            }
        }
    }
    for e in read_dir(&profile.join(INCREMENTAL))? {
        let name = name_of(&e);
        if name.rsplit_once('-').is_some_and(|(c, _)| !live.targets.contains(c)) {
            out.push(e.path());
        }
    }
    for folder in OUTPUT_FOLDERS {
        for e in read_dir(&profile.join(folder))? {
            let (name, path) = (name_of(&e), e.path());
            // A folder without a unit hash is no output of cargo's (the target folder of another command): it stays.
            let keep = (e.file_type()?.is_dir() && unit_hash(&name).is_none())
                || live.paths.contains(&Path::new(folder).join(&name))
                || unit_hash(&name).is_some_and(|h| live.hashes.contains(h))
                || live.crates.iter().any(|c| crate_file(&name, c));
            if !keep {
                out.push(path);
            }
        }
    }
    Ok(out)
}

/// An unhashed output of the crate `c` in `deps`: `lib<c>.<ext>` (the file that cargo compares, and its uplifted copy),
/// `<c>.d` (its dep-info) or one of its object files (`<c>.<cgu>.<build>.rcgu.o`).
fn crate_file(name: &str, c: &str) -> bool {
    name == format!("{c}.d")
        || name.strip_prefix(&format!("lib{c}.")).is_some_and(|ext| !ext.is_empty() && !ext.contains('-'))
        || name.strip_prefix(&format!("{c}.")).is_some_and(|rest| rest.ends_with(".rcgu.o"))
}

/// Cargo's lock files in a profile folder: `.cargo-lock`, `.cargo-build-lock`, `.cargo-artifact-lock`.
fn is_cargo_lock(name: &str) -> bool {
    name.starts_with(".cargo-") && name.ends_with("lock")
}

/// What a sweep did: the bytes that its removals freed, the entries it could not remove, and the profile folders it
/// skipped because their lock was not free (busy, or no lock file).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Swept {
    pub freed: u64,
    pub failed: usize,
    pub busy: usize,
}

/// Remove the entries of the profile folder `profile` that `live` does not need (counted, not removed, with `dry`). An
/// inode frees its bytes when every one of its links is removed; an entry whose removal failed frees none of its bytes.
#[cfg(test)]
fn sweep(profile: &Path, live: &Live, dry: bool) -> Swept {
    remove_all(&doomed(profile, live).unwrap_or_default(), dry)
}

/// Removes `doomed` (counts only, with `dry`): the bytes of the inodes whose every link went, and the removals that
/// failed.
pub fn remove_all(doomed: &[PathBuf], dry: bool) -> Swept {
    let freed = freed_inodes(doomed);
    let failed: Vec<&PathBuf> = doomed.iter().filter(|p| !dry && remove(p).is_err()).collect();
    // An inode that a failed removal kept frees nothing.
    let mut kept = BTreeMap::new();
    for p in &failed {
        visit_inodes(p, &mut kept);
    }
    let freed = freed.iter().filter(|(ino, _)| !kept.contains_key(*ino)).map(|(_, len)| len).sum();
    Swept { freed, failed: failed.len(), busy: 0 }
}

/// The inodes that removing `paths` frees, with their bytes: a file's inode goes when every link to it is in `paths`.
fn freed_inodes(paths: &[PathBuf]) -> BTreeMap<(u64, u64), u64> {
    // (dev, ino) -> (links removed, links in total, bytes)
    let mut doomed: BTreeMap<(u64, u64), (u64, u64, u64)> = BTreeMap::new();
    for p in paths {
        visit_inodes(p, &mut doomed);
    }
    doomed.into_iter().filter(|(_, (removed, links, _))| removed == links).map(|(ino, (_, _, len))| (ino, len)).collect()
}

#[cfg(test)]
fn freed_by(paths: &[PathBuf]) -> u64 {
    freed_inodes(paths).values().sum()
}

/// Removes `p`.
fn remove(p: &Path) -> std::io::Result<()> {
    match p.symlink_metadata() {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        // Gone meanwhile: nothing to remove.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn ino(p: &Path) -> std::io::Result<Option<(u64, u64)>> {
    let m = p.symlink_metadata()?;
    Ok(m.is_file().then(|| (m.dev(), m.ino())))
}

fn name_of(e: &std::fs::DirEntry) -> String {
    e.file_name().to_string_lossy().into_owned()
}

/// Cargo's build lock of the profile folder `debug`, held by this process until `unlock_all`. It is taken without
/// waiting: `None` when another cargo holds it, or when the folder has no lock file yet.
pub fn lock(debug: &Path) -> Result<Option<File>> {
    let lock = match File::open(debug.join(LOCK)) {
        Ok(lock) => lock,
        // No lock file yet: no build of this folder finished, so it is not swept.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("cannot open the cargo build lock"),
    };
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e).context("cannot lock the cargo build lock"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    const H1: &str = "0123456789abcdef";
    const H2: &str = "fedcba9876543210";
    const H3: &str = "1111111111111111";
    const H4: &str = "2222222222222222";

    fn touch(p: &Path, n: usize) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![b'x'; n]).unwrap();
    }

    fn at(p: &Path, secs: u64) {
        File::open(p).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    }

    fn names(dir: &Path) -> BTreeSet<String> {
        read_dir(dir).unwrap_or_default().iter().map(name_of).collect()
    }

    /// A new folder for each call. `cargo test` runs the tests of this binary in one process, so the
    /// process id alone does not separate two tests that use the same name.
    fn tempdir(n: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let k = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("layr-retest-sweep-{n}-{}-{k}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// A profile folder with a live unit (H1) and a unit that is not live (H2) in every folder cargo uses,
    /// and every kind of stale output. Returns the folder, the live set, and the bytes that the sweep frees.
    fn fake_debug(n: &str) -> (PathBuf, Live, u64) {
        let debug = tempdir(n).join("debug");
        for h in [H1, H2] {
            touch(&debug.join(format!(".fingerprint/lib-a-{h}/dep-lib-a")), 10);
            touch(&debug.join(format!("build/lib-a-{h}/out/bindgen.rs")), 10);
        }
        touch(&debug.join(format!("deps/liblib_a-{H1}.rlib")), 10);
        touch(&debug.join(format!("deps/liblib_a-{H1}.rmeta")), 10);
        touch(&debug.join(format!("deps/lib_a-{H1}.d")), 10);
        touch(&debug.join(format!("deps/lib_a-{H1}.dSYM/Contents/x")), 10);
        touch(&debug.join(format!("examples/ex-{H1}")), 10);
        touch(&debug.join(format!("deps/liblib_a-{H2}.rlib")), 10);
        touch(&debug.join(format!("deps/lib_a-{H2}.d")), 10);
        touch(&debug.join(format!("examples/ex-{H2}")), 10);
        // Outputs with no hash: never listed, so removed. A stale top-level bin and example copy too.
        touch(&debug.join("deps/notes.txt"), 10);
        touch(&debug.join("examples/ex.d"), 10);
        touch(&debug.join("libgone.a"), 10);
        touch(&debug.join("stale-bin"), 10);
        touch(&debug.join(".cargo-lock"), 0);
        let live = Live {
            hashes: BTreeSet::from([H1.to_string()]),
            paths: BTreeSet::from([PathBuf::from("deps/liblib_a-0123456789abcdef.rlib")]),
            ..Default::default()
        };
        let freed = 90;
        (debug, live, freed)
    }

    #[test]
    fn new_layout_keeps_every_file_of_a_live_unit() {
        let profile = tempdir("unit-objects").join("debug");
        let unit = profile.join(format!("build/foo/{H1}"));
        let old = unit.join(format!("out/foo-{H1}.a.old.rcgu.o"));
        let new = unit.join(format!("out/foo-{H1}.a.new.rcgu.o"));
        touch(&old, 10);
        touch(&new, 10);
        at(&old, 100);
        at(&new, 200);
        touch(&unit.join("fingerprint/lib-foo"), 1);
        let artifact = unit.join(format!("out/libfoo-{H1}.rlib"));
        touch(&artifact, 10);
        let live = Live {
            hashes: BTreeSet::from([H1.into()]),
            paths: BTreeSet::from([artifact.strip_prefix(&profile).unwrap().to_path_buf()]),
            ..Default::default()
        };
        sweep(&profile, &live, false);
        assert!(old.exists() && new.exists() && artifact.exists());
        let _ = std::fs::remove_dir_all(profile.parent().unwrap());
    }

    #[test]
    fn unit_hash_reads_cargo_hashes_only() {
        assert_eq!(unit_hash(&format!("libfoo-{H1}.rlib")), Some(H1));
        assert_eq!(unit_hash(&format!("foo-{H1}.cgu.1aaa.rcgu.o")), Some(H1));
        assert_eq!(unit_hash(&format!("lib-a-{H1}")), Some(H1));
        assert_eq!(unit_hash("app-0tw3p7axdwsy8"), None);
        assert_eq!(unit_hash("notes.txt"), None);
        assert_eq!(unit_hash("short-abc.rlib"), None);
    }

    #[test]
    fn plan_names_the_outputs_of_the_messages_per_profile() {
        let (debug, _, _) = fake_debug("plan");
        let target = debug.parent().unwrap().to_path_buf();
        let d = debug.display().to_string();
        // An uplifted bin and a dylib with no hash in their names keep every unit of their target; a build script.
        touch(&debug.join(format!("deps/app-{H3}")), 7);
        touch(&debug.join("app"), 7);
        touch(&debug.join(format!(".fingerprint/app-{H3}/bin-app")), 1);
        touch(&debug.join("libdy.dylib"), 9);
        touch(&debug.join(format!(".fingerprint/dy-{H4}/lib-dy")), 1);
        touch(&debug.join(format!(".fingerprint/dy-{H2}/lib-dy")), 1);
        let msgs = [
            serde_json::json!({"reason": "compiler-artifact", "target": {"name": "app", "kind": ["bin"]}, "filenames": [format!("{d}/app")], "executable": format!("{d}/app")}),
            serde_json::json!({"reason": "compiler-artifact", "target": {"name": "dy", "kind": ["dylib"]}, "filenames": [format!("{d}/libdy.dylib")], "executable": null}),
            serde_json::json!({"reason": "build-script-executed", "out_dir": format!("{d}/build/lib-a-{H1}/out")}),
            serde_json::json!({"reason": "build-finished", "success": true}),
        ];
        let text = msgs.iter().map(|m| m.to_string()).collect::<Vec<_>>().join("\n");
        let plans = plan(&target, &text).unwrap();
        let live = &plans[&debug];
        assert!(live.hashes.contains(H3) && live.hashes.contains(H1), "{live:?}");
        assert!(live.hashes.contains(H4) && live.hashes.contains(H2), "{live:?}");
        assert!(live.paths.contains(Path::new("app")) && live.paths.contains(Path::new("libdy.dylib")), "{live:?}");
        assert!(live.paths.contains(Path::new("build/lib-a-0123456789abcdef/out")), "{live:?}");
        std::fs::remove_dir_all(debug.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_uplifted_bin_whose_name_ends_in_a_hash_names_its_own_unit() -> Result<()> {
        let (debug, _, _) = fake_debug("plan-uplift-hash");
        let target = debug.parent().context("a target folder")?.to_path_buf();
        let bin = format!("app-{H1}");
        touch(&debug.join(format!("deps/app-{H3}")), 7);
        std::fs::hard_link(debug.join(format!("deps/app-{H3}")), debug.join(&bin))?;
        let msg = serde_json::json!({"reason": "compiler-artifact", "target": {"name": bin, "kind": ["bin"]},
            "filenames": [debug.join(&bin)], "executable": debug.join(&bin)});
        let hashes = &plan(&target, &msg.to_string())?[&debug].hashes;
        assert!(hashes.contains(H3) && !hashes.contains(H1), "{hashes:?}");
        Ok(std::fs::remove_dir_all(target)?)
    }

    #[test]
    fn plan_fails_when_a_marker_of_a_unit_cannot_be_looked_up() -> Result<()> {
        let (debug, _, _) = fake_debug("plan-marker");
        let target = debug.parent().context("a target folder")?.to_path_buf();
        touch(&debug.join("app"), 7);
        touch(&debug.join(format!(".fingerprint/app-{H3}/bin-app")), 1);
        touch(&debug.join(format!(".fingerprint/app-{H4}/bin-app")), 1);
        let msg = serde_json::json!({"reason": "compiler-artifact", "target": {"name": "app", "kind": ["bin"]},
            "filenames": [format!("{}/app", debug.display())], "executable": format!("{}/app", debug.display())});
        let hidden = debug.join(format!(".fingerprint/app-{H4}"));
        std::fs::set_permissions(&hidden, std::os::unix::fs::PermissionsExt::from_mode(0o000))?;
        let planned = plan(&target, &msg.to_string()).map(|plans| plans[&debug].hashes.clone());
        std::fs::set_permissions(&hidden, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        assert!(planned.is_err(), "a unit whose marker cannot be looked up may be the live one: {planned:?}");
        // A unit folder of the new layout under a package folder that can be listed but not searched.
        touch(&debug.join(format!("build/app/{H4}/fingerprint/bin-app")), 1);
        std::fs::set_permissions(debug.join("build/app"), std::os::unix::fs::PermissionsExt::from_mode(0o444))?;
        let planned = plan(&target, &msg.to_string()).map(|plans| plans[&debug].hashes.clone());
        std::fs::set_permissions(debug.join("build/app"), std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        assert!(planned.is_err(), "a unit folder that cannot be looked up: {planned:?}");
        Ok(std::fs::remove_dir_all(target)?)
    }

    #[test]
    fn plan_fails_on_a_line_that_is_no_message_and_a_build_script_without_its_folder() -> Result<()> {
        let (debug, _, _) = fake_debug("plan-strict");
        let target = debug.parent().context("a target folder")?.to_path_buf();
        let artifact = serde_json::json!({"reason": "compiler-artifact", "target": {"name": "lib-a", "kind": ["lib"]},
            "filenames": [format!("{}/deps/liblib_a-{H1}.rlib", debug.display())]});
        let unowned = format!(r#"{{"reason": "build-script-executed", "out_dir": "{}/deps/gen-{H1}/out"}}"#, debug.display());
        for broken in ["Compiling x", r#"{"reason": "build-script-executed"}"#, &unowned] {
            assert!(plan(&target, &format!("{artifact}\n\n{broken}")).is_err(), "{broken}");
        }
        assert!(plan(&target, &format!("{artifact}\n\n")).is_ok(), "an empty line is no message");
        Ok(std::fs::remove_dir_all(target)?)
    }

    #[test]
    fn an_uplifted_bin_names_the_unit_it_is_a_hard_link_of_in_either_layout() {
        let debug = tempdir("uplift").join("debug");
        let target = debug.parent().unwrap().to_path_buf();
        let d = debug.display().to_string();
        // Legacy layout: `debug/app` is a link of `deps/app-H3`; the older unit H2 of the same bin is not live.
        for h in [H2, H3] {
            touch(&debug.join(format!("deps/app-{h}")), 7);
            touch(&debug.join(format!(".fingerprint/app-{h}/bin-app")), 1);
        }
        std::fs::hard_link(debug.join(format!("deps/app-{H3}")), debug.join("app")).unwrap();
        // Unit directories: `debug/tool` is a link of `build/tool/H4/out/tool`; the older unit H1 is not live.
        for h in [H1, H4] {
            touch(&debug.join(format!("build/tool/{h}/out/tool")), 7);
            touch(&debug.join(format!("build/tool/{h}/fingerprint/bin-tool")), 1);
        }
        std::fs::hard_link(debug.join(format!("build/tool/{H4}/out/tool")), debug.join("tool")).unwrap();
        let msg = |name: &str| {
            serde_json::json!({"reason": "compiler-artifact", "target": {"name": name, "kind": ["bin"]},
            "filenames": [format!("{d}/{name}")], "executable": format!("{d}/{name}")})
            .to_string()
        };
        let plans = plan(&target, &format!("{}\n{}", msg("app"), msg("tool"))).unwrap();
        assert_eq!(plans[&debug].hashes, BTreeSet::from([H3.to_string(), H4.to_string()]));
        std::fs::remove_dir_all(target).unwrap();
    }

    #[test]
    fn plan_refuses_an_output_outside_a_profile_folder() {
        let t = tempdir("refuse").join("target");
        std::fs::create_dir_all(t.join("loose")).unwrap();
        let msg = serde_json::json!({"reason": "compiler-artifact", "target": {"name": "a", "kind": ["bin"]}, "filenames": [format!("{}/loose/a", t.display())], "executable": null});
        assert!(plan(&t, &msg.to_string()).is_err());
        std::fs::remove_dir_all(t.parent().unwrap()).unwrap();
    }

    #[test]
    fn sweep_keeps_the_live_set_and_removes_every_other_entry() {
        let (debug, live, freed) = fake_debug("allow");
        // The target folder of another configured command below the profile (`target_dir = "debug/secondary"`).
        touch(&debug.join("secondary/debug/.fingerprint/x-0123456789abcdef/lib-x"), 3);
        touch(&debug.join("deps/inner/debug/.fingerprint/y-0123456789abcdef/lib-y"), 3);
        assert_eq!(sweep(&debug, &live, false), Swept { freed, ..Swept::default() });
        assert!(debug.join("secondary/debug/.fingerprint/x-0123456789abcdef/lib-x").exists(), "an unknown folder stays");
        assert!(debug.join("deps/inner/debug/.fingerprint/y-0123456789abcdef/lib-y").exists(), "and one in deps");
        let left = |sub: &str| names(&debug.join(sub));
        assert_eq!(left(".fingerprint"), BTreeSet::from([format!("lib-a-{H1}")]));
        assert_eq!(left("build"), BTreeSet::from([format!("lib-a-{H1}")]));
        assert_eq!(left("examples"), BTreeSet::from([format!("ex-{H1}")]));
        assert_eq!(
            left("deps"),
            BTreeSet::from([
                format!("liblib_a-{H1}.rlib"),
                format!("liblib_a-{H1}.rmeta"),
                format!("lib_a-{H1}.d"),
                format!("lib_a-{H1}.dSYM"),
                "inner".to_string()
            ])
        );
        assert_eq!(
            left(""),
            BTreeSet::from([
                ".cargo-lock".to_string(),
                "build".into(),
                "deps".into(),
                ".fingerprint".into(),
                "examples".into(),
                "secondary".into()
            ])
        );
        std::fs::remove_dir_all(debug.parent().unwrap()).unwrap();
    }

    #[test]
    fn sweep_with_an_empty_live_set_removes_nothing() {
        let (debug, _, _) = fake_debug("empty");
        let before = names(&debug.join("deps"));
        assert_eq!(sweep(&debug, &Live::default(), false), Swept::default());
        assert_eq!(names(&debug.join("deps")), before);
        std::fs::remove_dir_all(debug.parent().unwrap()).unwrap();
    }

    #[test]
    fn sweep_dry_run_removes_nothing_and_counts_the_same() {
        let (debug, live, freed) = fake_debug("dry");
        let before = names(&debug.join("deps"));
        assert_eq!(sweep(&debug, &live, true).freed, freed);
        assert_eq!(names(&debug.join("deps")), before);
        assert!(debug.join(format!(".fingerprint/lib-a-{H2}")).exists());
        std::fs::remove_dir_all(debug.parent().unwrap()).unwrap();
    }

    #[test]
    fn sweep_keeps_the_objects_of_live_owners_and_the_incremental_folders_of_live_crates() {
        let debug = tempdir("obj").join("debug");
        let d = debug.join("deps");
        for f in [
            format!("foo-{H1}.cgu1.aaa.rcgu.o"),
            format!("foo-{H1}.cgu1.bbb.rcgu.o"),
            format!("foo-{H2}.cgu1.aaa.rcgu.o"),
            "core.cgu1.old.rcgu.o".to_string(),
            "gone.cgu1.old.rcgu.o".to_string(),
        ] {
            touch(&d.join(f), 4);
        }
        touch(&d.join("core.d"), 1);
        touch(&d.join("libcore.rlib"), 1);
        touch(&debug.join("incremental/gone-zz/s-1-aa/x.o"), 3);
        touch(&debug.join("incremental/foo-zz/s-1-aa/x.o"), 3);
        let live = Live {
            hashes: BTreeSet::from([H1.to_string()]),
            paths: BTreeSet::from([PathBuf::from("deps/libcore.rlib")]),
            crates: BTreeSet::from(["core".to_string()]),
            targets: BTreeSet::from(["core".to_string(), "foo".to_string()]),
        };
        sweep(&debug, &live, false);
        assert_eq!(
            names(&d),
            BTreeSet::from([
                format!("foo-{H1}.cgu1.aaa.rcgu.o"),
                format!("foo-{H1}.cgu1.bbb.rcgu.o"),
                "core.cgu1.old.rcgu.o".into(),
                "core.d".into(),
                "libcore.rlib".into()
            ])
        );
        assert!(!debug.join("incremental/gone-zz").exists(), "the folder of a crate with no live unit goes");
        assert!(debug.join("incremental/foo-zz/s-1-aa/x.o").exists(), "the folder of a live unit's crate stays whole");
        std::fs::remove_dir_all(debug.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_failed_removal_takes_back_only_the_bytes_counted_for_it() {
        use std::os::unix::fs::PermissionsExt;
        let debug = tempdir("failed").join("debug");
        touch(&debug.join("deps/gone.cgu1.old.rcgu.o"), 4);
        // A folder that cannot go, whose file has a link outside the sweep: its bytes were never counted.
        let kept = debug.join("incremental/gone-zz/s-1-aa");
        touch(&kept.join("x.o"), 3);
        std::fs::hard_link(kept.join("x.o"), debug.parent().unwrap().join("outside")).unwrap();
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o555)).unwrap();
        let live = Live {
            hashes: BTreeSet::from([H1.to_string()]),
            paths: BTreeSet::from([PathBuf::from("deps/libcore.rlib")]),
            crates: BTreeSet::from(["core".to_string()]),
            targets: BTreeSet::from(["core".to_string()]),
        };
        let done = sweep(&debug, &live, false);
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!((done.freed, done.failed), (4, 1), "{done:?}");
        assert!(!debug.join("deps/gone.cgu1.old.rcgu.o").exists());
        std::fs::remove_dir_all(debug.parent().unwrap()).unwrap();
    }

    #[test]
    fn removing_folders_counts_each_inode_once_and_only_when_every_link_goes() -> std::io::Result<()> {
        let d = tempdir("remove-all");
        touch(&d.join("old/a"), 4096);
        std::fs::hard_link(d.join("old/a"), d.join("old/b"))?;
        touch(&d.join("old/c"), 1000);
        std::fs::hard_link(d.join("old/c"), d.join("outside"))?;
        let done = remove_all(&[d.join("old")], false);
        assert_eq!((done.freed, done.failed), (4096, 0), "{done:?}");
        assert!(!d.join("old").exists() && d.join("outside").exists());
        std::fs::remove_dir_all(&d)
    }

    #[test]
    fn hard_link_frees_bytes_only_when_every_link_goes() {
        let d = tempdir("link");
        touch(&d.join("a"), 10);
        std::fs::hard_link(d.join("a"), d.join("b")).unwrap();
        assert_eq!(freed_by(&[d.join("a")]), 0);
        assert_eq!(freed_by(&[d.join("a"), d.join("b")]), 10);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn lock_skips_a_busy_lock_and_a_missing_lock_file() -> Result<()> {
        let t = tempdir("lock");
        let debug = t.join("debug");
        assert!(lock(&debug)?.is_none());
        touch(&debug.join(LOCK), 0);
        super::super::unlock_all(&[lock(&debug)?.context("a free lock")?]);
        let held = File::open(debug.join(LOCK))?;
        held.lock()?;
        assert!(lock(&debug)?.is_none());
        drop(held);
        assert!(lock(&debug)?.is_some());
        Ok(std::fs::remove_dir_all(&t)?)
    }
}
