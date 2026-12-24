//! Real-tool adapter canary & runtime version-gate enforcement scenarios.
// # ci: macos overlayfs
//!
//! Exercises the real installed `cargo`, `pnpm`, `npm`, `ninja`, and `clang` binaries on
//! `PATH` (zero network access via local `file:` packages and zero-dep projects) and
//! verifies that `adapter.toml` version gates enforce fail-closed degradation at runtime.

use anyhow::Result;
use layr_testkit::{TestConfig, fixtures};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use crate::support::RepoFixture;

fn tool_available(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn require_or_skip(bin: &str) -> bool {
    if tool_available(bin) {
        return true;
    }
    assert!(
        !TestConfig::current().strict,
        "CI profile requires real '{bin}' on PATH for canary adapter tests"
    );
    eprintln!("skipped: '{bin}' unavailable locally");
    false
}

fn warm_cache(fx: &RepoFixture, line_dir: &Path, cache_name: &str) -> Result<String> {
    let out = fx
        .layr(line_dir, ["cache", "warm", cache_name, "--json"])
        .ok()?;
    let outcomes: BTreeMap<String, String> = serde_json::from_str(&out.stdout)?;
    outcomes
        .get(cache_name)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing cache key '{cache_name}' in warm outcomes: {outcomes:?}"))
}

fn setup_cargo_with_warm_cache(label: &str, project: &str) -> Result<RepoFixture> {
    let fx = RepoFixture::init(label, project);
    fs::write(
        fx.main.join("layr.toml"),
        "[caches.target]\npath = \"target\"\nadapter = \"cargo\"\n",
    )?;
    fixtures::seed_rust_crate(&fx.main)?;
    // The first build writes `Cargo.lock`. Layr publishes only a build that started from an
    // empty directory it recorded at HEAD, so rebuild from one.
    fx.sb.cmd("cargo", Some(&fx.main), ["build", "--offline"]).ok()?;
    fx.layr(&fx.main, ["snap", "-m", "base"]).ok()?;
    fs::remove_dir_all(fx.main.join("target"))?;
    fx.layr(&fx.main, ["cache", "warm", "target"]).ok()?;
    fx.sb.cmd("cargo", Some(&fx.main), ["build", "--offline"]).ok()?;
    fx.layr(&fx.main, ["cache", "save", "target"]).ok()?;
    Ok(fx)
}

fn setup_node_with_warm_cache(
    label: &str,
    project: &str,
    adapter: &str,
    mgr: &str,
    lockfile: &str,
    install_args: &[&str],
) -> Result<RepoFixture> {
    let fx = RepoFixture::init(label, project);
    fs::write(
        fx.main.join("layr.toml"),
        format!("[caches.deps]\npath = \"node_modules\"\nadapter = \"{adapter}\"\n"),
    )?;
    fixtures::seed_node_local_pkg(&fx.main)?;
    fx.sb.cmd(mgr, Some(&fx.main), install_args).ok()?;
    assert!(fx.main.join(lockfile).is_file(), "{mgr} did not generate {lockfile}");
    assert!(fx.main.join("node_modules").is_dir(), "{mgr} did not populate node_modules");
    fx.layr(&fx.main, ["snap", "-m", "base"]).ok()?;
    let save = fx.layr(&fx.main, ["cache", "save", "deps"]).ok()?;
    assert!(save.stdout.contains("Saved cache 'deps'"), "{mgr}: {}", save.stdout);
    Ok(fx)
}

/// Real `pnpm` and `npm` offline installs produce lockfiles + `node_modules` that save,
/// relocate cleanly to forked lines, and degrade cleanly on lockfile drift.
#[test]
fn real_pnpm_and_npm_lockfile_warm_cache_relocates_across_lines() -> Result<()> {
    for (mgr, lockfile, install_args) in [
        ("pnpm", "pnpm-lock.yaml", &["install", "--offline", "--ignore-scripts"][..]),
        ("npm", "package-lock.json", &["install", "--offline", "--ignore-scripts", "--no-audit", "--no-fund"][..]),
    ] {
        if !require_or_skip(mgr) {
            continue;
        }
        let fx = setup_node_with_warm_cache(
            &format!("canary-{mgr}"),
            "node-canary",
            mgr,
            mgr,
            lockfile,
            install_args,
        )?;

        // Fork with matching lockfile -> warm hit, symlink resolves inside forked workspace.
        fx.layr(&fx.main, ["fork", "warm"]).ok()?;
        let warm = fx.line("warm");
        let outcome = warm_cache(&fx, &warm, "deps")?;
        assert!(
            outcome == "exact" && warm.join("node_modules/demo/index.js").is_file(),
            "{mgr} expected exact warm hit resolving node_modules/demo/index.js, got: {outcome}"
        );

        // Mutate lockfile in another fork -> fail-closed cold fallback with stale diagnostic.
        fx.layr(&fx.main, ["fork", "stale"]).ok()?;
        let stale = fx.line("stale");
        let stale_lock = stale.join(lockfile);
        let mut content = fs::read_to_string(&stale_lock)?;
        content.push('\n');
        fs::write(&stale_lock, content)?;
        let stale_msg = warm_cache(&fx, &stale, "deps")?;
        assert!(
            (stale_msg.starts_with("cold:") || stale_msg.starts_with("preserved:"))
                && stale_msg.contains("relocation_failed")
                && stale_msg.contains("lockfile stale"),
            "{mgr} expected fail-closed degradation with 'lockfile stale', got: {stale_msg}"
        );
    }
    Ok(())
}

/// Real `cargo`, `ninja`, and `clang` builds save warm caches and relocate cleanly to forked lines.
#[test]
fn real_cargo_and_ninja_warm_cache_relocates_across_lines() -> Result<()> {
    if require_or_skip("cargo") {
        let fx = setup_cargo_with_warm_cache("canary-cargo", "cargo-canary")?;
        fx.layr(&fx.main, ["fork", "warm"]).ok()?;
        let warm = fx.line("warm");
        let outcome = warm_cache(&fx, &warm, "target")?;
        assert!(
            (outcome == "exact" || outcome.starts_with("exact:")) && warm.join("target").exists(),
            "expected exact cargo warm hit, got: {outcome}"
        );
        fx.sb.cmd("cargo", Some(&warm), ["build", "--offline"]).ok()?;
    }

    if require_or_skip("ninja") && require_or_skip("clang") {
        let fx = RepoFixture::init("canary-ninja", "ninja-canary");
        fs::write(
            fx.main.join("layr.toml"),
            "[caches.out]\npath = \"out\"\nadapter = \"ninja\"\n",
        )?;
        fixtures::seed_ninja_c_app(&fx.main)?;
        let rules = fs::read(fx.main.join("out/build.ninja"))?;
        fs::remove_dir_all(fx.main.join("out"))?;
        fx.layr(&fx.main, ["snap", "-m", "base"]).ok()?;
        fx.layr(&fx.main, ["cache", "warm", "out"]).ok()?;
        fs::write(fx.main.join("out/build.ninja"), rules)?;
        fx.sb.cmd("ninja", Some(&fx.main), ["-C", "out"]).ok()?;
        assert!(fx.main.join("out/.ninja_deps").is_file(), "ninja did not create .ninja_deps");
        fx.layr(&fx.main, ["cache", "save", "out"]).ok()?;

        fx.layr(&fx.main, ["fork", "warm"]).ok()?;
        let warm = fx.line("warm");
        let outcome = warm_cache(&fx, &warm, "out")?;
        assert!(
            (outcome == "exact" || outcome.starts_with("exact:")) && warm.join("out/.ninja_deps").is_file(),
            "expected exact ninja warm hit, got: {outcome}"
        );
    }
    Ok(())
}

/// Runtime enforcement of `adapter.toml` version gates:
/// - `cargo 1.84.0` (< relocate floor `1.85.0`) degrades warm cache restore to cold fallback.
/// - `cargo 1.99.0` (>= relocate `1.85.0`) restores the warm cache.
#[test]
fn version_gate_rejects_below_floor_cargo_on_relocate() -> Result<()> {
    if !require_or_skip("cargo") {
        return Ok(());
    }
    let fx = setup_cargo_with_warm_cache("canary-gates", "gate-demo")?;

    // 1. Below relocate floor (1.84.0 < 1.85.0) -> cold fallback with `unsupported_version`.
    #[cfg(unix)]
    fx.sb.shim_version_tool("cargo", "cargo 1.84.0 (synthetic)")?;
    fx.layr(&fx.main, ["fork", "old-reloc"]).ok()?;
    let reloc_msg = warm_cache(&fx, &fx.line("old-reloc"), "target")?;
    assert!(
        reloc_msg.starts_with("cold:") && reloc_msg.contains("unsupported_version"),
        "expected cold fallback with unsupported_version for cargo 1.84.0, got: {reloc_msg}"
    );

    // 2. At or above the relocate floor (1.85.0): `cargo 1.99.0` warms fine.
    #[cfg(unix)]
    fx.sb.shim_version_tool("cargo", "cargo 1.99.0 (synthetic)")?;
    fx.layr(&fx.main, ["fork", "above-floor"]).ok()?;
    let above_msg = warm_cache(&fx, &fx.line("above-floor"), "target")?;
    assert!(
        above_msg == "exact" || above_msg.starts_with("exact:"),
        "expected cargo 1.99.0 to pass relocate gate (>=1.85.0) with exact hit, got: {above_msg}"
    );

    // 3. Failing `cargo --version` probe must fail closed on relocate.
    #[cfg(unix)]
    fx.sb.shim_script("cargo", "#!/bin/sh\nexit 1\n")?;
    fx.layr(&fx.main, ["fork", "broken-probe"]).ok()?;
    let broken_msg = warm_cache(&fx, &fx.line("broken-probe"), "target")?;
    assert!(
        broken_msg.starts_with("cold:") && broken_msg.contains("unsupported_version"),
        "failing cargo --version must fail closed on relocate, got: {broken_msg}"
    );

    // 4. Clang 17.0.6 (< 18.0.0) must block check reuse (`skipped` stays false).
    #[cfg(unix)]
    {
        let fx_cc = RepoFixture::init("canary-clang-gate", "cc-gate");
        fs::write(
            fx_cc.main.join("layr.toml"),
            "[checks.cc]\ntools = [\"clang\"]\ncommand = \"true\"\ninputs = [\"a.c\"]\n",
        )?;
        fs::write(fx_cc.main.join("a.c"), "int main(void) { return 0; }\n")?;
        fx_cc.layr(&fx_cc.main, ["snap", "-m", "base"]).ok()?;
        fx_cc.sb.shim_version_tool("clang", "clang version 17.0.6")?;
        let j1 = fx_cc.layr(&fx_cc.main, ["run", "--check", "cc", "--json"]).ok()?.json_value()?;
        let j2 = fx_cc.layr(&fx_cc.main, ["run", "--check", "cc", "--json"]).ok()?.json_value()?;
        assert_ne!(
            j2["skipped"], true,
            "clang 17.0.6 (< 18.0.0) must not reuse check result: r1={j1} r2={j2}"
        );
    }

    // 5. Generic `adapter = "node"` with `pnpm-lock.yaml` must enforce the pnpm gate (>=12.15.0).
    #[cfg(unix)]
    if tool_available("pnpm") {
        let fx_node = setup_node_with_warm_cache(
            "canary-node-generic-gate",
            "node-gate",
            "node",
            "pnpm",
            "pnpm-lock.yaml",
            &["install", "--offline", "--ignore-scripts"],
        )?;
        fx_node.sb.shim_version_tool("pnpm", "12.14.9")?;
        fx_node.layr(&fx_node.main, ["fork", "old-pnpm"]).ok()?;
        let msg = warm_cache(&fx_node, &fx_node.line("old-pnpm"), "deps")?;
        assert!(
            msg.contains("unsupported_version"),
            "generic adapter='node' with pnpm-lock.yaml must reject pnpm 12.14.9, got: {msg}"
        );
    }
    Ok(())
}

/// Real `cargo` multi-crate workspace with two Cargo caches (`cargo` + `cargo_osr`),
/// `rerun-if-changed=<dir>`, old-mtime `OUT_DIR` files, and an incremental rebuild after atomic
/// file edits: a fresh `layr fork` at the exact cache commit restores both caches as `exact` and
/// hits 100% Fresh (0 workspace crates recompiled), while editing a single workspace file triggers
/// recompilation immediately.
#[test]
fn real_cargo_fork_exact_commit_hits_100pct_fresh_and_edit_recompiles() -> Result<()> {
    if !require_or_skip("cargo") {
        return Ok(());
    }
    let fx = RepoFixture::init("canary-cargo-100pct-fresh", "cargo-fresh");
    fs::write(
        fx.main.join("layr.toml"),
        "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n\n[caches.cargo_osr]\npath = \"osr/target\"\nadapter = \"cargo\"\n",
    )?;
    for d in ["crates/unchanged/src", "crates/dir_watch/src", "crates/rebuilt/src", "crates/app/src", "osr/src"] {
        fs::create_dir_all(fx.main.join(d))?;
    }
    fs::write(
        fx.main.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\nexclude = [\"osr\"]\n",
    )?;
    fs::write(
        fx.main.join("crates/unchanged/Cargo.toml"),
        "[package]\nname = \"unchanged\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    fs::write(fx.main.join("crates/unchanged/src/lib.rs"), "pub fn base() -> i32 { 10 }\n")?;

    fs::write(
        fx.main.join("crates/dir_watch/Cargo.toml"),
        "[package]\nname = \"dir_watch\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    // Watches the `src` directory via `rerun-if-changed=src` and writes a very old file in `OUT_DIR`.
    fs::write(
        fx.main.join("crates/dir_watch/build.rs"),
        "use std::{fs, path::PathBuf, time::{Duration, UNIX_EPOCH}};\n\
         fn main() {\n\
             println!(\"cargo:rerun-if-changed=src\");\n\
             let out = PathBuf::from(std::env::var(\"OUT_DIR\").unwrap()).join(\"prebuilt.dat\");\n\
             fs::write(&out, b\"ok\").unwrap();\n\
             let _ = fs::File::options().write(true).open(&out).and_then(|f| f.set_modified(UNIX_EPOCH + Duration::from_secs(1000)));\n\
         }\n",
    )?;
    fs::write(fx.main.join("crates/dir_watch/src/lib.rs"), "pub fn watched() -> i32 { 20 }\n")?;

    fs::write(
        fx.main.join("crates/rebuilt/Cargo.toml"),
        "[package]\nname = \"rebuilt\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nunchanged = { path = \"../unchanged\" }\ndir_watch = { path = \"../dir_watch\" }\n",
    )?;
    fs::write(
        fx.main.join("crates/rebuilt/src/lib.rs"),
        "pub fn sum() -> i32 { unchanged::base() + dir_watch::watched() + 1 }\n",
    )?;

    fs::write(
        fx.main.join("crates/app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nrebuilt = { path = \"../rebuilt\" }\n",
    )?;
    fs::write(fx.main.join("crates/app/src/main.rs"), "fn main() { println!(\"{}\", rebuilt::sum()); }\n")?;

    fs::write(
        fx.main.join("osr/Cargo.toml"),
        "[package]\nname = \"osr_bin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    fs::write(fx.main.join("osr/src/main.rs"), "fn main() { println!(\"osr\"); }\n")?;

    // Generate lockfiles, snap base commit, warm managed cache dirs, and run initial full builds at T0.
    fx.sb.cmd("cargo", Some(&fx.main), ["generate-lockfile", "--offline"]).ok()?;
    fx.sb.cmd("cargo", Some(&fx.main.join("osr")), ["generate-lockfile", "--offline"]).ok()?;
    fx.layr(&fx.main, ["snap", "-m", "base"]).ok()?;
    fx.layr(&fx.main, ["cache", "warm"]).ok()?;
    fx.sb.cmd("cargo", Some(&fx.main), ["build", "--offline"]).ok()?;
    fx.sb.cmd("cargo", Some(&fx.main.join("osr")), ["build", "--offline"]).ok()?;

    // Advance clock past T0, atomically edit workspace crates (updating parent dir ctimes/mtimes
    // while Cargo lock files and `unchanged` remain at T0), snap, rebuild incrementally, and save.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let atomic_write = |path: &Path, body: &str| -> Result<()> {
        let tmp = path.with_extension("rs.tmp");
        fs::write(&tmp, body)?;
        fs::rename(&tmp, path)?;
        Ok(())
    };
    atomic_write(&fx.main.join("crates/dir_watch/src/lib.rs"), "pub fn watched() -> i32 { 25 }\n")?;
    atomic_write(&fx.main.join("crates/rebuilt/src/lib.rs"), "pub fn sum() -> i32 { unchanged::base() + dir_watch::watched() + 2 }\n")?;
    fx.layr(&fx.main, ["snap", "-m", "incremental edit"]).ok()?;
    fx.sb.cmd("cargo", Some(&fx.main), ["build", "--offline"]).ok()?;

    let save_cargo = fx.layr(&fx.main, ["cache", "save", "cargo"]).ok()?;
    assert!(save_cargo.stdout.contains("Saved cache 'cargo'"), "save cargo: {}", save_cargo.stdout);
    let save_osr = fx.layr(&fx.main, ["cache", "save", "cargo_osr"]).ok()?;
    assert!(save_osr.stdout.contains("Saved cache 'cargo_osr'"), "save cargo_osr: {}", save_osr.stdout);

    // Fork after the build clock advances so every checked-out file starts with a fork-time mtime
    // newer than Cargo's saved outputs.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let fork_json = fx.layr(&fx.main, ["fork", "worker", "--from", "main", "--json"]).ok()?.json_value()?;
    assert_eq!(fork_json["caches"]["cargo"], "exact", "cargo must hit exact cleanly: {fork_json}");
    assert_eq!(fork_json["caches"]["cargo_osr"], "exact", "cargo_osr must hit exact cleanly: {fork_json}");

    let collect_fresh = |dir: &Path| -> Result<BTreeMap<String, bool>> {
        let out = fx.sb.cmd("cargo", Some(dir), ["build", "--offline", "--message-format=json"]).ok()?;
        let mut map = BTreeMap::new();
        for line in out.stdout.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            if v.get("reason").and_then(|r| r.as_str()) == Some("compiler-artifact")
                && let Some(name) = v.pointer("/target/name").and_then(|n| n.as_str())
                && let Some(fresh) = v.get("fresh").and_then(|f| f.as_bool())
            {
                map.entry(name.to_owned()).and_modify(|cur| *cur &= fresh).or_insert(fresh);
            }
        }
        Ok(map)
    };

    let worker = fx.line("worker");
    let root_fresh = collect_fresh(&worker)?;
    for crate_name in ["unchanged", "dir_watch", "rebuilt", "app"] {
        assert_eq!(
            root_fresh.get(crate_name),
            Some(&true),
            "workspace crate '{crate_name}' must be 100% Fresh on forked line: {root_fresh:?}"
        );
    }
    let osr_fresh = collect_fresh(&worker.join("osr"))?;
    assert_eq!(
        osr_fresh.get("osr_bin"),
        Some(&true),
        "osr_bin must be 100% Fresh on forked line: {osr_fresh:?}"
    );

    // Editing a single workspace file must immediately trigger recompilation of that crate and its
    // dependent while unaffected crates remain Fresh.
    fs::write(
        worker.join("crates/rebuilt/src/lib.rs"),
        "pub fn sum() -> i32 { unchanged::base() + dir_watch::watched() + 99 }\n",
    )?;
    let after_edit = collect_fresh(&worker)?;
    assert_eq!(after_edit.get("rebuilt"), Some(&false), "edited crate must recompile: {after_edit:?}");
    assert_eq!(after_edit.get("app"), Some(&false), "dependent crate must recompile: {after_edit:?}");
    assert_eq!(after_edit.get("unchanged"), Some(&true), "unrelated crate must stay Fresh: {after_edit:?}");
    assert_eq!(after_edit.get("dir_watch"), Some(&true), "unrelated dir_watch crate must stay Fresh: {after_edit:?}");

    let run = fx.sb.cmd("cargo", Some(&worker), ["run", "--offline", "-q", "-p", "app"]).ok()?;
    assert_eq!(run.stdout.trim(), "134");
    Ok(())
}
