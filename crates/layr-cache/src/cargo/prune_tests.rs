//! The cargo adapter on a real cargo project. Offline: the project has no dependencies.

use super as cargo;
use crate::{prune, Cause, LocalHost, Outcome};

/// The bytes of a done prune.
fn done(outcome: Outcome) -> u64 {
    match outcome {
        Outcome::Done { freed } => freed,
        other => panic!("expected a prune, got {other:?}"),
    }
}

/// The text of a failed build.
fn failed(outcome: Outcome) -> String {
    match outcome {
        Outcome::Failed { problem, .. } => problem.detail,
        other => panic!("expected a failure, got {other:?}"),
    }
}

fn host() -> LocalHost {
    LocalHost::new(std::time::Duration::from_secs(600))
}
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// An empty folder under the temp dir, named for the test.
fn tmp(name: &str) -> PathBuf {
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!("layr-cache-cargo-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    base
}

/// A one-crate project with the feature `extra`. `sweep` is the `sweep = [...]` line of the workspace
/// metadata, or None for no metadata. Returns the path of its `target` folder.
fn project(dir: &Path, sweep: Option<&str>) -> PathBuf {
    let meta = sweep.map(|s| format!("\n[workspace.metadata.layr-retest]\n{s}\n")).unwrap_or_default();
    std::fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"prunews\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n\n[workspace]\n{meta}"),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn a() -> i32 {\n    1\n}\n").unwrap();
    dir.join("target")
}

/// Runs cargo in `dir` with `target` as its target folder. Returns stderr, where cargo writes `Compiling`.
fn cargo_in(dir: &Path, target: &Path, args: &[&str]) -> String {
    let o = LocalHost::prepare("cargo")
        .args(args)
        .current_dir(dir)
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    assert!(o.status.success(), "cargo {args:?} failed:\n{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Every file and folder under `dir`, as paths relative to it. Cargo's own cache of the rustc version
/// (`.rustc_info.json`) is left out: any cargo call can write it, the listing of a prune too.
fn names(dir: &Path) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if e.file_name() == ".rustc_info.json" {
                continue;
            }
            out.insert(p.strip_prefix(dir).unwrap().to_path_buf());
            if p.is_dir() {
                todo.push(p);
            }
        }
    }
    out
}

#[test]
fn removes_a_stale_unit_and_the_next_build_compiles_nothing() {
    let dir = tmp("stale");
    let target = project(&dir, Some("sweep = [[\"build\", \"--workspace\"]]"));
    cargo_in(&dir, &target, &["build", "--workspace"]);
    let standard = names(&target);
    // The feature build makes units that no standard command uses.
    cargo_in(&dir, &target, &["build", "--workspace", "--features", "extra"]);
    let with_feature = names(&target);
    assert!(with_feature.len() > standard.len());

    assert!(done(prune(None, &target).unwrap().1) > 0);
    let after = names(&target);
    assert!(after.len() < with_feature.len(), "nothing was removed");
    assert!(after.is_subset(&with_feature));
    let stderr = cargo_in(&dir, &target, &["build", "--workspace"]);
    assert!(!stderr.contains("Compiling"), "{stderr}");
}

/// A bin and an example whose names end in 16 hex digits: their uplifted copies name no unit, and the sweep keeps their
/// units (the next build compiles nothing).
#[test]
fn a_sweep_keeps_the_units_of_targets_named_like_a_hash() -> std::io::Result<()> {
    let dir = tmp("hash-names");
    let build = ["build", "--workspace", "--bins", "--examples"];
    let target = project(&dir, Some("sweep = [[\"build\", \"--workspace\", \"--bins\", \"--examples\"]]"));
    for folder in ["src/bin", "examples"] {
        std::fs::create_dir_all(dir.join(folder))?;
        std::fs::write(dir.join(folder).join("app-0123456789abcdef.rs"), "fn main() {}\n")?;
    }
    cargo_in(&dir, &target, &build);
    let outcome = prune(None, &target).map(|(_, outcome)| outcome);
    assert!(matches!(outcome, Ok(Outcome::Done { .. })), "{outcome:?}");
    let stderr = cargo_in(&dir, &target, &build);
    assert!(!stderr.contains("Compiling"), "{stderr}");
    std::fs::remove_dir_all(dir)
}

/// A cdylib in a profile whose name ends in 16 hex digits: the profile's name is no unit hash.
#[test]
fn a_sweep_keeps_a_library_of_a_profile_named_like_a_hash() -> std::io::Result<()> {
    let dir = tmp("hash-profile");
    let profile = "custom-0123456789abcdef";
    let manifest = format!(
        "[package]\nname = \"ex\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n\
         [profile.{profile}]\ninherits = \"dev\"\n\n[workspace]\n\n[workspace.metadata.layr-retest]\n\
         sweep = [[\"build\", \"--profile\", \"{profile}\"]]\n"
    );
    std::fs::write(dir.join("Cargo.toml"), manifest)?;
    std::fs::create_dir_all(dir.join("src"))?;
    std::fs::write(dir.join("src/lib.rs"), "pub fn a() {}\n")?;
    let target = dir.join("target");
    cargo_in(&dir, &target, &["build", "--profile", profile]);
    let outcome = prune(None, &target).map(|(_, outcome)| outcome);
    assert!(matches!(outcome, Ok(Outcome::Done { .. })), "{outcome:?}");
    let stderr = cargo_in(&dir, &target, &["build", "--profile", profile]);
    assert!(!stderr.contains("Compiling"), "{stderr}");
    std::fs::remove_dir_all(dir)
}

/// The cargo hash of the unit of `target/debug` whose fingerprint lists the feature `extra` (`extra`) or none.
fn unit_hash(target: &Path, extra: bool) -> String {
    cargo::layout::Layout::units(&target.join("debug"))
        .unwrap()
        .into_iter()
        .find(|u| {
            let data = std::fs::read(u.fingerprint.join("lib-prunews.json")).unwrap();
            let fingerprint: serde_json::Value = serde_json::from_slice(&data).unwrap();
            (fingerprint["features"] == "[\"extra\"]") == extra
        })
        .expect("the unit of the feature build")
        .hash
}

