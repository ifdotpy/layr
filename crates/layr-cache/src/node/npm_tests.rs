//! The npm adapter on a real npm project. The packages are local tarballs (`file:` specs), and the registry is an
//! address that refuses connections: a call that reaches the network fails.

use super as pnpm;
use crate::LocalHost;
use layr_adapter::{gate, observe, transaction, Cause, Op, Outcome, Restore};
use std::path::{Path, PathBuf};

fn host() -> LocalHost {
    LocalHost::new(std::time::Duration::from_secs(600))
}

fn tmp(name: &str) -> PathBuf {
    std::env::set_var("npm_config_registry", "http://127.0.0.1:9/");
    std::env::set_var("npm_config_cache", std::env::temp_dir().join("layr-cache-npm-test-cache"));
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!("layr-cache-npm-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    base
}

fn check_supported(dir: &Path) -> bool {
    let tools = observe(&host(), &pnpm::Node(&pnpm::NPM), &dir.join("node_modules"));
    gate(&pnpm::NPM, Op::Check, &tools, &tools).is_ok()
}

/// The fixture supplies the check command itself, so it needs no installed npm.
fn warm_fixture(spec: &'static layr_adapter::Spec, host: &LocalHost, folder: &Path) -> Outcome {
    transaction::run(host, spec, folder, transaction::Step::Warm, &pnpm::testing::tested(spec))
}

fn npm_ok(dir: &Path, args: &[&str]) {
    let o = LocalHost::prepare("npm").args(args).args(["--no-audit", "--no-fund"]).current_dir(dir).output().unwrap();
    assert!(o.status.success(), "npm {args:?}: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
}

fn tarball(dir: &Path, name: &str) {
    let pkg = dir.join("src").join(name).join("package");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(pkg.join("package.json"), format!("{{\"name\":\"{name}\",\"version\":\"1.0.0\",\"main\":\"index.js\"}}"))
        .unwrap();
    std::fs::write(pkg.join("index.js"), format!("module.exports = \"{name}\";\n")).unwrap();
    let o = LocalHost::prepare("tar")
        .args(["-czf", &format!("{name}-1.0.0.tgz"), "-C", &format!("src/{name}"), "package"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(o.status.success());
}

fn manifest(dir: &Path, deps: &[&str]) {
    let list: Vec<String> = deps.iter().map(|d| format!("\"{d}\":\"file:./{d}-1.0.0.tgz\"")).collect();
    std::fs::write(
        dir.join("package.json"),
        format!("{{\"name\":\"proj\",\"version\":\"1.0.0\",\"private\":true,\"dependencies\":{{{}}}}}", list.join(",")),
    )
    .unwrap();
}

#[test]
fn npm_prunes_a_removed_package_and_warm_installs_an_added_one() {
    let dir = tmp("flow");
    if !check_supported(&dir) {
        return;
    }
    tarball(&dir, "pkg-a");
    tarball(&dir, "pkg-b");
    manifest(&dir, &["pkg-a", "pkg-b"]);
    npm_ok(&dir, &["install"]);
    let nm = dir.join("node_modules");
    assert!(pnpm::NPM.detects(&nm) && !pnpm::PNPM.detects(&nm));

    // The lockfile drops pkg-b: the warm step removes it.
    manifest(&dir, &["pkg-a"]);
    npm_ok(&dir, &["install", "--package-lock-only"]);
    // The lockfile is a file of the line: the prune leaves its bytes and its time, also when npm would write it in
    // its own format.
    let lock = dir.join("package-lock.json");
    let compact =
        serde_json::to_vec(&serde_json::from_slice::<serde_json::Value>(&std::fs::read(&lock).unwrap()).unwrap()).unwrap();
    std::fs::write(&lock, &compact).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    std::fs::File::options().write(true).open(&lock).unwrap().set_modified(old).unwrap();
    assert!(matches!(pnpm::testing::warm_with(&pnpm::NPM, &host(), &nm), Outcome::Done { freed } if freed > 0));
    assert_eq!(std::fs::read(&lock).unwrap(), compact, "the warm step keeps the bytes of the lockfile");
    assert_eq!(std::fs::metadata(&lock).unwrap().modified().unwrap(), old, "and its time");
    assert!(nm.join("pkg-b").symlink_metadata().is_err(), "pkg-b stays");
    assert!(nm.join("pkg-a/index.js").is_file());

    // A merged change adds pkg-b again: the warm step installs it, and leaves no copy.
    manifest(&dir, &["pkg-a", "pkg-b"]);
    npm_ok(&dir, &["install", "--package-lock-only"]);
    assert_eq!(pnpm::testing::warm_with(&pnpm::NPM, &host(), &nm), Outcome::Done { freed: 0 });
    assert!(nm.join("pkg-b/index.js").is_file());
    assert!(!dir.join("node_modules.layr-prune").exists());
}

/// Round 063 red team #1: package.json names a package that the lockfile lacks. `npm install` would resolve against
/// package.json, and the put-back lockfile would not match the modules. The check refuses before anything changes.
#[test]
fn npm_refuses_a_lockfile_that_does_not_match_package_json() -> std::io::Result<()> {
    let dir = tmp("mismatch");
    if !check_supported(&dir) {
        return Ok(());
    }
    tarball(&dir, "pkg-a");
    tarball(&dir, "pkg-b");
    manifest(&dir, &["pkg-a"]);
    npm_ok(&dir, &["install"]);
    let nm = dir.join("node_modules");
    let lock = std::fs::read(dir.join("package-lock.json"))?;
    manifest(&dir, &["pkg-a", "pkg-b"]);
    // A `usage` setting would make npm print its usage and exit 0: the check still runs.
    std::fs::write(dir.join(".npmrc"), "usage=true\n")?;
    match pnpm::testing::warm_with(&pnpm::NPM, &host(), &nm) {
        Outcome::Failed { problem, restore: Restore::NotNeeded } => {
            assert_eq!(problem.cause, Cause::NpmCheckRefused, "{}", problem.detail)
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(nm.join("pkg-b").symlink_metadata().is_err(), "nothing was installed");
    assert_eq!(std::fs::read(dir.join("package-lock.json"))?, lock);
    assert!(!dir.join("node_modules.layr-prune").exists());
    Ok(())
}

/// Adds a postinstall script that runs `script` (a Node program) to the manifest, and the lockfile that matches.
fn with_postinstall(dir: &Path, deps: &[&str], script: &str) -> std::io::Result<String> {
    manifest(dir, deps);
    std::fs::write(dir.join("postinstall.js"), script)?;
    let text = std::fs::read_to_string(dir.join("package.json"))?.replacen(
        "\"private\":true",
        "\"private\":true,\"scripts\":{\"postinstall\":\"node postinstall.js\"}",
        1,
    );
    std::fs::write(dir.join("package.json"), &text)?;
    npm_ok(dir, &["install", "--package-lock-only", "--ignore-scripts"]);
    Ok(text)
}

/// A step that changes package.json (here its own postinstall) fails, and the folder and the file go back.
#[test]
fn npm_puts_the_folder_back_when_the_step_changes_package_json() -> std::io::Result<()> {
    let dir = tmp("inputs");
    if !check_supported(&dir) {
        return Ok(());
    }
    tarball(&dir, "pkg-a");
    tarball(&dir, "pkg-b");
    manifest(&dir, &["pkg-a"]);
    npm_ok(&dir, &["install"]);
    let nm = dir.join("node_modules");
    let text = with_postinstall(&dir, &["pkg-a", "pkg-b"], "require('fs').appendFileSync('package.json', ' ');")?;
    match pnpm::testing::warm_with(&pnpm::NPM, &host(), &nm) {
        Outcome::Failed { problem, restore: Restore::Confirmed } => {
            assert_eq!(problem.cause, Cause::InputsChanged, "{}", problem.detail)
        }
        other => panic!("expected a failure with the folder put back, got {other:?}"),
    }
    assert_eq!(std::fs::read_to_string(dir.join("package.json"))?, text, "package.json is put back");
    assert!(nm.join("pkg-b").symlink_metadata().is_err(), "the folder is put back");
    assert!(nm.join("pkg-a/index.js").is_file());
    Ok(())
}

/// A step that changes package.json and leaves it read-only: package.json is written anew with its bytes and mode, and
/// the folder goes back.
#[test]
fn npm_puts_back_a_package_json_that_the_step_made_read_only() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp("put-back");
    if !check_supported(&dir) {
        return Ok(());
    }
    tarball(&dir, "pkg-a");
    manifest(&dir, &["pkg-a"]);
    npm_ok(&dir, &["install"]);
    let nm = dir.join("node_modules");
    let lock_down = "const fs = require('fs'); fs.appendFileSync('package.json', ' '); fs.chmodSync('package.json', 0o444);";
    let text = with_postinstall(&dir, &["pkg-a"], lock_down)?;
    let mode = std::fs::metadata(dir.join("package.json"))?.permissions().mode();
    match pnpm::testing::warm_with(&pnpm::NPM, &host(), &nm) {
        Outcome::Failed { problem, restore: Restore::Confirmed } => {
            assert_eq!(problem.cause, Cause::InputsChanged, "{}", problem.detail)
        }
        other => panic!("expected the folder put back, got {other:?}"),
    }
    assert_eq!(std::fs::read_to_string(dir.join("package.json"))?, text);
    assert_eq!(std::fs::metadata(dir.join("package.json"))?.permissions().mode(), mode);
    std::fs::remove_dir_all(dir)
}

/// A check whose program does not start compared nothing: no lock mismatch.
#[test]
fn a_check_that_cannot_start_is_no_lock_mismatch() -> std::io::Result<()> {
    let dir = tmp("no-npm");
    std::fs::write(dir.join("package-lock.json"), "{}\n")?;
    let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
        r.program = "/nonexistent/npm";
    });
    match warm_fixture(tool, &host(), &dir.join("node_modules")) {
        Outcome::Failed { problem, .. } => assert_eq!(problem.cause, Cause::BuildFailed, "{}", problem.detail),
        other => panic!("expected a failure, got {other:?}"),
    }
    std::fs::remove_dir_all(dir)
}

/// Project settings that would make npm install nothing (a dry run, or the lockfile only): the warm step and the
/// repair still install the checked lockfile.
#[test]
fn npm_installs_the_lockfile_whatever_the_project_settings_say() -> std::io::Result<()> {
    let dir = tmp("settings");
    if !check_supported(&dir) {
        return Ok(());
    }
    tarball(&dir, "pkg-a");
    tarball(&dir, "pkg-b");
    manifest(&dir, &["pkg-a"]);
    npm_ok(&dir, &["install"]);
    manifest(&dir, &["pkg-a", "pkg-b"]);
    npm_ok(&dir, &["install", "--package-lock-only"]);
    std::fs::write(dir.join(".npmrc"), "dry-run=true\npackage-lock-only=true\nusage=true\n")?;
    let nm = dir.join("node_modules");
    assert!(matches!(pnpm::testing::warm_with(&pnpm::NPM, &host(), &nm), Outcome::Done { .. }));
    assert!(nm.join("pkg-b/index.js").is_file(), "the warm step installed pkg-b");
    std::fs::remove_dir_all(nm.join("pkg-a"))?;
    assert!(matches!(pnpm::testing::repair_with(&pnpm::NPM, &host(), &nm), Outcome::Done { .. }));
    assert!(nm.join("pkg-a/index.js").is_file() && nm.join("pkg-b/index.js").is_file(), "the repair installed both");
    Ok(())
}

/// A package.json that is a link to nothing cannot be read: the step refuses before any change, and the link stays.
#[test]
fn a_dangling_package_json_link_refuses_the_step_and_stays() -> std::io::Result<()> {
    let dir = tmp("dangling");
    std::fs::write(dir.join("package-lock.json"), "{}")?;
    std::os::unix::fs::symlink(dir.join("missing.json"), dir.join("package.json"))?;
    std::fs::create_dir_all(dir.join("node_modules"))?;
    match warm_fixture(&pnpm::NPM, &host(), &dir.join("node_modules")) {
        Outcome::Failed { problem, restore: Restore::NotNeeded } => assert_eq!(problem.cause, Cause::InputsUnreadable),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(std::fs::read_link(dir.join("package.json"))?, dir.join("missing.json"));
    Ok(())
}

/// A check that fails after it changed the lockfile and wrote a package.json that was not there leaves neither: both
/// files are put back. The folder is not copied before the check (`npm ci --dry-run` changes nothing), so a refusal
/// leaves it as it is.
#[test]
fn a_failed_check_puts_the_project_files_back() -> std::io::Result<()> {
    const CHECK: &[&str] = &["-c", "echo '{}' > package.json; echo ' ' >> package-lock.json; exit 1"];
    let dir = tmp("check");
    std::fs::write(dir.join("package-lock.json"), "{}\n")?;
    let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
        r.program = "sh";
        r.check = Some(CHECK);
    });
    match warm_fixture(tool, &host(), &dir.join("node_modules")) {
        Outcome::Failed { problem, restore: Restore::NotNeeded } => assert_eq!(problem.cause, Cause::NpmCheckRefused),
        other => panic!("expected a refused check, got {other:?}"),
    }
    assert!(dir.join("package.json").symlink_metadata().is_err(), "the new package.json goes");
    assert_eq!(std::fs::read_to_string(dir.join("package-lock.json"))?, "{}\n", "the lockfile is put back");
    std::fs::remove_dir_all(dir)
}

/// The installed npm either runs a dry check without deleting modules or is refused before running it.
#[test]
fn npm_check_preserves_existing_modules() -> std::io::Result<()> {
    let dir = tmp("check-live");
    let nm = dir.join("node_modules");
    std::fs::create_dir_all(nm.join("sentinel"))?;
    std::fs::write(dir.join("package.json"), r#"{"name":"proj","version":"1.0.0"}"#)?;
    std::fs::write(
        dir.join("package-lock.json"),
        r#"{"name":"proj","lockfileVersion":3,"packages":{"":{"name":"proj","version":"1.0.0"}}}"#,
    )?;
    let spec = pnpm::testing::tool(&pnpm::NPM, |recipe| recipe.warm = &[]);
    let outcome = pnpm::testing::warm_with(spec, &host(), &nm);
    let admitted = check_supported(&dir);
    match std::env::var("LAYR_TEST_NPM_CHECK").as_deref() {
        Ok("admit") => assert!(admitted, "{outcome:?}"),
        Ok("refuse") => assert!(!admitted, "{outcome:?}"),
        Ok(other) => panic!("invalid LAYR_TEST_NPM_CHECK: {other}"),
        Err(_) => {}
    }
    if admitted {
        assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    } else {
        assert!(
            matches!(
                outcome,
                Outcome::Failed {
                    problem: layr_adapter::Problem { cause: Cause::GateUnqualified | Cause::GateWriterUnknown, .. },
                    restore: Restore::NotNeeded,
                }
            ),
            "{outcome:?}"
        );
    }
    assert!(nm.join("sentinel").is_dir());
    std::fs::remove_dir_all(dir)
}

/// npm 9.9.4's `ci --dry-run` empties node_modules: an npm whose check was not tested is refused before the check
/// runs, and the folder stays; an unknown npm too.
#[test]
fn an_untested_npm_check_never_runs() -> std::io::Result<()> {
    const CHECK: &[&str] = &["-c", "rm -r node_modules/pkg"];
    let dir = tmp("untested-check");
    std::fs::write(dir.join("package-lock.json"), "{}\n")?;
    std::fs::create_dir_all(dir.join("node_modules/pkg"))?;
    let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
        r.program = "sh";
        r.check = Some(CHECK);
    });
    let old = layr_adapter::Tools::from([("npm".to_owned(), layr_adapter::ToolVersion::try_from("9.9.4".to_owned()).unwrap())]);
    for (tools, cause) in [(old, Cause::GateUnqualified), (layr_adapter::Tools::new(), Cause::GateWriterUnknown)] {
        let outcome = layr_adapter::transaction::run(
            &host(),
            tool,
            &dir.join("node_modules"),
            layr_adapter::transaction::Step::Warm,
            &tools,
        );
        match outcome {
            // The pair that the gate saw goes to the journal with the refusal.
            Outcome::Failed { problem, restore: Restore::NotNeeded } => {
                assert_eq!(problem.cause, cause, "{}", problem.detail);
                assert!(problem.pair.is_some_and(|pair| pair.op == layr_adapter::Op::Check && pair.program == "npm"));
            }
            other => panic!("expected a refusal before the check, got {other:?}"),
        }
        assert!(dir.join("node_modules/pkg").is_dir(), "the check did not run");
    }
    std::fs::remove_dir_all(dir)
}

/// Next to both lockfiles detection picks pnpm; npm that a setting names still runs there (a folder named like the
/// pnpm lockfile is no lockfile).
#[test]
fn an_explicit_npm_runs_beside_a_pnpm_lockfile() -> std::io::Result<()> {
    let dir = tmp("both-locks");
    let nm = dir.join("node_modules");
    std::fs::create_dir_all(&nm)?;
    std::fs::write(dir.join("package-lock.json"), "{}\n")?;
    std::fs::create_dir(dir.join("pnpm-lock.yaml"))?;
    assert!(pnpm::NPM.detects(&nm), "a folder is no lockfile");
    std::fs::remove_dir(dir.join("pnpm-lock.yaml"))?;
    std::fs::write(dir.join("pnpm-lock.yaml"), "")?;
    assert!(!pnpm::NPM.detects(&nm) && pnpm::PNPM.detects(&nm) && pnpm::NPM.root(&nm) == Some(dir.as_path()));
    std::fs::remove_dir_all(dir)
}

/// npm checks and installs npm-shrinkwrap.json when there is one, not the lockfile that the step keeps: npm is refused
/// before any run. pnpm reads its own lockfile and runs.
#[test]
fn a_project_with_npm_shrinkwrap_is_refused_for_npm_only() -> std::io::Result<()> {
    const STEP: &[&[&str]] = &[&["-c", "touch ran"]];
    let dir = tmp("shrinkwrap");
    for file in ["package-lock.json", "npm-shrinkwrap.json", "pnpm-lock.yaml"] {
        std::fs::write(dir.join(file), "{}\n")?;
    }
    match pnpm::testing::warm_with(&pnpm::NPM, &host(), &dir.join("node_modules")) {
        Outcome::Failed { problem, restore: Restore::NotNeeded } => assert_eq!(problem.cause, Cause::NotConfigured),
        other => panic!("expected a refusal, got {other:?}"),
    }
    let tool = pnpm::testing::tool(&pnpm::PNPM, |r| {
        r.program = "sh";
        r.warm = STEP;
    });
    assert!(matches!(pnpm::testing::warm_with(tool, &host(), &dir.join("node_modules")), Outcome::Done { .. }));
    assert!(dir.join("ran").exists(), "the pnpm recipe ran");
    // npm still detects the folder without a pnpm lockfile: its toolchain keys the cache.
    std::fs::remove_file(dir.join("pnpm-lock.yaml"))?;
    assert!(pnpm::NPM.detects(&dir.join("node_modules")));
    std::fs::remove_dir_all(dir)
}

/// A workspace member with its own lockfile: npm checks and installs the member, not the workspace root above it
/// (whose lockfile fits): the member's stale lockfile is refused, and the root's modules stay as they were.
#[test]
fn npm_works_on_the_member_folder_not_on_its_workspace_root() -> std::io::Result<()> {
    let dir = tmp("workspace");
    if !check_supported(&dir) {
        return Ok(());
    }
    let member = dir.join("member");
    std::fs::create_dir_all(&member)?;
    tarball(&member, "pkg-a");
    manifest(&member, &["pkg-a"]);
    std::fs::write(dir.join("package.json"), r#"{"name":"root","version":"1.0.0","private":true,"workspaces":["member"]}"#)?;
    npm_ok(&dir, &["install"]);
    let stale = r#"{"name":"proj","version":"1.0.0","lockfileVersion":3,"packages":{"":{"name":"proj","version":"1.0.0"}}}"#;
    std::fs::write(member.join("package-lock.json"), stale)?;
    let (root_lock, root_modules) = (std::fs::read(dir.join("package-lock.json"))?, dir.join("node_modules/pkg-a/index.js"));
    match pnpm::testing::warm_with(&pnpm::NPM, &host(), &member.join("node_modules")) {
        Outcome::Failed { problem, .. } => assert_eq!(problem.cause, Cause::NpmCheckRefused, "{}", problem.detail),
        other => panic!("expected the member's lockfile refused, got {other:?}"),
    }
    assert_eq!(std::fs::read(dir.join("package-lock.json"))?, root_lock, "the root's lockfile stays");
    assert!(root_modules.is_file(), "the root's modules stay");
    assert_eq!(std::fs::read_to_string(member.join("package-lock.json"))?, stale);
    std::fs::remove_dir_all(dir)
}

/// A failed step that replaced package.json by a link to a file in node_modules: package.json becomes the regular file
/// it was (not written through the link, whose target goes with the folder's rollback), and the folder is put back.
#[test]
fn a_rollback_puts_back_a_regular_file_that_a_step_replaced_by_a_link() -> std::io::Result<()> {
    const STEP: &[&[&str]] =
        &[&["-c", "echo '{}' > node_modules/gen; rm package.json; ln -s node_modules/gen package.json; exit 1"]];
    let dir = tmp("relinked");
    std::fs::write(dir.join("package-lock.json"), "{}\n")?;
    std::fs::write(dir.join("package.json"), "{}\n")?;
    // An executable package.json: its mode is tracked and goes back too.
    std::fs::set_permissions(dir.join("package.json"), std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    std::fs::create_dir(dir.join("node_modules"))?;
    let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
        r.program = "sh";
        r.check = None;
        r.warm = STEP;
    });
    match pnpm::testing::warm_with(tool, &host(), &dir.join("node_modules")) {
        Outcome::Failed { restore: Restore::Confirmed, .. } => {}
        other => panic!("expected the folder put back, got {other:?}"),
    }
    assert!(dir.join("package.json").symlink_metadata()?.is_file(), "a regular file again");
    let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(dir.join("package.json"))?.permissions());
    assert_eq!(mode & 0o777, 0o755, "with its mode");
    assert_eq!(std::fs::read_to_string(dir.join("package.json"))?, "{}\n");
    assert!(!dir.join("node_modules/gen").exists(), "the folder is as it was");
    std::fs::remove_dir_all(dir)
}

