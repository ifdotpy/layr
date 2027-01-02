//! A graph built partly after an input changed is published with that input's time, and every
//! restore replays it: units built after the change stay fresh, older ones still rebuild.
use anyhow::Result;
use std::fs;
use std::process::Command;

use crate::support::RepoFixture;

fn available(bin: &str) -> bool {
    Command::new(bin).arg("--version").output().is_ok_and(|o| o.status.success())
}

/// Whether the main line's filesystem tracks mapped writes via `ctime` (matching `store.rs` manual save).
fn tracks_mapped_writes(fx: &RepoFixture) -> bool {
    layr_objects::fsutil::dir_tracks_mapped_writes(&fx.main)
}

/// Cargo checks a program edited to print B after a build of A. The graph is published for B with
/// the edited source. A fork at B checks nothing again, and its build prints B.
#[test]
fn a_check_after_an_edit_stays_warm_and_a_build_takes_the_edit() -> Result<()> {
    if !available("cargo") {
        return Ok(());
    }
    let fx = RepoFixture::init("replay-cargo", "replay");
    fs::write(fx.main.join("layr.toml"), "[caches.target]\npath = \"target\"\nadapter = \"cargo\"\n")?;
    fs::write(fx.main.join("Cargo.toml"), "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")?;
    fs::create_dir(fx.main.join("src"))?;
    let print = |text: &str| fs::write(fx.main.join("src/main.rs"), format!("fn main() {{ println!(\"{text}\"); }}\n"));
    print("A")?;
    let cargo =
        |line: &std::path::Path, args: &[&str]| fx.sb.cmd("cargo", Some(line), [args, &["--offline"]].concat()).ok().unwrap();
    cargo(&fx.main, &["generate-lockfile"]);
    fx.layr(&fx.main, ["snap", "-m", "A"]).ok()?;
    fx.layr(&fx.main, ["cache", "warm", "target"]).ok()?;
    cargo(&fx.main, &["build"]);
    let first_save = fx.layr(&fx.main, ["cache", "save", "target"]).run()?;
    if !tracks_mapped_writes(&fx) {
        assert!(!first_save.success && first_save.stdout.contains("Skipped"), "{}", first_save.stdout);
        return Ok(());
    }
    first_save.ensure_success()?;
    print("B")?;
    fx.layr(&fx.main, ["snap", "-m", "B"]).ok()?;
    cargo(&fx.main, &["check"]);
    let save = fx.layr(&fx.main, ["cache", "save", "target"]).ok()?;
    assert!(save.stdout.contains("Saved"), "{}", save.stdout);
    fs::remove_dir_all(fx.main.join("target"))?;
    let fork = fx.layr(&fx.main, ["fork", "next", "--mount", "target", "--json"]).ok()?;
    assert!(fork.stdout.contains("exact"), "{}", fork.stdout);
    let next = fx.line("next");
    let check = cargo(&next, &["check"]);
    assert!(!check.stderr.contains("Checking"), "{}", check.stderr);
    let run = cargo(&next, &["run", "-q"]);
    assert_eq!(run.stdout, "B\n");
    Ok(())
}

