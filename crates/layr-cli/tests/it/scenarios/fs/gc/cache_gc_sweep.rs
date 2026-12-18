use std::fs;

use anyhow::Result;

use crate::support::RepoFixture;

/// `layr sys gc` preserves live line refs/objects, and `layr sys sweep` removes only run state.
#[cfg(unix)]
#[test]
fn sys_gc_and_sweep_preserve_live_lines_and_their_caches() -> Result<()> {
    let fx = RepoFixture::init("fs-gc-sweep", "app");
    fs::write(fx.main.join("layr.toml"), "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n")?;
    fs::write(fx.main.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")?;
    fs::create_dir_all(fx.main.join("src"))?;
    fs::write(fx.main.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n")?;
    fx.layr(&fx.main, ["snap", "-m", "init"]).ok()?;

    // Save a cargo cache on `main`, fork a live line with `--mount cargo`, and run GC; both stay intact.
    let base_path = std::env::var("PATH").unwrap_or_default();
    let shim_ok = fx.sb.dir().join("shim-cargo-1100");
    layr_testkit::fixtures::write_tool_shim(&shim_ok, "cargo", "cargo 1.100.0 (test)")?;
    layr_testkit::fixtures::write_tool_shim(&shim_ok, "rustc", "rustc 1.100.0 (test)")?;
    let path_ok = format!("{}:{base_path}", shim_ok.display());

    fs::create_dir_all(fx.main.join("target/debug/.fingerprint"))?;
    fx.layr(&fx.main, ["cache", "save", "cargo"]).env("PATH", &path_ok).ok()?;
    fx.layr(&fx.main, ["fork", "live-line", "--mount", "cargo"]).env("PATH", &path_ok).ok()?;
    let live = fx.line("live-line");
    fs::write(live.join("live.txt"), "keep-me\n")?;
    fx.layr(&live, ["snap", "-m", "feat: live object"]).ok()?;

    let gc: serde_json::Value = fx.layr(&fx.main, ["sys", "gc", "--json"]).json()?;
    assert!(gc.is_object(), "expected structured sys gc report: {gc}");
    assert!(live.join("target").exists(), "GC must preserve live line mounted cache");
    let show = fx.layr(&live, ["show", "@:live.txt"]).ok()?;
    assert!(show.stdout.contains("keep-me"), "GC dropped live line blob: {}", show.stdout);

    // `sys sweep` never runs a cache adapter: an old Cargo does not matter and the line keeps its cache.
    let shim_old = fx.sb.dir().join("shim-cargo-199");
    layr_testkit::fixtures::write_tool_shim(&shim_old, "cargo", "cargo 1.99.9 (test)")?;
    let path_old = format!("{}:{base_path}", shim_old.display());
    let swept: serde_json::Value = fx.layr(&live, ["sys", "sweep", "--json"]).env("PATH", &path_old).json()?;
    assert!(swept["run_state"].is_object() && swept["caches"] == serde_json::json!([]), "{swept}");
    assert!(live.join("target/debug/.fingerprint").is_dir(), "sweep must keep the mounted cache");
    Ok(())
}
