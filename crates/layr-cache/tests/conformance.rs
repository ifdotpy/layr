//! Contract checks through the same adapter registry and resolver as the binary.

use anyhow::{ensure, Result};
use layr_adapter::{resolve, CacheAdapter, Host, Op, Outcome, Recipe, Spec, Tools};
use layr_cache::{adapters, LocalHost};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn contents(root: &Path) -> std::io::Result<BTreeMap<PathBuf, (SystemTime, Option<Vec<u8>>)>> {
    fn walk(root: &Path, out: &mut BTreeMap<PathBuf, (SystemTime, Option<Vec<u8>>)>) -> std::io::Result<()> {
        for item in std::fs::read_dir(root)? {
            let item = item?;
            let path = item.path();
            let directory = item.file_type()?.is_dir();
            let data = (!directory).then(|| std::fs::read(&path)).transpose()?;
            out.insert(path.clone(), (item.metadata()?.modified()?, data));
            if directory {
                walk(&path, out)?;
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(root, &mut out)?;
    Ok(out)
}

fn cargo_fixture(root: &Path) -> Result<PathBuf> {
    let manifest = format!(
        "[workspace.metadata.layr-retest.env]\nCARGO_BUILD_RUSTFLAGS = \"plain\"\nCARGO_TARGET_TEST_RUSTFLAGS = \"target\"\n\
         [workspace.metadata.layr-retest.env.{}]\nCARGO_BUILD_RUSTFLAGS = \"os\"\n",
        std::env::consts::OS
    );
    std::fs::write(root.join("Cargo.toml"), manifest)?;
    std::fs::create_dir(root.join(".cargo"))?;
    std::fs::write(root.join(".cargo/config.toml"), "[build]\nbuild-dir = \"obj\"\n")?;
    std::fs::write(root.join("lib.rs"), "const ROOT: &str = env!(\"CARGO_MANIFEST_DIR\");\n")?;
    let folder = root.join("target");
    std::fs::create_dir_all(folder.join("host-triple/release"))?;
    Ok(folder)
}

fn node_fixture(root: &Path, tool: &str) -> Result<PathBuf> {
    std::fs::write(root.join("package.json"), r#"{"name":"fixture","version":"1.0.0"}"#)?;
    std::fs::write(root.join(if tool == "pnpm" { "pnpm-lock.yaml" } else { "package-lock.json" }), "")?;
    if tool == "pnpm" {
        std::fs::write(root.join("pnpm-workspace.yaml"), "packages: []\nstoreDir: ./fixture-store\npackageImportMethod: copy\n")?;
        std::fs::write(root.join(".npmrc"), "store-dir=./fixture-store\npackage-import-method=copy\n")?;
    } else {
        std::fs::write(root.join(".npmrc"), "cache=./fixture-store\nlogs-max=0\n")?;
    }
    let folder = root.join("node_modules");
    std::fs::create_dir(&folder)?;
    Ok(folder)
}

fn available(host: &LocalHost, program: &str) -> bool {
    host.command(program).and_then(|mut command| command.arg("--version").output()).is_ok_and(|out| out.status.success())
}

fn moved_node_installation(host: &LocalHost, tool: &str, base: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if !available(host, tool) || !available(host, "node") {
        eprintln!("{tool}: moved installation test requires the package manager and Node.js");
        return Ok(());
    }
    let project = base.join("original");
    let package = project.join("package");
    std::fs::create_dir_all(&package)?;
    std::fs::write(
        project.join("package.json"),
        r#"{"name":"move-test","version":"1.0.0","dependencies":{"local-fixture":"file:./package"}}"#,
    )?;
    std::fs::write(
        package.join("package.json"),
        r#"{"name":"local-fixture","version":"1.0.0","main":"index.js","bin":{"sample-fixture":"bin.js"}}"#,
    )?;
    std::fs::write(package.join("index.js"), "module.exports = 42;\n")?;
    std::fs::write(package.join("bin.js"), "#!/usr/bin/env node\nconsole.log(require('./index.js'));\n")?;
    std::fs::set_permissions(package.join("bin.js"), std::fs::Permissions::from_mode(0o755))?;
    let mut cmd = host.command(tool)?;
    cmd.current_dir(&project).args(["install", "--offline", "--ignore-scripts"]);
    if tool == "pnpm" {
        cmd.args(["--store-dir", "fixture-store", "--config.manage-package-manager-versions=false"]);
    } else {
        cmd.args(["--cache", "fixture-store", "--install-links", "--no-audit", "--no-fund", "--logs-max=0"]);
    }
    layr_cache::output(&mut cmd)?;
    let moved = base.join("moved");
    std::fs::rename(&project, &moved)?;
    let module = layr_cache::output(host.command("node")?.args(["-p", "require('local-fixture')"]).current_dir(&moved))?;
    ensure!(module == b"42\n", "{tool}: load the existing install after moving it");
    let bin = moved.join("node_modules/.bin/sample-fixture");
    let shim = layr_cache::output(
        host.command(bin.to_str().ok_or_else(|| anyhow::anyhow!("fixture path is not UTF-8"))?)?.current_dir(&moved),
    )?;
    ensure!(shim == b"42\n", "{tool}: run the existing bin shim after moving it");
    Ok(())
}

struct PinnedHost<'a>(&'a LocalHost, &'a Path);
impl Host for PinnedHost<'_> {
    fn command(&self, program: &str) -> std::io::Result<std::process::Command> {
        self.0.command(program)
    }

    fn deadline(&self) -> std::time::Instant {
        self.0.deadline()
    }

    fn env(&self, name: &str) -> Option<String> {
        match name {
            "CARGO_BUILD_RUSTFLAGS" => Some("os".into()),
            "XDG_DATA_HOME" => Some(self.1.join(".data").display().to_string()),
            _ => None,
        }
    }

    fn env_names(&self) -> Vec<String> {
        vec!["CARGO_BUILD_RUSTFLAGS".into()]
    }
}

fn scratch(name: &str) -> Result<Scratch> {
    let scope = Scratch(std::env::temp_dir().join(format!("layr-adapter-{name}-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&scope.0);
    std::fs::create_dir(&scope.0)?;
    Ok(scope)
}

fn adapter(name: &str) -> Result<Box<dyn CacheAdapter>> {
    adapters().into_iter().find(|a| a.spec().name == name).ok_or_else(|| anyhow::anyhow!("no adapter {name}"))
}

/// What every adapter must do, whatever its tool: the registry resolves it from its own folder only, the setting
/// selects it by name, the inspection changes no file, and an adapter that is only data (a command-only tool) builds
/// at its final path and has no relocation. A new adapter adds only its fixture here.
#[test]
fn every_adapter_follows_the_cache_contract() -> Result<()> {
    let scope = scratch("conformance")?;
    let adapters = adapters();
    let host = LocalHost::new(Duration::from_secs(60));
    for adapter in &adapters {
        let name = adapter.spec().name;
        let root = scope.0.join(name);
        std::fs::create_dir(&root)?;
        let folder = match name {
            "cargo" => cargo_fixture(&root)?,
            "npm" | "pnpm" => node_fixture(&root, name)?,
            _ => anyhow::bail!("missing conformance fixture for {name}"),
        };
        ensure!(std::ptr::eq(resolve(&adapters, None, &folder).map_err(anyhow::Error::msg)?, adapter.as_ref()));
        ensure!(resolve(&adapters, None, &root.join("lookalike")).is_err());
        let bare = root.join("lookalike").join(folder.file_name().unwrap_or_default());
        std::fs::create_dir_all(&bare)?;
        ensure!(resolve(&adapters, None, &bare).is_err());
        ensure!(resolve(&adapters, Some("none"), &folder).is_err());
        ensure!(resolve(&adapters, Some(name), &bare).is_ok());
        let before = contents(&root)?;
        adapter.inspect(&PinnedHost(&host, &root), &root, &[&folder]);
        ensure!(contents(&root)? == before, "{name}: doctor changed workspace files");
    }
    Ok(())
}

/// A command-only tool (a `tsc -b` project) is data alone: its recipe runs at the folder's final path, without a copy
/// (it protects no file), and every hook it does not declare refuses or names nothing.
#[test]
fn a_command_only_tool_is_a_spec_and_no_code() -> Result<()> {
    static TSC: Spec = Spec {
        name: "tsc",
        folder: "dist",
        beside: "tsconfig.json",
        unless_beside: &[],
        import_beside: "tsconfig.json",
        bin_dirs: &[],
        locks: &[],
        portable: false,
        key_env: &[],
        key_env_like: |_| false,
        probes: &[],
        gates: &[],
        recipe: Some(Recipe {
            // `tsc -b` in a real spec; the shell stands in for it here.
            program: "sh",
            check: None,
            check_refused: layr_adapter::Cause::BuildFailed,
            warm: &[&["-c", "mkdir -p dist && pwd > dist/built-at"]],
            repair: &["-c", "exit 1"],
            protect: &[],
            env: &[],
            refuse_beside: &[],
            inputs: &[],
        }),
    };
    struct Tsc;
    impl CacheAdapter for Tsc {
        fn spec(&self) -> &'static Spec {
            &TSC
        }
    }
    let scope = scratch("command-only")?;
    let root = scope.0.canonicalize()?;
    std::fs::write(root.join("tsconfig.json"), "{}")?;
    let folder = root.join("dist");
    let host = LocalHost::new(Duration::from_secs(60));
    // A project's own folders with the names of core's copies are no copies of a step that protects nothing.
    for name in ["dist.layr-prune", "dist.layr-broken", "dist.layr-prune.part"] {
        std::fs::create_dir(root.join(name))?;
        std::fs::write(root.join(name).join("own"), name)?;
    }
    ensure!(Tsc.warm(&host, &folder, &Tools::new()) == Outcome::Done { freed: 0 });
    ensure!(std::fs::read_to_string(folder.join("built-at"))?.trim() == root.display().to_string(), "built at its final path");
    ensure!(layr_adapter::transaction::recover(&host, &TSC, &folder) == Ok(layr_adapter::Restore::NotNeeded));
    for name in ["dist.layr-prune", "dist.layr-broken", "dist.layr-prune.part"] {
        ensure!(std::fs::read_to_string(root.join(name).join("own"))? == name, "{name} stays");
    }
    ensure!(std::fs::read_dir(&root)?.count() == 5, "no copy of the folder was made");
    let none = layr_adapter::gate(&TSC, Op::Relocate, &Tools::new(), &Tools::new());
    ensure!(none.is_err(), "no relocation row");
    Ok(())
}

/// Cargo on its fixture: the toolchain and the last OS pin in the key, target rustflags in it, the doctor's
/// findings, and a cross-target profile lock as a writer.
#[test]
fn cargo_keys_its_toolchain_and_pins_and_its_doctor_names_outside_folders() -> Result<()> {
    let scope = scratch("cargo")?;
    let (cargo, root) = (adapter("cargo")?, scope.0.clone());
    let folder = cargo_fixture(&root)?;
    let host = LocalHost::new(Duration::from_secs(60));
    let diagnostic_host = PinnedHost(&host, &root);
    ensure!(cargo.spec().probes.iter().any(|probe| probe.key), "cargo: toolchain key");
    let pins = cargo.pins(&folder);
    let pin = pins.iter().rfind(|(name, _)| name == "CARGO_BUILD_RUSTFLAGS").map(|(_, value)| value.as_str());
    ensure!(pin == Some("os"), "last OS pin wins");
    ensure!((cargo.spec().key_env_like)("CARGO_TARGET_TEST_RUSTFLAGS"));
    let findings = cargo.inspect(&diagnostic_host, &root, &[&folder]).findings;
    ensure!(!findings.iter().any(|finding| finding.id == "cargo.pinned-env"));
    ensure!(findings.iter().any(|finding| finding.id == "cargo.build-dir-outside" && finding.fix.is_some()));
    ensure!(findings.iter().any(|finding| finding.id == "cargo.compiled-path"));
    ensure!(cargo.spec().locks.contains(&".cargo-artifact-lock"), "a cross-target profile lock vetoes retirement");

    let artifacts = root.join("artifacts");
    std::fs::create_dir(&artifacts)?;
    std::fs::write(root.join(".cargo/config.toml"), "[build]\ntarget-dir = \"artifacts\"\n")?;
    let findings = cargo.inspect(&diagnostic_host, &root, &[&folder, &artifacts]).findings;
    ensure!(!findings.iter().any(|finding| matches!(finding.id, "cargo.target-dir-outside" | "cargo.build-dir-outside")));
    Ok(())
}

/// npm and pnpm on their fixtures: node and the package manager in the key, a new path starts cold by default, an
/// install still works after a move (the opt-in), and pnpm's store is found without a change to the workspace.
#[test]
fn node_adapters_key_their_tools_and_start_cold_at_a_new_path() -> Result<()> {
    let scope = scratch("node")?;
    let host = LocalHost::new(Duration::from_secs(60));
    for name in ["npm", "pnpm"] {
        let (node, root) = (adapter(name)?, scope.0.join(name));
        std::fs::create_dir(&root)?;
        let folder = node_fixture(&root, name)?;
        ensure!(node.spec().detects(&folder), "{name}: its fixture");
        let programs: Vec<_> = node.spec().probes.iter().filter(|probe| probe.key).map(|probe| probe.program).collect();
        ensure!(programs == ["node", name], "{name}: key {programs:?}");
        ensure!(!node.spec().portable, "{name}: new paths start cold by default");
        let diagnostic_host = PinnedHost(&host, &root);
        if name == "pnpm" {
            if available(&host, name) {
                let store = node.inspect(&diagnostic_host, &root, &[]).store;
                ensure!(store.is_some_and(|store| store.path == root.join("fixture-store")));
            }
            std::fs::remove_file(root.join("pnpm-workspace.yaml"))?;
            std::fs::remove_file(root.join(".npmrc"))?;
            let before = contents(&root)?;
            let _ = node.inspect(&diagnostic_host, &root, &[]);
            ensure!(contents(&root)? == before, "default pnpm store discovery changed the workspace");
        }
        moved_node_installation(&host, name, &root)?;
    }
    Ok(())
}