/// The same with a package.json that was a link to a tracked file: the link goes back to its own target, which keeps
/// its bytes, and the folder is put back.
#[test]
fn a_rollback_puts_back_a_link_that_a_step_pointed_elsewhere() -> std::io::Result<()> {
    const STEP: &[&[&str]] =
        &[&["-c", "echo '{}' > node_modules/gen; rm package.json; ln -s node_modules/gen package.json; exit 1"]];
    let dir = tmp("link-kept");
    std::fs::write(dir.join("package-lock.json"), "{}\n")?;
    std::fs::write(dir.join("manifest.json"), "{}\n")?;
    std::os::unix::fs::symlink("manifest.json", dir.join("package.json"))?;
    std::fs::create_dir(dir.join("node_modules"))?;
    let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
        r.program = "sh";
        r.check = None;
        r.warm = STEP;
    });
    match pnpm::testing::warm_with(tool, &host(), &dir.join("node_modules")) {
        Outcome::Failed { restore: Restore::Confirmed, .. } => {}
        other => panic!("expected the folder put back, got {other:?}"),
    }
    assert_eq!(std::fs::read_link(dir.join("package.json"))?, Path::new("manifest.json"));
    assert_eq!(std::fs::read_to_string(dir.join("package.json"))?, "{}\n");
    std::fs::remove_dir_all(dir)
}

