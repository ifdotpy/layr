//! Cargo cache diagnostics shared with the Rust test selector.

use super::{cargo_home_dir, config_entries, layout::Layout, manifest_env, relocate, target_rustflags, Listed, Settings};
use layr_adapter::{Finding, Host, ToolStore};
use std::path::{Path, PathBuf};

/// The cargo variables whose value is a path of this folder: `env!` of one compiles the path into the crate.
const PATH_VARS: &[&str] = &["CARGO_MANIFEST_DIR", "CARGO_BIN_EXE_", "CARGO_TARGET_TMPDIR", "OUT_DIR"];

/// Lines of a source that compile a path of this folder in: `env!` or `option_env!` of a path variable
/// (`PATH_VARS`). Such a crate names the line's folder, so a cache taken at another path (another line,
/// another machine) builds it again; with `OUT_DIR`, the build script runs again too.
/// Returns (line number, line).
pub fn compiled_path_hits(src: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (i, l) in src.lines().enumerate() {
        let t = l.trim();
        if t.starts_with("//") {
            continue;
        }
        let hit = ["env!(\"", "option_env!(\""].iter().any(|p| {
            t.split(p).skip(1).any(|rest| {
                let name = rest.split('"').next().unwrap_or("");
                PATH_VARS.iter().any(|v| name == *v || (v.ends_with('_') && name.starts_with(v)))
            })
        });
        if hit {
            out.push((i + 1, t.to_string()));
        }
    }
    out
}

/// The part of a source that holds tests: all of a file under `tests/`, else from `#[cfg(test)]` on.
pub fn test_part<'a>(path: &Path, src: &'a str) -> &'a str {
    if path.components().any(|c| c.as_os_str() == "tests") {
        return src;
    }
    src.find("\n#[cfg(test)]").map_or("", |i| &src[i..])
}

/// Read each Rust source once. Do not follow symlinks or walk build output.
pub fn rust_files(root: &Path, skip: &dyn Fn(&Path) -> bool, visit: &mut dyn FnMut(&Path, &str)) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            if !matches!(entry.file_name().to_str(), Some("target" | ".git" | ".layr-retest")) && !skip(&path) {
                rust_files(&path, skip, visit);
            }
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            if let Ok(text) = std::fs::read_to_string(&path) {
                visit(&path, &text);
            }
        }
    }
}

pub fn compiled_path_findings(root: &Path, path: &Path, source: &str) -> Vec<Finding> {
    // Every hit has this text (`option_env!("` too): most files have none, and need no split into lines.
    if !source.contains("env!(\"") {
        return Vec::new();
    }
    let tests = test_part(path, source);
    let first_test_line = source[..source.len() - tests.len()].matches('\n').count();
    compiled_path_hits(source).into_iter().map(|(line, text)| {
        let advice = if line > first_test_line {
            "read it at run time with std::env::var (cargo and nextest set CARGO_MANIFEST_DIR for every test, and CARGO_BIN_EXE_<name> for integration tests)"
        } else {
            "take the path at run time (an argument, a config file or the executable's location)"
        };
        Finding::new("cargo.compiled-path", true, format!(
            "{}:{line}: compiles a path of this folder in, so a cache taken at another path builds this crate again; {advice}: {text}",
            path.strip_prefix(root).unwrap_or(path).display(),
        ))
    }).collect()
}

pub fn no_compiled_paths() -> Finding {
    Finding::new(
        "cargo.compiled-path",
        false,
        "no crate compiles a path of this folder in (env! of CARGO_MANIFEST_DIR, CARGO_BIN_EXE_* or OUT_DIR)",
    )
}

/// The profile folders under `root/target`: a folder with cargo's build output (`build` or `.fingerprint`), at most
/// three levels down (`target/debug`, `target/<triple>/release`, `target/retest/debug`). A profile folder is not searched further.
pub fn profile_dirs(root: &Path) -> Vec<PathBuf> {
    profiles_below(&root.join("target"))
}

