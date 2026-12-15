//! Real-tool adapter canary & runtime version-gate enforcement scenarios.
// # ci: macos overlayfs
//!
//! Exercises the real installed `cargo`, `pnpm`, `npm`, `ninja`, and `clang` binaries on
//! `PATH` (zero network access via local `file:` packages and zero-dep projects) and
//! verifies that `adapter.toml` version gates enforce fail-closed degradation at runtime.

use anyhow::Result;
use layr_testkit::TestConfig;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::support::{layr_bin, sandbox};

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

fn write_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(())
}

fn line_dir(home: &Path, project: &str, line: &str) -> PathBuf {
    home.join("projects").join(project).join("lines").join(line)
}

/// Real `pnpm` and `npm` offline installs produce lockfiles + `node_modules` that save,
/// relocate cleanly to forked lines, and degrade cleanly on lockfile drift.
#[test]
fn real_pnpm_and_npm_lockfile_warm_cache_relocates_across_lines() -> Result<()> {
    for (mgr, lockfile, install_args) in [
        (
            "pnpm",
            "pnpm-lock.yaml",
            &["install", "--offline", "--ignore-scripts"][..],
        ),
        (
            "npm",
            "package-lock.json",
            &["install", "--offline", "--ignore-scripts", "--no-audit", "--no-fund"][..],
        ),
    ] {
        if !require_or_skip(mgr) {
            continue;
        }
        let sb = sandbox(&format!("canary-{mgr}"));
        sb.layr(layr_bin(), None, ["init", "node-canary"]).ok()?;
        let main = line_dir(sb.home(), "node-canary", "main");
        write_file(
            &main.join("layr.toml"),
            &format!("[caches.deps]\npath = \"node_modules\"\nadapter = \"{mgr}\"\n"),
        )?;
        write_file(
            &main.join("packages/demo/package.json"),
            r#"{"name":"demo","version":"1.0.0","main":"index.js"}"#,
        )?;
        write_file(&main.join("packages/demo/index.js"), "module.exports = 42;\n")?;
        write_file(
            &main.join("package.json"),
            r#"{"name":"root","version":"1.0.0","dependencies":{"demo":"file:./packages/demo"}}"#,
        )?;

        sb.cmd(mgr, Some(&main), install_args).ok()?;
        assert!(main.join(lockfile).is_file(), "{mgr} did not generate {lockfile}");
        assert!(main.join("node_modules").is_dir(), "{mgr} did not populate node_modules");

        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok()?;
        sb.layr(layr_bin(), Some(&main), ["cache", "save", "deps"]).ok()?;

        // Fork with matching lockfile -> warm hit, symlink resolves inside forked workspace.
        sb.layr(layr_bin(), Some(&main), ["fork", "warm"]).ok()?;
        let warm = line_dir(sb.home(), "node-canary", "warm");
        let warm_out = sb
            .layr(layr_bin(), Some(&warm), ["cache", "warm", "deps", "--json"])
            .ok()?;
        let outcomes: BTreeMap<String, String> = serde_json::from_str(&warm_out.stdout)?;
        let outcome = outcomes.get("deps").map(String::as_str).unwrap_or("");
        assert!(
            outcome == "exact" && warm.join("node_modules/demo/index.js").is_file(),
            "{mgr} expected exact warm hit resolving node_modules/demo/index.js, got: {outcomes:?}"
        );

        // Mutate lockfile in another fork -> fail-closed cold fallback with stale diagnostic.
        sb.layr(layr_bin(), Some(&main), ["fork", "stale"]).ok()?;
        let stale = line_dir(sb.home(), "node-canary", "stale");
        let stale_lock = stale.join(lockfile);
        let mut content = fs::read_to_string(&stale_lock)?;
        content.push('\n');
        fs::write(&stale_lock, content)?;
        let stale_out = sb
            .layr(layr_bin(), Some(&stale), ["cache", "warm", "deps", "--json"])
            .ok()?;
        let stale_outcomes: BTreeMap<String, String> = serde_json::from_str(&stale_out.stdout)?;
        let stale_msg = stale_outcomes.get("deps").map(String::as_str).unwrap_or("");
        assert!(
            (stale_msg.starts_with("cold:") || stale_msg.starts_with("preserved:"))
                && stale_msg.contains("relocation_failed")
                && stale_msg.contains("lockfile stale"),
            "{mgr} expected fail-closed degradation with 'lockfile stale', got: {stale_outcomes:?}"
        );
    }
    Ok(())
}