/// A replacement link that cannot be removed (the project folder became read-only) stops the put-back: the saved bytes
/// are never written through it into the file it names, and the folder does not count as put back.
#[test]
fn a_put_back_that_cannot_remove_a_link_writes_nothing_through_it() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return Ok(()); // root removes entries of a read-only folder
    }
    const STEP: &[&[&str]] = &[&["-c", "rm package.json; ln -s other.json package.json; chmod 555 .; exit 1"]];
    let dir = tmp("stuck-link");
    std::fs::write(dir.join("package-lock.json"), "{}\n")?;
    std::fs::write(dir.join("package.json"), "{\"name\":\"a\"}\n")?;
    std::fs::write(dir.join("other.json"), "other\n")?;
    std::fs::create_dir(dir.join("node_modules"))?;
    let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
        r.program = "sh";
        r.check = None;
        r.warm = STEP;
    });
    let outcome = pnpm::testing::warm_with(tool, &host(), &dir.join("node_modules"));
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))?;
    assert!(matches!(outcome, Outcome::Failed { restore: Restore::Uncertain, .. }), "{outcome:?}");
    assert_eq!(std::fs::read_to_string(dir.join("other.json"))?, "other\n", "the other file keeps its bytes");
    std::fs::remove_dir_all(dir)
}

