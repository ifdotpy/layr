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

fn assert_sweep_rejected(fx: &RepoFixture, line_dir: &Path, cache_name: &str, why: &str) -> Result<()> {
    let out = fx.layr(line_dir, ["cache", "sweep", cache_name]).run()?;
    assert!(
        !out.success
            && (out.stderr.contains("unsupported_version")
                || out.stdout.contains("unsupported_version")),
        "{why}: expected unsupported_version rejection, got success={} stdout={} stderr={}",
        out.success,
        out.stdout,
        out.stderr
    );
    Ok(())
}

fn setup_cargo_with_warm_cache(label: &str, project: &str) -> Result<RepoFixture> {
    let fx = RepoFixture::init(label, project);
    fs::write(
        fx.main.join("layr.toml"),
        "[caches.target]\npath = \"target\"\nadapter = \"cargo\"\n",
    )?;
    fixtures::seed_rust_crate(&fx.main)?;
    fx.sb.cmd("cargo", Some(&fx.main), ["build", "--offline"]).ok()?;
    fx.layr(&fx.main, ["snap", "-m", "base"]).ok()?;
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
    fx.layr(&fx.main, ["cache", "save", "deps"]).ok()?;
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
        fx.layr(&fx.main, ["snap", "-m", "base"]).ok()?;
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
/// - `cargo 1.99.0` (>= relocate `1.85.0`, < sweep `1.100.0`) allows relocate but fails closed on `cache sweep`.
#[test]
fn version_gate_rejects_below_floor_cargo_on_relocate_and_sweep() -> Result<()> {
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

    // 2. Between relocate (1.85.0) and sweep (1.100.0): `cargo 1.99.0` warms fine, rejects sweep.
    #[cfg(unix)]
    fx.sb.shim_version_tool("cargo", "cargo 1.99.0 (synthetic)")?;
    fx.layr(&fx.main, ["fork", "mid-sweep"]).ok()?;
    let mid_sweep = fx.line("mid-sweep");
    let mid_msg = warm_cache(&fx, &mid_sweep, "target")?;
    assert!(
        mid_msg == "exact" || mid_msg.starts_with("exact:"),
        "expected cargo 1.99.0 to pass relocate gate (>=1.85.0) with exact hit, got: {mid_msg}"
    );
    assert_sweep_rejected(&fx, &mid_sweep, "target", "cargo 1.99.0 (<1.100.0)")?;

    // 3. Failing `cargo --version` probe must fail closed on both relocate and sweep.
    #[cfg(unix)]
    fx.sb.shim_script("cargo", "#!/bin/sh\nexit 1\n")?;
    fx.layr(&fx.main, ["fork", "broken-probe"]).ok()?;
    let broken_msg = warm_cache(&fx, &fx.line("broken-probe"), "target")?;
    assert!(
        broken_msg.starts_with("cold:") && broken_msg.contains("unsupported_version"),
        "failing cargo --version must fail closed on relocate, got: {broken_msg}"
    );
    assert_sweep_rejected(&fx, &mid_sweep, "target", "failing cargo --version")?;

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