#[test]
fn listing_rejects_a_target_dir_argument() {
    let dir = tmp("target-argument");
    let target = project(&dir, None);
    let args = ["build".to_string(), "--target-dir".to_string(), target.display().to_string()];
    let error = match cargo::list_units(&host(), &dir, &target, &[], &args) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("the target-dir argument must be rejected"),
    };
    assert!(error.contains("--target-dir"), "{error}");
}

#[test]
fn listing_skips_a_target_with_a_symbolic_link() {
    let dir = tmp("target-link");
    let target = project(&dir, Some("sweep = [[\"build\", \"--workspace\"]]"));
    cargo_in(&dir, &target, &["build", "--workspace"]);
    std::os::unix::fs::symlink(dir.join("src"), target.join("link")).unwrap();
    let before = names(&target);
    let args = ["build".to_string(), "--workspace".to_string()];
    let error = match cargo::list_units(&host(), &dir, &target, &[], &args) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("a target with a link cannot be listed"),
    };
    assert!(error.contains("links or special files"), "{error}");
    assert_eq!(before, names(&target));
}

#[test]
fn listing_observes_the_lock_of_an_explicit_target() {
    let dir = tmp("target-lock");
    let target = project(&dir, Some("sweep = [[\"build\", \"--workspace\"]]"));
    let rustc = LocalHost::prepare("rustc").arg("-vV").output().unwrap();
    assert!(rustc.status.success());
    let version = String::from_utf8(rustc.stdout).unwrap();
    let triple = version.lines().find_map(|line| line.strip_prefix("host: ")).unwrap();
    cargo_in(&dir, &target, &["build", "--workspace", "--target", triple]);
    let lock = std::fs::File::options().write(true).open(target.join(triple).join("debug/.cargo-lock")).unwrap();
    lock.try_lock().unwrap();
    let args = ["build".to_string(), "--workspace".to_string(), "--target".to_string(), triple.to_string()];
    match cargo::list_units(&host(), &dir, &target, &[], &args).unwrap() {
        cargo::Listed::Busy(_) => {}
        _ => panic!("the target profile is busy"),
    }
}

#[test]
fn skipped_prune_keeps_old_unlisted_folders() {
    let dir = tmp("dirty-unlisted");
    let target = project(&dir, Some("sweep = [[\"build\", \"--workspace\"]]"));
    cargo_in(&dir, &target, &["build", "--workspace"]);
    let old = target.join("old-target");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("artifact"), "old output").unwrap();
    make_old(&old);
    std::fs::write(dir.join("Cargo.toml"), "[invalid\n").unwrap();
    failed(prune(None, &target).unwrap().1);
    assert!(old.join("artifact").is_file(), "a skipped prune removed an unlisted folder");
}

#[test]
fn prunes_a_workspace_with_only_a_separate_target_dir() {
    let dir = tmp("only-other-dir");
    let target = project(&dir, Some("sweep = [{ target_dir = \"special\", args = [\"build\", \"--workspace\"] }]"));
    let special = target.join("special");
    cargo_in(&dir, &special, &["build", "--workspace"]);
    cargo_in(&dir, &special, &["build", "--workspace", "--features", "extra"]);
    let before = names(&special);
    let freed = done(prune(None, &target).unwrap().1);
    assert!(freed > 0);
    assert!(names(&special).len() < before.len());
    assert!(!cargo_in(&dir, &special, &["build", "--workspace"]).contains("Compiling"));
}

#[test]
fn a_failed_separate_build_does_not_prune_the_main_target() {
    let dir = tmp("other-build-fails");
    let target = project(
        &dir,
        Some("sweep = [[\"build\", \"--workspace\"], { target_dir = \"special\", args = [\"build\", \"--features\", \"missing\"] }]"),
    );
    cargo_in(&dir, &target, &["build", "--workspace"]);
    cargo_in(&dir, &target, &["build", "--workspace", "--features", "extra"]);
    cargo_in(&dir, &target.join("special"), &["build", "--workspace"]);
    let before = names(&target);
    failed(prune(None, &target).unwrap().1);
    assert_eq!(before, names(&target));
}