/// A failed step that changed package.json in place puts its original inode back (bytes, time and mode): through a
/// link to a tracked file it made read-only or unreadable, with the same bytes and a new time and mode, and under a
/// second hard-link name. A package.json that the step made a hard link of the lockfile is written anew: the
/// lockfile keeps its bytes.
#[test]
fn a_rollback_puts_back_the_original_inode() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let cases: [(&str, &[&[&str]]); 5] = [
        ("linked", &[&["-c", "echo ' ' >> package.json; chmod 444 manifest.json; exit 1"]]),
        ("unreadable", &[&["-c", "echo ' ' >> package.json; chmod 000 manifest.json; exit 1"]]),
        ("same-bytes", &[&["-c", "touch -d 2030-01-01 manifest.json; chmod 555 manifest.json; exit 1"]]),
        ("hard-link", &[&["-c", "echo ' ' >> manifest.json; exit 1"]]),
        ("lock-link", &[&["-c", "rm package.json; ln package-lock.json package.json; exit 1"]]),
    ];
    for (name, step) in cases {
        let dir = tmp(&format!("inode-{name}"));
        std::fs::write(dir.join("package-lock.json"), "{\"lockfileVersion\":3}\n")?;
        std::fs::write(dir.join("manifest.json"), "{}\n")?;
        std::fs::set_permissions(dir.join("manifest.json"), std::fs::Permissions::from_mode(0o600))?;
        match name {
            "hard-link" | "lock-link" => std::fs::hard_link(dir.join("manifest.json"), dir.join("package.json"))?,
            _ => std::os::unix::fs::symlink("manifest.json", dir.join("package.json"))?,
        }
        let before = std::fs::metadata(dir.join("package.json"))?;
        let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
            r.program = "sh";
            r.check = None;
            r.warm = step;
        });
        let outcome = pnpm::testing::warm_with(tool, &host(), &dir.join("node_modules"));
        assert_eq!(std::fs::read_to_string(dir.join("package.json"))?, "{}\n", "{name}: bytes");
        assert_eq!(std::fs::read_to_string(dir.join("package-lock.json"))?, "{\"lockfileVersion\":3}\n", "{name}: lock");
        // lock-link: package.json is a file of its own now (manifest.json no longer names it): not put back as it was,
        // though with its bytes, mode and time.
        let expected = if name == "lock-link" { Restore::Uncertain } else { Restore::Confirmed };
        assert_eq!(outcome.restore(), Some(expected), "{name}: {outcome:?}");
        let after = std::fs::metadata(dir.join("package.json"))?;
        assert_eq!(after.permissions().mode(), before.permissions().mode(), "{name}: mode");
        assert_eq!(after.modified()?, before.modified()?, "{name}: time");
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

