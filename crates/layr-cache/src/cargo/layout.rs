//! Cargo profile layouts. Old caches can coexist with units built by newer Cargo.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Legacy,
    UnitDirectories,
}

#[derive(Debug)]
pub struct Unit {
    pub name: String,
    pub hash: String,
    pub fingerprint: PathBuf,
    pub outputs: PathBuf,
    pub directory: PathBuf,
    pub layout: Layout,
}

fn safe_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.file_type().is_dir())
}

/// The entries of the folder `path`; none when it is absent, no folder or a link. A lookup that fails is an error.
pub(crate) fn entries(path: &Path) -> std::io::Result<Vec<std::fs::DirEntry>> {
    match path.symlink_metadata() {
        Ok(m) if m.file_type().is_dir() => std::fs::read_dir(path)?.collect(),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(Vec::new()),
    }
}

/// A cargo unit hash: 16 hex digits.
pub(crate) fn hash(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Layout {
    /// All recognized units, including both layouts in a migrated profile.
    pub fn units(profile: &Path) -> std::io::Result<Vec<Unit>> {
        let mut units = Vec::new();
        let deps = profile.join("deps");
        let legacy_deps_safe = deps.symlink_metadata().map_or(true, |m| m.file_type().is_dir());
        // A folder that is no unit of a known shape: no unit of the profile may be read as known.
        let unknown = |path: PathBuf| std::io::Error::other(format!("{}: a unit of an unknown shape", path.display()));
        for e in entries(&profile.join(".fingerprint"))?.into_iter().filter(|_| legacy_deps_safe) {
            if !e.file_type()?.is_dir() {
                continue;
            }
            let stem = e.file_name().to_string_lossy().into_owned();
            let Some((name, h)) = stem.rsplit_once('-').filter(|(_, h)| hash(h)) else { return Err(unknown(e.path())) };
            units.push(Unit {
                name: name.into(),
                hash: h.into(),
                fingerprint: e.path(),
                outputs: profile.join("deps"),
                directory: e.path(),
                layout: Self::Legacy,
            });
        }
        for package in entries(&profile.join("build"))? {
            let Some(name) = package.file_name().to_str().map(str::to_owned) else { continue };
            if !package.file_type()?.is_dir() {
                continue;
            }
            for e in entries(&package.path())? {
                if !e.file_type()?.is_dir() {
                    continue;
                }
                let (fingerprint, outputs) = (e.path().join("fingerprint"), e.path().join("out"));
                let dir = |p: &Path| p.symlink_metadata().map_or(true, |m| m.file_type().is_dir());
                let unit = e.file_name().to_str().filter(|h| hash(h) && dir(&fingerprint) && dir(&outputs)).map(str::to_owned);
                let Some(h) = unit else {
                    // A folder with a fingerprint.
                    match fingerprint.symlink_metadata() {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e),
                        Ok(_) => return Err(unknown(e.path())),
                    }
                };
                units.push(Unit {
                    name: name.clone(),
                    hash: h,
                    fingerprint,
                    outputs,
                    directory: e.path(),
                    layout: Self::UnitDirectories,
                });
            }
        }
        Ok(units)
    }

    /// Directories containing compiler outputs, in either layout.
    pub fn output_dirs(profile: &Path) -> Vec<PathBuf> {
        let mut dirs: std::collections::BTreeSet<_> =
            Self::units(profile).unwrap_or_default().into_iter().map(|u| u.outputs).collect();
        if safe_dir(&profile.join("deps")) {
            dirs.insert(profile.join("deps"));
        }
        dirs.into_iter().collect()
    }

    /// The folders that hold the text dep-info of the units of `profile`, with the unit hash when the folder belongs
    /// to one unit: `deps`, `examples` and `build/<package>-<hash>` (a build script) of the legacy layout,
    /// `build/<package>/<hash>/out` of the new one. `None` when one of these, or a fingerprint folder, is a link (or,
    /// in a unit folder, no folder): its units cannot be checked in place. A linked package folder is out of the
    /// profile and left out.
    pub fn dep_info_dirs(profile: &Path) -> Option<Vec<(PathBuf, Option<String>)>> {
        let linked = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink());
        if ["deps", "examples", ".fingerprint", "build"].iter().any(|d| linked(&profile.join(d))) {
            return None;
        }
        let mut dirs: Vec<_> =
            ["deps", "examples"].map(|d| profile.join(d)).into_iter().filter(|d| safe_dir(d)).map(|d| (d, None)).collect();
        for package in entries(&profile.join("build")).ok()?.into_iter().filter(|e| safe_dir(&e.path())) {
            let name = package.file_name();
            if let Some((_, h)) = name.to_str().and_then(|n| n.rsplit_once('-')).filter(|(_, h)| hash(h)) {
                dirs.push((package.path(), Some(h.to_owned())));
                continue;
            }
            for unit in entries(&package.path()).ok()?.into_iter().filter(|e| safe_dir(&e.path())) {
                let Some(h) = unit.file_name().to_str().filter(|h| hash(h)).map(str::to_owned) else { continue };
                if ["out", "fingerprint"].iter().any(|d| unit.path().join(d).symlink_metadata().is_ok_and(|m| !m.is_dir())) {
                    return None;
                }
                dirs.push((unit.path().join("out"), Some(h)));
            }
        }
        Some(dirs)
    }

    /// Saved stdout of build script runs, paired with their package names.
    pub fn build_script_outputs(profile: &Path) -> Vec<(String, PathBuf)> {
        let mut outputs = Vec::new();
        for e in entries(&profile.join("build")).unwrap_or_default() {
            let Some(name) = e.file_name().to_str().map(str::to_owned) else { continue };
            let old = e.path().join("output");
            if old.symlink_metadata().is_ok_and(|m| m.file_type().is_file()) {
                outputs.push((name.rsplit_once('-').map_or(name.as_str(), |(p, _)| p).into(), old));
            }
        }
        for unit in Self::units(profile).unwrap_or_default().into_iter().filter(|u| u.layout == Self::UnitDirectories) {
            let path = unit.directory.join("run/stdout");
            if safe_dir(&unit.directory.join("run")) && path.symlink_metadata().is_ok_and(|m| m.file_type().is_file()) {
                outputs.push((unit.name, path));
            }
        }
        outputs.sort();
        outputs
    }

    pub fn has_units(profile: &Path) -> bool {
        let dirs = |p: &Path| entries(p).unwrap_or_default().into_iter().filter(|e| e.file_type().is_ok_and(|t| t.is_dir()));
        safe_dir(&profile.join(".fingerprint"))
            || dirs(&profile.join("build"))
                .any(|package| dirs(&package.path()).any(|unit| unit.file_name().to_str().is_some_and(hash)))
    }

    /// The unit hash of a build script's output folder `rel` below its profile folder, in either layout:
    /// `build/<package>/<hash>/…` or `build/<package>-<hash>/…`.
    pub fn build_script_unit(rel: &str) -> Option<String> {
        let mut parts = rel.strip_prefix("build/")?.split('/');
        let package = parts.next()?;
        match parts.next().filter(|h| hash(h)) {
            Some(h) => Some(h.into()),
            None => package.rsplit_once('-').map(|(_, h)| h).filter(|h| hash(h)).map(Into::into),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Layout;

    #[test]
    fn a_build_script_output_names_its_unit_in_either_layout() {
        let hash = "0123456789abcdef";
        let expected = Some(hash.to_string());
        assert_eq!(Layout::build_script_unit(&format!("build/foo/{hash}/out")), expected);
        assert_eq!(Layout::build_script_unit(&format!("build/foo-1111111111111111/{hash}/out")), expected, "the folder wins");
        assert_eq!(Layout::build_script_unit(&format!("build/foo-{hash}/out")), expected);
        assert_eq!(Layout::build_script_unit(&format!("build/foo-{hash}/out/build/generated/1111111111111111")), expected);
        assert_eq!(Layout::build_script_unit(&format!("deps/libfoo-{hash}.rlib")), None);
    }
}