#[test]
fn a_listing_of_a_stale_build_script_keeps_its_executable() {
    let dir = tmp("dirty-build-script");
    let target = project(&dir, Some("sweep = [[\"build\", \"--workspace\"]]"));
    std::fs::write(dir.join("build.rs"), "fn main() {}\n").unwrap();
    cargo_in(&dir, &target, &["build", "--workspace"]);
    let before = names(&target);
    std::fs::write(dir.join("build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }\n").unwrap();
    let args = ["build".to_string(), "--workspace".to_string()];
    assert!(matches!(cargo::list_units(&host(), &dir, &target, &[], &args).unwrap(), cargo::Listed::NotFresh(_)));
    let after = names(&target);
    let removed: Vec<_> = before.difference(&after).collect();
    assert!(removed.is_empty(), "the skipped listing removed {removed:?}");
}

#[test]
fn listing_never_runs_a_stale_build_script() {
    let dir = tmp("no-build-script");
    let target = project(&dir, Some("sweep = [[\"build\", \"--workspace\"]]"));
    std::fs::write(dir.join("trigger"), "first").unwrap();
    std::fs::write(
        dir.join("build.rs"),
        "fn main() { println!(\"cargo:rerun-if-changed=trigger\"); std::fs::write(\"marker\", \"ran\").unwrap(); }\n",
    )
    .unwrap();
    cargo_in(&dir, &target, &["build", "--workspace"]);
    std::fs::remove_file(dir.join("marker")).unwrap();
    std::fs::write(dir.join("trigger"), "changed").unwrap();
    let args = ["build".to_string(), "--workspace".to_string()];
    assert!(matches!(cargo::list_units(&host(), &dir, &target, &[], &args).unwrap(), cargo::Listed::NotFresh(_)));
    assert!(!dir.join("marker").exists(), "the listing ran the build script");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn listing_a_test_command_does_not_run_tests() {
    let dir = tmp("no-test-run");
    let target = project(&dir, Some("sweep = [[\"test\", \"--workspace\"]]"));
    std::fs::write(dir.join("src/lib.rs"), "#[test] fn writes_marker() { std::fs::write(\"test-marker\", \"ran\").unwrap(); }\n")
        .unwrap();
    cargo_in(&dir, &target, &["test", "--workspace", "--no-run"]);
    let args = ["test".to_string(), "--workspace".to_string()];
    assert!(matches!(cargo::list_units(&host(), &dir, &target, &[], &args).unwrap(), cargo::Listed::Fresh(_)));
    assert!(!dir.join("test-marker").exists(), "the listing ran a test");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn listing_a_doc_test_command_refuses_without_running_it() {
    let dir = tmp("no-doc-test-run");
    let target = project(&dir, Some("sweep = [[\"test\", \"--doc\"]]"));
    std::fs::write(
        dir.join("src/lib.rs"),
        "/// ```\n/// std::fs::write(\"doc-marker\", \"ran\").unwrap();\n/// ```\npub fn f() {}\n",
    )
    .unwrap();
    cargo_in(&dir, &target, &["build"]);
    let args = ["test".to_string(), "--doc".to_string()];
    assert!(cargo::list_units(&host(), &dir, &target, &[], &args).is_err());
    assert!(!dir.join("doc-marker").exists(), "the listing ran a doc test");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn partial_cross_target_listing_keeps_an_unlisted_host_profile() {
    let dir = tmp("partial-cross-host");
    let rustc = LocalHost::prepare("rustc").arg("-vV").output().unwrap();
    assert!(rustc.status.success());
    let version = String::from_utf8(rustc.stdout).unwrap();
    let triple = version.lines().find_map(|line| line.strip_prefix("host: ")).unwrap();
    let target = project(&dir, Some(&format!("sweep = [[\"build\", \"--workspace\", \"--target\", \"{triple}\"]]")));
    cargo_in(&dir, &target, &["build", "--workspace", "--target", triple]);
    let host = target.join("debug");
    std::fs::create_dir_all(host.join(".fingerprint/unlisted-0123456789abcdef")).unwrap();
    std::fs::create_dir_all(host.join("deps")).unwrap();
    let artifact = host.join("deps/libunlisted-0123456789abcdef.rlib");
    std::fs::write(&artifact, "host artifact").unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn a() -> i32 { 2 }\n").unwrap();
    done(prune(None, &target).unwrap().1);
    assert!(artifact.is_file(), "the unlisted host profile lost an artifact");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn skips_a_project_without_a_sweep_list() {
    let dir = tmp("nolist");
    let target = project(&dir, None);
    cargo_in(&dir, &target, &["build", "--workspace"]);
    let before = names(&target);
    let reason = failed(prune(None, &target).unwrap().1);
    assert!(reason.contains("sweep"), "{reason}");
    assert_eq!(names(&target), before);
}

/// An empty `sweep` list builds nothing: the warm is not configured, not a build whose sweep was skipped.
#[test]
fn an_empty_sweep_list_is_not_a_build() {
    let dir = tmp("emptylist");
    let target = project(&dir, Some("sweep = []"));
    match cargo::warm(&host(), &target) {
        Outcome::Failed { problem, .. } => assert_eq!(problem.cause, Cause::NotConfigured, "{}", problem.detail),
        other => panic!("expected a warm that is not configured, got {other:?}"),
    }
}

#[test]
fn skips_a_folder_that_is_not_named_target() {
    let dir = tmp("names");
    project(&dir, Some("sweep = [[\"build\", \"--workspace\"]]"));
    std::fs::create_dir_all(dir.join("out")).unwrap();
    let reason = failed(cargo::warm(&host(), &dir.join("out")));
    assert!(reason.contains("named target"), "{reason}");
}

#[test]
fn warm_builds_the_sweep_commands_so_the_next_build_compiles_nothing() {
    let dir = tmp("warm");
    let target = project(&dir, Some("sweep = [[\"build\", \"--workspace\"], [\"test\", \"--workspace\", \"--no-run\"]]"));
    done(cargo::warm(&host(), &target));
    for args in [&["build", "--workspace"][..], &["test", "--workspace", "--no-run"]] {
        let stderr = cargo_in(&dir, &target, args);
        assert!(!stderr.contains("Compiling"), "{args:?}: {stderr}");
    }
    // A project without a sweep list has nothing to build.
    let bare = tmp("warm-bare");
    let t = project(&bare, None);
    failed(cargo::warm(&host(), &t));
    assert!(!t.exists(), "nothing was built");
}

#[test]
fn a_warm_that_succeeds_removes_the_units_that_its_build_does_not_name() {
    let dir = tmp("warm-sweep");
    let target = project(&dir, Some("sweep = [[\"build\", \"--workspace\"]]"));
    cargo_in(&dir, &target, &["build", "--workspace"]);
    // The feature build makes a unit that the standard command does not use.
    cargo_in(&dir, &target, &["build", "--workspace", "--features", "extra"]);
    let (standard, extra) = (unit_hash(&target, false), unit_hash(&target, true));
    // A source edit makes the standard unit stale: the warm rebuilds it.
    std::fs::write(dir.join("src/lib.rs"), "pub fn a() -> i32 {\n    2\n}\n").unwrap();
    done(cargo::warm(&host(), &target));
    let left: Vec<String> = super::layout::Layout::units(&target.join("debug")).unwrap_or_default().into_iter().map(|u| u.hash).collect();
    assert_eq!(left, vec![standard], "the feature unit {extra} goes, the standard one stays");
    let stderr = cargo_in(&dir, &target, &["build", "--workspace"]);
    assert!(!stderr.contains("Compiling"), "{stderr}");
    // A warm that fails removes nothing.
    cargo_in(&dir, &target, &["build", "--workspace", "--features", "extra"]);
    std::fs::write(dir.join("src/lib.rs"), "pub fn a() -> i32 {\n    1\n}\ncompile_error!(\"broken\");\n").unwrap();
    failed(cargo::warm(&host(), &target));
    assert_eq!(super::layout::Layout::units(&target.join("debug")).unwrap_or_default().len(), 2, "a failed build prunes nothing");
}

#[test]
fn warm_runs_every_sweep_command_when_one_fails() {
    let dir = tmp("warm-fails");
    let target = project(&dir, Some("sweep = [[\"build\", \"--features\", \"extra\"], [\"build\", \"--release\"]]"));
    // The feature build does not compile; the release build does.
    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn a() -> i32 {\n    1\n}\n#[cfg(feature = \"extra\")]\ncompile_error!(\"broken\");\n",
    )
    .unwrap();
    let e = failed(cargo::warm(&host(), &target));
    assert!(e.contains("cargo build --features extra"), "{e}");
    assert!(!e.contains("--release"), "{e}");
    let stderr = cargo_in(&dir, &target, &["build", "--release"]);
    assert!(!stderr.contains("Compiling"), "the command after the failed one still warmed its profile: {stderr}");
}

#[test]
fn warm_builds_the_crates_that_do_not_need_a_broken_one() {
    // A workspace: `broken` does not compile; `fine` does not need it, but waits for `slow`, whose build script
    // runs for a second. Without --keep-going cargo starts no new job after `broken` fails, so `fine` stays cold.
    let dir = tmp("warm-keep-going");
    std::fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"broken\", \"fine\", \"slow\"]\nresolver = \"2\"\n\n[workspace.metadata.layr-retest]\nsweep = [[\"build\", \"--workspace\"]]\n",
    )
    .unwrap();
    for (name, body, deps) in [
        ("broken", "compile_error!(\"broken\");\n", ""),
        ("fine", "pub fn f() { slow::s() }\n", "\n[dependencies]\nslow = { path = \"../slow\" }\n"),
        ("slow", "pub fn s() {}\n", ""),
    ] {
        std::fs::create_dir_all(dir.join(name).join("src")).unwrap();
        std::fs::write(
            dir.join(name).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{deps}"),
        )
        .unwrap();
        std::fs::write(dir.join(name).join("src/lib.rs"), body).unwrap();
    }
    std::fs::write(dir.join("slow/build.rs"), "fn main() { std::thread::sleep(std::time::Duration::from_secs(1)); }\n").unwrap();
    let target = dir.join("target");
    failed(cargo::warm(&host(), &target));
    let stderr = cargo_in(&dir, &target, &["build", "-p", "fine"]);
    assert!(!stderr.contains("Compiling"), "the crate that compiles is warm: {stderr}");
}

/// A helper process that takes an exclusive flock on `path` and prints `locked`. It is killed on drop.
struct Holder {
    child: std::process::Child,
}

impl Holder {
    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = LocalHost::prepare("kill").args(["-KILL", "--", &format!("-{}", self.child.id())]).status();
        let _ = self.child.wait();
    }
}

fn hold(path: &Path) -> Holder {
    use std::os::unix::process::CommandExt;
    let mut child = LocalHost::prepare("perl")
        .args([
            "-MFcntl=:flock",
            "-e",
            "$| = 1; open my $f, '>>', $ARGV[0] or die $!; flock($f, LOCK_EX) or die $!; print \"locked\\n\"; sleep 600",
        ])
        .arg(path)
        .process_group(0)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.take().unwrap()), &mut line).unwrap();
    assert_eq!(line, "locked\n");
    Holder { child }
}

