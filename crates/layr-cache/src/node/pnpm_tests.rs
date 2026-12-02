//! The pnpm adapter on real pnpm projects. The packages are local tarballs (`file:` specs), so the
//! projects need no registry. The registry of every pnpm call is an address that refuses connections:
//! a call that reaches the network fails.

use super as pnpm;
use crate::{prune, Cause, LocalHost, Outcome, Restore};
use layr_adapter::{gate, CacheAdapter, Op};

/// The bytes of a done prune.
fn done(outcome: Outcome) -> u64 {
    match outcome {
        Outcome::Done { freed } => freed,
        other => panic!("expected a prune, got {other:?}"),
    }
}

/// The text of a failed step that put the folder back (or had nothing to put back).
fn failed(outcome: Outcome) -> String {
    match outcome {
        Outcome::Failed { problem, restore: Restore::Confirmed | Restore::NotNeeded } => problem.detail,
        other => panic!("expected a failure with the folder as it was, got {other:?}"),
    }
}

fn host() -> LocalHost {
    LocalHost::new(std::time::Duration::from_secs(600))
}
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

fn tmp(name: &str) -> PathBuf {
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!("layr-cache-pnpm-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    // Each test owns its store. The deadline test can kill pnpm during a store write.
    std::fs::write(
        base.join("pnpm-workspace.yaml"),
        format!("storeDir: {}\nregistry: http://127.0.0.1:9/\n", serde_json::to_string(&base.join("store")).unwrap()),
    )
    .unwrap();
    base
}

fn pnpm(dir: &Path, args: &[&str]) -> Output {
    let o = LocalHost::prepare("pnpm").args(args).current_dir(dir).stdin(Stdio::null()).output().unwrap();
    o
}

fn pnpm_ok(dir: &Path, args: &[&str]) {
    let o = pnpm(dir, args);
    assert!(
        o.status.success(),
        "pnpm {args:?} failed:\n{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
}

/// A package tarball `<name>-1.0.0.tgz` in `dir`. `preuninstall` is a shell command that pnpm runs when it removes the package.
fn tarball(dir: &Path, name: &str, preuninstall: Option<&str>) {
    let pkg = dir.join("src").join(name).join("package");
    std::fs::create_dir_all(&pkg).unwrap();
    let scripts = preuninstall.map(|s| format!(",\"scripts\":{{\"preuninstall\":\"{s}\"}}")).unwrap_or_default();
    std::fs::write(
        pkg.join("package.json"),
        format!("{{\"name\":\"{name}\",\"version\":\"1.0.0\",\"main\":\"index.js\"{scripts}}}"),
    )
    .unwrap();
    std::fs::write(pkg.join("index.js"), format!("module.exports = \"{name}\";\n")).unwrap();
    let o = LocalHost::prepare("tar")
        .args(["-czf", &format!("{name}-1.0.0.tgz"), "-C", &format!("src/{name}"), "package"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(o.status.success());
}

/// The project folder: the given dependencies, each a tarball of `dir`. Installed with `pnpm install`.
fn project(dir: &Path, deps: &[&str]) {
    let list: Vec<String> = deps.iter().map(|d| format!("\"{d}\":\"file:./{d}-1.0.0.tgz\"")).collect();
    write_manifest(dir, &list);
    let store = pnpm(dir, &["store", "path"]);
    assert!(store.status.success(), "cannot locate the test store");
    assert!(
        Path::new(String::from_utf8_lossy(&store.stdout).trim()).starts_with(dir.join("store")),
        "pnpm must use the test's own store: {}",
        String::from_utf8_lossy(&store.stdout)
    );
    pnpm_ok(dir, &["install", "--reporter=silent"]);
    for name in deps {
        assert_eq!(
            std::fs::read_to_string(dir.join("node_modules").join(name).join("index.js")).unwrap(),
            format!("module.exports = \"{name}\";\n"),
            "initial install of {name} is incomplete",
        );
    }
}

fn write_manifest(dir: &Path, list: &[String]) {
    std::fs::write(
        dir.join("package.json"),
        format!("{{\"name\":\"proj\",\"version\":\"1.0.0\",\"private\":true,\"dependencies\":{{{}}}}}", list.join(",")),
    )
    .unwrap();
}

/// The files of `dir` with their contents. A symbolic link is its target.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            let rel = p.strip_prefix(dir).unwrap().to_path_buf();
            let m = p.symlink_metadata().unwrap();
            if m.file_type().is_symlink() {
                out.insert(rel, format!("link:{}", std::fs::read_link(&p).unwrap().display()).into_bytes());
            } else if m.is_dir() {
                todo.push(p);
            } else {
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    out
}

/// The entries of `node_modules/.pnpm` whose name starts with `prefix`.
fn virtual_store(nm: &Path, prefix: &str) -> Vec<String> {
    std::fs::read_dir(nm.join(".pnpm"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(prefix))
        .collect()
}

#[test]
fn removes_a_package_that_the_lockfile_no_longer_has() {
    let dir = tmp("removed");
    tarball(&dir, "pkg-a", None);
    let marker = dir.join("ran-uninstall");
    tarball(&dir, "pkg-b", Some(&format!("touch {}", marker.display())));
    project(&dir, &["pkg-a", "pkg-b"]);
    write_manifest(&dir, &["\"pkg-a\":\"file:./pkg-a-1.0.0.tgz\"".to_string()]);
    pnpm_ok(&dir, &["install", "--lockfile-only", "--reporter=silent"]);
    let nm = dir.join("node_modules");
    assert!(nm.join("pkg-b").exists());

    assert!(done(prune(None, &nm).unwrap().1) > 0);
    assert!(nm.join("pkg-b").symlink_metadata().is_err());
    assert!(virtual_store(&nm, "pkg-b@").is_empty(), "{:?}", virtual_store(&nm, "pkg-b@"));
    assert_eq!(std::fs::read_to_string(nm.join("pkg-a/index.js")).unwrap(), "module.exports = \"pkg-a\";\n");
    // The removal runs no lifecycle script of the removed package.
    assert!(!marker.exists(), "a lifecycle script ran");
}

#[test]
fn skips_a_lockfile_that_needs_a_package_the_store_lacks_and_leaves_node_modules_unchanged() {
    let dir = tmp("missing");
    tarball(&dir, "pkg-a", None);
    tarball(&dir, "pkg-b", None);
    tarball(&dir, "pkg-c", None);
    project(&dir, &["pkg-a", "pkg-b"]);
    // pkg-c is locked, then its tarball is gone: the store cannot supply it.
    write_manifest(
        &dir,
        &["\"pkg-a\":\"file:./pkg-a-1.0.0.tgz\"".to_string(), "\"pkg-c\":\"file:./pkg-c-1.0.0.tgz\"".to_string()],
    );
    pnpm_ok(&dir, &["install", "--lockfile-only", "--reporter=silent"]);
    std::fs::remove_file(dir.join("pkg-c-1.0.0.tgz")).unwrap();
    let nm = dir.join("node_modules");
    let before = tree(&nm);

    let reason = failed(prune(None, &nm).unwrap().1);
    assert!(reason.contains("pnpm install"), "{reason}");
    assert!(tree(&nm) == before, "node_modules changed");
}

#[test]
fn skips_a_stale_lockfile_and_leaves_node_modules_unchanged() {
    let dir = tmp("stale");
    tarball(&dir, "pkg-a", None);
    tarball(&dir, "pkg-b", None);
    project(&dir, &["pkg-a", "pkg-b"]);
    // package.json drops pkg-b, but the lockfile still has it.
    write_manifest(&dir, &["\"pkg-a\":\"file:./pkg-a-1.0.0.tgz\"".to_string()]);
    let nm = dir.join("node_modules");
    let before = tree(&nm);

    failed(prune(None, &nm).unwrap().1);
    assert!(tree(&nm) == before, "node_modules changed");
}

#[test]
fn skips_a_folder_without_a_lockfile_or_with_another_name() {
    let dir = tmp("nolock");
    tarball(&dir, "pkg-a", None);
    project(&dir, &["pkg-a"]);
    std::fs::remove_file(dir.join("pnpm-lock.yaml")).unwrap();
    let nm = dir.join("node_modules");
    let before = tree(&nm);
    let reason = failed(pnpm::testing::warm_with(&pnpm::PNPM, &host(), &nm));
    assert!(reason.contains("pnpm-lock.yaml"), "{reason}");
    std::fs::create_dir_all(dir.join("out")).unwrap();
    let reason = failed(pnpm::testing::warm_with(&pnpm::PNPM, &host(), &dir.join("out")));
    assert!(reason.contains("node_modules"), "{reason}");
    assert!(tree(&nm) == before);
}

/// The deadline stops pnpm mid-run: its process is killed, the copy is put back, and node_modules is unchanged.
/// (50 ms is shorter than a pnpm start, so the run stops before pnpm finishes whatever the machine.)
#[test]
fn a_deadline_stops_pnpm_and_leaves_node_modules_unchanged() {
    let dir = tmp("deadline");
    tarball(&dir, "pkg-a", None);
    tarball(&dir, "pkg-b", None);
    project(&dir, &["pkg-a", "pkg-b"]);
    write_manifest(&dir, &["\"pkg-a\":\"file:./pkg-a-1.0.0.tgz\"".to_string()]);
    pnpm_ok(&dir, &["install", "--lockfile-only", "--reporter=silent"]);
    let nm = dir.join("node_modules");
    let before = tree(&nm);

    let outcome = pnpm::testing::warm_with(&pnpm::PNPM, &LocalHost::new(std::time::Duration::from_millis(50)), &nm);
    assert_eq!(outcome.problem().map(|p| p.cause), Some(Cause::TimedOut), "a timeout, no build failure: {outcome:?}");
    assert!(tree(&nm) == before, "node_modules changed");
    assert!(!nm.join("node_modules.layr-prune").exists() && !dir.join("node_modules.layr-prune").exists());
}

/// A host whose pnpm sees no store setting of the developer: the project files alone configure it.
struct ProjectSettings(LocalHost, PathBuf);

impl layr_adapter::Host for ProjectSettings {
    fn command(&self, program: &str) -> std::io::Result<std::process::Command> {
        let mut command = self.0.command(program)?;
        command.env("XDG_CONFIG_HOME", &self.1).env_remove("pnpm_config_store_dir").env_remove("PNPM_CONFIG_STORE_DIR");
        Ok(command)
    }

    fn deadline(&self) -> std::time::Instant {
        self.0.deadline()
    }
}

#[test]
fn doctor_warns_when_the_package_store_is_inside_a_declared_node_modules() {
    let dir = tmp("store-place");
    std::fs::write(dir.join("pnpm-lock.yaml"), "").unwrap();
    let (nm, member) = (dir.join("node_modules"), dir.join("web/node_modules"));
    let host = ProjectSettings(host(), dir.join("config"));
    let settings = |text: &str| std::fs::write(dir.join("pnpm-workspace.yaml"), text).unwrap();
    let found = |folders: &[&Path]| {
        pnpm::Node(&pnpm::PNPM).inspect(&host, &dir, folders).findings.into_iter().find(|f| f.id == "pnpm.store-in-node-modules")
    };

    settings("storeDir: ./node_modules/.pnpm-store\n");
    let finding = found(&[&nm]).unwrap();
    assert!(finding.warn);
    assert_eq!(finding.fix, Some((dir.join("pnpm-workspace.yaml").display().to_string(), "storeDir: <path>".into())));
    assert!(found(&[]).is_none(), "node_modules is no declared cache folder");
    settings("storeDir: web/node_modules/.pnpm-store\n");
    assert!(found(&[&nm, &member]).is_some(), "the store is in a member's folder");

    // A configured store outside wins over a fallback store in the folder. Only whole path components count.
    std::fs::create_dir_all(nm.join(".pnpm-store")).unwrap();
    settings("storeDir: ./node_modules-store\n");
    assert!(found(&[&nm]).is_none());

    // Without a store setting, only an existing fallback store counts.
    settings("packages: []\n");
    assert!(found(&[&nm]).is_some());
    std::fs::remove_dir(nm.join(".pnpm-store")).unwrap();
    assert!(found(&[&nm]).is_none());
    std::fs::create_dir_all(member.join(".pnpm-store")).unwrap();
    assert!(found(&[&member]).is_some(), "the fallback store is in a member's folder");
    std::fs::write(dir.join("web/pnpm-lock.yaml"), "").unwrap();
    assert!(found(&[&member]).is_none(), "a folder next to its own lockfile belongs to that project");
}

/// After a hard kill, recovery puts the copy back: node_modules is the copy, and the copy is gone.
#[test]
fn recover_puts_the_copy_back_after_a_hard_kill() {
    let dir = tmp("recover");
    tarball(&dir, "pkg-a", None);
    project(&dir, &["pkg-a"]);
    let nm = dir.join("node_modules");
    let before = tree(&nm);
    // What an interrupted warm step leaves: the copy, and a damaged folder.
    LocalHost::prepare("cp").args(["-R"]).arg(&nm).arg(dir.join("node_modules.layr-prune")).status().unwrap();
    std::fs::remove_dir_all(nm.join(".pnpm")).unwrap();
    assert!(!nm.join("pkg-a").exists());

    assert_eq!(layr_adapter::transaction::recover(&host(), &pnpm::PNPM, &nm), Ok(Restore::Uncertain));
    assert!(tree(&nm) == before, "node_modules is not the copy");
    assert!(!dir.join("node_modules.layr-prune").exists());
    assert_eq!(layr_adapter::transaction::recover(&host(), &pnpm::PNPM, &nm), Ok(Restore::Uncertain), "nothing left to restore");
}

#[test]
fn warm_installs_a_package_that_a_merge_added_and_a_failure_keeps_node_modules() -> std::io::Result<()> {
    let dir = tmp("warm");
    tarball(&dir, "pkg-a", None);
    tarball(&dir, "pkg-b", None);
    project(&dir, &["pkg-a"]);
    let nm = dir.join("node_modules");
    // A merged change adds pkg-b to package.json and the lockfile; node_modules does not have it yet.
    write_manifest(
        &dir,
        &["\"pkg-a\":\"file:./pkg-a-1.0.0.tgz\"".to_string(), "\"pkg-b\":\"file:./pkg-b-1.0.0.tgz\"".to_string()],
    );
    pnpm_ok(&dir, &["install", "--lockfile-only", "--reporter=silent"]);
    assert!(nm.join("pkg-b").symlink_metadata().is_err());
    done(pnpm::testing::warm_with(&pnpm::PNPM, &host(), &nm));
    assert_eq!(std::fs::read_to_string(nm.join("pkg-b/index.js")).unwrap(), "module.exports = \"pkg-b\";\n");
    assert!(!dir.join("node_modules.layr-prune").exists(), "the copy is removed");

    // A lockfile that needs a tarball that is gone: the install fails and node_modules stays as it was.
    tarball(&dir, "pkg-c", None);
    write_manifest(
        &dir,
        &["\"pkg-a\":\"file:./pkg-a-1.0.0.tgz\"".to_string(), "\"pkg-c\":\"file:./pkg-c-1.0.0.tgz\"".to_string()],
    );
    pnpm_ok(&dir, &["install", "--lockfile-only", "--reporter=silent"]);
    std::fs::remove_file(dir.join("pkg-c-1.0.0.tgz")).unwrap();
    let before = tree(&nm);
    failed(pnpm::testing::warm_with(&pnpm::PNPM, &host(), &nm));
    assert!(tree(&nm) == before, "node_modules changed");
    // Without node_modules, a failed install leaves none.
    std::fs::remove_dir_all(&nm)?;
    failed(pnpm::testing::warm_with(&pnpm::PNPM, &host(), &nm));
    assert!(nm.symlink_metadata().is_err(), "a failed install left a folder");
    Ok(())
}

#[test]
fn timed_sources_are_empty_for_npm_and_the_files_of_a_pnpm_state() -> std::io::Result<()> {
    let dir = tmp("timed-sources");
    let nm = dir.join("node_modules");
    std::fs::create_dir_all(dir.join("a"))?;
    std::fs::create_dir_all(&nm)?;
    assert_eq!(pnpm::testing::timed_sources(&pnpm::NPM, &nm), None, "no package-lock.json: no npm folder");
    std::fs::write(dir.join("package-lock.json"), "{}")?;
    assert_eq!(pnpm::testing::timed_sources(&pnpm::NPM, &nm), Some(Vec::new()), "npm compares the manifests by content");
    assert_eq!(pnpm::testing::timed_sources(&pnpm::NPM, &dir.join("other")), None, "only the folder next to the lockfile");
    let state = nm.join(".pnpm-workspace-state-v1.json");
    std::os::unix::fs::symlink(std::env::temp_dir(), dir.join("out"))?;
    let a = dir.join("a").display().to_string();
    std::fs::write(dir.join("a/signed"), "")?;
    let named = format!(r#"{{"projects":{{"{a}":{{}}}},"pnpmfiles":[],"validation":{{"files":{{"{a}/signed":{{}}}}}}}}"#);
    std::fs::write(&state, &named)?;
    // pnpm may read the folder next: an npm folder with a pnpm state compares any file.
    assert_eq!(pnpm::testing::timed_sources(&pnpm::NPM, &nm), None, "a pnpm state in an npm folder");
    std::fs::remove_file(dir.join("package-lock.json"))?;
    std::fs::write(dir.join("pnpm-lock.yaml"), "")?;
    std::fs::write(dir.join("a/PNPM-LOCK.Feature.YAML"), "")?;
    let files = pnpm::testing::timed_sources(&pnpm::PNPM, &nm).unwrap_or_default();
    // The conventional names in every project folder, and every file that `validation` names.
    for file in ["package.json", "a/package.yaml", "a/PNPM-LOCK.Feature.YAML", "a/signed", ".pnpmfile.cjs", "a/.pnpmfile.mjs"] {
        assert!(files.contains(&dir.join(file)), "{file} in {files:?}");
    }
    assert!(!files.contains(&dir.join("src/main.rs")));
    // A record that the tested pnpm does not write, of any shape, can only name more files; a digest or a folder names
    // none.
    std::fs::write(dir.join("a/extra"), "")?;
    let record =
        r#"{"projects":{},"pnpmfiles":[],"validation":{"newRecord":[{"x":"a/extra"}],"lockfile":"d41d8cd9","m":{".":"a"}}}"#;
    std::fs::write(&state, record)?;
    let files = pnpm::testing::timed_sources(&pnpm::PNPM, &nm).unwrap_or_default();
    assert!(files.contains(&dir.join("a/extra")) && !files.contains(&dir.join("a")), "{files:?}");
    // A string that names a path that cannot be looked up is listed: core then keeps every file from older times.
    std::fs::write(&state, r#"{"projects":{},"pnpmfiles":[],"validation":{"x":"locked/x"}}"#)?;
    std::fs::create_dir(dir.join("locked"))?;
    std::fs::set_permissions(dir.join("locked"), std::os::unix::fs::PermissionsExt::from_mode(0o000))?;
    let unreadable = pnpm::testing::timed_sources(&pnpm::PNPM, &nm).is_some_and(|files| files.contains(&dir.join("locked/x")));
    std::fs::set_permissions(dir.join("locked"), std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    assert!(unreadable, "a path below a folder that cannot be searched");
    // A state of pnpm before 12.15 (no `validation`) is below the floor of the reader's family.
    let tested = pnpm::testing::tested(&pnpm::PNPM);
    let cause = |text: &str| -> std::io::Result<Option<Cause>> {
        std::fs::write(&state, text)?;
        let permit = layr_adapter::gate(&pnpm::PNPM, layr_adapter::Op::Timed, &tested, &tested).map_err(|p| std::io::Error::other(p.detail))?;
        Ok(pnpm::Node(&pnpm::PNPM).timed(&permit, &nm).err().map(|p| p.cause))
    };
    assert_eq!(cause(r#"{"projects":{},"pnpmfiles":[]}"#)?, Some(Cause::GateUnqualified));
    assert_eq!(cause(r#"{"projects":{},"pnpmfiles":[],"validation":null}"#)?, Some(Cause::StateMalformed));
    for unresolved in [
        r#"{"projects":{},"validation":{}}"#,
        r#"{"projects":{},"pnpmfiles":["/hooks.cjs"],"validation":{}}"#,
        r#"{"projects":{},"pnpmfiles":[],"settings":{"patchedDependencies":{}},"validation":{}}"#,
        r#"{"pnpmfiles":[],"validation":{}}"#,
        r#"{"projects":{},"pnpmfiles":[],"newRecord":{},"validation":{}}"#,
        r#"{"projects":{},"pnpmfiles":[],"validation":[]}"#,
        r#"{"projects":{},"pnpmfiles":[],"validation":{"files":null}}"#,
        r#"{"projects":{},"pnpmfiles":[],"validation":{"files":["signed"]}}"#,
        r#"{"projects":{},"pnpmfiles":[],"settings":[],"validation":{}}"#,
        r#"{"projects":{},"pnpmfiles":[],"settings":null,"validation":{}}"#,
        r#"{"projects":{"/elsewhere":{}},"pnpmfiles":[],"validation":{}}"#,
        &format!(r#"{{"projects":{{"{}":{{}}}},"pnpmfiles":[],"validation":{{}}}}"#, dir.join("out").display()),
        "{",
    ] {
        std::fs::write(&state, unresolved)?;
        assert_eq!(pnpm::testing::timed_sources(&pnpm::PNPM, &nm), None, "{unresolved}");
    }
    std::fs::write(&state, &named)?;
    std::fs::write(dir.join("a/pnpm-loc\u{212a}.yaml"), "")?;
    assert_eq!(pnpm::testing::timed_sources(&pnpm::PNPM, &nm), None, "a name that is not ASCII can be a lockfile");
    std::fs::remove_file(dir.join("a/pnpm-loc\u{212a}.yaml"))?;
    for (file, setting) in [
        ("pnpm-workspace.yaml", "patchedDependencies:\n  a: p.patch\n"),
        ("package.yaml", "pnpm:\n  patchedDependencies:\n    a: p.patch\n"),
        ("package.json5", "{pnpm: {'patched\\Dependencies': {}}}"),
        (".npmrc", "lockfile-dir=..\n"),
        ("pnpm-workspace.yaml", "'patched${S:-Dependencies}': {}\n"),
        ("pnpm-workspace.yaml", "include:\n  ./deps.yaml: '*'\n"),
    ] {
        std::fs::write(dir.join(file), setting)?;
        assert_eq!(pnpm::testing::timed_sources(&pnpm::PNPM, &nm), None, "a patch or lockfile folder setting: {file}");
        std::fs::remove_file(dir.join(file))?;
    }
    std::fs::write(dir.join("package.json"), r#"{"scripts":{"a":"echo \"\\\\\" ${HOME}"}}"#)?;
    assert!(pnpm::testing::timed_sources(&pnpm::PNPM, &nm).is_some(), "a quote or a backslash escaped spells no setting");
    std::fs::remove_file(dir.join("package.json"))?;
    let fifo = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(dir.join(".npmrc").as_os_str()))?;
    // SAFETY: `fifo` is a NUL-terminated path that lives through the call.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert_eq!(pnpm::testing::timed_sources(&pnpm::PNPM, &nm), None, "a FIFO is read without waiting, and is no settings file");
    std::fs::remove_file(dir.join(".npmrc"))?;
    std::fs::write(nm.join(".pnpm-workspace-state.json"), "{}")?;
    assert_eq!(pnpm::testing::timed_sources(&pnpm::PNPM, &nm), None, "a state of pnpm before 10.13");
    std::fs::remove_file(nm.join(".pnpm-workspace-state.json"))?;
    std::fs::remove_file(&state)?;
    std::os::unix::fs::symlink("gone", &state)?;
    assert_eq!(pnpm::testing::timed_sources(&pnpm::PNPM, &nm), None, "a state that cannot be read");
    std::fs::remove_file(&state)?;
    std::fs::write(&state, &named)?;
    std::fs::write(dir.join("package-lock.json"), "{}")?;
    assert_eq!(pnpm::testing::timed_sources(&pnpm::NPM, &nm), None, "a pnpm folder is no npm folder");
    assert!(pnpm::testing::timed_sources(&pnpm::PNPM, &nm).is_some_and(|files| files.contains(&dir.join("pnpm-lock.yaml"))));
    std::fs::remove_file(&state)?;
    assert_eq!(pnpm::testing::timed_sources(&pnpm::PNPM, &nm), None, "pnpm without a state");
    std::fs::remove_dir_all(&dir)
}

/// The state that this pnpm writes (a private format, .github/workflows/canary.yml runs it on the floor, the latest and
/// the next pnpm): it names the workspace member, so its manifest gets the cache's time. `LAYR_TEST_PNPMS` (paths of
/// other pnpm executables, `:` between them) installs with each in turn on the same tree and requires each to be
/// admitted. The default executable can be refused if its version is outside the tested range.
#[test]
fn timed_sources_read_the_state_that_pnpm_writes() -> std::io::Result<()> {
    let dir = tmp("real-state");
    let workspace = std::fs::read_to_string(dir.join("pnpm-workspace.yaml")).unwrap();
    std::fs::write(dir.join("pnpm-workspace.yaml"), format!("{workspace}packages:\n  - member\n")).unwrap();
    std::fs::create_dir(dir.join("member")).unwrap();
    std::fs::write(dir.join("member/package.json"), r#"{"name":"member","version":"1.0.0"}"#).unwrap();
    tarball(&dir, "pkg-a", None);
    project(&dir, &["pkg-a"]);
    let others = std::env::var("LAYR_TEST_PNPMS").unwrap_or_default();
    let others = others.split(':').filter(|p| !p.is_empty()).map(|p| (p, true));
    for (program, must_admit) in std::iter::once(("pnpm", false)).chain(others) {
        let run = |args: &[&str]| LocalHost::prepare(program).args(args).current_dir(&dir).stdin(Stdio::null()).output();
        assert!(run(&["install", "--frozen-lockfile", "--offline", "--reporter=silent"])?.status.success(), "{program}");
        let version = layr_adapter::ToolVersion::of("pnpm", &String::from_utf8_lossy(&run(&["--version"])?.stdout));
        let tools = version.clone().map(|v| ("pnpm".to_owned(), v)).into_iter().collect();
        let files = pnpm::testing::timed_by(&pnpm::PNPM, &dir.join("node_modules"), &tools);
        if !must_admit && gate(&pnpm::PNPM, Op::Timed, &tools, &tools).is_err() {
            assert!(files.is_none(), "pnpm {version:?} is outside the tested range");
            continue;
        }
        let files = files.ok_or_else(|| std::io::Error::other(format!("pnpm {version:?} must admit its workspace state")))?;
        for file in ["package.json", "pnpm-lock.yaml", "member/package.json"] {
            assert!(files.contains(&dir.join(file)), "{version:?}: {file} in {files:?}");
        }
        // A pnpm that records the local tarballs (12.21) names them under `validation`: the tarball is listed.
        let state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("node_modules/.pnpm-workspace-state-v1.json"))?)?;
        if state["validation"].get("localDependencies").is_some() {
            assert!(files.contains(&dir.join("pkg-a-1.0.0.tgz")), "{version:?}: the tarball in {files:?}");
        }
    }
    std::fs::remove_dir_all(&dir)
}

/// The invariant of the timed list (docs/cache-overlays.md, section 26) against this pnpm: an ordinary install gives a
/// narrow list, and each kind of install input, changed with its old time put back, is in the list or makes the reader
/// keep every file from older times.
#[test]
fn every_install_input_is_timed_or_vetoed() -> std::io::Result<()> {
    let dir = tmp("invariant");
    let workspace = std::fs::read_to_string(dir.join("pnpm-workspace.yaml"))?;
    std::fs::write(dir.join("pnpm-workspace.yaml"), format!("{workspace}packages:\n  - member\n"))?;
    std::fs::create_dir(dir.join("member"))?;
    std::fs::write(dir.join("member/package.json"), r#"{"name":"member","version":"1.0.0"}"#)?;
    tarball(&dir, "pkg-a", None);
    project(&dir, &["pkg-a"]);
    let version = layr_adapter::ToolVersion::of("pnpm", &String::from_utf8_lossy(&pnpm(&dir, &["--version"]).stdout));
    let tools = version.map(|v| ("pnpm".to_owned(), v)).into_iter().collect();
    let timed = || pnpm::testing::timed_by(&pnpm::PNPM, &dir.join("node_modules"), &tools);
    if gate(&pnpm::PNPM, Op::Timed, &tools, &tools).is_err() {
        assert!(timed().is_none(), "an unsupported reader keeps every file from older times");
        return std::fs::remove_dir_all(&dir);
    }
    assert!(timed().is_some(), "an ordinary install gives a narrow list");
    let backdated = |file: &str, append: &str| -> std::io::Result<Option<Vec<PathBuf>>> {
        let path = dir.join(file);
        let old = path.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        let bytes = std::fs::read(&path).unwrap_or_default();
        std::fs::write(&path, [&bytes[..], append.as_bytes()].concat())?;
        std::fs::File::options().write(true).open(&path)?.set_modified(old)?;
        Ok(timed())
    };
    std::fs::create_dir(dir.join("patches"))?;
    std::fs::write(dir.join("patches/pkg-a.patch"), "")?;
    // The changed file, and the input that must be listed (a patch is one once a setting names it).
    for (file, append, input) in [
        ("package.json", " ", "package.json"),
        ("member/package.json", " ", "member/package.json"),
        ("pnpm-lock.yaml", "\n", "pnpm-lock.yaml"),
        ("pnpm-workspace.yaml", "\n", "pnpm-workspace.yaml"),
        ("member/pnpm-workspace.yaml", "\n", "member/pnpm-workspace.yaml"),
        (".pnpmfile.cjs", "module.exports = { hooks: {} };\n", ".pnpmfile.cjs"),
        ("member/.pnpmfile.mjs", "export const hooks = {};\n", "member/.pnpmfile.mjs"),
        ("pnpm-lock.feature.yaml", "\n", "pnpm-lock.feature.yaml"),
        ("pnpm-workspace.yaml", "patchedDependencies:\n  pkg-a: patches/pkg-a.patch\n", "patches/pkg-a.patch"),
    ] {
        let listed = backdated(file, append)?;
        assert!(listed.as_ref().is_none_or(|files| files.contains(&dir.join(input))), "{file}: {listed:?}");
    }
    // A local tarball that the state names (pnpm 12.21 on) is listed after a change too.
    let state = std::fs::read_to_string(dir.join("node_modules/.pnpm-workspace-state-v1.json"))?;
    if state.contains("pkg-a-1.0.0.tgz") {
        let listed = backdated("pkg-a-1.0.0.tgz", " ")?;
        assert!(listed.as_ref().is_none_or(|files| files.contains(&dir.join("pkg-a-1.0.0.tgz"))), "{listed:?}");
    }
    // pnpm itself after a pnpmfile: its state names the pnpmfile, and the reader keeps every file from older times.
    let installed = pnpm(&dir, &["install", "--offline", "--reporter=silent"]);
    assert!(!installed.status.success() || timed().is_none(), "after an install with a pnpmfile and a patch");
    std::fs::remove_dir_all(&dir)
}

/// Project settings that keep pnpm from writing the declared node_modules (`enableModulesDir: false`, another
/// `modulesDir`): the warm step and the repair still install the package that was missing there, and nowhere else.
#[test]
fn pnpm_installs_node_modules_whatever_the_project_settings_say() -> std::io::Result<()> {
    let dir = tmp("modules-dir");
    tarball(&dir, "pkg-a", None);
    project(&dir, &["pkg-a"]);
    let settings = std::fs::read_to_string(dir.join("pnpm-workspace.yaml"))?;
    std::fs::write(dir.join("pnpm-workspace.yaml"), format!("{settings}enableModulesDir: false\nmodulesDir: other\n"))?;
    let nm = dir.join("node_modules");
    for repair in [false, true] {
        std::fs::remove_dir_all(nm.join("pkg-a"))?;
        let outcome = if repair {
            pnpm::testing::repair_with(&pnpm::PNPM, &host(), &nm)
        } else {
            pnpm::testing::warm_with(&pnpm::PNPM, &host(), &nm)
        };
        assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
        assert!(nm.join("pkg-a/index.js").is_file(), "the package is installed (repair: {repair})");
        assert!(!dir.join("other").exists(), "nothing went elsewhere");
    }
    std::fs::remove_dir_all(dir)
}