fn profiles_below(target: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut dirs: Vec<PathBuf> =
            rd.flatten().filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir())).map(|entry| entry.path()).collect();
        dirs.sort();
        for p in dirs {
            if p.join("build").is_dir() || p.join(".fingerprint").is_dir() {
                out.push(p);
            } else if depth < 3 {
                walk(&p, depth + 1, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(target, 1, &mut out);
    out
}

/// A variable that changes the unit hash of a build: the incremental flag, the flags, and the profile and build
/// settings of cargo. The sweep keeps the units of the project env only (`[workspace.metadata.layr-retest] env`).
fn hash_var(name: &str) -> bool {
    matches!(name, "CARGO_INCREMENTAL" | "RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS" | "RUSTC_WRAPPER" | "RUSTC_WORKSPACE_WRAPPER")
        || name.starts_with("CARGO_PROFILE_")
        || name.starts_with("CARGO_BUILD_")
        || target_rustflags(name)
}

/// A warning for each hash variable of the shell env whose value is not the value of the project env. Builds
/// from that shell make units that the sweep does not keep (docs/cache-overlays.md, section 19).
pub fn shell_env_findings(host: &dyn Host, project: &[(String, String)]) -> Vec<Finding> {
    let keep = "builds from this shell make units that the sweep does not keep (docs/cache-overlays.md, section 19)";
    host.env_names()
        .into_iter()
        .filter(|name| hash_var(name))
        .filter_map(|name| {
            let value = host.env(&name)?;
            let pin = project.iter().rfind(|(key, _)| key == &name).map(|(_, pin)| pin);
            let text = match pin {
                Some(pin) if pin == &value => return None,
                Some(pin) => format!("shell sets {name}={value}, the project env sets {name}={pin}: {keep}"),
                None => format!("shell sets {name}={value}, the project env does not: {keep}"),
            };
            Some(Finding::new("cargo.pinned-env", true, text))
        })
        .collect()
}

/// Whether every `sweep` command of the project is fresh in the `target` of `root`: a stale unit is built again by the
/// next warm, before its prune. The check lists the units without building (cargo stops at the first unit that is not
/// fresh) and names the unit and the command.
pub fn prune_findings(host: &dyn Host, root: &Path, cfg: &Settings) -> Vec<Finding> {
    let target = root.join("target");
    if !cfg.listed {
        return Vec::new();
    }
    if !super::built(&target) {
        let build: Vec<String> = cfg.commands.iter().map(|a| format!("cargo {}", a.join(" "))).collect();
        let text = format!("prune: no build output in target, so the sweep commands never ran; run `{}`", build.join("` and `"));
        return vec![Finding::new("cargo.prune", true, text)];
    }
    let mut env = cfg.env.clone();
    env.push(("CARGO_NET_OFFLINE".to_string(), "true".to_string()));
    let mut out = Vec::new();
    let groups = match super::live_by_profile(host, root, &target, &env, &cfg.commands) {
        Ok(g) => g,
        Err(e) => return vec![Finding::new("cargo.prune", true, format!("prune skipped: {e:#}"))],
    };
    for (profile, cmds, listed) in groups {
        match listed {
            Listed::NotFresh(why) => {
                let unit = why.trim_start_matches("Compiling ").trim_start_matches("Dirty ");
                let build: Vec<String> = cmds.iter().map(|a| format!("cargo {}", a.join(" "))).collect();
                out.push(Finding::new("cargo.prune", true, format!(
                    "prune skipped for {profile}: unit {unit} is not fresh for the standard commands; build with `{}` or add it to [workspace.metadata.layr-retest] sweep",
                    build.join("` and `")
                )));
            }
            Listed::Busy(_) => out.push(Finding::new(
                "cargo.prune",
                false,
                format!("prune: the {profile} build lock is busy; the check is skipped"),
            )),
            Listed::Fresh(_) => {}
        }
    }
    if out.is_empty() {
        out.push(Finding::new("cargo.prune", false, "prune: the standard commands are fresh in every profile folder"));
    }
    out
}

/// The `rerun-if-changed` paths of the build script outputs in `target_dir` (`<target_dir>/build/<package>-<hash>/output`),
/// each output read once, as `(package, path)` without duplicates: the absolute paths under one of `roots`, and the
/// paths with a `.git` component. Also whether any build output was read. The absolute paths under the first root
/// come first.
fn rerun_paths(target_dir: &Path, roots: &[&Path]) -> (Vec<(String, String)>, Vec<(String, String)>, bool) {
    let (mut absolute, mut git, mut seen) = (Vec::new(), Vec::<(String, String)>::new(), false);
    for (package, path) in Layout::build_script_outputs(target_dir) {
        let Ok(text) = std::fs::read_to_string(path) else { continue };
        seen = true;
        for line in text.lines() {
            let Some(v) = line.strip_prefix("cargo:rerun-if-changed=").or_else(|| line.strip_prefix("cargo::rerun-if-changed="))
            else {
                continue;
            };
            let p = Path::new(v);
            let root = roots.iter().position(|root| p.is_absolute() && p.starts_with(root));
            if let Some(i) = root.filter(|_| !absolute.iter().any(|(_, k, w)| *k == package && w == v)) {
                absolute.push((i, package.clone(), v.to_string()));
            }
            if p.components().any(|c| c.as_os_str() == ".git") && !git.iter().any(|(k, w)| *k == package && w == v) {
                git.push((package.clone(), v.to_string()));
            }
        }
    }
    absolute.sort_by_key(|(i, ..)| *i);
    (absolute.into_iter().map(|(_, package, path)| (package, path)).collect(), git, seen)
}

/// Absolute `rerun-if-changed` paths under `root` in the build script outputs of `target_dir`.
/// Every line has its own absolute path, so such a path makes cargo rebuild the build script and
/// all crates after it in each new line.
pub fn absolute_rerun_paths(target_dir: &Path, root: &Path) -> (Vec<(String, String)>, bool) {
    let (absolute, _, seen) = rerun_paths(target_dir, &[root]);
    (absolute, seen)
}

/// `rerun-if-changed` paths with a `.git` component (relative or absolute) in the build script
/// outputs of `target_dir`. Each layr line has its own `.git`, so such a path rebuilds the build
/// script and all crates after it in each new line.
pub fn dot_git_rerun_paths(target_dir: &Path) -> (Vec<(String, String)>, bool) {
    let (_, git, seen) = rerun_paths(target_dir, &[]);
    (git, seen)
}

pub fn rerun_checks(root: &Path, target: &Path, f: &mut Vec<Finding>) {
    let canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut seen = false;
    let mut bad = false;
    let mut reported: Vec<String> = Vec::new();
    for d in profiles_below(target) {
        let (absolute, git, s) = rerun_paths(&d, &[root, &canon]);
        seen |= s;
        let texts = absolute
            .into_iter()
            .map(|(package, path)| {
                format!(
                    "{package}: build script prints an absolute rerun-if-changed path {path}; \
                     print a path relative to CARGO_MANIFEST_DIR (an absolute path rebuilds it in every new line)"
                )
            })
            .chain(git.into_iter().map(|(package, path)| {
                format!(
                    "{package}: build script watches {path} in .git, which rebuilds it in every new line; \
                     take the version from the build environment (for example an env var set by the release build) instead of watching .git"
                )
            }));
        for text in texts {
            bad = true;
            if !reported.contains(&text) {
                reported.push(text.clone());
                f.push(Finding::new("cargo.build-script-path", true, text));
            }
        }
    }
    if !seen {
        f.push(Finding::new("cargo.build-script-path", false, "build once to check build script paths"));
    } else if !bad {
        f.push(Finding::new(
            "cargo.build-script-path",
            false,
            "no build script prints an absolute rerun-if-changed path or a path in .git",
        ));
    }
}

/// Units that name a source of another folder of the workspace by its absolute path (`relocate::outside_sources`).
/// One finding per package, with the number of such files and the first ones.
pub fn outside_source_findings(root: &Path, target: &Path) -> Vec<Finding> {
    if !target.is_dir() {
        return Vec::new();
    }
    // The lib, test and clippy units of a package name the same files.
    let by_package = match relocate::outside_sources(target, root) {
        Ok(by_package) => by_package,
        Err(e) => return vec![Finding::new("cargo.outside-source", true, format!("outside sources not checked: {e:#}"))],
    };
    if by_package.is_empty() {
        return vec![Finding::new(
            "cargo.outside-source",
            false,
            "no unit names a file of another workspace folder by an absolute path",
        )];
    }
    by_package
        .into_iter()
        .map(|(package, files)| {
            let first: Vec<&str> = files.iter().take(3).map(String::as_str).collect();
            let more = if files.len() > 3 { format!(" and {} more", files.len() - 3) } else { String::new() };
            Finding::new(
                "cargo.outside-source",
                true,
                format!(
                    "{package}: includes {} file(s) out of its package ({}{more}), which cargo names by an absolute path; \
                 a copy of the workspace at another path reuses it only while those files have the same bytes. Move a shared file into the package",
                    files.len(),
                    first.join(", ")
                ),
            )
        })
        .collect()
}

pub(super) fn store(host: &dyn Host, project: &Path) -> Option<ToolStore> {
    if !project.join("Cargo.toml").is_file() {
        return None;
    }
    Some(ToolStore { path: cargo_home_dir(project, &|name| host.env(name))?, setting: "CARGO_HOME" })
}

pub(super) fn check(host: &dyn Host, root: &Path, folders: &[&Path]) -> Vec<Finding> {
    let manifest = root.join("Cargo.toml");
    let Ok(document) = std::fs::read_to_string(&manifest) else { return Vec::new() };
    let Ok(manifest_values) = document.parse::<toml::Table>() else { return Vec::new() };
    let pinned = manifest_env(&manifest_values);
    let env = |name: &str| pinned.iter().rfind(|(key, _)| key == name).map(|(_, value)| value.clone()).or_else(|| host.env(name));
    let config = config_entries(root, &env).unwrap_or_default();
    let config_entry = |section: &str, key: &str| {
        config.iter().rev().find_map(|(file, values)| Some((file, values.get(section)?.get(key)?.as_str()?)))
    };
    let workspace = root.to_string_lossy();
    let cargo_home = cargo_home_dir(root, &env);
    let substitute = |value: &str| {
        let value = value.replace("{workspace-root}", &workspace);
        match &cargo_home {
            Some(path) => value.replace("{cargo-cache-home}", &path.to_string_lossy()),
            None => value,
        }
    };
    let config_path = |key: &str| -> Option<PathBuf> {
        let (file, value) = config_entry("build", key)?;
        Some(file.parent()?.parent()?.join(substitute(value)))
    };
    let expected = root.join("target");
    let target = env("CARGO_TARGET_DIR")
        .or_else(|| env("CARGO_BUILD_TARGET_DIR"))
        .map(|value| root.join(value))
        .or_else(|| config_path("target-dir"))
        .unwrap_or_else(|| expected.clone());
    let build = env("CARGO_BUILD_BUILD_DIR")
        .map(|value| root.join(substitute(&value)))
        .or_else(|| config_path("build-dir"))
        .unwrap_or_else(|| target.clone());
    let cached = |path: &Path| {
        let path = relocate::lexical(path);
        path.starts_with(&expected) || folders.iter().any(|folder| path.starts_with(folder))
    };
    let mut findings = shell_env_findings(host, &pinned);
    for (path, key, id) in [(&target, "target-dir", "cargo.target-dir-outside"), (&build, "build-dir", "cargo.build-dir-outside")]
    {
        if !cached(path) {
            findings.push(
                Finding::new(id, true, format!("Cargo's {key} at {} is outside the cached output folder", path.display()))
                    .with_fix(root.join(".cargo/config.toml").display().to_string(), format!("[build]\n{key} = \"target\"")),
            );
        }
    }
    let value = |package_override| {
        let debug = |values: &toml::Table| {
            let profile = values.get("profile")?.get("dev")?;
            if package_override {
                profile.get("package")?.get("*")?.get("debug").cloned()
            } else {
                profile.get("debug").cloned()
            }
        };
        config.iter().rev().find_map(|(_, table)| debug(table)).or_else(|| debug(&manifest_values))
    };
    let enabled =
        |debug: toml::Value| debug.as_integer() != Some(0) && debug.as_bool() != Some(false) && debug.as_str() != Some("none");
    let debug_on = if let Some(debug) = value(true) {
        enabled(debug)
    } else if let Some(raw) = env("CARGO_PROFILE_DEV_DEBUG") {
        !matches!(raw.as_str(), "0" | "false" | "none")
    } else {
        value(false).is_none_or(enabled)
    };
    if debug_on {
        findings.push(
            Finding::new(
                "cargo.dependency-debuginfo",
                true,
                "Cargo's development profile includes dependency debug information, increasing cached bytes",
            )
            .with_fix(manifest.display().to_string(), "[profile.dev.package.\"*\"]\ndebug = 0"),
        );
    }
    let clean = env("CARGO_CACHE_AUTO_CLEAN_FREQUENCY")
        .or_else(|| config_entry("cache", "auto-clean-frequency").map(|(_, value)| value.to_owned()))
        .unwrap_or_else(|| "1 day".into());
    if clean != "never" {
        let mut finding = Finding::new(
            "cargo.cache-auto-clean-frequency",
            false,
            format!(
                "Cargo checks its download store for unused entries every {clean}; this setting also affects offline rebuilds"
            ),
        );
        if let Some(home) = cargo_home {
            let legacy = home.join("config");
            let path = if legacy.is_file() { legacy } else { home.join("config.toml") };
            finding = finding.with_fix(path.display().to_string(), "[cache]\nauto-clean-frequency = \"never\"");
        }
        findings.push(finding);
    }

    rust_files(root, &|path| path == target || path == build || folders.contains(&path), &mut |path, source| {
        findings.extend(compiled_path_findings(root, path, source));
    });
    rerun_checks(root, &build, &mut findings);
    findings.extend(outside_source_findings(root, &build));
    findings
}