/// The listing names the process that holds a busy build lock, within its deadline. The project's env may set
/// `CARGO_TERM_COLOR=always`, which puts escape codes in front of cargo's status lines.
#[test]
fn busy_build_lock_names_its_holder_within_the_deadline_even_with_colors() {
    let dir = tmp("busy-holder");
    let target = project(&dir, Some("sweep = [[\"build\", \"--workspace\"]]"));
    cargo_in(&dir, &target, &["build", "--workspace"]);
    let holder = hold(&target.join("debug/.cargo-lock"));
    let env = [("CARGO_TERM_COLOR".to_string(), "always".to_string())];
    let deadline = std::time::Duration::from_secs(10);
    let started = std::time::Instant::now();
    let args = ["build".to_string(), "--workspace".to_string()];
    match cargo::list_units(&LocalHost::new(deadline), &dir, &target, &env, &args).unwrap() {
        cargo::Listed::Busy(reason) => assert!(reason.contains(&format!("pid {} (", holder.pid())), "{reason}"),
        _ => panic!("the build lock is busy"),
    }
    assert!(started.elapsed() < deadline - std::time::Duration::from_secs(2), "{:?}", started.elapsed());
}

/// A host whose cargo is a script. The script waits for the package cache lock and leaves a process in its
/// own session, which keeps the output pipes open.
struct Script {
    path: PathBuf,
    until: std::time::Instant,
}

impl layr_adapter::Host for Script {
    fn command(&self, program: &str) -> std::io::Result<Command> {
        use std::os::unix::process::CommandExt;
        let mut c = if program == "cargo" { LocalHost::prepare(&self.path) } else { LocalHost::prepare(program) };
        c.process_group(0);
        Ok(c)
    }

    fn deadline(&self) -> std::time::Instant {
        self.until
    }
}