/// Ninja regenerates only `gen` after `input` changed to B, then the graph is saved. A fork at B
/// keeps `gen` and rebuilds `result` from it, all within one second of the edit. Returning the
/// input to A rebuilds both from the graph saved at B.
#[test]
fn a_partial_ninja_build_keeps_its_order_and_a_reverted_input_rebuilds() -> Result<()> {
    if !available("ninja") {
        return Ok(());
    }
    let fx = RepoFixture::init("replay-ninja", "replay");
    fs::write(fx.main.join("layr.toml"), "[caches.graph]\npath = \"out\"\nadapter = \"gn\"\n")?;
    let ninja = |line: &std::path::Path, targets: &[&str]| {
        let out = Command::new("ninja").arg("-C").arg(line.join("out")).args(targets).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let input = |text: &str| fs::write(fx.main.join("input"), text);
    input("A")?;
    fx.layr(&fx.main, ["snap", "-m", "A"]).ok()?;
    fx.layr(&fx.main, ["cache", "warm", "graph"]).ok()?;
    fs::create_dir_all(fx.main.join("out"))?;
    fs::write(
        fx.main.join("out/build.ninja"),
        "rule gen\n  command = cmp -s $in $out || cp $in $out\n  restat = 1\n\
        rule consume\n  command = cp $in $out\nbuild gen: gen ../input\nbuild result: consume gen\n",
    )?;
    ninja(&fx.main, &[]);
    let first_save = fx.layr(&fx.main, ["cache", "save", "graph"]).run()?;
    if !tracks_mapped_writes(&fx) {
        assert!(!first_save.success && first_save.stdout.contains("Skipped"), "{}", first_save.stdout);
        return Ok(());
    }
    first_save.ensure_success()?;
    input("B")?;
    fx.layr(&fx.main, ["snap", "-m", "B"]).ok()?;
    ninja(&fx.main, &["gen"]);
    let save = fx.layr(&fx.main, ["cache", "save", "graph"]).ok()?;
    assert!(save.stdout.contains("Saved"), "{}", save.stdout);
    fs::remove_dir_all(fx.main.join("out"))?;
    fx.layr(&fx.main, ["fork", "next", "--mount", "graph"]).ok()?;
    let log = ninja(&fx.line("next"), &[]);
    assert!(!log.contains("cmp -s"), "{log}");
    assert_eq!(fs::read_to_string(fx.line("next").join("out/result"))?, "B", "{log}");
    input("A")?;
    fx.layr(&fx.main, ["snap", "-m", "A again"]).ok()?;
    fx.layr(&fx.main, ["fork", "back", "--mount", "graph"]).ok()?;
    let log = ninja(&fx.line("back"), &[]);
    assert_eq!(fs::read_to_string(fx.line("back").join("out/result"))?, "A", "{log}");
    Ok(())
}

/// Restoring an ancestor graph alongside a partial exact graph must produce the same result
/// regardless of restore order: the partial graph's carried obligation is never lowered below its
/// recorded source time by the ancestor coming first or second, and no input is given a future time.
/// Caches restore in name order, so each order gets its own names.
#[test]
fn two_graphs_keep_partial_obligations_in_either_restore_order() -> Result<()> {
    if !available("ninja") {
        return Ok(());
    }
    for (anc, part) in [("a_anc", "z_part"), ("z_anc", "a_part")] {
        two_graphs_in_order(anc, part)?;
    }
    Ok(())
}

fn two_graphs_in_order(anc: &str, part: &str) -> Result<()> {
    let fx = RepoFixture::init(&format!("replay-order-{anc}"), "replay");
    if !tracks_mapped_writes(&fx) {
        return Ok(());
    }
    fs::write(
        fx.main.join("layr.toml"),
        format!("[caches.{anc}]\npath = \"out/anc\"\nadapter = \"gn\"\n[caches.{part}]\npath = \"out/part\"\nadapter = \"gn\"\n"),
    )?;
    let ninja = |line: &std::path::Path, sub: &str, targets: &[&str]| {
        let out = Command::new("ninja").arg("-C").arg(line.join("out").join(sub)).args(targets).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let write_ninja = |dir: &std::path::Path| -> Result<()> {
        fs::create_dir_all(dir)?;
        fs::write(
            dir.join("build.ninja"),
            "rule copy\n  command = cp $in $out\nbuild result: copy ../../input\nbuild extra: copy ../../extra\n",
        )?;
        Ok(())
    };
    fs::write(fx.main.join("input"), "A")?;
    fs::write(fx.main.join("extra"), "E1")?;
    fx.layr(&fx.main, ["snap", "-m", "A"]).ok()?;
    fx.layr(&fx.main, ["cache", "warm", anc]).ok()?;
    fx.layr(&fx.main, ["cache", "warm", part]).ok()?;
    write_ninja(&fx.main.join("out/anc"))?;
    write_ninja(&fx.main.join("out/part"))?;
    ninja(&fx.main, "anc", &[]);
    ninja(&fx.main, "part", &[]);
    fx.layr(&fx.main, ["cache", "save", anc]).ok()?;
    fx.layr(&fx.main, ["cache", "save", part]).ok()?;

    // Commit B edits `input` to B, then builds ONLY `extra` in the partial graph (leaving `result`
    // stale A) and does not touch the ancestor (so it stays at A).
    fs::write(fx.main.join("input"), "B")?;
    fs::write(fx.main.join("extra"), "E2")?;
    fx.layr(&fx.main, ["snap", "-m", "B"]).ok()?;
    ninja(&fx.main, "part", &["extra"]);
    let save = fx.layr(&fx.main, ["cache", "save", part]).ok()?;
    assert!(save.stdout.contains("Saved"), "{}", save.stdout);
    fs::remove_dir_all(fx.main.join("out"))?;

    let name = format!("{anc}-first-of-two");
    let fork = fx.layr(&fx.main, ["fork", &name, "--mount", anc, "--mount", part]).ok()?;
    assert!(fork.stdout.contains(&format!("Cache '{anc}': ancestor")), "{name}: {}", fork.stdout);
    assert!(fork.stdout.contains(&format!("Cache '{part}': exact")), "{name}: {}", fork.stdout);
    let line = fx.line(&name);
    let input_time = fs::metadata(line.join("input"))?.modified()?;
    assert!(input_time <= std::time::SystemTime::now(), "{name}: input given a future time {input_time:?}");
    let log_part = ninja(&line, "part", &[]);
    let log_anc = ninja(&line, "anc", &[]);
    assert_eq!(fs::read_to_string(line.join("out/part/result"))?, "B", "{name}: part result stale: {log_part}");
    assert_eq!(fs::read_to_string(line.join("out/part/extra"))?, "E2", "{name}: part extra stale: {log_part}");
    assert_eq!(fs::read_to_string(line.join("out/anc/result"))?, "B", "{name}: anc result stale: {log_anc}");
    Ok(())
}