/// Real `cargo`, `ninja`, and `clang` builds save warm caches and relocate cleanly to forked lines.
#[test]
fn real_cargo_and_ninja_warm_cache_relocates_across_lines() -> Result<()> {
    if require_or_skip("cargo") {
        let sb = sandbox("canary-cargo");
        sb.layr(layr_bin(), None, ["init", "cargo-canary"]).ok()?;
        let main = line_dir(sb.home(), "cargo-canary", "main");
        write_file(
            &main.join("layr.toml"),
            "[caches.target]\npath = \"target\"\nadapter = \"cargo\"\n",
        )?;
        write_file(
            &main.join("Cargo.toml"),
            "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )?;
        write_file(&main.join("src/main.rs"), "fn main() { println!(\"ok\"); }\n")?;
        sb.cmd("cargo", Some(&main), ["build", "--offline"]).ok()?;
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok()?;
        sb.layr(layr_bin(), Some(&main), ["cache", "save", "target"]).ok()?;

        sb.layr(layr_bin(), Some(&main), ["fork", "warm"]).ok()?;
        let warm = line_dir(sb.home(), "cargo-canary", "warm");
        let warm_out = sb
            .layr(layr_bin(), Some(&warm), ["cache", "warm", "target", "--json"])
            .ok()?;
        let outcomes: BTreeMap<String, String> = serde_json::from_str(&warm_out.stdout)?;
        let outcome = outcomes.get("target").map(String::as_str).unwrap_or("");
        assert!(
            (outcome == "exact" || outcome.starts_with("exact:")) && warm.join("target").exists(),
            "expected exact cargo warm hit, got: {outcomes:?}"
        );
        sb.cmd("cargo", Some(&warm), ["build", "--offline"]).ok()?;
    }

    if require_or_skip("ninja") && require_or_skip("clang") {
        let sb = sandbox("canary-ninja");
        sb.layr(layr_bin(), None, ["init", "ninja-canary"]).ok()?;
        let main = line_dir(sb.home(), "ninja-canary", "main");
        write_file(
            &main.join("layr.toml"),
            "[caches.out]\npath = \"out\"\nadapter = \"ninja\"\n",
        )?;
        write_file(&main.join("src/hello.c"), "int main(void) { return 0; }\n")?;
        write_file(
            &main.join("out/build.ninja"),
            "rule cc\n  command = clang -MMD -MF $out.d -c $in -o $out\n  depfile = $out.d\n  deps = gcc\nbuild hello.o: cc ../src/hello.c\n",
        )?;
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok()?;

        sb.cmd("ninja", Some(&main), ["-C", "out"]).ok()?;
        assert!(main.join("out/.ninja_deps").is_file(), "ninja did not create .ninja_deps");
        sb.layr(layr_bin(), Some(&main), ["cache", "save", "out"]).ok()?;

        sb.layr(layr_bin(), Some(&main), ["fork", "warm"]).ok()?;
        let warm = line_dir(sb.home(), "ninja-canary", "warm");
        let warm_out = sb
            .layr(layr_bin(), Some(&warm), ["cache", "warm", "out", "--json"])
            .ok()?;
        let outcomes: BTreeMap<String, String> = serde_json::from_str(&warm_out.stdout)?;
        let outcome = outcomes.get("out").map(String::as_str).unwrap_or("");
        assert!(
            (outcome == "exact" || outcome.starts_with("exact:")) && warm.join("out/.ninja_deps").is_file(),
            "expected exact ninja warm hit, got: {outcomes:?}"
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
    let sb = sandbox("canary-gates");
    sb.layr(layr_bin(), None, ["init", "gate-demo"]).ok()?;
    let main = line_dir(sb.home(), "gate-demo", "main");
    write_file(
        &main.join("layr.toml"),
        "[caches.target]\npath = \"target\"\nadapter = \"cargo\"\n",
    )?;
    write_file(
        &main.join("Cargo.toml"),
        "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    write_file(&main.join("src/main.rs"), "fn main() {}\n")?;
    sb.cmd("cargo", Some(&main), ["build", "--offline"]).ok()?;
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok()?;
    sb.layr(layr_bin(), Some(&main), ["cache", "save", "target"]).ok()?;

    // 1. Below relocate floor (1.84.0 < 1.85.0) -> cold fallback with `unsupported_version`.
    #[cfg(unix)]
    sb.shim_version_tool("cargo", "cargo 1.84.0 (synthetic)")?;
    sb.layr(layr_bin(), Some(&main), ["fork", "old-reloc"]).ok()?;
    let old_reloc = line_dir(sb.home(), "gate-demo", "old-reloc");
    let reloc_out = sb
        .layr(layr_bin(), Some(&old_reloc), ["cache", "warm", "target", "--json"])
        .ok()?;
    let reloc_outcomes: BTreeMap<String, String> = serde_json::from_str(&reloc_out.stdout)?;
    let reloc_msg = reloc_outcomes.get("target").map(String::as_str).unwrap_or("");
    assert!(
        reloc_msg.starts_with("cold:") && reloc_msg.contains("unsupported_version"),
        "expected cold fallback with unsupported_version for cargo 1.84.0, got: {reloc_outcomes:?}"
    );

    // 2. Between relocate (1.85.0) and sweep (1.100.0): `cargo 1.99.0` warms fine, rejects sweep.
    #[cfg(unix)]
    sb.shim_version_tool("cargo", "cargo 1.99.0 (synthetic)")?;
    sb.layr(layr_bin(), Some(&main), ["fork", "mid-sweep"]).ok()?;
    let mid_sweep = line_dir(sb.home(), "gate-demo", "mid-sweep");
    let mid_warm = sb
        .layr(layr_bin(), Some(&mid_sweep), ["cache", "warm", "target", "--json"])
        .ok()?;
    let mid_outcomes: BTreeMap<String, String> = serde_json::from_str(&mid_warm.stdout)?;
    let mid_msg = mid_outcomes.get("target").map(String::as_str).unwrap_or("");
    assert!(
        mid_msg == "exact" || mid_msg.starts_with("exact:"),
        "expected cargo 1.99.0 to pass relocate gate (>=1.85.0) with exact hit, got: {mid_outcomes:?}"
    );
    let sweep_out = sb
        .layr(layr_bin(), Some(&mid_sweep), ["cache", "sweep", "target"])
        .run()?;
    assert!(
        !sweep_out.success,
        "expected cargo 1.99.0 to fail sweep gate (>=1.100.0), got success:\n{}",
        sweep_out.stdout
    );
    assert!(
        sweep_out.stderr.contains("unsupported_version")
            || sweep_out.stdout.contains("unsupported_version"),
        "expected unsupported_version in sweep error, got stdout={} stderr={}",
        sweep_out.stdout,
        sweep_out.stderr
    );

    // 3. Failing `cargo --version` probe must fail closed on both relocate and sweep.
    #[cfg(unix)]
    sb.shim_script("cargo", "#!/bin/sh\nexit 1\n")?;
    sb.layr(layr_bin(), Some(&main), ["fork", "broken-probe"]).ok()?;
    let broken = line_dir(sb.home(), "gate-demo", "broken-probe");
    let broken_warm = sb
        .layr(layr_bin(), Some(&broken), ["cache", "warm", "target", "--json"])
        .ok()?;
    let broken_outcomes: BTreeMap<String, String> = serde_json::from_str(&broken_warm.stdout)?;
    let broken_msg = broken_outcomes.get("target").map(String::as_str).unwrap_or("");
    assert!(
        broken_msg.starts_with("cold:") && broken_msg.contains("unsupported_version"),
        "failing cargo --version must fail closed on relocate, got: {broken_outcomes:?}"
    );
    let broken_sweep = sb
        .layr(layr_bin(), Some(&mid_sweep), ["cache", "sweep", "target"])
        .run()?;
    assert!(
        !broken_sweep.success
            && (broken_sweep.stderr.contains("unsupported_version")
                || broken_sweep.stdout.contains("unsupported_version")),
        "failing cargo --version must fail closed on sweep, got stdout={} stderr={}",
        broken_sweep.stdout,
        broken_sweep.stderr
    );

    // 4. Clang 17.0.6 (< 18.0.0) must block check reuse (`skipped` stays false).
    #[cfg(unix)]
    {
        let sb_cc = sandbox("canary-clang-gate");
        sb_cc.layr(layr_bin(), None, ["init", "cc-gate"]).ok()?;
        let cc_main = line_dir(sb_cc.home(), "cc-gate", "main");
        write_file(
            &cc_main.join("layr.toml"),
            "[checks.cc]\ntools = [\"clang\"]\ncommand = \"true\"\ninputs = [\"a.c\"]\n",
        )?;
        write_file(&cc_main.join("a.c"), "int main(void) { return 0; }\n")?;
        sb_cc.layr(layr_bin(), Some(&cc_main), ["snap", "-m", "base"]).ok()?;
        sb_cc.shim_version_tool("clang", "clang version 17.0.6")?;
        let r1 = sb_cc
            .layr(layr_bin(), Some(&cc_main), ["run", "--check", "cc", "--json"])
            .ok()?;
        let r2 = sb_cc
            .layr(layr_bin(), Some(&cc_main), ["run", "--check", "cc", "--json"])
            .ok()?;
        let j1: serde_json::Value = serde_json::from_str(&r1.stdout)?;
        let j2: serde_json::Value = serde_json::from_str(&r2.stdout)?;
        assert_ne!(
            j2["skipped"], true,
            "clang 17.0.6 (< 18.0.0) must not reuse check result: r1={j1} r2={j2}"
        );
    }

    // 5. Generic `adapter = "node"` with `pnpm-lock.yaml` must enforce the pnpm gate (>=12.15.0).
    #[cfg(unix)]
    if tool_available("pnpm") {
        let sb_node = sandbox("canary-node-generic-gate");
        sb_node.layr(layr_bin(), None, ["init", "node-gate"]).ok()?;
        let n_main = line_dir(sb_node.home(), "node-gate", "main");
        write_file(
            &n_main.join("layr.toml"),
            "[caches.deps]\npath = \"node_modules\"\nadapter = \"node\"\n",
        )?;
        write_file(
            &n_main.join("packages/demo/package.json"),
            r#"{"name":"demo","version":"1.0.0","main":"index.js"}"#,
        )?;
        write_file(&n_main.join("packages/demo/index.js"), "module.exports = 1;\n")?;
        write_file(
            &n_main.join("package.json"),
            r#"{"name":"root","version":"1.0.0","dependencies":{"demo":"file:./packages/demo"}}"#,
        )?;
        sb_node
            .cmd("pnpm", Some(&n_main), ["install", "--offline", "--ignore-scripts"])
            .ok()?;
        sb_node.layr(layr_bin(), Some(&n_main), ["snap", "-m", "base"]).ok()?;
        sb_node.layr(layr_bin(), Some(&n_main), ["cache", "save", "deps"]).ok()?;
        sb_node.shim_version_tool("pnpm", "12.14.9")?;
        sb_node.layr(layr_bin(), Some(&n_main), ["fork", "old-pnpm"]).ok()?;
        let old_pnpm = line_dir(sb_node.home(), "node-gate", "old-pnpm");
        let warm = sb_node
            .layr(layr_bin(), Some(&old_pnpm), ["cache", "warm", "deps", "--json"])
            .ok()?;
        let out: BTreeMap<String, String> = serde_json::from_str(&warm.stdout)?;
        let msg = out.get("deps").map(String::as_str).unwrap_or("");
        assert!(
            msg.contains("unsupported_version"),
            "generic adapter='node' with pnpm-lock.yaml must reject pnpm 12.14.9, got: {out:?}"
        );
    }
    Ok(())
}
