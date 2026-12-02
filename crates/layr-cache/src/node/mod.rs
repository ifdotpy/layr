//! The node adapters: pnpm (`node_modules` next to `pnpm-lock.yaml`) and npm (next to `package-lock.json`), two
//! `Spec`s of one implementation. Their recipe (core's transaction) makes `node_modules` match the lockfile: `pnpm
//! install --frozen-lockfile` and `pnpm prune`, or `npm install` after `npm ci --dry-run`, online and with the lifecycle
//! scripts, as the project's own install runs; a repair installs from the local store. The code here reads pnpm's
//! workspace state (`timed`) and inspects the store.

use crate::fs::inspect;
use layr_adapter::{
    process::exec, transaction::read_regular, CacheAdapter, Cause, Finding, Gate, Host, Inspection, Op, Permit, Probe, Problem,
    Recipe, Spec, ToolStore,
};
use std::path::{Path, PathBuf};
#[cfg(test)]
mod npm_tests;
#[cfg(test)]
mod pnpm_tests;

const NODE: Probe = Probe { program: "node", args: &["--version"], env: &[], key: true };

pub static PNPM: Spec = Spec {
    name: "pnpm",
    folder: "node_modules",
    beside: "pnpm-lock.yaml",
    unless_beside: &[],
    import_beside: "package.json",
    bin_dirs: &[],
    locks: &[],
    portable: false,
    key_env: &[],
    key_env_like: |_| false,
    // Node, and the package manager that writes the folder: another version can write another tree.
    probes: &[NODE, Probe { program: "pnpm", args: &["--version"], env: &[], key: true }],
    // The reader of the workspace state: pnpm from 12.15 checks the contents of what it names (`timed`).
    gates: &[Gate { op: Op::Timed, program: "pnpm", from: [12, 15, 0], until: None, except: &[] }],
    recipe: Some(Recipe {
        program: "pnpm",
        check: None,
        check_refused: Cause::BuildFailed,
        warm: &[&["install", "--frozen-lockfile", "-s"], &["prune", "--ignore-scripts", "-s"]],
        // It runs the lifecycle scripts, as the project's own install does: a postinstall puts platform binaries in place.
        repair: &["install", "--frozen-lockfile", "--offline", "--force", "-s"],
        protect: &["pnpm-lock.yaml", "package.json"],
        // pnpm writes the declared node_modules whatever the project's settings say (`pnpm_config_*` variables win).
        env: &[("pnpm_config_modules_dir", "node_modules"), ("pnpm_config_enable_modules_dir", "true")],
        refuse_beside: &[],
        // Catalogs, overrides and patch settings, hooks, settings.
        inputs: &["pnpm-workspace.yaml", ".pnpmfile.cjs", ".pnpmfile.mjs", ".npmrc"],
    }),
};

pub static NPM: Spec = Spec {
    name: "npm",
    beside: "package-lock.json",
    unless_beside: &["pnpm-lock.yaml"],
    probes: &[NODE, Probe { program: "npm", args: &["--version"], env: &[], key: true }],
    gates: &[
        // No pnpm state in the folder: npm compares no file by time (its hidden lockfile with folder times only).
        Gate { op: Op::Timed, program: "npm", from: [9, 2, 0], until: None, except: &[] },
        // Before npm 10.5.1, `npm ci --dry-run` can empty node_modules.
        Gate { op: Op::Check, program: "npm", from: [10, 5, 1], until: None, except: &[] },
    ],
    recipe: Some(Recipe {
        program: "npm",
        // npm install resolves against package.json and writes a new lockfile when they disagree (the copy of the
        // line's lockfile is then put back, and the modules would not match it); `npm ci` documents this check.
        // `--prefix=.`: npm works on this folder, never on a workspace root above it, whose lockfile is not the one
        // checked. `--usage=false`: npm runs the command, never only prints its usage (a `usage` setting would make
        // it exit 0).
        check: Some(&["ci", "--prefix=.", "--usage=false", "--dry-run", "--ignore-scripts", "--no-audit", "--loglevel=error"]),
        check_refused: Cause::NpmCheckRefused,
        // The lockfile that the check accepted is the one installed, whatever the project's settings say.
        warm: &[&[
            "install",
            "--prefix=.",
            "--package-lock=true",
            "--package-lock-only=false",
            "--dry-run=false",
            "--no-audit",
            "--no-fund",
            "--usage=false",
        ]],
        // The repair installs too, whatever the project's settings say (a lock-only or dry-run setting would empty
        // the folder and install nothing).
        repair: &["ci", "--prefix=.", "--offline", "--package-lock-only=false", "--dry-run=false", "--no-audit", "--usage=false"],
        protect: &["package-lock.json", "package.json"],
        env: &[],
        // npm checks and installs npm-shrinkwrap.json when there is one: not the lockfile that the step keeps.
        refuse_beside: &["npm-shrinkwrap.json"],
        inputs: &[".npmrc", "npm-shrinkwrap.json"],
    }),
    ..PNPM
};