#[test]
fn listing_disables_both_build_script_names_only_in_its_copy() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp("no-build-script-alias");
    let target = project(&dir, Some("sweep = [[\"build\"]]"));
    let build = target.join("debug/build/demo-0123456789abcdef");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::create_dir_all(target.join("debug/.fingerprint")).unwrap();
    std::fs::write(target.join("debug/.cargo-lock"), "").unwrap();
    let aliases = [build.join("build-script-build"), build.join("build_script_build-0123456789abcdef")];
    for file in &aliases {
        std::fs::write(file, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let script = dir.join("fake-cargo.sh");
    std::fs::write(&script, "#!/bin/sh\np=\"$CARGO_TARGET_DIR/debug/build/demo-0123456789abcdef\"\nif [ -x \"$p/build-script-build\" ] || [ -x \"$p/build_script_build-0123456789abcdef\" ]; then touch unsafe-marker; fi\necho 'Dirty demo v0.1.0' >&2\nsleep 0.2\nexit 1\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let host = Script { path: script, until: std::time::Instant::now() + std::time::Duration::from_secs(30) };
    let _ = cargo::list_units(&host, &dir, &target, &[], &["build".into()]);
    assert!(!dir.join("unsafe-marker").exists());
    for file in &aliases {
        assert_ne!(std::fs::metadata(file).unwrap().permissions().mode() & 0o111, 0);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_partial_listing_with_an_unrelated_error_is_not_a_live_set() {
    partial_listing_with("partial-error", "echo 'error: unrelated failure' >&2\n");
}

/// A partial listing that names no output (only the expected refusal) plans no sweep: nothing was examined.
#[test]
fn a_partial_listing_that_names_no_output_plans_nothing() {
    partial_listing_with("partial-empty", "");
}

fn partial_listing_with(name: &str, extra: &str) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp(name);
    let target = project(&dir, Some("sweep = [[\"build\"]]"));
    std::fs::create_dir_all(target.join("debug/.fingerprint/demo-0123456789abcdef")).unwrap();
    std::fs::write(target.join("debug/.cargo-lock"), "").unwrap();
    std::fs::create_dir_all(target.join("debug/deps")).unwrap();
    let artifact = target.join("debug/deps/libother-0123456789abcdef.rlib");
    std::fs::write(&artifact, "keep this").unwrap();
    let script = dir.join("fake-cargo.sh");
    let metadata = serde_json::json!({"workspace_members":["demo-id"],"packages":[{"id":"demo-id","name":"demo","manifest_path":dir.join("Cargo.toml")}]}).to_string();
    let body = format!("#!/bin/sh\nif [ \"$1\" = metadata ]; then echo '{metadata}'; exit 0; fi\necho 'Dirty demo v0.1.0 ({})' >&2\nsleep 0.2\necho '{{\"reason\":\"build-finished\",\"success\":false}}'\necho LAYR_PRUNE_COMPILE_REFUSED >&2\necho 'error: could not compile `demo` (lib)' >&2\n{extra}exit 101\n", dir.display());
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let host = Script { path: script, until: std::time::Instant::now() + std::time::Duration::from_secs(30) };
    let result = cargo::live_units(&host, &dir, &target, &[], &[vec!["build".into()]]);
    if extra.is_empty() {
        assert!(matches!(&result, Ok(cargo::Listed::Fresh(live)) if live.is_empty()), "no output named: nothing to sweep");
    } else {
        assert!(!matches!(result, Ok(cargo::Listed::Fresh(_))), "an incomplete listing cannot authorize deletion");
        failed(cargo::warm(&host, &target));
    }
    assert_eq!(std::fs::read(&artifact).unwrap(), b"keep this");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stale_non_workspace_package_with_the_same_name_is_not_accepted() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp("same-name-external");
    let target = dir.join("target");
    let foreign = dir.join("foreign");
    std::fs::create_dir(&foreign).unwrap();
    let manifest = dir.join("Cargo.toml");
    std::fs::write(&manifest, "[workspace]\n").unwrap();
    let metadata =
        serde_json::json!({"workspace_members":["demo-id"],"packages":[{"id":"demo-id","name":"demo","manifest_path":manifest}]})
            .to_string();
    let script = dir.join("fake-cargo.sh");
    let body = format!("#!/bin/sh\nif [ \"$1\" = metadata ]; then echo '{metadata}'; exit 0; fi\necho 'Dirty demo v0.1.0 ({})' >&2\nsleep 0.2\necho '{{\"reason\":\"build-finished\",\"success\":false}}'\necho LAYR_PRUNE_COMPILE_REFUSED >&2\necho 'error: could not compile `demo` (lib)' >&2\nexit 101\n", foreign.display());
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let host = Script { path: script, until: std::time::Instant::now() + std::time::Duration::from_secs(30) };
    let result = cargo::live_units(&host, &dir, &target, &[], &[vec!["build".into()]]);
    assert!(!matches!(result, Ok(cargo::Listed::Fresh(_))), "a different package is not a workspace member");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_partial_listing_with_invalid_json_cannot_authorize_cleanup() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp("partial-invalid-json");
    let target = dir.join("target");
    let manifest = dir.join("Cargo.toml");
    std::fs::write(&manifest, "[workspace]\n").unwrap();
    let metadata =
        serde_json::json!({"workspace_members":["demo-id"],"packages":[{"id":"demo-id","name":"demo","manifest_path":manifest}]})
            .to_string();
    let script = dir.join("fake-cargo.sh");
    let body = format!("#!/bin/sh\nif [ \"$1\" = metadata ]; then echo '{metadata}'; exit 0; fi\necho 'Dirty demo v0.1.0 ({})' >&2\nsleep 0.2\necho '{{broken'\necho '{{\"reason\":\"build-finished\",\"success\":false}}'\necho LAYR_PRUNE_COMPILE_REFUSED >&2\necho 'error: could not compile `demo` (lib)' >&2\nexit 101\n", dir.display());
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let host = Script { path: script, until: std::time::Instant::now() + std::time::Duration::from_secs(30) };
    let result = cargo::live_units(&host, &dir, &target, &[], &[vec!["build".into()]]);
    assert!(!matches!(result, Ok(cargo::Listed::Fresh(_))), "invalid JSON cannot authorize deletion");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A listing that waits for the package cache past its time limit is killed, and its error names the holder.
/// The output pipes stay open in a process outside the group: the listing still returns at the limit.
#[test]
fn listing_past_its_time_limit_is_killed_and_names_the_holder() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp("waits");
    let target = dir.join("target");
    let home = dir.join("cargo-home");
    std::fs::create_dir_all(&home).unwrap();
    let holder = hold(&home.join(".package-cache"));
    let daemon = dir.join("daemon.pid");
    let script = dir.join("fake-cargo.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\necho '    Blocking waiting for file lock on package cache' >&2\n\
         perl -MPOSIX -e 'POSIX::setsid(); exec \"sleep\", \"600\"' &\n\
         echo $! > \"$DAEMON_PID\"\nsleep 600\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let host = Script { path: script, until: std::time::Instant::now() + std::time::Duration::from_secs(2) };
    let env =
        vec![("CARGO_HOME".to_string(), home.display().to_string()), ("DAEMON_PID".to_string(), daemon.display().to_string())];
    let (root, target2) = (dir.clone(), target.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    let started = std::time::Instant::now();
    std::thread::spawn(move || {
        let _ = tx.send(cargo::list_units(&host, &root, &target2, &env, &["build".to_string(), "--workspace".to_string()]));
    });
    let result = rx.recv_timeout(std::time::Duration::from_secs(60));
    // The process that the script left behind is stopped whatever the result.
    if let Ok(pid) = std::fs::read_to_string(&daemon) {
        let _ = LocalHost::prepare("kill").args(["-KILL", pid.trim()]).status();
    }
    let result = result.expect("the listing did not return: its output pipes kept it open past the limit");
    let msg = match result {
        Err(e) => format!("{e:#}"),
        Ok(_) => panic!("a listing past its limit is an error"),
    };
    assert!(msg.contains("time limit") && msg.contains("package cache"), "{msg}");
    assert!(msg.contains(&format!("pid {} (", holder.pid())), "{msg}");
    assert!(started.elapsed() < std::time::Duration::from_secs(30), "{:?}", started.elapsed());
    drop(holder);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sets the modification time of `path` and of everything under it to 2001-01-01.
fn make_old(path: &Path) {
    let st =
        LocalHost::prepare("find").arg(path).args(["-exec", "touch", "-h", "-t", "200101010000", "{}", "+"]).status().unwrap();
    assert!(st.success());
}

#[test]
fn an_unlisted_folder_goes_only_when_no_build_wrote_it_for_a_week() {
    let target = tmp("unlisted").join("target");
    for d in [
        "debug/deps",
        "release/deps",
        "retest/debug",
        "profraw/other",
        "x86_64-unknown-linux-gnu/debug",
        "doc/prunews",
        "custom/deps",
        "aarch64-apple-darwin/debug",
    ] {
        std::fs::create_dir_all(target.join(d)).unwrap();
        std::fs::write(target.join(d).join("f"), "x").unwrap();
    }
    std::fs::write(target.join("CACHEDIR.TAG"), "x").unwrap();
    let commands: Vec<Vec<String>> =
        [vec!["build"], vec!["build", "--release"], vec!["build", "--target", "aarch64-apple-darwin"]]
            .iter()
            .map(|c| c.iter().map(|s| s.to_string()).collect())
            .collect();
    let now = std::time::SystemTime::now();
    assert!(cargo::stale_unlisted(&target, &commands, now).is_ok_and(|s| s.is_empty()), "a folder written now stays");
    let week = std::time::Duration::from_secs(8 * 24 * 3600);
    let stale: Vec<String> = cargo::stale_unlisted(&target, &commands, now + week)
        .unwrap_or_default()
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(stale, ["custom", "doc", "x86_64-unknown-linux-gnu"]);
}

#[test]
fn prune_removes_an_old_unlisted_folder_and_keeps_a_new_one() {
    let dir = tmp("unlisted-prune");
    let target = project(&dir, Some("sweep = [[\"build\", \"--workspace\"]]"));
    cargo_in(&dir, &target, &["build", "--workspace"]);
    for d in ["doc/prunews", "x86_64-unknown-linux-gnu/debug"] {
        std::fs::create_dir_all(target.join(d)).unwrap();
        std::fs::write(target.join(d).join("big"), vec![0u8; 4096]).unwrap();
    }
    make_old(&target.join("doc"));
    let freed = done(prune(None, &target).unwrap().1);
    assert!(freed >= 4096, "freed {freed}");
    assert!(!target.join("doc").exists(), "the old unlisted folder goes");
    assert!(target.join("x86_64-unknown-linux-gnu/debug/big").exists(), "a folder a build wrote this week stays");
    let stderr = cargo_in(&dir, &target, &["build", "--workspace"]);
    assert!(!stderr.contains("Compiling"), "{stderr}");
}

/// A target that cargo's configuration names (`build.target`) is no argument of the sweep command: its folder holds a
/// profile that the build named, and the cleanup of old unlisted folders keeps it however old it looks.
#[test]
fn prune_keeps_an_old_looking_folder_of_a_configured_target() -> std::io::Result<()> {
    let dir = tmp("configured-target");
    let rustc = String::from_utf8_lossy(&LocalHost::prepare("rustc").arg("-vV").output()?.stdout).into_owned();
    let host = rustc.lines().find_map(|line| line.strip_prefix("host: ")).unwrap_or_default().to_owned();
    let target = project(&dir, Some("sweep = [[\"build\", \"--workspace\"]]"));
    std::fs::create_dir_all(dir.join(".cargo"))?;
    std::fs::write(dir.join(".cargo/config.toml"), format!("[build]\ntarget = \"{host}\"\n"))?;
    cargo_in(&dir, &target, &["build", "--workspace"]);
    // Old as the cleanup reads it (the folder and two levels below), fresh as cargo reads its units.
    let mut aged = LocalHost::prepare("find");
    aged.arg(target.join(&host)).args(["-maxdepth", "2", "-exec", "touch", "-h", "-t", "200101010000", "{}", "+"]);
    assert!(aged.status()?.success());
    let outcome = prune(None, &target).map(|(_, outcome)| outcome);
    assert!(matches!(outcome, Ok(Outcome::Done { .. })), "{outcome:?}");
    let stderr = cargo_in(&dir, &target, &["build", "--workspace"]);
    assert!(!stderr.contains("Compiling"), "{stderr}");
    std::fs::remove_dir_all(dir)
}

/// The target folder of another sweep command in a profile's `incremental` folder is that command's, not an old session.
#[test]
fn prune_keeps_a_target_folder_of_another_command_in_a_profile() -> std::io::Result<()> {
    let dir = tmp("nested-target");
    let other = "debug/incremental/other-build";
    let target = project(&dir, Some(&format!("sweep = [[\"build\"], {{ target_dir = \"{other}\", args = [\"build\"] }}]")));
    cargo_in(&dir, &target, &["build"]);
    cargo_in(&dir, &target.join(other), &["build"]);
    let outcome = prune(None, &target).map(|(_, outcome)| outcome);
    assert!(matches!(outcome, Ok(Outcome::Done { .. })), "{outcome:?}");
    let stderr = cargo_in(&dir, &target.join(other), &["build"]);
    assert!(!stderr.contains("Compiling"), "{stderr}");
    std::fs::remove_dir_all(dir)
}

/// A project whose crate `prunews` uses the crate `dep` by path from out of the workspace, so `dep` is not a
/// workspace member, like a registry crate. `dep` has the feature `extra`. Returns (project, its target folder).
fn project_with_dep(base: &Path, sweep: &str) -> (PathBuf, PathBuf) {
    let dep = base.join("dep");
    std::fs::create_dir_all(dep.join("src")).unwrap();
    std::fs::write(
        dep.join("Cargo.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n",
    )
    .unwrap();
    std::fs::write(dep.join("src/lib.rs"), "pub fn d() -> i32 {\n    1\n}\n").unwrap();
    let dir = base.join("project");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"prunews\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep = {{ path = \"../dep\" }}\n\n[workspace]\n\n[workspace.metadata.layr-retest]\n{sweep}\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn a() -> i32 {\n    dep::d()\n}\n").unwrap();
    let target = dir.join("target");
    (dir, target)
}

/// The `.fingerprint` folders of the crate `name` in `target/debug`.
fn units_of(target: &Path, name: &str) -> BTreeSet<String> {
    cargo::layout::Layout::units(&target.join("debug"))
        .unwrap()
        .into_iter()
        .filter(|unit| unit.name == name)
        .map(|unit| format!("{}-{}", unit.name, unit.hash))
        .collect()
}

#[test]
fn prune_after_a_source_edit_rebuilds_clippy_and_keeps_only_the_standard_dependency_units() {
    let base = tmp("stale-clippy");
    let (dir, target) = project_with_dep(&base, "sweep = [[\"build\", \"--workspace\"], [\"clippy\", \"--workspace\"]]");
    cargo_in(&dir, &target, &["build", "--workspace"]);
    cargo_in(&dir, &target, &["clippy", "--workspace"]);
    let standard_dep = units_of(&target, "dep");
    // Garbage: a build with a feature of `dep` makes units with other hashes.
    cargo_in(&dir, &target, &["build", "--workspace", "--features", "dep/extra"]);
    let garbage: BTreeSet<String> = units_of(&target, "dep").difference(&standard_dep).cloned().collect();
    assert!(!garbage.is_empty());
    // A source edit and a build: the clippy units of the workspace crate are stale now, as in a line whose gate
    // runs no clippy.
    std::fs::write(dir.join("src/lib.rs"), "pub fn a() -> i32 {\n    dep::d() + 1\n}\n").unwrap();
    cargo_in(&dir, &target, &["build", "--workspace"]);

    let freed = done(prune(None, &target).unwrap().1);
    assert!(freed > 0);
    let left = units_of(&target, "dep");
    assert!(left.is_disjoint(&garbage), "the feature units of dep stay: {left:?}");
    assert_eq!(left, standard_dep);
    // The prune ran clippy too: the next clippy checks nothing.
    let stderr = cargo_in(&dir, &target, &["clippy", "--workspace"]);
    assert!(!stderr.contains("Checking"), "{stderr}");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_stale_unit_out_of_the_workspace_is_not_a_live_set() {
    let base = tmp("stale-dep");
    let (dir, target) = project_with_dep(&base, "sweep = [[\"build\", \"--workspace\"], [\"clippy\", \"--workspace\"]]");
    cargo_in(&dir, &target, &["build", "--workspace"]);
    cargo_in(&dir, &target, &["clippy", "--workspace"]);
    cargo_in(&dir, &target, &["build", "--workspace", "--features", "dep/extra"]);
    let before = units_of(&target, "dep");
    // `dep` changes and only the build runs: its clippy unit is stale, and `dep` is not a workspace member.
    std::fs::write(base.join("dep/src/lib.rs"), "pub fn d() -> i32 {\n    2\n}\n").unwrap();
    cargo_in(&dir, &target, &["build", "--workspace"]);

    let commands = [["build", "--workspace"], ["clippy", "--workspace"]].map(|c| c.map(String::from).to_vec());
    match cargo::live_units(&host(), &dir, &target, &[], &commands).unwrap() {
        cargo::Listed::NotFresh(reason) => assert!(reason.contains("dep is not a workspace member"), "{reason}"),
        _ => panic!("a stale unit out of the workspace is not fresh"),
    }
    assert_eq!(units_of(&target, "dep"), before);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_stale_workspace_dependency_keeps_the_other_dependencies_of_its_dependents() {
    let base = tmp("stale-workspace-graph");
    let dep = base.join("dep");
    std::fs::create_dir_all(dep.join("src")).unwrap();
    std::fs::write(dep.join("Cargo.toml"), "[package]\nname='dep'\nversion='0.1.0'\nedition='2021'\n[features]\nextra=[]\n")
        .unwrap();
    std::fs::write(dep.join("src/lib.rs"), "pub fn d() -> i32 { 1 }\n").unwrap();
    let dir = base.join("project");
    for name in ["basecrate", "consumer"] {
        std::fs::create_dir_all(dir.join(name).join("src")).unwrap();
    }
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers=['basecrate','consumer']\nresolver='2'\n[workspace.metadata.layr-retest]\nsweep=[[\"build\",\"--workspace\"]]\n").unwrap();
    std::fs::write(dir.join("basecrate/Cargo.toml"), "[package]\nname='basecrate'\nversion='0.1.0'\nedition='2021'\n").unwrap();
    std::fs::write(dir.join("basecrate/src/lib.rs"), "pub fn value() -> i32 { 1 }\n").unwrap();
    std::fs::write(dir.join("consumer/Cargo.toml"), "[package]\nname='consumer'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nbasecrate={path='../basecrate'}\ndep={path='../../dep'}\n").unwrap();
    std::fs::write(dir.join("consumer/src/lib.rs"), "pub fn value() -> i32 { basecrate::value() + dep::d() }\n").unwrap();
    let target = dir.join("target");
    cargo_in(&dir, &target, &["build", "--workspace"]);
    let needed = units_of(&target, "dep");
    cargo_in(&dir, &target, &["build", "--workspace", "--features", "dep/extra"]);
    let garbage: BTreeSet<String> = units_of(&target, "dep").difference(&needed).cloned().collect();
    assert!(!garbage.is_empty());
    std::fs::write(dir.join("basecrate/src/lib.rs"), "pub fn value() -> i32 { 2 }\n").unwrap();
    done(prune(None, &target).unwrap().1);
    let left = units_of(&target, "dep");
    assert!(needed.is_subset(&left) && left.is_disjoint(&garbage), "needed={needed:?} left={left:?}");
    let stderr = cargo_in(&dir, &target, &["build", "--workspace", "-v"]);
    assert!(!stderr.contains("Compiling dep"), "{stderr}");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn sweep_keeps_incremental_for_unhashed_binary_named_differently_from_package() {
    let dir = tmp("unhashed-binary");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname='package'\nversion='0.1.0'\nedition='2021'\n[[bin]]\nname='tool'\npath='src/main.rs'\n[profile.dev]\ndebug=0\n[workspace]\n[workspace.metadata.layr-retest]\nsweep=[[\"build\"]]\n").unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() { println!(\"hi\"); }\n").unwrap();
    let target = dir.join("target");
    cargo_in(&dir, &target, &["build"]);
    let incremental = target.join("debug/incremental");
    let folders = || -> BTreeSet<_> {
        std::fs::read_dir(&incremental)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .filter(|n| n.to_string_lossy().starts_with("tool-"))
            .collect()
    };
    let before = folders();
    assert!(!before.is_empty());
    done(prune(None, &target).unwrap().1);
    assert_eq!(folders(), before);
    let _ = std::fs::remove_dir_all(dir);
}

/// Build messages that are no UTF-8 name no live set: a name read with a replacement could be another unit's.
#[test]
fn build_messages_that_are_no_utf8_name_no_live_set() {
    let artifact = r#"{"reason":"compiler-artifact","target":{"name":"Z","kind":["bin"]},"filenames":["/t/debug/Z"],"fresh":true}"#;
    let mut out = format!("{artifact}\n{{\"reason\":\"build-finished\",\"success\":true}}\n").into_bytes();
    out.iter_mut().filter(|b| **b == b'Z').for_each(|b| *b = 0xff);
    let planned = cargo::build_plans(Path::new("/t"), &out).err().map(|e| e.to_string());
    assert_eq!(planned.as_deref(), Some("Cargo output is no UTF-8"));
}

/// Round 063 observe: a sweep command that succeeds but writes no build messages names no live set. The prune is
/// skipped, never "pruned, freed 0.0 MB".
#[test]
fn a_command_without_build_messages_skips_the_sweep() {
    let dir = tmp("metadata-only");
    let target = project(&dir, Some("sweep = [[\"metadata\", \"--no-deps\", \"--format-version\", \"1\"]]"));
    cargo_in(&dir, &target, &["build", "--workspace"]);
    let before = names(&target);
    match prune(None, &target).unwrap().1 {
        Outcome::Skipped { problem } => assert_eq!(problem.cause, layr_adapter::Cause::NoBuildMessages, "{}", problem.detail),
        other => panic!("expected a skipped sweep, got {other:?}"),
    }
    assert_eq!(names(&target), before);
}

/// A planned profile folder without a lock file is not swept and counts as one without a free lock (no build holds it).
#[test]
fn a_profile_folder_without_a_lock_file_is_not_swept() {
    let debug = tmp("no-lock").join("debug");
    std::fs::create_dir_all(debug.join("deps")).unwrap();
    std::fs::write(debug.join("deps/old.rlib"), "old").unwrap();
    let plans = cargo::sweep::Plans::from([(debug.clone(), cargo::sweep::Live::default())]);
    let Ok(permit) = cargo::sweep_permit(&host(), &std::env::temp_dir(), &[]) else {
        return eprintln!("skipped: this machine's cargo is no tested one");
    };
    let done = cargo::sweep_plans(&permit, &plans, &[], false).map(|done| (done.busy, done.failed, done.freed));
    assert_eq!(done.ok(), Some((1, 0, 0)));
    assert!(debug.join("deps/old.rlib").exists(), "nothing went");
}

/// A profile folder that cannot be read removes nothing in any folder: the plan is whole before the first removal.
#[test]
fn a_folder_that_cannot_be_read_removes_nothing_anywhere() -> std::io::Result<()> {
    let root = tmp("unreadable");
    let (one, two) = (root.join("a/debug"), root.join("b/debug"));
    for debug in [&one, &two] {
        std::fs::create_dir_all(debug.join("deps"))?;
        std::fs::write(debug.join(".cargo-lock"), "")?;
        std::fs::write(debug.join("deps/old.rlib"), "old")?;
    }
    let live = || cargo::sweep::Live { paths: [PathBuf::from("deps/live.rlib")].into(), ..Default::default() };
    let plans = cargo::sweep::Plans::from([(one.clone(), live()), (two.clone(), live())]);
    let Ok(permit) = cargo::sweep_permit(&host(), &std::env::temp_dir(), &[]) else {
        eprintln!("skipped: this machine's cargo is no tested one");
        return Ok(());
    };
    std::fs::set_permissions(two.join("deps"), std::os::unix::fs::PermissionsExt::from_mode(0o000))?;
    let done = cargo::sweep_plans(&permit, &plans, &[], false).err().map(|problem| problem.cause);
    std::fs::set_permissions(two.join("deps"), std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    assert_eq!(done, Some(layr_adapter::Cause::NoBuildMessages));
    assert!(one.join("deps/old.rlib").exists() && two.join("deps/old.rlib").exists(), "nothing went");
    assert_eq!(cargo::sweep_plans(&permit, &plans, &[], false).map(|done| done.failed).ok(), Some(0));
    assert!(!one.join("deps/old.rlib").exists(), "a readable folder is swept");
    std::fs::remove_dir_all(root)
}

/// A sweep command that names a message format itself keeps it (either spelling); its output is then validated as
/// build messages like any other build's. A command without one gets Layr's format.
#[test]
fn a_command_with_its_own_message_format_keeps_it() {
    let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let ours = args(&["build", "--message-format=json-render-diagnostics"]);
    let split = args(&["build", "--message-format", "json-render-diagnostics"]);
    assert_eq!(cargo::with_messages(&ours), (ours.clone(), true));
    assert_eq!(cargo::with_messages(&split), (split, true));
    assert_eq!(cargo::with_messages(&args(&["build"])), (ours, true));
    assert!(!cargo::with_messages(&args(&["metadata", "--format-version", "1"])).1);
}