/// A package.json linked to manifest.json, which the step made a hard link of the lockfile: nothing is written
/// through the link into the lockfile; the folder does not count as put back.
#[test]
fn a_rollback_writes_nothing_through_a_link_into_another_file() -> std::io::Result<()> {
    const STEP: &[&[&str]] = &[&["-c", "rm manifest.json; ln package-lock.json manifest.json; exit 1"]];
    let dir = tmp("lock-behind-link");
    std::fs::write(dir.join("package-lock.json"), "{\"lockfileVersion\":3}\n")?;
    std::fs::write(dir.join("manifest.json"), "{}\n")?;
    std::os::unix::fs::symlink("manifest.json", dir.join("package.json"))?;
    let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
        r.program = "sh";
        r.check = None;
        r.warm = STEP;
    });
    let outcome = pnpm::testing::warm_with(tool, &host(), &dir.join("node_modules"));
    assert!(matches!(outcome, Outcome::Failed { restore: Restore::Uncertain, .. }), "{outcome:?}");
    assert_eq!(std::fs::read_to_string(dir.join("package-lock.json"))?, "{\"lockfileVersion\":3}\n", "the lockfile stays");
    std::fs::remove_dir_all(dir)
}

/// A check that does not end before the host's deadline compared nothing: a timeout, no lock mismatch.
#[test]
fn a_check_past_its_deadline_is_a_timeout() -> std::io::Result<()> {
    const CHECK: &[&str] = &["-c", "sleep 5"];
    let dir = tmp("check-deadline");
    std::fs::write(dir.join("package-lock.json"), "{}\n")?;
    let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
        r.program = "sh";
        r.check = Some(CHECK);
    });
    let outcome = warm_fixture(tool, &LocalHost::new(std::time::Duration::from_millis(300)), &dir.join("node_modules"));
    assert_eq!(outcome.problem().map(|p| p.cause), Some(Cause::TimedOut), "{outcome:?}");
    std::fs::remove_dir_all(dir)
}