/// The node adapter of one of the two specs.
pub struct Node(pub &'static Spec);

impl Node {
    fn can_inspect_store(&self, host: &dyn Host, project: &Path) -> bool {
        // npm initializes its cache from config queries. pnpm's config get only reads.
        self.0.name == PNPM.name && inspect(host, || PNPM.detects(&project.join("node_modules"))).unwrap_or(false)
    }

    fn config_output(&self, host: &dyn Host, root: &Path, args: &[&str]) -> Option<String> {
        let out = exec(host, self.0.name, |command| {
            command.current_dir(root).envs([
                ("COREPACK_ENABLE_NETWORK", "0"),
                ("COREPACK_DEFAULT_TO_LATEST", "0"),
                ("COREPACK_ENABLE_AUTO_PIN", "0"),
            ]);
            for name in [
                "XDG_DATA_HOME",
                "XDG_CACHE_HOME",
                "XDG_CONFIG_HOME",
                "PNPM_HOME",
                "NPM_CONFIG_USERCONFIG",
                "npm_config_userconfig",
                "npm_config_store_dir",
                "npm_config_package_import_method",
                "pnpm_config_store_dir",
                "pnpm_config_package_import_method",
            ] {
                if let Some(value) = host.env(name) {
                    command.env(name, value);
                }
            }
            command.args(["--config.manage-package-manager-versions=false", "--config.offline=true"]).args(args)
        })
        .ok()?;
        let out = String::from_utf8(out).ok()?;
        let value = out.trim();
        (!value.is_empty() && !value.contains('\n') && value != "undefined").then(|| value.to_owned())
    }

    /// A package store inside a declared `node_modules` stays with that folder, which a new line does not get by
    /// default. A workspace can set its store to the folder of any member. Without a setting, an existing fallback
    /// store of pnpm counts in a folder of this project: one whose nearest lockfile is the project's.
    fn store_placement(&self, host: &dyn Host, project: &Path, folders: &[&Path], store: Option<&ToolStore>) -> Option<Warning> {
        let mut modules = folders.iter().filter(|folder| folder.ends_with("node_modules"));
        let inside = match store {
            Some(store) => modules.any(|folder| store.path.starts_with(folder)),
            None => inspect(host, || {
                modules.any(|folder| {
                    let owner = folder.ancestors().skip(1).find(|root| root.join(self.0.beside).is_file());
                    owner == Some(project) && folder.join(".pnpm-store").is_dir()
                })
            })?,
        };
        inside.then(|| Warning {
            finding: Finding::new(
                "pnpm.store-in-node-modules",
                true,
                "The pnpm package store is inside this line's node_modules, so a new line starts without it and cannot \
                 install offline. Set storeDir to one user-owned directory outside all lines on the same filesystem.",
            ),
            workspace: "storeDir: <path>",
            npmrc: "store-dir=<path>",
        })
    }

    fn import_method(&self, host: &dyn Host, project: &Path) -> Option<Warning> {
        let method = self.config_output(host, project, &["config", "get", "package-import-method"])?;
        matches!(method.as_str(), "copy" | "hardlink").then(|| Warning {
            finding: Finding::new(
                "pnpm.package-import-method",
                true,
                format!("pnpm package import method {method} does not try reflink copies"),
            ),
            workspace: "packageImportMethod: auto",
            npmrc: "package-import-method=auto",
        })
    }
}

/// A pnpm finding and the line that fixes it, in each of the two project files that can hold the setting.
struct Warning {
    finding: Finding,
    workspace: &'static str,
    npmrc: &'static str,
}

impl CacheAdapter for Node {
    fn spec(&self) -> &'static Spec {
        self.0
    }

    // npm compares package.json and package-lock.json by content; its only time check compares the hidden lockfile with
    // folder times, which Layr does not set. pnpm takes a manifest, lockfile, pnpmfile or patch older than its workspace
    // state for checked (pnpm 12 a pnpmfile or patch without signature). The list holds the conventional input names in
    // every project folder of the state and every file that the state's `validation` names: pnpm compares no file by time
    // that it has no name for. A folder cannot tell which pnpm reads it next, so a state in an npm folder (the project
    // moved from pnpm to npm) keeps every file from older times. Patches and a lockfile folder name files that a state may
    // not, and so can a pnpmfile (it can set patches): any file then. So does an escape in a settings file, which can
    // spell a setting.
    fn timed(&self, permit: &Permit, folder: &Path) -> Result<Vec<PathBuf>, Problem> {
        permit.check(self.0, Op::Timed)?;
        let (malformed, broad) = (|d: &str| Problem::new(Cause::StateMalformed, d), |d: &str| Problem::new(Cause::TimedBroad, d));
        let root = self.0.root(folder).ok_or_else(|| malformed("no node_modules next to its lockfile"))?;
        let absent = |name| folder.join(name).symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        let states = [".pnpm-workspace-state.json", ".pnpm-workspace-state-v1.json"].map(absent);
        match (self.0.name == NPM.name, states) {
            (true, [true, true]) => return Ok(Vec::new()),
            (true, _) => return Err(broad("a pnpm workspace state in an npm folder: pnpm may read it next")),
            (false, [false, _]) => return Err(malformed("a workspace state of pnpm before 10.13")),
            (false, [true, true]) => return Err(Problem::new(Cause::StateAbsent, "no pnpm workspace state")),
            (false, [true, false]) => {}
        }
        let state = read_regular(&folder.join(".pnpm-workspace-state-v1.json")).map_err(|e| malformed(&e.to_string()))?;
        let state: serde_json::Value = serde_json::from_slice(&state).map_err(|e| malformed(&e.to_string()))?;
        // A top-level field that pnpm 12.25 does not write can be a new rule on file times, as `pnpmfiles` was in
        // 10.13. A state without `validation` is of pnpm before 12.15, which takes a file by its time alone.
        const STATE: [&str; 7] = [
            "lastValidatedTimestamp",
            "projects",
            "pnpmfiles",
            "filteredInstall",
            "configDependencies",
            "settings",
            "validation",
        ];
        let map = |v: Option<&serde_json::Value>| v.is_none_or(serde_json::Value::is_object);
        if !state.as_object().is_some_and(|o| o.keys().all(|k| STATE.contains(&k.as_str())))
            || !map(state.get("settings"))
            || !map(state.get("validation"))
            || !map(state.get("validation").and_then(|v| v.get("files")))
        {
            return Err(malformed("a field that the tested pnpm does not write"));
        }
        let below = "a workspace state without validation (pnpm before 12.15): below the tested floor";
        let validation = state.get("validation").ok_or_else(|| Problem::new(Cause::GateUnqualified, below))?;
        let pnpmfiles = state["pnpmfiles"].as_array().ok_or_else(|| malformed("pnpmfiles is no list"))?;
        if !pnpmfiles.is_empty() || state["settings"].get("patchedDependencies").is_some() {
            return Err(broad("a pnpmfile or patched dependencies"));
        }
        const MANIFESTS: [&str; 3] = ["package.json", "package.yaml", "package.json5"];
        for name in MANIFESTS.iter().chain(&["pnpm-workspace.yaml", ".npmrc"]) {
            let bytes = match read_regular(&root.join(name)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                bytes => bytes.map_err(|e| broad(&format!("{name}: {e}")))?,
            };
            // Only `\\` and `\"` spell no letter. In its own two files pnpm puts variables in for `${`, and
            // `include` takes settings from other files.
            let mut escapes = bytes.iter();
            while let Some(&b) = escapes.next() {
                if b == b'\\' && !matches!(escapes.next(), Some(b'\\' | b'"')) {
                    return Err(broad(&format!("an escape in {name}")));
                }
            }
            let text = std::str::from_utf8(&bytes).map_err(|_| broad(&format!("{name} is no UTF-8")))?;
            let settings: &[&str] = if name.starts_with("package") { &[] } else { &["${", "include"] };
            if ["patchedDependencies", "lockfile-dir", "lockfileDir"].iter().chain(settings).any(|s| text.contains(s)) {
                return Err(broad(&format!("a setting in {name} that can name any file")));
            }
        }
        // Every path that a record of `validation` names, whatever the record (a new one only adds files), unless it
        // names nothing or a folder; one that cannot be looked up is kept (core then keeps every file from older times).
        let mut files = Vec::new();
        strings(validation, &mut |s| {
            let path = root.join(s);
            let none = |e: std::io::Error| matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory);
            if !path.metadata().map_or_else(none, |m| m.is_dir()) {
                files.push(path);
            }
        });
        let projects = state["projects"].as_object().ok_or_else(|| malformed("projects is no map"))?;
        let mut dirs: Vec<_> = projects.keys().map(|dir| root.join(dir)).collect();
        if !dirs.iter().any(|dir| dir == root) {
            dirs.push(root.to_owned());
        }
        let real = |dir: &Path| dir.canonicalize().map_err(|e| broad(&format!("{}: {e}", dir.display())));
        let real_root = real(root)?;
        for dir in dirs {
            // A state of another checkout (the line moved), or a project that leads there, names no file of this one.
            if !real(&dir)?.starts_with(&real_root) {
                return Err(broad("a project of the state outside this one"));
            }
            let conventional = ["pnpm-lock.yaml", "pnpm-workspace.yaml", ".pnpmfile.cjs", ".pnpmfile.mjs"];
            files.extend(MANIFESTS.iter().chain(&conventional).map(|f| dir.join(f)));
            // The lockfiles of a git branch (`pnpm-lock.<branch>.yaml`) in any case; a name that is not ASCII can be
            // one where the file system folds Unicode.
            let listed = |e: std::io::Error| broad(&format!("{}: {e}", dir.display()));
            for entry in std::fs::read_dir(&dir).map_err(listed)? {
                let name = entry.map_err(listed)?.file_name();
                let b = name.as_encoded_bytes();
                if !b.is_ascii() {
                    return Err(broad("a file name that is not ASCII"));
                }
                if b.len() >= 14 && b[..10].eq_ignore_ascii_case(b"pnpm-lock.") && b[b.len() - 5..].eq_ignore_ascii_case(b".yaml")
                {
                    files.push(dir.join(name));
                }
            }
        }
        Ok(files)
    }

    fn inspect(&self, host: &dyn Host, project: &Path, folders: &[&Path]) -> Inspection {
        if !self.can_inspect_store(host, project) {
            return Inspection::default();
        }
        // The default store command can create directories while selecting a volume.
        let store = self.config_output(host, project, &["config", "get", "store-dir"]).and_then(|configured| {
            let path = match configured.strip_prefix("~/") {
                Some(relative) => PathBuf::from(host.env("HOME")?).join(relative),
                None => project.join(configured),
            };
            Some(ToolStore { path, setting: "storeDir" })
        });
        let warnings: Vec<_> = [self.store_placement(host, project, folders, store.as_ref()), self.import_method(host, project)]
            .into_iter()
            .flatten()
            .collect();
        // pnpm 11 and later read settings from the workspace file. With an unknown version there is no fix.
        let version = (!warnings.is_empty()).then(|| self.config_output(host, project, &["--version"])).flatten();
        let major = version.and_then(|version| version.split('.').next()?.parse::<u32>().ok());
        let findings = warnings
            .into_iter()
            .map(|Warning { finding, workspace, npmrc }| {
                let Some(major) = major else { return finding };
                let (file, lines) = if major >= 11 { ("pnpm-workspace.yaml", workspace) } else { (".npmrc", npmrc) };
                finding.with_fix(project.join(file).display().to_string(), lines)
            })
            .collect();
        Inspection { findings, store }
    }
}

