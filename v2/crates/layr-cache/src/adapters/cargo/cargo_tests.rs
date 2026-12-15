//! Cargo dep-info selection and per-unit invalidation on restore.
use crate::adapters::workspace_cache;
use crate::{CacheManager, MaterializeReport, PlatformKey};
use layr_core::{CommitOptions, Repo};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const DTRACE: &[u8] = b"provider RACCompoundDisposable {\n    probe added(char *, char *, long);\n    probe removed(char *, char *, long);\n};\n";
const H1: &str = "0123456789abcdef";
const H2: &str = "fedcba9876543210";

struct Project {
    repo: Repo,
    home: PathBuf,
    main: PathBuf,
}

impl Project {
    fn new(name: &str) -> Self {
        let home = std::env::temp_dir().join(format!("layr-cargo-depinfo-{name}-{}", rand::random::<u64>()));
        let repo = Repo::init(&home, "demo").unwrap();
        let main = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        Self { repo, home, main }
    }

    fn write(&self, path: &str, data: &[u8]) {
        let path = self.main.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn commit(&self, message: &str) -> String {
        self.repo.commit("main", CommitOptions { message: message.into(), ..Default::default() }).unwrap()[0].oid.clone()
    }

    fn save(&self, commit: &str) {
        let platform = PlatformKey::for_adapter("cargo");
        CacheManager::save_cache(&self.repo, commit, "target", &self.main.join("target"), "cargo", &platform).unwrap();
    }

    // Fork a line at a later commit and restore the cache from its ancestor, as `layr fork` does.
    fn fork(&self, name: &str) -> (MaterializeReport, PathBuf) {
        self.write("README.md", name.as_bytes());
        let commit = self.commit(name);
        let line = PathBuf::from(self.repo.line_new(name, Some(&commit), None).unwrap().path);
        let platform = PlatformKey::for_adapter("cargo");
        let decl = workspace_cache(None);
        let rep = CacheManager::materialize_into_line_with_platform(&self.repo, name, "target", &decl, &commit, &platform)
            .unwrap();
        (rep, line.join("target"))
    }

    fn prefix(&self) -> String {
        self.main.display().to_string()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

// Commit the sources, then add one compile unit and one build-script run unit in
// each Cargo layout. Returns the commit to store the cache under.
fn units(project: &Project) -> String {
    let p = project.prefix();
    let dep_info = |out: &str| format!("{out}: {p}/src/lib.rs\n\n{p}/src/lib.rs:\n");
    project.write("Cargo.toml", b"[package]\nname = \"app\"\nversion = \"0.1.0\"\n");
    project.write("src/lib.rs", b"pub fn f() {}\n");
    let commit = project.commit("sources");
    // Classic layout.
    project.write(&format!("target/debug/deps/app-{H1}.d"), dep_info(&format!("{p}/target/debug/deps/libapp-{H1}.rlib")).as_bytes());
    project.write(&format!("target/debug/.fingerprint/app-{H1}/lib-app.json"), b"{}");
    project.write(&format!("target/debug/build/app-{H2}/output"), b"cargo:rerun-if-changed=build.rs\n");
    // Cargo 1.100 layout.
    let unit = format!("target/release/build/app/{H1}");
    project.write(&format!("{unit}/out/app-{H1}.d"), dep_info(&format!("{p}/{unit}/out/libapp-{H1}.rlib")).as_bytes());
    project.write(&format!("{unit}/fingerprint/lib-app.json"), b"{}");
    let run = format!("target/release/build/app/{H2}");
    project.write(&format!("{run}/run/root-output"), format!("{p}/{run}/out").as_bytes());
    project.write(&format!("{run}/fingerprint/run-build-script-build-script-build.json"), b"{}");
    commit
}

const SCRIPT_OUTPUTS: [&str; 2] = [
    "target/debug/build/app-fedcba9876543210/out",
    "target/release/build/app/fedcba9876543210/out",
];

#[test]
fn build_script_out_dir_files_restore_warm() {
    let project = Project::new("dtrace");
    let commit = units(&project);
    for out in SCRIPT_OUTPUTS {
        project.write(&format!("{out}/x.d"), DTRACE);
        project.write(&format!("{out}/squirrel-mac-port/reactiveobjc/ReactiveObjC/RACCompoundDisposableProvider.d"), DTRACE);
    }
    project.save(&commit);

    let (rep, target) = project.fork("agent");
    assert!(rep.warm_hit && !rep.cold_fallback, "{:?}", rep.diagnostic);
    assert_eq!(rep.diagnostic, None);
    for out in SCRIPT_OUTPUTS {
        let out = target.join(out.strip_prefix("target/").unwrap());
        assert_eq!(fs::read(out.join("x.d")).unwrap(), DTRACE);
        assert_eq!(fs::read(out.join("squirrel-mac-port/reactiveobjc/ReactiveObjC/RACCompoundDisposableProvider.d")).unwrap(), DTRACE);
    }
    // Cargo's own metadata is still relocated.
    let line = target.parent().unwrap().display().to_string();
    for path in [format!("debug/deps/app-{H1}.d"), format!("release/build/app/{H1}/out/app-{H1}.d")] {
        let text = fs::read_to_string(target.join(path)).unwrap();
        assert!(text.contains(&line) && !text.contains(&project.prefix()), "{text}");
    }
}

#[test]
fn make_depfiles_under_out_stay_byte_identical() {
    let project = Project::new("make");
    let commit = units(&project);
    let p = project.prefix();
    let make = format!("{p}/target/obj/a.o: {p}/vendor/a.c \\\n  {p}/vendor/a.h\n");
    for out in SCRIPT_OUTPUTS {
        project.write(&format!("{out}/a.d"), make.as_bytes());
        project.write(&format!("{out}/build/CMakeFiles/a.dir/a.c.o.d"), make.as_bytes());
    }
    project.save(&commit);

    let (rep, target) = project.fork("agent");
    assert!(rep.warm_hit, "{:?}", rep.diagnostic);
    assert_eq!(rep.diagnostic, None);
    for out in SCRIPT_OUTPUTS {
        let out = target.join(out.strip_prefix("target/").unwrap());
        assert_eq!(fs::read_to_string(out.join("a.d")).unwrap(), make);
        assert_eq!(fs::read_to_string(out.join("build/CMakeFiles/a.dir/a.c.o.d")).unwrap(), make);
    }
}

#[test]
fn broken_dep_info_invalidates_only_its_unit() {
    let project = Project::new("broken");
    let commit = units(&project);
    // A second compile unit in each layout with a dep-info file that is not dep-info.
    let bad = "badbadbadbadbad0";
    project.write(&format!("target/debug/deps/libbroken-{bad}.d"), b"no separator here\n");
    project.write(&format!("target/debug/.fingerprint/broken-{bad}/lib-broken.json"), b"{}");
    let unit = format!("target/release/build/broken/{bad}");
    project.write(&format!("{unit}/out/broken-{bad}.d"), b"\0binary");
    project.write(&format!("{unit}/fingerprint/lib-broken.json"), b"{}");
    // No unit owns this one, so it stays as it is.
    project.write("target/debug/libbroken.d", b"still no separator\n");
    project.save(&commit);

    let (rep, target) = project.fork("agent");
    assert!(rep.warm_hit && !rep.cold_fallback, "{:?}", rep.diagnostic);
    let diagnostic = rep.diagnostic.unwrap();
    assert!(diagnostic.contains(&format!("invalidated cargo unit debug/.fingerprint/broken-{bad}: corrupted Cargo dep-info (missing ':' separator) in debug/deps/libbroken-{bad}.d")), "{diagnostic}");
    assert!(diagnostic.contains(&format!("invalidated cargo unit release/build/broken/{bad}/fingerprint: corrupted Cargo dep-info (NUL byte)")), "{diagnostic}");
    assert!(diagnostic.contains("left debug/libbroken.d unchanged"), "{diagnostic}");
    assert!(!target.join(format!("debug/.fingerprint/broken-{bad}")).exists());
    assert!(!target.join(format!("release/build/broken/{bad}/fingerprint")).exists());
    assert!(target.join(format!("release/build/broken/{bad}/out/broken-{bad}.d")).is_file());
    // Every other unit is kept.
    for kept in [
        format!("debug/.fingerprint/app-{H1}/lib-app.json"),
        format!("release/build/app/{H1}/fingerprint/lib-app.json"),
        format!("release/build/app/{H2}/fingerprint/run-build-script-build-script-build.json"),
        format!("debug/deps/app-{H1}.d"),
    ] {
        assert!(target.join(&kept).is_file(), "{kept}");
    }
    assert_eq!(fs::read(target.join("debug/libbroken.d")).unwrap(), b"still no separator\n");
}

// Real Cargo, as in the report: a build script writes a DTrace file to OUT_DIR.
#[test]
fn real_build_script_dtrace_file_restores_warm() {
    let project = Project::new("real");
    project.write("Cargo.toml", b"[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    project.write("src/lib.rs", b"pub fn f() -> u32 { 42 }\n");
    project.write("build.rs", br#"fn main() {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(out.join("x.d"), "provider p { probe a(); };\n").unwrap();
    std::fs::create_dir_all(out.join("obj")).unwrap();
    std::fs::write(out.join("obj/a.d"), format!("obj/a.o: {}/a.c\n", out.display())).unwrap();
    println!("cargo:rerun-if-changed=build.rs");
}"#);
    let build = |dir: &Path| {
        let out = Command::new("cargo")
            .args(["build", "--offline", "--message-format=json"])
            .env("CARGO_TARGET_DIR", dir.join("target")).env("RUSTC_WRAPPER", "").env("CARGO_BUILD_RUSTC_WRAPPER", "")
            .current_dir(dir).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).lines().filter(|line| {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            v["reason"] == "compiler-artifact" && v["fresh"] == false
        }).count()
    };
    let commit = project.commit("sources");
    let cold = build(&project.main);
    let script_files = |target: &Path| -> Vec<(PathBuf, Vec<u8>)> {
        let mut found = Vec::new();
        let mut stack = vec![target.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.ends_with("x.d") || path.ends_with("obj/a.d") {
                    found.push((path.strip_prefix(target).unwrap().to_path_buf(), fs::read(&path).unwrap()));
                }
            }
        }
        found.sort();
        found
    };
    let before = script_files(&project.main.join("target"));
    assert_eq!(before.len(), 2, "{before:?}");
    project.save(&commit);

    let (rep, target) = project.fork("agent");
    assert!(rep.warm_hit && !rep.cold_fallback, "{:?}", rep.diagnostic);
    assert_eq!(rep.diagnostic, None);
    assert_eq!(script_files(&target), before);
    let warm = build(target.parent().unwrap());
    assert!(warm < cold, "warm {warm}, cold {cold}");
}