/// A package.json linked to manifest.json, which the step made a dangling link: nothing is written (no file appears
/// at the new destination), and the folder does not count as put back.
#[test]
fn a_rollback_creates_nothing_through_a_dangling_link() -> std::io::Result<()> {
    const STEP: &[&[&str]] = &[&["-c", "rm manifest.json; ln -s elsewhere.json manifest.json; exit 1"]];
    let dir = tmp("dangling-link");
    std::fs::write(dir.join("package-lock.json"), "{}\n")?;
    std::fs::write(dir.join("manifest.json"), "{}\n")?;
    std::os::unix::fs::symlink("manifest.json", dir.join("package.json"))?;
    let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
        r.program = "sh";
        r.check = None;
        r.warm = STEP;
    });
    let outcome = pnpm::testing::warm_with(tool, &host(), &dir.join("node_modules"));
    assert!(matches!(outcome, Outcome::Failed { restore: Restore::Uncertain, .. }), "{outcome:?}");
    assert!(!dir.join("elsewhere.json").exists(), "nothing created at the new destination");
    std::fs::remove_dir_all(dir)
}

/// A verified install whose old copy cannot be removed (a read-only folder in it, for its owner) is a partial
/// outcome: the cleanup failed.
#[test]
fn an_old_copy_that_stays_is_a_failed_cleanup() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return Ok(()); // root removes entries of a read-only folder
    }
    // The step removes a big file from the live folder; the old copy that stays still holds it.
    const STEP: &[&[&str]] = &[&["-c", "chmod u+w node_modules/ro; rm -f node_modules/ro/big; chmod u-w node_modules/ro"]];
    let dir = tmp("old-copy-stays");
    std::fs::write(dir.join("package-lock.json"), "{}\n")?;
    std::fs::create_dir_all(dir.join("node_modules/ro"))?;
    std::fs::write(dir.join("node_modules/ro/file"), "x")?;
    std::fs::write(dir.join("node_modules/ro/big"), vec![0u8; 10_000])?;
    std::fs::set_permissions(dir.join("node_modules/ro"), std::fs::Permissions::from_mode(0o555))?;
    // The warm step and the repair (which core then counts as made whole, its cleanup failed) alike.
    for repair in [false, true] {
        let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
            r.program = "sh";
            r.check = None;
            r.warm = STEP;
            r.repair = STEP[0];
        });
        let folder = dir.join("node_modules");
        let outcome = if repair {
            pnpm::testing::repair_with(tool, &host(), &folder)
        } else {
            pnpm::testing::warm_with(tool, &host(), &folder)
        };
        let _ = LocalHost::prepare("chmod").args(["-R", "u+w"]).arg(&dir).status();
        let partial = matches!(&outcome, Outcome::Partial { freed: 0, problem } if problem.cause == Cause::RemoveFailed);
        assert!(partial, "nothing freed while the old copy stays: {outcome:?}");
        // The next step, with the old copy still in the way, starts nothing and leaves the folder as it is.
        if !repair {
            std::fs::set_permissions(dir.join("node_modules.layr-broken/ro"), std::fs::Permissions::from_mode(0o555))?;
            const RUN: &[&[&str]] = &[&["-c", "touch ran"]];
            let again = pnpm::testing::warm_with(
                pnpm::testing::tool(tool, |r| {
                    r.warm = RUN;
                }),
                &host(),
                &folder,
            );
            let _ = LocalHost::prepare("chmod").args(["-R", "u+w"]).arg(&dir).status();
            let refused = (again.problem().map(|p| p.cause), again.restore());
            assert_eq!(refused, (Some(Cause::RemoveFailed), Some(Restore::NotNeeded)), "{again:?}");
            assert!(!dir.join("ran").exists(), "nothing ran");
        }
        let _ = std::fs::remove_dir_all(dir.join("node_modules.layr-broken"));
        std::fs::set_permissions(folder.join("ro"), std::fs::Permissions::from_mode(0o555))?;
    }
    let _ = LocalHost::prepare("chmod").args(["-R", "u+w"]).arg(&dir).status();
    std::fs::remove_dir_all(dir)
}