/// Calls `f` with each string in `value`: the keys and the string values of its maps, at any depth.
fn strings(value: &serde_json::Value, f: &mut impl FnMut(&str)) {
    match value {
        serde_json::Value::String(s) => f(s),
        serde_json::Value::Array(list) => list.iter().for_each(|v| strings(v, f)),
        serde_json::Value::Object(map) => map.iter().for_each(|(k, v)| {
            f(k);
            strings(v, f);
        }),
        _ => {}
    }
}

/// Test helpers: the transaction and the timed reader with the tested versions of a spec's rows.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use layr_adapter::{gate, transaction, Outcome, ToolVersion, Tools};

    /// The tested floor of each program of `spec`'s rows.
    pub fn tested(spec: &Spec) -> Tools {
        let version = |row: &Gate| ToolVersion::try_from(row.from.map(|n| n.to_string()).join(".")).ok();
        spec.gates.iter().filter_map(|row| Some((row.program.to_owned(), version(row)?))).collect()
    }

    /// `spec` with its recipe changed by `change`.
    pub fn tool(spec: &Spec, change: impl FnOnce(&mut Recipe)) -> &'static Spec {
        let mut spec = *spec;
        if let Some(recipe) = spec.recipe.as_mut() {
            change(recipe);
        }
        Box::leak(Box::new(spec))
    }

    /// The recipe's warm step with the tools that this machine's probes name (`observe`).
    pub fn warm_with(spec: &'static Spec, host: &dyn Host, folder: &Path) -> Outcome {
        transaction::run(host, spec, folder, transaction::Step::Warm, &layr_adapter::observe(host, &Node(spec), folder))
    }

    pub fn repair_with(spec: &'static Spec, host: &dyn Host, folder: &Path) -> Outcome {
        transaction::run(host, spec, folder, transaction::Step::Repair, &layr_adapter::observe(host, &Node(spec), folder))
    }

    /// The timed reader with the first tested version of the spec's rows (synthetic states).
    pub fn timed_sources(spec: &'static Spec, folder: &Path) -> Option<Vec<PathBuf>> {
        timed_by(spec, folder, &tested(spec))
    }

    /// The timed reader of `tools` on both sides of the gate: refused for an untested version.
    pub fn timed_by(spec: &'static Spec, folder: &Path, tools: &Tools) -> Option<Vec<PathBuf>> {
        Node(spec).timed(&gate(spec, Op::Timed, tools, tools).ok()?, folder).ok()
    }
}