/// A check that a signal stopped compared nothing: no lock mismatch.
#[test]
fn a_check_stopped_by_a_signal_is_no_lock_mismatch() -> std::io::Result<()> {
    const CHECK: &[&str] = &["-c", "kill -9 $$"];
    let dir = tmp("check-killed");
    std::fs::write(dir.join("package-lock.json"), "{}\n")?;
    let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
        r.program = "sh";
        r.check = Some(CHECK);
    });
    let outcome = warm_fixture(tool, &host(), &dir.join("node_modules"));
    assert_eq!(outcome.problem().map(|p| p.cause), Some(Cause::BuildFailed), "{outcome:?}");
    std::fs::remove_dir_all(dir)
}

/// A FIFO in place of package.json is never read with a blocking open: before the step it refuses the step (the
/// input cannot be read), and one that a step made is replaced by the saved file. Each run is bounded by a wait.
#[test]
fn a_fifo_in_place_of_package_json_blocks_nothing() -> std::io::Result<()> {
    const STEP: &[&[&str]] = &[&["-c", "rm package.json; mkfifo package.json; exit 1"]];
    let bounded = |dir: PathBuf, step: &'static [&'static [&'static str]]| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
                r.program = "sh";
                r.check = None;
                r.warm = step;
            });
            let _ = tx.send(pnpm::testing::warm_with(tool, &host(), &dir.join("node_modules")));
        });
        rx.recv_timeout(std::time::Duration::from_secs(60)).map_err(std::io::Error::other)
    };
    for before in [true, false] {
        let dir = tmp(&format!("fifo-{before}"));
        std::fs::write(dir.join("package-lock.json"), "{}\n")?;
        if before {
            assert!(LocalHost::prepare("mkfifo").arg(dir.join("package.json")).status()?.success());
            let outcome = bounded(dir.clone(), STEP)?;
            assert_eq!(outcome.problem().map(|p| p.cause), Some(Cause::InputsUnreadable), "{outcome:?}");
        } else {
            std::fs::write(dir.join("package.json"), "{}\n")?;
            let outcome = bounded(dir.clone(), STEP)?;
            assert!(matches!(outcome, Outcome::Failed { restore: Restore::Confirmed, .. }), "{outcome:?}");
            assert_eq!(std::fs::read_to_string(dir.join("package.json"))?, "{}\n");
        }
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

/// npm and its lifecycle scripts never see the settings that Layr pins for pnpm: a nested pnpm tool keeps its own.
#[test]
fn npm_lifecycle_scripts_see_no_pnpm_settings() -> std::io::Result<()> {
    let dir = tmp("lifecycle-env");
    if !check_supported(&dir) {
        return Ok(());
    }
    tarball(&dir, "pkg-a");
    manifest(&dir, &["pkg-a"]);
    npm_ok(&dir, &["install"]);
    let seen = "require('fs').writeFileSync('seen', String(process.env.pnpm_config_modules_dir));";
    with_postinstall(&dir, &["pkg-a"], seen)?;
    let outcome = pnpm::testing::warm_with(&pnpm::NPM, &host(), &dir.join("node_modules"));
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    assert_eq!(std::fs::read_to_string(dir.join("seen"))?, "undefined");
    std::fs::remove_dir_all(dir)
}

/// package.json with a second hard-link name inside node_modules: putting the folder back gives that name its own
/// file, so package.json lost a link and the folder does not count as put back. When the folder moved aside cannot
/// be removed (a read-only folder in it, for its owner), package.json keeps both links, one of them in that folder.
#[test]
fn a_rollback_that_breaks_a_hard_link_into_node_modules_is_uncertain() -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    const STEP: &[&[&str]] = &[&["-c", "exit 1"]];
    // SAFETY: geteuid has no preconditions and cannot fail.
    let root = unsafe { libc::geteuid() } == 0; // root removes entries of a read-only folder
    for (name, mode) in [("link-inside", 0o755), ("link-inside-stuck", 0o555)].into_iter().take(if root { 1 } else { 2 }) {
        let dir = tmp(name);
        std::fs::write(dir.join("package-lock.json"), "{}\n")?;
        std::fs::write(dir.join("package.json"), "{}\n")?;
        std::fs::create_dir_all(dir.join("node_modules/pkg"))?;
        std::fs::hard_link(dir.join("package.json"), dir.join("node_modules/pkg/manifest.json"))?;
        std::fs::set_permissions(dir.join("node_modules/pkg"), std::fs::Permissions::from_mode(mode))?;
        let tool = pnpm::testing::tool(&pnpm::NPM, |r| {
            r.program = "sh";
            r.check = None;
            r.warm = STEP;
        });
        let outcome = pnpm::testing::warm_with(tool, &host(), &dir.join("node_modules"));
        let _ = LocalHost::prepare("chmod").args(["-R", "u+w"]).arg(&dir).status();
        let live = std::fs::metadata(dir.join("node_modules/pkg/manifest.json"))?.ino();
        assert_ne!(std::fs::metadata(dir.join("package.json"))?.ino(), live, "{name}: the folder's copy has its own file");
        assert_eq!(outcome.restore(), Some(Restore::Uncertain), "{name}: {outcome:?}");
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}
