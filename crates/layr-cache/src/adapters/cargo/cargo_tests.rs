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
        CacheManager::save_seed(&self.repo, commit, "target", &self.main.join("target"), "cargo", &platform).unwrap();
    }

    // Fork a line at a later commit and restore the cache from its ancestor, as `layr fork` does.
    fn fork(&self, name: &str) -> (MaterializeReport, PathBuf) { self.fork_with(name, |_| {}) }

    // `checkout` changes the line's workspace before the restore.
    fn fork_with(&self, name: &str, checkout: impl FnOnce(&Path)) -> (MaterializeReport, PathBuf) {
        self.write("README.md", name.as_bytes());
        let commit = self.commit(name);
        let line = PathBuf::from(self.repo.line_new(name, Some(&commit), None).unwrap().path);
        checkout(&line);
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

fn cargo(dir: &Path, cmd: &str) -> String {
    let out = Command::new("cargo").args([cmd, "--offline", "-q"])
        .env("CARGO_TARGET_DIR", dir.join("target")).env("RUSTC_WRAPPER", "").env("CARGO_BUILD_RUSTC_WRAPPER", "")
        .current_dir(dir).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

// Real Cargo: a file deleted since the build changes the directory a build script watches
// (`rerun-if-changed=watched`). The restore marks that directory changed, also where the checkout
// keeps an old directory time, so the script runs again.
#[test]
fn real_restore_reruns_a_build_script_watching_a_directory_with_a_deleted_file() {
    let project = Project::new("watched");
    project.write("Cargo.toml", b"[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    project.write("src/main.rs", br#"fn main() { print!("{}", env!("DATA")); }"#);
    project.write("build.rs", br#"fn main() {
        println!("cargo:rerun-if-changed=watched");
        println!("cargo:rustc-env=DATA={}", std::path::Path::new("watched/a").exists());
    }"#);
    project.write("watched/a", b"a");
    project.write("watched/b", b"b");
    let commit = project.commit("A");
    assert_eq!(cargo(&project.main, "run"), "true");
    project.save(&commit);

    fs::remove_file(project.main.join("watched/a")).unwrap();
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    let (rep, target) = project.fork_with("agent", |line| fs::File::open(line.join("watched")).unwrap().set_modified(old).unwrap());
    assert!(rep.warm_hit && !rep.cold_fallback, "{:?}", rep.diagnostic);
    assert_eq!(cargo(target.parent().unwrap(), "run"), "false");
}

// Real Cargo: a restore keeps every target time, so Cargo compares as it did at the build, and
// a source changed since then is newer than every output, so the binary is rebuilt.
#[test]
fn real_restore_keeps_target_times_and_rebuilds_a_changed_source() {
    let project = Project::new("times");
    project.write("Cargo.toml", b"[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    project.write("src/main.rs", br#"fn main() { print!("A"); }"#);
    let commit = project.commit("A");
    assert_eq!(cargo(&project.main, "run"), "A");
    cargo(&project.main, "check");
    let times = |target: &Path| -> Vec<(PathBuf, std::time::SystemTime)> {
        let mut found = Vec::new();
        let mut stack = vec![target.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let (path, meta) = { let e = entry.unwrap(); (e.path(), e.metadata().unwrap()) };
                if meta.is_dir() { stack.push(path); } else if !path.ends_with(crate::CACHE_META_FILE) {
                    found.push((path.strip_prefix(target).unwrap().to_path_buf(), meta.modified().unwrap()));
                }
            }
        }
        found.sort();
        found
    };
    let saved = times(&project.main.join("target"));
    project.save(&commit);

    project.write("src/main.rs", br#"fn main() { print!("B"); }"#);
    let (rep, target) = project.fork("agent");
    assert!(rep.warm_hit && !rep.cold_fallback, "{:?}", rep.diagnostic);
    assert_eq!(times(&target), saved, "every target file keeps its time");
    assert_eq!(cargo(target.parent().unwrap(), "run"), "B");
}

#[cfg(unix)]
#[test]
fn verify_unbumpable_cargo_binary_dep_rerun_manifest_and_ninja_edges() {
    use crate::adapters::{CargoAdapter, NinjaAdapter, CacheAdapter, RelocateContext};
    let tmp = std::env::temp_dir().join(format!("layr-verify-unbump-{}", rand::random::<u64>()));
    let (old_ws, new_ws, cache, ncache) = (tmp.join("old"), tmp.join("new"), tmp.join("target"), tmp.join("out"));
    fs::create_dir_all(new_ws.join("crates/app/assets")).unwrap();
    fs::create_dir_all(new_ws.join("crates/chain/data")).unwrap();
    fs::create_dir_all(new_ws.join("ninc")).unwrap();
    let ext = tmp.join("ext.txt");
    fs::write(&ext, b"ext").unwrap();
    std::os::unix::fs::symlink(&ext, new_ws.join("crates/chain/data/b.txt")).unwrap();
    std::os::unix::fs::symlink("b.txt", new_ws.join("crates/chain/data/a.txt")).unwrap();
    std::os::unix::fs::symlink(&ext, new_ws.join("ninc/c2.h")).unwrap();
    std::os::unix::fs::symlink("c2.h", new_ws.join("ninc/chain.h")).unwrap();

    // Build a Cargo binary dep-info v1 with checksum + kind=1 absolute old_ws path + kind=0 package path.
    let mut bin = Vec::new();
    let push_str = |v: &mut Vec<u8>, s: &str| { v.extend_from_slice(&(s.len() as u32).to_le_bytes()); v.extend_from_slice(s.as_bytes()); };
    bin.extend_from_slice(&1u32.to_le_bytes()); bin.extend_from_slice(b"\xff\x01");
    bin.extend_from_slice(&2u32.to_le_bytes());
    bin.push(1); push_str(&mut bin, &format!("{}/crates/chain/src/../data/a.txt", old_ws.display()));
    bin.push(1); bin.extend_from_slice(&42u64.to_le_bytes()); push_str(&mut bin, "deadbeef");
    bin.push(0); push_str(&mut bin, "src/lib.rs"); bin.push(0);
    bin.extend_from_slice(&0u32.to_le_bytes());

    let (u_bin, u_rerun, u_clean) = (
        cache.join(format!("debug/.fingerprint/chain-{H1}")),
        cache.join(format!("debug/.fingerprint/app-{H2}")),
        cache.join("debug/.fingerprint/clean-1111111111111111"),
    );
    for u in [&u_bin, &u_rerun, &u_clean] { fs::create_dir_all(u).unwrap(); }
    fs::write(u_bin.join("dep-lib-chain"), &bin).unwrap();
    fs::write(u_rerun.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["assets"]}}]}"#).unwrap();
    fs::write(u_clean.join("lib-clean.json"), r#"{"local":[{"Precalculated":"0.6.2"}]}"#).unwrap();
    let ctx = RelocateContext { old_root: Some(old_ws.clone()), new_root: new_ws.clone(), cache_dir: cache.clone(), cache_rel_path: "target".into(), baseline_mtime: 100, origin: None };

    // 1. Relocate rewrites kind=1 absolute old_ws path in binary dep-* while preserving checksum & format.
    CargoAdapter.relocate(&ctx).unwrap();
    let relocated = fs::read(u_bin.join("dep-lib-chain")).unwrap();
    assert!(relocated.windows(new_ws.to_string_lossy().len()).any(|w| w == new_ws.to_string_lossy().as_bytes()));
    assert!(!relocated.windows(old_ws.to_string_lossy().len()).any(|w| w == old_ws.to_string_lossy().as_bytes()));

    // 2. Unrelated symlink & sibling crate under shared `crates/` stay intact; `.cargo` fails closed;
    // chained symlink, direct retarget (`bumped_links`), and subdir `RerunIfChanged` invalidate only their units.
    fs::write(u_clean.join("dep-lib-clean"), {
        let mut d = Vec::new();
        d.extend_from_slice(&1u32.to_le_bytes()); d.extend_from_slice(b"\xff\x01");
        d.extend_from_slice(&1u32.to_le_bytes()); d.push(2); push_str(&mut d, "crates/unrelated/src/lib.rs"); d.push(0);
        d.extend_from_slice(&0u32.to_le_bytes()); d
    }).unwrap();
    assert!(CargoAdapter.verify_unbumpable(&ctx, &["ui/unrelated.js".into()], &[]).unwrap().is_empty());
    assert!(CargoAdapter.verify_unbumpable(&ctx, &[".cargo".into()], &[]).is_err());
    let w = CargoAdapter.verify_unbumpable(&ctx, &["crates/app/assets/link".into()], &["crates/chain/data/b.txt".into()]).unwrap();
    assert_eq!(w.len(), 2, "{w:?}");
    assert!(w.iter().any(|w| w.contains("(retargeted link 'crates/chain/data/b.txt')")), "{w:?}");
    assert!(w.iter().any(|w| w.contains("(unbumpable input 'crates/app/assets/link')")), "{w:?}");
    assert!(!u_bin.exists() && !u_rerun.exists() && u_clean.exists());

    // 3. Ninja: unrelated stays warm; mid-token `$` continuation, `|` without spaces, arbitrary `subninja` extension,
    // exact root symlink target, chained symlink, retained `.d`, and `.siso_fs_state` fail closed.
    fs::create_dir_all(ncache.join("obj")).unwrap();
    std::os::unix::fs::symlink(&new_ws, new_ws.join("ws_root_alias")).unwrap();
    fs::write(ncache.join("build.ninja"), "build note.txt: copy ../nd$\n    ata/n.txt|../ws_root_alias/hdr.h\nsubninja obj/edges.inc\n").unwrap();
    fs::write(ncache.join("obj/edges.inc"), "build o.o: cc ../ninc/chain.h\n").unwrap();
    fs::write(ncache.join("o.o.d"), "o.o: ../inc/h.h\n").unwrap();
    let nctx = RelocateContext { old_root: None, new_root: new_ws.clone(), cache_dir: ncache.clone(), cache_rel_path: "out".into(), baseline_mtime: 100, origin: None };
    assert!(NinjaAdapter.verify_unbumpable(&nctx, &["ui/unrelated.js".into()], &[]).unwrap().is_empty());
    for hit in ["ndata/n.txt", "hdr.h", "ninc/c2.h", "inc/h.h"] {
        assert!(NinjaAdapter.verify_unbumpable(&nctx, &[hit.into()], &[]).is_err(), "ninja missed {hit}");
    }
    fs::write(ncache.join(".siso_fs_state"), b"siso").unwrap();
    assert!(NinjaAdapter.verify_unbumpable(&nctx, &["ui/unrelated.js".into()], &[]).is_err());
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn verify_unbumpable_collapses_many_units_into_compact_summary() {
    use super::{CacheAdapter, CargoAdapter, RelocateContext};
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-compact-warn-{}", rand::random::<u64>())));
    let ws = root.0.join("ws");
    let cache = root.0.join("cache");
    fs::create_dir_all(ws.join("shared")).unwrap();
    fs::write(ws.join("shared/active.txt"), "v1").unwrap();

    for i in 0..12 {
        let hash = format!("{i:016x}");
        let fp = cache.join(format!("debug/.fingerprint/pkg{i}-{hash}"));
        fs::create_dir_all(&fp).unwrap();
        fs::create_dir_all(cache.join("debug/deps")).unwrap();
        fs::write(
            cache.join(format!("debug/deps/libpkg{i}-{hash}.d")),
            format!("libpkg{i}.rlib: {}/shared/active.txt\n", ws.display()),
        ).unwrap();
    }
    let ctx = RelocateContext {
        old_root: None, new_root: ws.clone(), cache_dir: cache.clone(),
        cache_rel_path: "target".into(), baseline_mtime: 100, origin: None,
    };
    let warnings = CargoAdapter.verify_unbumpable(&ctx, &["shared/active.txt".into()], &[]).unwrap();
    assert_eq!(warnings, vec!["invalidated 12 units (unbumpable input 'shared/active.txt')"]);

    let mut inputs = Vec::new();
    for i in 0..5 {
        let hash = format!("aa{i:014x}");
        let rel = format!("shared/in_{i}.txt");
        fs::write(ws.join(&rel), "x").unwrap();
        fs::create_dir_all(cache.join(format!("debug/.fingerprint/m{i}-{hash}"))).unwrap();
        fs::write(
            cache.join(format!("debug/deps/libm{i}-{hash}.d")),
            format!("libm{i}.rlib: {}/{rel}\n", ws.display()),
        ).unwrap();
        inputs.push(rel);
    }
    let w2 = CargoAdapter.verify_unbumpable(&ctx, &inputs, &[]).unwrap();
    assert_eq!(w2.len(), 1, "{w2:?}");
    assert!(w2[0].starts_with("invalidated 5 units (unbumpable input '") && w2[0].ends_with(", +2 more)"), "{w2:?}");
}

#[cfg(unix)]
#[test]
fn verify_unbumpable_scopes_precalculated_and_rerun_dot_to_package_dir() {
    use super::{CacheAdapter, CargoAdapter, RelocateContext};
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-scope-{}", rand::random::<u64>())));
    let (ws, cache, ext) = (root.0.join("ws"), root.0.join("target"), root.0.join("ext_git"));
    fs::create_dir_all(ws.join("crates/alpha/src")).unwrap();
    fs::create_dir_all(ws.join("crates/beta/src")).unwrap();
    fs::create_dir_all(ws.join("crates/common")).unwrap();
    fs::create_dir_all(ws.join("crates/pkg/src")).unwrap();
    fs::create_dir_all(ws.join("shared")).unwrap();
    fs::create_dir_all(ext.join("src")).unwrap();
    fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
    fs::write(ws.join("crates/alpha/Cargo.toml"), "[package]\nname = \"alpha\"\n").unwrap();
    fs::write(ws.join("crates/beta/Cargo.toml"), "[package]\nname = \"beta\"\n").unwrap();
    fs::write(ws.join("crates/common/Cargo.toml"), "[package]\nname = \"common\"\n").unwrap();
    fs::write(ws.join("crates/pkg/Cargo.toml"), "[package]\nname = \"some-pkg\"\n").unwrap();
    fs::write(ext.join("Cargo.toml"), "[package]\nname = \"ext_git\"\n").unwrap();
    fs::write(ws.join("shared/target.txt"), "v1").unwrap();
    std::os::unix::fs::symlink("target.txt", ws.join("shared/link")).unwrap();

    let (u_alpha, u_beta, u_ext, u_shared_build) = (
        cache.join(format!("debug/.fingerprint/alpha-{H1}")),
        cache.join(format!("debug/.fingerprint/beta-{H2}")),
        cache.join("debug/.fingerprint/ext_git-3333333333333333"),
        cache.join("debug/.fingerprint/some-pkg-4444444444444444"),
    );
    for u in [&u_alpha, &u_beta, &u_ext, &u_shared_build] { fs::create_dir_all(u).unwrap(); }
    fs::create_dir_all(cache.join("debug/deps")).unwrap();
    fs::create_dir_all(cache.join("debug/build/some-pkg-4444444444444444")).unwrap();
    fs::write(cache.join(format!("debug/deps/libalpha-{H1}.d")), format!("libalpha.rlib: {}/crates/alpha/src/lib.rs\n", ws.display())).unwrap();
    fs::write(cache.join(format!("debug/deps/libbeta-{H2}.d")), format!("libbeta.rlib: {}/crates/beta/src/lib.rs\n", ws.display())).unwrap();
    // External dep with OUT_DIR generated file + comment line: must still resolve strictly to ext_git (not workspace).
    fs::write(
        cache.join("debug/deps/libext_git-3333333333333333.d"),
        format!("# env-dep:VALUE=OLD\nlibext_git.rlib: {}/src/lib.rs {}/debug/build/ext_git-3333333333333333/out/gen.rs\n", ext.display(), cache.display()),
    ).unwrap();
    // Shared build script in `common` + renamed binary `different-bin` sharing hash 4444... with `some-pkg`.
    fs::write(
        cache.join("debug/build/some-pkg-4444444444444444/build-script-build.d"),
        format!("build: {}/crates/pkg/../common/script.rs\n", ws.display()),
    ).unwrap();
    fs::write(
        cache.join("debug/deps/different_bin-4444444444444444.d"),
        format!("different_bin: {}/crates/pkg/src/main.rs\n", ws.display()),
    ).unwrap();
    fs::write(u_alpha.join("run-build-script-b.json"), r#"{"local":[{"Precalculated":"1700000000.0s (src/lib.rs)"}]}"#).unwrap();
    fs::write(u_beta.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    fs::write(u_ext.join("run-build-script-b.json"), r#"{"local":[{"Precalculated":"1700000000.0s (build.rs)"},{"RerunIfChanged":{"paths":["build.rs"]}}]}"#).unwrap();
    fs::write(u_shared_build.join("run-build-script-b.json"), r#"{"local":[{"Precalculated":"1700000000.0s (src/main.rs)"}]}"#).unwrap();

    let ctx = RelocateContext {
        old_root: None, new_root: ws.clone(), cache_dir: cache.clone(),
        cache_rel_path: "target".into(), baseline_mtime: 100, origin: None,
    };

    // 1. Unrelated retargeted JS symlink outside every Rust package must invalidate 0 units.
    let w0 = CargoAdapter.verify_unbumpable(&ctx, &[], &["ports/etcher/port/ui/attar-host/native-sink.js".into()]).unwrap();
    assert!(w0.is_empty(), "unrelated symlink must not invalidate proven-scope units: {w0:?}");
    assert!(u_alpha.exists() && u_beta.exists() && u_ext.exists() && u_shared_build.exists());

    // 2. Shared build script crate `some-pkg` (proven via hash -> crates/pkg, NOT crates/common) invalidates on crates/pkg/link.
    let w_pkg = CargoAdapter.verify_unbumpable(&ctx, &["crates/pkg/link".into()], &[]).unwrap();
    assert_eq!(w_pkg, vec!["invalidated 1 unit (unbumpable input 'crates/pkg/link')"]);
    assert!(!u_shared_build.exists() && u_alpha.exists() && u_beta.exists() && u_ext.exists());

    // 3. Unchanged symlink inside `crates/alpha` pointing to changed workspace `shared/link` MUST invalidate alpha (and not beta/ext).
    std::os::unix::fs::symlink("../../shared/link", ws.join("crates/alpha/shared")).unwrap();
    let w_alias = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
    assert_eq!(w_alias, vec!["invalidated 1 unit (unbumpable input 'shared/link')"]);
    assert!(!u_alpha.exists() && u_beta.exists() && u_ext.exists());

    // 4. External crate symlink pointing back into workspace (`ext/shared -> ../ws/shared`) MUST invalidate ext_git.
    std::os::unix::fs::symlink(ws.join("shared"), ext.join("shared")).unwrap();
    fs::write(u_ext.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["shared/link"]}}]}"#).unwrap();
    let w_ext = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
    assert_eq!(w_ext, vec!["invalidated 1 unit (unbumpable input 'shared/link')"]);
    assert!(!u_ext.exists() && u_beta.exists());

    // 5. Retargeted link inside crates/beta invalidates ONLY beta.
    let w_beta = CargoAdapter.verify_unbumpable(&ctx, &[], &["crates/beta/link.js".into()]).unwrap();
    assert_eq!(w_beta, vec!["invalidated 1 unit (retargeted link 'crates/beta/link.js')"]);
    assert!(!u_beta.exists());

    // 6. Root package (`PkgRoot::Workspace("")`) watching `src/lib.rs` must stay warm on unrelated
    // symlink changes, while `Precalculated` (`.`) on the root package invalidates as expected.
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("Cargo.toml"), "[package]\nname = \"root_pkg\"\n[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
    let u_root = cache.join("debug/.fingerprint/root_pkg-5555555555555555");
    fs::create_dir_all(&u_root).unwrap();
    fs::write(cache.join("debug/deps/libroot_pkg-5555555555555555.d"), format!("libroot_pkg.rlib: {}/src/lib.rs\n", ws.display())).unwrap();
    fs::write(u_root.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["src/lib.rs"]}}]}"#).unwrap();
    assert!(CargoAdapter.verify_unbumpable(&ctx, &[], &["ports/etcher/native-sink.js".into()]).unwrap().is_empty());
    assert!(u_root.exists());
    fs::write(u_root.join("run-build-script-b.json"), r#"{"local":[{"Precalculated":"1700000000.0s (src/lib.rs)"}]}"#).unwrap();
    assert_eq!(CargoAdapter.verify_unbumpable(&ctx, &[], &["ports/etcher/native-sink.js".into()]).unwrap().len(), 1);
    assert!(!u_root.exists());

    // 7. Distinct Cargo package names `dup-pkg` vs `dup_pkg` must NOT collide on `-`/`_` normalization:
    // if `dup-pkg` has shared sources inside `dup_pkg/`, its root remains unknown and fails closed.
    fs::create_dir_all(ws.join("crates/dup_a")).unwrap();
    fs::create_dir_all(ws.join("crates/dup_b/src")).unwrap();
    fs::write(ws.join("crates/dup_a/Cargo.toml"), "[package]\nname = \"dup-pkg\"\n").unwrap();
    fs::write(ws.join("crates/dup_b/Cargo.toml"), "[package]\nname = \"dup_pkg\"\n").unwrap();
    std::os::unix::fs::symlink("../../shared/link", ws.join("crates/dup_a/link")).unwrap();
    let u_dup_pre = cache.join("debug/.fingerprint/dup-pkg-6666666666666666");
    let u_dup_dot = cache.join("debug/.fingerprint/dup-pkg-7777777777777777");
    fs::create_dir_all(&u_dup_pre).unwrap();
    fs::create_dir_all(&u_dup_dot).unwrap();
    fs::create_dir_all(cache.join("debug/build/dup-pkg-6666666666666666")).unwrap();
    fs::write(cache.join("debug/build/dup-pkg-6666666666666666/build-script-build.d"), format!("b: {}/crates/dup_b/src/build.rs\n", ws.display())).unwrap();
    fs::write(cache.join("debug/deps/demo-6666666666666666.d"), format!("demo: {}/crates/dup_b/src/main.rs\n", ws.display())).unwrap();
    fs::write(u_dup_pre.join("run-build-script-b.json"), r#"{"local":[{"Precalculated":"1700000000.0s (src/main.rs)"}]}"#).unwrap();
    fs::write(u_dup_dot.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_dup = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_dup.is_empty() && !u_dup_pre.exists() && !u_dup_dot.exists(), "colliding `-`/`_` package must fail closed: {w_dup:?}");

    // 8. Nested member precise file watch (`src/lib.rs` and BinDepKind::Package) must NOT falsely
    // invalidate on unrelated sibling changes inside the same package (`crates/prec/images/pic`).
    fs::create_dir_all(ws.join("crates/prec/src")).unwrap();
    fs::create_dir_all(ws.join("crates/prec/images")).unwrap();
    fs::write(ws.join("crates/prec/Cargo.toml"), "[package]\nname = \"prec\"\n").unwrap();
    fs::write(ws.join("crates/prec/src/lib.rs"), "").unwrap();
    let u_prec = cache.join("debug/.fingerprint/prec-8888888888888888");
    fs::create_dir_all(&u_prec).unwrap();
    fs::write(cache.join("debug/deps/libprec-8888888888888888.d"), format!("libprec.rlib: {}/crates/prec/src/lib.rs\n", ws.display())).unwrap();
    fs::write(u_prec.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["src/lib.rs"]}}]}"#).unwrap();
    fs::write(u_prec.join("dep-lib-prec"), {
        let mut d = Vec::new();
        d.extend_from_slice(&1u32.to_le_bytes()); d.extend_from_slice(b"\xff\x01");
        d.extend_from_slice(&1u32.to_le_bytes()); d.push(0); // BinDepKind::Package
        d.extend_from_slice(&(10u32).to_le_bytes()); d.extend_from_slice(b"src/lib.rs"); d.push(0);
        d.extend_from_slice(&0u32.to_le_bytes()); d
    }).unwrap();
    assert!(CargoAdapter.verify_unbumpable(&ctx, &["crates/prec/images/pic".into()], &[]).unwrap().is_empty());
    assert!(u_prec.exists(), "precise file watch must not invalidate on unrelated sibling in same package");

    // 9. Managed Layr cache symlink (`ws/target -> cache`) must be skipped (not walked as package content)
    // and converging symlink DAG must visit each directory once (linear work, not exponential).
    std::os::unix::fs::symlink(&cache, ws.join("target")).unwrap();
    let dag = root.0.join("dag");
    for i in 0..=16 { fs::create_dir_all(dag.join(format!("l{i}"))).unwrap(); }
    for i in 0..16 {
        let next = dag.join(format!("l{}", i + 1));
        std::os::unix::fs::symlink(&next, dag.join(format!("l{i}/a"))).unwrap();
        std::os::unix::fs::symlink(&next, dag.join(format!("l{i}/b"))).unwrap();
    }
    let canon_ws = fs::canonicalize(&ws).unwrap();
    let canon_cache = fs::canonicalize(&cache).unwrap();
    let unb = vec!["unrelated/x".to_owned()];
    let wctx = super::watch::WatchCtx {
        root: &ws, canon_root: Some(&canon_ws), canon_cache: Some(&canon_cache),
        ws_cache: ws.join("target"), canon_ws_cache: Some(canon_ws.join("target")),
        new_prefix: &ws.to_string_lossy(), old_prefix: None,
        new_norm: ws.to_string_lossy().replace('\\', "/"), old_norm: None, ws_rel: None, unbumpable: &unb,
    };
    let mut dir_cache = std::collections::HashMap::new();
    let mut state = super::watch::WalkState { dir_cache: &mut dir_cache, visited: std::collections::HashSet::new(), budget: 0 };
    let canon_dag = fs::canonicalize(dag.join("l0")).unwrap();
    assert_eq!(super::watch::trace_path_to_workspace(&canon_dag, Path::new("."), &wctx, &mut state, 0), None);
    assert!(state.visited.len() <= 17 && state.budget <= 40, "converging DAG must be O(N): visited={} budget={}", state.visited.len(), state.budget);
    assert_eq!(super::watch::trace_path_to_workspace(&canon_ws, Path::new("target"), &wctx, &mut state, 0), None, "managed cache symlink must not walk target/");

    // 10. Managed cache symlink pointing to a DIFFERENT previous backing dir (during staging restore)
    // must be skipped before dereferencing the symlink (even if previous backing contains a hitting link).
    let prev_backing = root.0.join("prev-backing");
    let staging = root.0.join("staging-cache");
    fs::create_dir_all(&prev_backing).unwrap();
    fs::create_dir_all(staging.join("debug/.fingerprint/prec-8888888888888888")).unwrap();
    fs::create_dir_all(staging.join("debug/deps")).unwrap();
    std::os::unix::fs::symlink(ws.join("shared/link"), prev_backing.join("stale_link")).unwrap();
    std::os::unix::fs::symlink(&prev_backing, ws.join("crates/prec/target")).unwrap();
    fs::write(staging.join("debug/deps/libprec-8888888888888888.d"), format!("libprec.rlib: {}/crates/prec/src/lib.rs\n", ws.display())).unwrap();
    fs::write(staging.join("debug/.fingerprint/prec-8888888888888888/run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let staging_ctx = RelocateContext {
        old_root: None, new_root: ws.clone(), cache_dir: staging.clone(),
        cache_rel_path: "crates/prec/target".into(), baseline_mtime: 100, origin: None,
    };
    assert!(CargoAdapter.verify_unbumpable(&staging_ctx, &["shared/link".into()], &[]).unwrap().is_empty(),
        "staging restore must skip crates/prec/target symlink to previous backing dir");

    // 11. Aggregate hyphenated binary dep-info (`debug/some-pkg.d`) must invalidate `.fingerprint/some-pkg-*`
    // rather than failing with MtimeUnavailable.
    let u_hyph = staging.join("debug/.fingerprint/some-pkg-9999999999999999");
    fs::create_dir_all(&u_hyph).unwrap();
    fs::write(staging.join("debug/some-pkg.d"), format!("some-pkg: {}/crates/pkg/src/main.rs\n", ws.display())).unwrap();
    let w_hyph = CargoAdapter.verify_unbumpable(&staging_ctx, &["crates/pkg/src/main.rs".into()], &[]).unwrap();
    assert_eq!(w_hyph.len(), 1, "hyphenated binary dep-info must invalidate unit cleanly: {w_hyph:?}");
    assert!(!u_hyph.exists());

    // 12. Same-name multi-version Cargo packages (`ver-pkg` 2.0.0 in workspace `v2/` depending on
    // `ver-pkg` 1.0.0 in `v1/`): both `../sources` and `../v1` shared-source layouts must invalidate
    // when `v2/link -> ../shared/link` changes.
    let mv = Cleanup(std::env::temp_dir().join(format!("layr-cargo-mv-{}", rand::random::<u64>())));
    let (mv_ws, mv_cache) = (mv.0.join("ws"), mv.0.join("target"));
    for d in ["v2", "v1/src", "sources", "shared"] { fs::create_dir_all(mv_ws.join(d)).unwrap(); }
    fs::write(mv_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"v2\"]\nexclude = [\"v1\"]\n").unwrap();
    fs::write(mv_ws.join("v2/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n[dependencies]\nold = { package = \"ver-pkg\", path = \"../v1\" }\n").unwrap();
    fs::write(mv_ws.join("v1/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"1.0.0\"\n").unwrap();
    fs::write(mv_ws.join("shared/target.txt"), "v1").unwrap();
    std::os::unix::fs::symlink("target.txt", mv_ws.join("shared/link")).unwrap();
    std::os::unix::fs::symlink("../shared/link", mv_ws.join("v2/link")).unwrap();
    let mv_ctx = RelocateContext {
        old_root: None, new_root: mv_ws.clone(), cache_dir: mv_cache.clone(),
        cache_rel_path: "target".into(), baseline_mtime: 100, origin: None,
    };
    let abs_v2 = format!("[\"{}\"]", mv_ws.join("v2").display());
    fs::create_dir_all(mv_ws.join("vé")).unwrap();
    fs::write(mv_ws.join("vé/Cargo.toml"), "[project]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n[dependencies]\nold = { package = \"ver-pkg\", path = \"../v1\" }\n").unwrap();
    std::os::unix::fs::symlink("../shared/link", mv_ws.join("vé/link")).unwrap();
    for (members, src_dir, tag) in [
        ("[\"v2\"]", "sources", "external-sources"),
        ("[\"v2\"]", "v1/src", "same-name-dep-sources"),
        ("[\"v[2]\"]", "v1/src", "bracket-glob-same-name"),
        ("[\"v?\"]", "v1/src", "utf8-qmark-glob-same-name"),
        (abs_v2.as_str(), "v1/src", "abs-member-same-name"),
        ("[\"vé\"]", "v1/src", "legacy-project-table-same-name"),
    ] {
        fs::write(mv_ws.join("Cargo.toml"), format!("[workspace]\nmembers = {members}\nexclude = [\"v1\"]\n")).unwrap();
        let _ = fs::remove_dir_all(&mv_cache);
        let u_v1 = mv_cache.join("debug/.fingerprint/ver-pkg-aaaaaaaaaaaaaaaa");
        let u_v2 = mv_cache.join("debug/.fingerprint/ver-pkg-bbbbbbbbbbbbbbbb");
        for u in [&u_v1, &u_v2] { fs::create_dir_all(u).unwrap(); }
        fs::create_dir_all(mv_cache.join("debug/deps")).unwrap();
        fs::create_dir_all(mv_cache.join("debug/build/ver-pkg-bbbbbbbbbbbbbbbb")).unwrap();
        fs::write(mv_cache.join("debug/deps/libver_pkg-aaaaaaaaaaaaaaaa.d"), format!("lib: {}/v1/src/lib.rs\n", mv_ws.display())).unwrap();
        fs::write(mv_cache.join("debug/build/ver-pkg-bbbbbbbbbbbbbbbb/build-script-build.d"), format!("b: {}/{src_dir}/build.rs\n", mv_ws.display())).unwrap();
        fs::write(mv_cache.join("debug/deps/demo-bbbbbbbbbbbbbbbb.d"), format!("demo: {}/{src_dir}/main.rs\n", mv_ws.display())).unwrap();
        fs::write(u_v2.join("run-build-script-b.json"), r#"{"local":[{"Precalculated":"1700000000.0s (build.rs)"}]}"#).unwrap();
        let w = CargoAdapter.verify_unbumpable(&mv_ctx, &["shared/link".into()], &[]).unwrap();
        assert!(!w.is_empty() && !u_v2.exists(), "same-name multi-version ({tag}) must invalidate v2: {w:?}");
    }

    // 13. Shared library source outside package dir + named relative watch (`rerun-if-changed=alias`
    // with different basename from `shared/link`): uncertain ownership must retain seeded candidate
    // and invalidate conservatively (including when package is named `build-script-demo` under an
    // incomplete workspace glob `members = ["v[2]"]`).
    fs::write(mv_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"v[2]\"]\nexclude = [\"v1\"]\n").unwrap();
    std::os::unix::fs::symlink("../shared/link", mv_ws.join("v2/alias")).unwrap();
    let _ = fs::remove_dir_all(&mv_cache);
    let u_rel = mv_cache.join("debug/.fingerprint/build-script-demo-cccccccccccccccc");
    fs::create_dir_all(&u_rel).unwrap();
    fs::create_dir_all(mv_cache.join("debug/deps")).unwrap();
    fs::write(mv_cache.join("debug/deps/build_script_demo-cccccccccccccccc.d"), format!("lib: {}/sources/lib.rs\n", mv_ws.display())).unwrap();
    fs::write(u_rel.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["alias"]}}]}"#).unwrap();
    let w_rel = CargoAdapter.verify_unbumpable(&mv_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_rel.is_empty() && !u_rel.exists(), "uncertain build-script-demo with relative watch must invalidate: {w_rel:?}");
    // Also isolate hash-based build-script detection with a COMPLETE workspace (`members = ["v2"]`).
    fs::write(mv_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"v2\"]\nexclude = [\"v1\"]\n").unwrap();
    fs::create_dir_all(&u_rel).unwrap();
    fs::write(u_rel.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["alias"]}}]}"#).unwrap();
    let w_rel2 = CargoAdapter.verify_unbumpable(&mv_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_rel2.is_empty() && !u_rel.exists(), "complete workspace must still reject build-script-demo spoof: {w_rel2:?}");

    // 14. Nested Cargo workspace targeting outer `target/` (`--manifest-path workspace/Cargo.toml
    // --target-dir target`): must NOT mistake a same-name root package or root workspace for the
    // producing workspace (covering missing root manifest, conflicting aggregate `debug/<bin>.d`,
    // and relative-only `cargo check` dep-info), while a genuine root build with matching aggregate
    // `debug/app.d` stays warm on unrelated symlinks.
    let nw = Cleanup(std::env::temp_dir().join(format!("layr-cargo-nested-{}", rand::random::<u64>())));
    let (nw_ws, nw_cache) = (nw.0.join("repo"), nw.0.join("repo/target"));
    for d in ["demo/src", "workspace/demo/src", "shared"] { fs::create_dir_all(nw_ws.join(d)).unwrap(); }
    fs::write(nw_ws.join("demo/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"1.0.0\"\n").unwrap();
    fs::write(nw_ws.join("demo/src/lib.rs"), "").unwrap();
    fs::write(nw_ws.join("workspace/Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\n").unwrap();
    fs::write(nw_ws.join("workspace/demo/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n").unwrap();
    fs::write(nw_ws.join("workspace/demo/src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(nw_ws.join("shared/old.txt"), "OLD").unwrap();
    std::os::unix::fs::symlink("old.txt", nw_ws.join("shared/link")).unwrap();
    std::os::unix::fs::symlink("../../shared/link", nw_ws.join("workspace/demo/alias")).unwrap();
    let nw_ctx = RelocateContext {
        old_root: None, new_root: nw_ws.clone(), cache_dir: nw_cache.clone(),
        cache_rel_path: "target".into(), baseline_mtime: 100, origin: None,
    };
    for (root_ws, agg_dep, tag) in [
        (false, true, "no-root-manifest"),
        (true, true, "separate-root-workspace"),
        (true, false, "relative-only-check"),
    ] {
        if root_ws {
            fs::write(nw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\n").unwrap();
        } else {
            let _ = fs::remove_file(nw_ws.join("Cargo.toml"));
        }
        let _ = fs::remove_dir_all(&nw_cache);
        let u = nw_cache.join("debug/.fingerprint/ver-pkg-dddddddddddddddd");
        fs::create_dir_all(&u).unwrap();
        fs::create_dir_all(nw_cache.join("debug/deps")).unwrap();
        fs::write(nw_cache.join("debug/deps/demo-dddddddddddddddd.d"), "demo: demo/src/main.rs\n").unwrap();
        if agg_dep {
            fs::write(nw_cache.join("debug/demo.d"), format!("demo: {}/workspace/demo/src/main.rs\n", nw_ws.display())).unwrap();
        }
        fs::write(u.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
        let w = CargoAdapter.verify_unbumpable(&nw_ctx, &["shared/link".into()], &[]).unwrap();
        assert!(!w.is_empty() && !u.exists(), "nested workspace ({tag}) must invalidate: {w:?}");
    }
    // Positive control: genuine single-workspace root build (no colliding nested `workspace/`)
    // stays warm on unrelated symlink changes across `build + check`, `--features`, `--target`,
    // `links`-deps, `tests/*.rs` (`--all-targets`), external unrelated dir symlink, and target dir named `build`.
    let sw = Cleanup(std::env::temp_dir().join(format!("layr-cargo-single-{}", rand::random::<u64>())));
    let (sw_ws, sw_cache, sw_ext_assets) = (sw.0.join("repo"), sw.0.join("repo/build"), sw.0.join("ext_assets"));
    for d in ["demo/src", "demo/tests", "shared"] { fs::create_dir_all(sw_ws.join(d)).unwrap(); }
    fs::create_dir_all(&sw_ext_assets).unwrap();
    fs::write(sw_ext_assets.join("asset.txt"), "unrelated external asset\n").unwrap();
    std::os::unix::fs::symlink(&sw_ext_assets, sw_ws.join("unrelated-assets")).unwrap();
    fs::write(sw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\n").unwrap();
    fs::write(sw_ws.join("demo/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"1.0.0\"\n").unwrap();
    fs::write(sw_ws.join("demo/src/lib.rs"), "").unwrap();
    fs::write(sw_ws.join("demo/tests/it.rs"), "#[test] fn t() {}\n").unwrap();
    fs::write(sw_ws.join("demo/build.rs"), "fn main() {}\n").unwrap();
    let sw_ctx = RelocateContext {
        old_root: None, new_root: sw_ws.clone(), cache_dir: sw_cache.clone(),
        cache_rel_path: "build".into(), baseline_mtime: 100, origin: None,
    };
    let u_ok = sw_cache.join("debug/.fingerprint/ver-pkg-eeeeeeeeeeeeeeee");
    let u_chk_dup = sw_cache.join("debug/.fingerprint/ver-pkg-e1e1e1e1e1e1e1e1");
    let u_bs_host = sw_cache.join("debug/.fingerprint/ver-pkg-e2e2e2e2e2e2e2e2");
    let u_bs_feat = sw_cache.join("debug/.fingerprint/ver-pkg-e3e3e3e3e3e3e3e3");
    let u_it = sw_cache.join("debug/.fingerprint/ver-pkg-e4e4e4e4e4e4e4e4");
    for u in [&u_ok, &u_chk_dup, &u_bs_host, &u_bs_feat, &u_it] { fs::create_dir_all(u).unwrap(); }
    fs::create_dir_all(sw_cache.join("x86_64-unknown-linux-gnu/debug/deps")).unwrap();
    fs::create_dir_all(sw_cache.join("debug/build/ver-pkg-e2e2e2e2e2e2e2e2")).unwrap();
    fs::write(sw_cache.join("debug/build/ver-pkg-e2e2e2e2e2e2e2e2/build-script-build.d"), "b: demo/build.rs\n").unwrap();
    fs::write(sw_cache.join("x86_64-unknown-linux-gnu/debug/deps/libver_pkg-eeeeeeeeeeeeeeee.d"), "lib: demo/src/lib.rs\n").unwrap();
    fs::write(sw_cache.join("x86_64-unknown-linux-gnu/debug/deps/it-e4e4e4e4e4e4e4e4.d"), "it: demo/tests/it.rs\n").unwrap();
    fs::write(sw_cache.join("x86_64-unknown-linux-gnu/debug/libver_pkg.d"), format!("lib: {}/demo/src/lib.rs {}/demo/build.rs\n", sw_ws.display(), sw_ws.display())).unwrap();
    fs::write(u_bs_host.join("build-script-build-script-build.json"), r#"{"features":"[]","declared_features":"[\"extra\"]","target":1,"profile":1,"rustflags":[],"config":0}"#).unwrap();
    fs::write(u_bs_feat.join("build-script-build-script-build.json"), r#"{"features":"[\"extra\"]","declared_features":"[\"extra\"]","target":1,"profile":1,"rustflags":[],"config":0}"#).unwrap();
    // Simulate `links`-dep (`my-sys` + own `build_script_build` in run-build-script deps), `build + check`, `--features extra`, `tests/it.rs`, `--target`, and target dir named `build`.
    fs::write(u_ok.join("run-build-script-b.json"), r#"{"deps":[[111,"build_script_build",false,11],[222,"build_script_build",false,99]],"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    fs::write(u_chk_dup.join("run-build-script-b.json"), r#"{"deps":[[111,"build_script_build",false,22],[222,"build_script_build",false,99]],"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    fs::write(u_ok.join("lib-ver_pkg.json"), r#"{"deps":[[111,"build_script_build",false,33]]}"#).unwrap();
    fs::write(u_chk_dup.join("lib-ver_pkg.json"), r#"{"deps":[[111,"build_script_build",false,44]]}"#).unwrap();
    fs::write(u_it.join("test-integration-test-it.json"), r#"{"deps":[[111,"build_script_build",false,33]]}"#).unwrap();
    assert!(CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap().is_empty());
    assert!(u_ok.exists() && u_chk_dup.exists() && u_it.exists(), "single-workspace build+check+features+links+tests+target-triple+build-dir+ext-symlink must stay warm");

    // 15. Symlink escaping through managed `target/` after a child component (`../target/debug/../../other/link`)
    // must still invalidate for both physical and symlinked target directories.
    for symlinked_target in [false, true] {
        let esc = Cleanup(std::env::temp_dir().join(format!("layr-cargo-esc-{}", rand::random::<u64>())));
        let (repo, backing) = (esc.0.join("repo"), esc.0.join("backing"));
        for d in ["app/src", "other"] { fs::create_dir_all(repo.join(d)).unwrap(); }
        fs::write(repo.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
        fs::write(repo.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\n").unwrap();
        fs::write(repo.join("app/src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(repo.join("other/old.txt"), "OLD").unwrap();
        std::os::unix::fs::symlink("old.txt", repo.join("other/link")).unwrap();
        let tdir = if symlinked_target {
            fs::create_dir_all(backing.join("debug")).unwrap();
            std::os::unix::fs::symlink("../backing", repo.join("target")).unwrap();
            std::os::unix::fs::symlink("../target/debug/../../repo/other/link", repo.join("app/alias")).unwrap();
            backing.clone()
        } else {
            fs::create_dir_all(repo.join("target/debug")).unwrap();
            std::os::unix::fs::symlink("../target/debug/../../other/link", repo.join("app/alias")).unwrap();
            repo.join("target")
        };
        let u_esc = tdir.join("debug/.fingerprint/app-ffffffffffffffff");
        fs::create_dir_all(&u_esc).unwrap();
        fs::create_dir_all(tdir.join("debug/deps")).unwrap();
        fs::write(tdir.join("debug/deps/app-ffffffffffffffff.d"), "app: app/src/main.rs\n").unwrap();
        fs::write(tdir.join("debug/app.d"), format!("app: {}/app/src/main.rs\n", repo.display())).unwrap();
        fs::write(u_esc.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
        let ectx = RelocateContext {
            old_root: None, new_root: repo.clone(), cache_dir: tdir.clone(),
            cache_rel_path: "target".into(), baseline_mtime: 100, origin: None,
        };
        let w = CargoAdapter.verify_unbumpable(&ectx, &["other/link".into()], &[]).unwrap();
        assert!(!w.is_empty() && !u_esc.exists(), "target escape (symlinked={symlinked_target}) must invalidate: {w:?}");
    }

    // 16. Direct `Cargo.lock` multi-version check (unseeded local duplicate fails closed while
    // registry-only duplicate stays warm) + positive non-ASCII `star_match` checks.
    assert!(super::watch::star_match("v*", "vé") && super::watch::star_match("v*é", "v123é"));
    assert!(!super::watch::star_match("a*a", "a") && super::watch::star_match("*-x*", "ab-xc"));
    fs::write(
        sw_ws.join("Cargo.lock"),
        "[[package]]\nname = \"ver-pkg\"\nversion = \"1.0.0\"\n[[package]]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n",
    ).unwrap();
    let w_lock = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_lock.is_empty() && !u_ok.exists(), "Cargo.lock local multi-version duplicate must fail closed: {w_lock:?}");
    fs::create_dir_all(&u_ok).unwrap();
    fs::write(u_ok.join("run-build-script-b.json"), r#"{"deps":[[1322478694,"build_script_build",false,11]],"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    fs::write(
        sw_ws.join("Cargo.lock"),
        "[[package]]\nname = \"ver-pkg\"\nversion = \"1.0.0\"\n\
         [[package]]\nname = \"syn\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         [[package]]\nname = \"syn\"\nversion = \"2.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
    ).unwrap();
    assert!(CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap().is_empty());
    assert!(u_ok.exists(), "registry-only multi-version lock entries must stay warm");

    // 17. Shared target with outer (1.0.0) + inner (2.0.0 or same-version 1.0.0 or `build = false`)
    // AND orphaned outer aggregate `debug/demo.d` on a 2nd change: repo-wide Cargo.toml collision
    // scan and build-script PackageId/presence checks must invalidate `ver-pkg` every time, while
    // multi-version external registry crates (per-unit absolute paths) stay warm.
    let _ = fs::remove_dir_all(&nw_cache);
    fs::write(nw_ws.join("demo/src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(nw_ws.join("demo/build.rs"), "fn main() {}\n").unwrap();
    let u_out_run = nw_cache.join("debug/.fingerprint/ver-pkg-1111111111111111");
    let u_in_run = nw_cache.join("debug/.fingerprint/ver-pkg-2222222222222222");
    let u_out_bin = nw_cache.join("debug/.fingerprint/ver-pkg-3333333333333333");
    let u_in_bin = nw_cache.join("debug/.fingerprint/ver-pkg-4444444444444444");
    for u in [&u_out_run, &u_in_run, &u_out_bin, &u_in_bin] { fs::create_dir_all(u).unwrap(); }
    fs::create_dir_all(nw_cache.join("debug/deps")).unwrap();
    fs::write(nw_cache.join("debug/deps/demo-3333333333333333.d"), "demo: demo/src/main.rs\n").unwrap();
    fs::write(nw_cache.join("debug/deps/demo-4444444444444444.d"), "demo: demo/src/main.rs\n").unwrap();
    fs::write(nw_cache.join("debug/demo.d"), format!("demo: {}/demo/src/main.rs {}/demo/build.rs\n", nw_ws.display(), nw_ws.display())).unwrap();
    fs::write(u_out_run.join("run-build-script-b.json"), r#"{"deps":[[100,"build_script_custom",false,1]],"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    fs::write(u_in_run.join("run-build-script-b.json"), r#"{"deps":[[200,"build_script_custom",false,2]],"local":[{"Precalculated":"1700000000.0s (alias)"}]}"#).unwrap();
    fs::write(u_out_bin.join("bin-demo.json"), r#"{"deps":[]}"#).unwrap();
    fs::write(u_in_bin.join("test-bin-demo.json"), r#"{"deps":[[200,"build_script_custom",false,2]]}"#).unwrap();
    let ext_v2 = nw.0.join("ext_v2");
    fs::create_dir_all(ext_v2.join("src")).unwrap();
    fs::write(ext_v2.join("Cargo.toml"), "[package]\nname = \"ext_git\"\nversion = \"2.0.0\"\n").unwrap();
    let u_ext1 = nw_cache.join("debug/.fingerprint/ext_git-5555555555555555");
    let u_ext2 = nw_cache.join("debug/.fingerprint/ext_git-6666666666666666");
    for u in [&u_ext1, &u_ext2] { fs::create_dir_all(u).unwrap(); }
    fs::write(nw_cache.join("debug/deps/libext_git-5555555555555555.d"), format!("lib: {}/src/lib.rs\n", ext.display())).unwrap();
    fs::write(nw_cache.join("debug/deps/libext_git-6666666666666666.d"), format!("lib: {}/src/lib.rs\n", ext_v2.display())).unwrap();
    fs::write(u_ext1.join("lib-ext_git.json"), r#"{"local":[{"Precalculated":"1700000000.0s (build.rs)"}]}"#).unwrap();
    fs::write(u_ext2.join("lib-ext_git.json"), r#"{"local":[{"Precalculated":"1700000000.0s (build.rs)"}]}"#).unwrap();
    let w_amb = CargoAdapter.verify_unbumpable(&nw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_amb.is_empty() && !u_out_run.exists() && !u_in_run.exists(), "shared target must invalidate ver-pkg on 1st change: {w_amb:?}");
    assert!(u_ext1.exists() && u_ext2.exists(), "multi-version external registry crates with per-unit abs paths must stay warm");
    // 2nd successive change: only inner test units remain alongside orphaned outer `debug/demo.d`!
    fs::create_dir_all(&u_in_run).unwrap();
    fs::create_dir_all(&u_in_bin).unwrap();
    fs::write(u_in_run.join("run-build-script-b.json"), r#"{"deps":[[200,"build_script_custom",false,2]],"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    fs::write(u_in_bin.join("test-bin-demo.json"), r#"{"deps":[[200,"build_script_custom",false,2]]}"#).unwrap();
    let w_amb2 = CargoAdapter.verify_unbumpable(&nw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_amb2.is_empty() && !u_in_run.exists(), "2nd change with orphaned outer aggregate must still invalidate: {w_amb2:?}");

    // Also isolate relative-only `cargo check` in a clean single workspace (outer `demo/src/lib.rs`
    // exists, NO colliding `workspace/`, NO aggregate `debug/libver_pkg.d`).
    let _ = fs::remove_dir_all(&sw_cache);
    let _ = fs::remove_file(sw_ws.join("Cargo.lock"));
    let u_chk = sw_cache.join("debug/.fingerprint/ver-pkg-7777777777777777");
    fs::create_dir_all(&u_chk).unwrap();
    fs::create_dir_all(sw_cache.join("debug/deps")).unwrap();
    fs::write(sw_cache.join("debug/deps/libver_pkg-7777777777777777.d"), "lib: demo/src/lib.rs\n").unwrap();
    fs::write(u_chk.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_chk = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_chk.is_empty() && !u_chk.exists(), "relative-only cargo check without aggregate must fail closed: {w_chk:?}");

    // 18. Unix special spellings: literal backslash names (`a\b`, directly or in external dir),
    // two leading backslashes (`\\alias`), and repeated separator in absolute watch (`<repo>//alias`).
    for mode in ["direct-bs", "ext-bs", "leading-double-bs", "double-slash-abs"] {
        let bs = Cleanup(std::env::temp_dir().join(format!("layr-cargo-bs-{}", rand::random::<u64>())));
        let (repo, ext_d) = (bs.0.join("repo"), bs.0.join("ext"));
        for d in ["app/src", "other"] { fs::create_dir_all(repo.join(d)).unwrap(); }
        fs::create_dir_all(&ext_d).unwrap();
        fs::write(repo.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
        fs::write(repo.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\n").unwrap();
        fs::write(repo.join("app/src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(repo.join("other/old.txt"), "OLD").unwrap();
        std::os::unix::fs::symlink("old.txt", repo.join("other/link")).unwrap();
        let watch_json = match mode {
            "direct-bs" => {
                std::os::unix::fs::symlink("../other/link", repo.join(r"app/a\b")).unwrap();
                r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#.to_owned()
            }
            "ext-bs" => {
                std::os::unix::fs::symlink(repo.join("other/link"), ext_d.join(r"a\b")).unwrap();
                std::os::unix::fs::symlink(&ext_d, repo.join("app/alias")).unwrap();
                r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#.to_owned()
            }
            "leading-double-bs" => {
                std::os::unix::fs::symlink("../other/link", repo.join(r"app/\\alias")).unwrap();
                r#"{"local":[{"RerunIfChanged":{"paths":["\\\\alias"]}}]}"#.to_owned()
            }
            _ => {
                std::os::unix::fs::symlink(repo.join("other/link"), ext_d.join("leaf")).unwrap();
                std::os::unix::fs::symlink(&ext_d, repo.join("alias")).unwrap();
                format!(r#"{{"local":[{{"RerunIfChanged":{{"paths":["{}//alias"]}}}}]}}"#, repo.display())
            }
        };
        let tdir = repo.join("target");
        let u_bs = tdir.join("debug/.fingerprint/app-8888888888888888");
        fs::create_dir_all(&u_bs).unwrap();
        fs::create_dir_all(tdir.join("debug/deps")).unwrap();
        fs::write(tdir.join("debug/deps/app-8888888888888888.d"), "app: app/src/main.rs\n").unwrap();
        fs::write(tdir.join("debug/app.d"), format!("app: {}/app/src/main.rs\n", repo.display())).unwrap();
        fs::write(u_bs.join("run-build-script-b.json"), &watch_json).unwrap();
        let bctx = RelocateContext {
            old_root: None, new_root: repo.clone(), cache_dir: tdir,
            cache_rel_path: "target".into(), baseline_mtime: 100, origin: None,
        };
        let w = CargoAdapter.verify_unbumpable(&bctx, &["other/link".into()], &[]).unwrap();
        assert!(!w.is_empty() && !u_bs.exists(), "special watch ({mode}) must invalidate: {w:?}");
    }

    // 19. Single-workspace warm controls matching real Cargo shapes + scan boundary guards:
    // (a) identical-config duplicate `build-script-*.json` hashes (`build + clippy`, version bump,
    //     or toolchain update) and cross-profile `build --release` + `check`/`clippy`/`test` stay warm;
    // (b) `node_modules/` is skipped and 520 in-repo vendor manifests / missing glob dirs stay warm;
    // (c) external directory symlinks, declared lexical/transitive path deps, multi-segment globs,
    //     and seeded duplicate local roots (`roots.len() > 1`) enforce the documented boundary;
    // (d) non-regular `scratch/Cargo.toml` FIFO fails closed without stalling.
    let _ = fs::remove_dir_all(&sw_cache);
    let _ = fs::remove_file(sw_ws.join("Cargo.lock"));
    let u_bs1 = sw_cache.join("debug/.fingerprint/ver-pkg-a1a1a1a1a1a1a1a1");
    let u_bs2 = sw_cache.join("debug/.fingerprint/ver-pkg-a2a2a2a2a2a2a2a2");
    let u_run = sw_cache.join("debug/.fingerprint/ver-pkg-a3a3a3a3a3a3a3a3");
    let u_tst = sw_cache.join("debug/.fingerprint/ver-pkg-a4a4a4a4a4a4a4a4");
    let u_rel = sw_cache.join("release/.fingerprint/ver-pkg-9191919191919191");
    for u in [&u_bs1, &u_bs2, &u_run, &u_tst, &u_rel] { fs::create_dir_all(u).unwrap(); }
    fs::create_dir_all(sw_cache.join("debug/deps")).unwrap();
    fs::create_dir_all(sw_cache.join("release/deps")).unwrap();
    fs::write(sw_cache.join("release/libver_pkg.d"), format!("lib: {}/demo/src/lib.rs {}/demo/build.rs\n", sw_ws.display(), sw_ws.display())).unwrap();
    fs::write(sw_cache.join("debug/deps/libver_pkg-a4a4a4a4a4a4a4a4.d"), "lib: demo/src/lib.rs\n").unwrap();
    fs::write(sw_cache.join("release/deps/libver_pkg-9191919191919191.d"), "lib: demo/src/lib.rs\n").unwrap();
    let same_bs_cfg = r#"{"features":"[]","declared_features":"[]","target":1,"profile":1,"rustflags":[],"config":0}"#;
    fs::write(u_bs1.join("build-script-build-script-build.json"), same_bs_cfg).unwrap();
    fs::write(u_bs2.join("build-script-build-script-build.json"), same_bs_cfg).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    fs::write(u_tst.join("test-bin-demo.json"), r#"{"deps":[[1,"build_script_build",false,1]]}"#).unwrap();
    fs::write(u_rel.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    // (b) `node_modules/` is skipped, 520 in-repo vendor manifests with `[lib] path` + 520 non-Cargo
    // in-repo dir symlinks + missing glob stay warm, and self-symlink `self-link -> .` stays warm.
    fs::create_dir_all(sw_ws.join("node_modules/pkg")).unwrap();
    fs::write(sw_ws.join("node_modules/pkg/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"1.0.0\"\n").unwrap();
    fs::create_dir_all(sw_ws.join("aux-ws")).unwrap();
    fs::write(sw_ws.join("aux-ws/Cargo.toml"), "[workspace]\nmembers = [\"optional/*\"]\n").unwrap();
    fs::create_dir_all(sw_ws.join("empty-target")).unwrap();
    fs::create_dir_all(sw_ws.join("many-links")).unwrap();
    for i in 0..520 {
        let vd = sw_ws.join(format!("vendor/c{i}"));
        fs::create_dir_all(vd.join("src")).unwrap();
        fs::write(vd.join("src/lib.rs"), "").unwrap();
        fs::write(vd.join("Cargo.toml"), format!("[package]\nname = \"v{i}\"\nversion = \"0.1.0\"\n[lib]\npath = \"src/lib.rs\"\n")).unwrap();
        std::os::unix::fs::symlink("../empty-target", sw_ws.join(format!("many-links/l{i}"))).unwrap();
    }
    let w_warm = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w_warm.is_empty() && u_run.exists() && u_rel.exists(), "clippy/version-bump/cross-profile/node_modules/520-vendor/520-links/missing-glob must stay warm: {w_warm:?}");
    for d in ["node_modules", "aux-ws", "vendor", "many-links", "empty-target"] { let _ = fs::remove_dir_all(sw_ws.join(d)); }
    std::os::unix::fs::symlink(".", sw_ws.join("self-link")).unwrap();
    let w_self = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w_self.is_empty() && u_run.exists(), "self-symlink `self-link -> .` must stay warm: {w_self:?}");
    let _ = fs::remove_file(sw_ws.join("self-link"));
    // (c) External directory symlinks & declared path deps from other in-repo manifests:
    // - symlink to an unrelated external `[workspace]` (no colliding name) stays warm;
    // - symlink to a colliding external `[workspace]` (`rust -> ../ext-sibling-ws`) fails closed;
    // - symlink directly to a colliding external `[package]` (`ext-pkg -> .../app`) fails closed;
    // - independent in-repo `tools/Cargo.toml` declaring a path dep to colliding `../ext-sibling-ws/app`
    //   fails closed across both `debug` and `release` profiles on 1st and 2nd changes.
    let ext_unrel = sw.0.join("ext-unrel-ws");
    fs::create_dir_all(ext_unrel.join("other/src")).unwrap();
    fs::write(ext_unrel.join("Cargo.toml"), "[workspace]\nmembers = [\"other\"]\n").unwrap();
    fs::write(ext_unrel.join("other/Cargo.toml"), "[package]\nname = \"unrelated-ext\"\nversion = \"1.0.0\"\n").unwrap();
    std::os::unix::fs::symlink(&ext_unrel, sw_ws.join("ext-unrel")).unwrap();
    let w_unrel = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w_unrel.is_empty() && u_run.exists() && u_rel.exists(), "unrelated external workspace symlink must stay warm: {w_unrel:?}");
    let _ = fs::remove_file(sw_ws.join("ext-unrel"));

    let ext_sib = sw.0.join("ext-sibling-ws");
    fs::create_dir_all(ext_sib.join("app/src")).unwrap();
    fs::write(ext_sib.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    fs::write(ext_sib.join("app/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"1.0.0\"\n").unwrap();
    for (link_name, target) in [("rust", ext_sib.as_path()), ("ext-pkg", ext_sib.join("app").as_path())] {
        fs::create_dir_all(&u_run).unwrap();
        fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
        std::os::unix::fs::symlink(target, sw_ws.join(link_name)).unwrap();
        let w = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
        assert!(!w.is_empty() && !u_run.exists(), "symlinked external {link_name} must fail closed: {w:?}");
        let _ = fs::remove_file(sw_ws.join(link_name));
    }

    fs::create_dir_all(sw_ws.join("tools/src")).unwrap();
    fs::write(
        sw_ws.join("tools/Cargo.toml"),
        "[package]\nname = \"repo-tools\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../ext-sibling-ws/app\" }\n",
    ).unwrap();
    for pass in [1, 2] {
        for u in [&u_run, &u_rel] {
            fs::create_dir_all(u).unwrap();
            fs::write(u.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
        }
        let w = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
        assert!(!w.is_empty() && !u_run.exists() && !u_rel.exists(), "in-repo tools path dep collision must fail closed on pass {pass}: {w:?}");
    }
    let _ = fs::remove_dir_all(sw_ws.join("tools"));

    // Lexical `..` normalization over absent/symlinked components, transitive symlinked bridge
    // preserving lexical base, multi-segment glob crossing a symlink after `*`, and seeded
    // duplicate local root (`scope.roots.len() > 1` without `Cargo.lock`).
    let real_bridge = sw.0.join("real/bridge");
    fs::create_dir_all(real_bridge.join("src")).unwrap();
    fs::write(real_bridge.join("Cargo.toml"), "[package]\nname = \"bridge\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../ext-sibling-ws/app\" }\n").unwrap();
    std::os::unix::fs::symlink(&real_bridge, sw.0.join("linked-bridge")).unwrap();
    std::os::unix::fs::symlink(ext_unrel.join("other"), sw.0.join("redirect")).unwrap();
    let ext_mid = sw.0.join("ext-no-manifest/mid");
    fs::create_dir_all(ext_mid.join("src")).unwrap();
    fs::write(ext_mid.join("Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n").unwrap();
    for (tag, toml_body, mk_link) in [
        ("lex-absent", "[package]\nname = \"t\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../absent/../ext-sibling-ws/app\" }\n", false),
        ("lex-redirect", "[package]\nname = \"t\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../redirect/../ext-sibling-ws/app\" }\n", false),
        ("lex-bridge", "[package]\nname = \"t\"\nversion = \"0.1.0\"\n[dependencies]\nbridge = { path = \"../../linked-bridge\" }\n", false),
        ("glob-after-star", "[workspace]\nmembers = [\"links/*/mid\"]\n", true),
    ] {
        fs::create_dir_all(sw_ws.join("tools/links")).unwrap();
        fs::write(sw_ws.join("tools/Cargo.toml"), toml_body).unwrap();
        if mk_link { std::os::unix::fs::symlink(sw.0.join("ext-no-manifest"), sw_ws.join("tools/links/one")).unwrap(); }
        fs::create_dir_all(&u_run).unwrap();
        fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
        let w = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
        assert!(!w.is_empty() && !u_run.exists(), "{tag} must fail closed: {w:?}");
        let _ = fs::remove_dir_all(sw_ws.join("tools"));
    }
    // Trailing glob through an in-repo symlink anchor (`tools/links -> ../deep/nested/pkgs`).
    fs::create_dir_all(sw_ws.join("deep/nested/pkgs/bridge/src")).unwrap();
    fs::write(
        sw_ws.join("deep/nested/pkgs/bridge/Cargo.toml"),
        "[package]\nname = \"bridge2\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../../../ext-sibling-ws/app\" }\n",
    ).unwrap();
    fs::create_dir_all(sw_ws.join("tools")).unwrap();
    fs::write(sw_ws.join("tools/Cargo.toml"), "[workspace]\nmembers = [\"links/*\"]\n").unwrap();
    std::os::unix::fs::symlink("../deep/nested/pkgs", sw_ws.join("tools/links")).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_anchor = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_anchor.is_empty() && !u_run.exists(), "trailing glob through in-repo symlink anchor must fail closed: {w_anchor:?}");
    let _ = fs::remove_dir_all(sw_ws.join("tools"));
    let _ = fs::remove_dir_all(sw_ws.join("deep"));
    // Nested standalone package under single (`links`) and chained (`a -> b`, `b/links`) in-repo
    // directory aliases declaring `../../../ext-sibling-ws/app` reachable via the shallower alias.
    fs::create_dir_all(sw_ws.join("deep/dir/real/tools/src")).unwrap();
    fs::write(
        sw_ws.join("deep/dir/real/tools/Cargo.toml"),
        "[package]\nname = \"nested-tools\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../../ext-sibling-ws/app\" }\n",
    ).unwrap();
    std::os::unix::fs::symlink("deep/dir/real", sw_ws.join("links")).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_nested_alias = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_nested_alias.is_empty() && !u_run.exists(), "nested package under in-repo directory alias must fail closed: {w_nested_alias:?}");
    let _ = fs::remove_file(sw_ws.join("links"));
    fs::create_dir_all(sw_ws.join("hop/inner")).unwrap();
    std::os::unix::fs::symlink("../../deep/dir/real", sw_ws.join("hop/inner/links")).unwrap();
    std::os::unix::fs::symlink("hop/inner", sw_ws.join("a")).unwrap();
    fs::write(
        sw_ws.join("deep/dir/real/tools/Cargo.toml"),
        "[package]\nname = \"nested-tools\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../../../ext-sibling-ws/app\" }\n",
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_chain_alias = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_chain_alias.is_empty() && !u_run.exists(), "chained in-repo directory aliases must fail closed: {w_chain_alias:?}");
    // Diamond aliases (`hop/inner/l1 -> ../../deep/dir/real`, `hop/inner/l2 -> ../../deep/dir/real/tools`,
    // `a -> hop/inner`): only `a/l2` resolves `../../../ext-sibling-ws/app`.
    std::os::unix::fs::symlink("../../deep/dir/real/tools", sw_ws.join("hop/inner/l2")).unwrap();
    fs::write(
        sw_ws.join("deep/dir/real/tools/Cargo.toml"),
        "[package]\nname = \"nested-tools\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../../ext-sibling-ws/app\" }\n",
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_diamond = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_diamond.is_empty() && !u_run.exists(), "diamond in-repo directory aliases must fail closed: {w_diamond:?}");
    let _ = fs::remove_file(sw_ws.join("a"));
    let _ = fs::remove_dir_all(sw_ws.join("hop"));
    let _ = fs::remove_dir_all(sw_ws.join("deep"));
    // Overlapping aliases (inner target inside outer target: `a -> hop/inner`,
    // `hop/inner/links -> deep/dir/real`, `tools` at `hop/inner/deep/dir/real/tools`):
    // only `a/links/tools` resolves `../../../../ext-sibling-ws/app` (N6 / Astra #1/#2).
    fs::create_dir_all(sw_ws.join("hop/inner/deep/dir/real/tools/src")).unwrap();
    fs::write(
        sw_ws.join("hop/inner/deep/dir/real/tools/Cargo.toml"),
        "[package]\nname = \"ov-tools\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../../../ext-sibling-ws/app\" }\n",
    ).unwrap();
    std::os::unix::fs::symlink("deep/dir/real", sw_ws.join("hop/inner/links")).unwrap();
    std::os::unix::fs::symlink("hop/inner", sw_ws.join("a")).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_overlap = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_overlap.is_empty() && !u_run.exists(), "overlapping in-repo directory aliases must fail closed: {w_overlap:?}");
    let _ = fs::remove_file(sw_ws.join("a"));
    let _ = fs::remove_dir_all(sw_ws.join("hop"));
    // Self-link cycle with `../../../../ext-sibling-ws/app` (S2H4: 2 repeats) and 5-hop path
    // (S2H5: 3 repeats, catches `> 1` cuts) plus `workspace.members` `..` hops (MM1).
    fs::create_dir_all(sw_ws.join("s2h4-tools/src")).unwrap();
    fs::write(
        sw_ws.join("s2h4-tools/Cargo.toml"),
        "[package]\nname = \"s2h4-tools\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../../../ext-sibling-ws/app\" }\n",
    ).unwrap();
    std::os::unix::fs::symlink(".", sw_ws.join("self-link")).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_s2h4 = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_s2h4.is_empty() && !u_run.exists(), "self-link S2H4 needing 2 cycle repeats must fail closed: {w_s2h4:?}");
    fs::write(
        sw_ws.join("s2h4-tools/Cargo.toml"),
        "[package]\nname = \"s2h4-tools\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../../../../ext-sibling-ws/app\" }\n",
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_s2h5 = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_s2h5.is_empty() && !u_run.exists(), "self-link S2H5 needing 3 cycle repeats must fail closed: {w_s2h5:?}");
    fs::write(
        sw_ws.join("s2h4-tools/Cargo.toml"),
        "[workspace]\nmembers = [\"../../../../ext-sibling-ws/app\"]\n",
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_mm1 = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_mm1.is_empty() && !u_run.exists(), "self-link workspace.members .. hops (MM1) must fail closed: {w_mm1:?}");
    let _ = fs::remove_file(sw_ws.join("self-link"));
    let _ = fs::remove_dir_all(sw_ws.join("s2h4-tools"));
    // Seeding through a deeper alias (`ext/aliases/driver -> repo/driver`) expands `[workspace] members`
    // under both lexical (`ext/mid-canon`) and canonical (`mid-canon`) bases.
    fs::create_dir_all(sw_ws.join("driver/src")).unwrap();
    fs::write(sw_ws.join("driver/Cargo.toml"), "[package]\nname = \"driver\"\nversion = \"0.1.0\"\n[workspace]\nmembers = [\"../../mid-canon\"]\n").unwrap();
    fs::create_dir_all(sw.0.join("ext/aliases")).unwrap();
    std::os::unix::fs::symlink(sw_ws.join("driver"), sw.0.join("ext/aliases/driver")).unwrap();
    fs::create_dir_all(sw.0.join("mid-canon/src")).unwrap();
    fs::write(
        sw.0.join("mid-canon/Cargo.toml"),
        "[package]\nname = \"mid-canon\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../ext-sibling-ws/app\" }\n",
    ).unwrap();
    fs::write(sw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\n[workspace.dependencies]\ndriver = { path = \"../ext/aliases/driver\" }\n").unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_alias_seed = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_alias_seed.is_empty() && !u_run.exists(), "seeding through deeper alias must expand canonical workspace members: {w_alias_seed:?}");
    let _ = fs::remove_dir_all(sw_ws.join("driver"));
    // Symlinked workspace root (`sym-parent/alias-repo -> repo`):
    // - 300-crate `crates/*` workspace stays warm (frontier cap 4096);
    // - lexical members (`../../mid-canon`) fail closed;
    // - in-repo package seeded via physical path still resolves deps relative to `lex_root`.
    let sym_base = sw.0.join("sym-parent");
    fs::create_dir_all(&sym_base).unwrap();
    std::os::unix::fs::symlink(&sw_ws, sym_base.join("alias-repo")).unwrap();
    let sym_ctx = RelocateContext {
        old_root: None, new_root: sym_base.join("alias-repo"), cache_dir: sw_cache.clone(),
        cache_rel_path: "build".into(), baseline_mtime: 100, origin: None,
    };
    for i in 0..300 {
        let cd = sw_ws.join(format!("crates/m{i}"));
        fs::create_dir_all(cd.join("src")).unwrap();
        fs::write(cd.join("src/lib.rs"), "").unwrap();
        fs::write(cd.join("Cargo.toml"), format!("[package]\nname = \"m{i}\"\nversion = \"0.1.0\"\n")).unwrap();
    }
    fs::write(sw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\", \"crates/*\"]\n").unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_300 = CargoAdapter.verify_unbumpable(&sym_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w_300.is_empty() && u_run.exists(), "300-crate symlinked-root glob workspace must stay warm: {w_300:?}");
    let _ = fs::remove_dir_all(sw_ws.join("crates"));
    // Non-seeded in-repo workspace under symlinked root (`sym_ctx`): glob anchor + >512 literal
    // members stay warm (`is_lex_alias == false`), while a `lex_root`-only path dep fails closed.
    fs::write(sw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\n").unwrap();
    fs::create_dir_all(sw_ws.join("aux-sym/crates/p0/src")).unwrap();
    fs::write(sw_ws.join("aux-sym/crates/p0/Cargo.toml"), "[package]\nname = \"aux-p0\"\nversion = \"0.1.0\"\n").unwrap();
    let mut aux_members = String::from("[workspace]\nmembers = [\"crates/*\"");
    for i in 0..520 {
        let ld = sw_ws.join(format!("aux-sym/lit/l{i}"));
        fs::create_dir_all(ld.join("src")).unwrap();
        fs::write(ld.join("Cargo.toml"), format!("[package]\nname = \"aux-l{i}\"\nversion = \"0.1.0\"\n")).unwrap();
        aux_members.push_str(&format!(", \"lit/l{i}\""));
    }
    aux_members.push_str("]\n");
    fs::write(sw_ws.join("aux-sym/Cargo.toml"), &aux_members).unwrap();
    let w_sym_aux = CargoAdapter.verify_unbumpable(&sym_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w_sym_aux.is_empty() && u_run.exists(), "non-seeded glob + 520 literal members under symlinked root must stay warm: {w_sym_aux:?}");
    fs::write(
        sw_ws.join("aux-sym/crates/p0/Cargo.toml"),
        "[package]\nname = \"aux-p0\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../../../../ext-sibling-ws/app\" }\n",
    ).unwrap();
    let w_sym_lex_dep = CargoAdapter.verify_unbumpable(&sym_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_sym_lex_dep.is_empty() && !u_run.exists(), "non-seeded lex_root path dep under symlinked root must fail closed: {w_sym_lex_dep:?}");
    let _ = fs::remove_dir_all(sw_ws.join("aux-sym"));
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    fs::write(sw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\", \"../../mid-canon\"]\n").unwrap();
    let w_sym_root = CargoAdapter.verify_unbumpable(&sym_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_sym_root.is_empty() && !u_run.exists(), "symlinked workspace root must preserve lexical members: {w_sym_root:?}");
    fs::create_dir_all(sw_ws.join("phys-tools/src")).unwrap();
    fs::write(
        sw_ws.join("phys-tools/Cargo.toml"),
        "[package]\nname = \"phys-tools\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../../ext-sibling-ws/app\" }\n",
    ).unwrap();
    fs::write(
        sw_ws.join("Cargo.toml"),
        format!("[workspace]\nmembers = [\"demo\"]\n[workspace.dependencies]\nphys-tools = {{ path = \"{}\" }}\n", sw_ws.join("phys-tools").display()),
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_phys_seed = CargoAdapter.verify_unbumpable(&sym_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_phys_seed.is_empty() && !u_run.exists(), "physical-path seeded in-repo crate must also resolve deps under lex_root: {w_phys_seed:?}");
    let _ = fs::remove_dir_all(sw_ws.join("phys-tools"));
    fs::write(sw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\n[workspace.dependencies]\nver-pkg = { path = \"../ext-sibling-ws/app\" }\n").unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_dup_seed = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_dup_seed.is_empty() && !u_run.exists(), "seeded duplicate local root must fail closed without Cargo.lock: {w_dup_seed:?}");
    fs::write(sw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\n").unwrap();

    // Workspace inheritance (`package.workspace`, implicit ancestor search, `workspace.exclude`,
    // double symlinks, and self-link warm controls):
    // - Ordinary in-repo inheritance (with AND without `self-link -> .` + `..` path dep) stays warm.
    // - In-repo member with `package.workspace = "../../ext-inherit-ws"` + `ver-pkg.workspace = true`
    //   fails closed.
    // - Transitive external bridge package (both with and without `workspace = true`) fails closed.
    // - Combined directory symlink + manifest symlink resolves `canon_d` and fails closed.
    // - `workspace.exclude` keeps searching upward to an enclosing workspace and fails closed.
    // - Seeded crate with `package.workspace = "../../ext-inherit-ws"` fails closed.
    fs::create_dir_all(sw_ws.join("helper/src")).unwrap();
    fs::write(sw_ws.join("helper/Cargo.toml"), "[package]\nname = \"helper\"\nversion = \"0.1.0\"\n").unwrap();
    fs::create_dir_all(sw_ws.join("in-member/src")).unwrap();
    fs::write(
        sw_ws.join("in-member/Cargo.toml"),
        "[package]\nname = \"in-member\"\nversion = \"0.1.0\"\nworkspace = \"..\"\n[dependencies]\nhelper.workspace = true\n",
    ).unwrap();
    fs::write(
        sw_ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"demo\", \"helper\", \"in-member\"]\n[workspace.dependencies]\nhelper = { path = \"helper\" }\n",
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_inherit_warm = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w_inherit_warm.is_empty() && u_run.exists(), "ordinary in-repo workspace inheritance must stay warm: {w_inherit_warm:?}");
    std::os::unix::fs::symlink(".", sw_ws.join("self-link")).unwrap();
    let w_inherit_self_warm = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w_inherit_self_warm.is_empty() && u_run.exists(), "self-link with package.workspace = \"..\" must stay warm (no ELOOP): {w_inherit_self_warm:?}");
    fs::write(
        sw_ws.join("in-member/Cargo.toml"),
        "[package]\nname = \"in-member\"\nversion = \"0.1.0\"\n[dependencies]\nhelper = { path = \"../helper\" }\n",
    ).unwrap();
    let w_dep_self_warm = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w_dep_self_warm.is_empty() && u_run.exists(), "self-link with ../helper path dep must stay warm (no ELOOP): {w_dep_self_warm:?}");
    fs::write(
        sw_ws.join("in-member/Cargo.toml"),
        "[package]\nname = \"in-member\"\nversion = \"0.1.0\"\n[dependencies]\nhelper = { path = \"../self-link/helper\" }\n",
    ).unwrap();
    let w_lit_self_warm = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w_lit_self_warm.is_empty() && u_run.exists(), "literal ../self-link/helper path dep must stay warm (no ELOOP): {w_lit_self_warm:?}");
    let _ = fs::remove_file(sw_ws.join("self-link"));
    let _ = fs::remove_dir_all(sw_ws.join("in-member"));
    let _ = fs::remove_dir_all(sw_ws.join("helper"));
    fs::write(sw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\n").unwrap();

    let inh_ws = sw.0.join("ext-inherit-ws");
    fs::create_dir_all(inh_ws.join("demo/src")).unwrap();
    fs::write(inh_ws.join("demo/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n").unwrap();
    fs::create_dir_all(inh_ws.join("crates/bridge/src")).unwrap();
    fs::write(
        inh_ws.join("crates/bridge/Cargo.toml"),
        "[package]\nname = \"bridge\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg.workspace = true\n",
    ).unwrap();
    fs::create_dir_all(inh_ws.join("crates/plain/src")).unwrap();
    fs::write(
        inh_ws.join("crates/plain/Cargo.toml"),
        "[package]\nname = \"plain\"\nversion = \"0.1.0\"\n",
    ).unwrap();
    fs::write(
        inh_ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"demo\", \"crates/bridge\", \"crates/plain\"]\n[workspace.dependencies]\nver-pkg = { path = \"demo\" }\n",
    ).unwrap();
    fs::create_dir_all(sw_ws.join("inh-tools/src")).unwrap();
    fs::write(
        sw_ws.join("inh-tools/Cargo.toml"),
        "[package]\nname = \"inh-tools\"\nversion = \"0.1.0\"\nworkspace = \"../../ext-inherit-ws\"\n[dependencies]\nver-pkg.workspace = true\n",
    ).unwrap();
    let w_pkg_ws = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_pkg_ws.is_empty() && !u_run.exists(), "explicit package.workspace inheritance must fail closed: {w_pkg_ws:?}");
    // `package.workspace` `..` hops counted into `max_up` across self-link cycles.
    std::os::unix::fs::symlink(".", sw_ws.join("self-link")).unwrap();
    fs::write(
        sw_ws.join("inh-tools/Cargo.toml"),
        "[package]\nname = \"inh-tools\"\nversion = \"0.1.0\"\nworkspace = \"../../../../ext-inherit-ws\"\n[dependencies]\nver-pkg.workspace = true\n",
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_pkg_ws_hops = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_pkg_ws_hops.is_empty() && !u_run.exists(), "package.workspace .. hops across self-link must fail closed: {w_pkg_ws_hops:?}");
    let _ = fs::remove_file(sw_ws.join("self-link"));
    // Transitive external bridge with implicit workspace inheritance (no `package.workspace`).
    fs::write(
        sw_ws.join("inh-tools/Cargo.toml"),
        "[package]\nname = \"inh-tools\"\nversion = \"0.1.0\"\n[dependencies]\nbridge = { path = \"../../ext-inherit-ws/crates/bridge\" }\n",
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_imp_ws = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_imp_ws.is_empty() && !u_run.exists(), "transitive implicit workspace inheritance must fail closed: {w_imp_ws:?}");
    // Transitive external member with neither `workspace = true` nor `package.workspace`.
    fs::write(
        sw_ws.join("inh-tools/Cargo.toml"),
        "[package]\nname = \"inh-tools\"\nversion = \"0.1.0\"\n[dependencies]\nplain = { path = \"../../ext-inherit-ws/crates/plain\" }\n",
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_plain_ext = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_plain_ext.is_empty() && !u_run.exists(), "plain external workspace member must fail closed: {w_plain_ext:?}");
    // Seeded manifest pointing to external workspace via `package.workspace`.
    fs::write(
        sw_ws.join("inh-tools/Cargo.toml"),
        "[package]\nname = \"inh-tools\"\nversion = \"0.1.0\"\nworkspace = \"../../ext-inherit-ws\"\n[dependencies]\nver-pkg.workspace = true\n",
    ).unwrap();
    fs::write(
        sw_ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"demo\"]\n[workspace.dependencies]\ninh-tools = { path = \"inh-tools\" }\n",
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_seed_ws = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_seed_ws.is_empty() && !u_run.exists(), "seeded package.workspace inheritance must fail closed: {w_seed_ws:?}");
    let _ = fs::remove_dir_all(sw_ws.join("inh-tools"));
    fs::write(sw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\n").unwrap();
    // Double symlink (`repo/dbl-link -> ext-inherit-ws/crates/dbl` and `Cargo.toml -> templates/dbl/Cargo.toml`).
    let tpl_dbl = sw.0.join("templates/dbl");
    fs::create_dir_all(&tpl_dbl).unwrap();
    fs::write(
        tpl_dbl.join("Cargo.toml"),
        "[package]\nname = \"dbl\"\nversion = \"0.1.0\"\nworkspace = \"../..\"\n[dependencies]\nver-pkg.workspace = true\n",
    ).unwrap();
    fs::create_dir_all(inh_ws.join("crates/dbl/src")).unwrap();
    std::os::unix::fs::symlink(tpl_dbl.join("Cargo.toml"), inh_ws.join("crates/dbl/Cargo.toml")).unwrap();
    std::os::unix::fs::symlink(inh_ws.join("crates/dbl"), sw_ws.join("dbl-link")).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_dbl_sym = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_dbl_sym.is_empty() && !u_run.exists(), "double symlink (dir + Cargo.toml) must resolve canon_d and fail closed: {w_dbl_sym:?}");
    let _ = fs::remove_file(sw_ws.join("dbl-link"));
    // `workspace.exclude` skips past the excluding workspace to an enclosing outer workspace.
    fs::create_dir_all(sw_ws.join("excl-tools/src")).unwrap();
    fs::write(
        sw_ws.join("excl-tools/Cargo.toml"),
        "[package]\nname = \"excl-tools\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg.workspace = true\n",
    ).unwrap();
    fs::write(sw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\nexclude = [\"excl-tools\"]\n").unwrap();
    fs::write(
        sw.0.join("Cargo.toml"),
        "[workspace]\nmembers = [\"ext-inherit-ws/demo\", \"ws/excl-tools\"]\n[workspace.dependencies]\nver-pkg = { path = \"ext-inherit-ws/demo\" }\n",
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_excl_ws = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_excl_ws.is_empty() && !u_run.exists(), "workspace.exclude must keep searching upward to outer workspace: {w_excl_ws:?}");
    let _ = fs::remove_file(sw.0.join("Cargo.toml"));
    let _ = fs::remove_dir_all(sw_ws.join("excl-tools"));
    fs::write(sw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\n").unwrap();
    // Ancestor `package.workspace` pointer outside repo (only reachable via `find_ws_at_or_above`).
    let ext_anc = sw.0.join("ext-anc/parent");
    fs::create_dir_all(ext_anc.join("child/src")).unwrap();
    fs::write(
        ext_anc.join("Cargo.toml"),
        "[package]\nname = \"anc-parent\"\nversion = \"0.1.0\"\nworkspace = \"../../ext-inherit-ws\"\n",
    ).unwrap();
    fs::write(
        ext_anc.join("child/Cargo.toml"),
        "[package]\nname = \"anc-child\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg.workspace = true\n",
    ).unwrap();
    fs::create_dir_all(sw_ws.join("anc-caller/src")).unwrap();
    fs::write(
        sw_ws.join("anc-caller/Cargo.toml"),
        "[package]\nname = \"anc-caller\"\nversion = \"0.1.0\"\n[dependencies]\nanc-child = { path = \"../../ext-anc/parent/child\" }\n",
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_anc_pw = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_anc_pw.is_empty() && !u_run.exists(), "ancestor package.workspace must fail closed: {w_anc_pw:?}");
    let _ = fs::remove_dir_all(sw_ws.join("anc-caller"));
    let _ = fs::remove_dir_all(sw.0.join("ext-anc"));
    // External workspace with `self -> .` and `../self/helper` stays warm (seeded & non-seeded).
    let ext_self = sw.0.join("ext-self-ws");
    fs::create_dir_all(ext_self.join("foo/src")).unwrap();
    fs::create_dir_all(ext_self.join("helper/src")).unwrap();
    fs::write(ext_self.join("Cargo.toml"), "[workspace]\nmembers = [\"foo\"]\n").unwrap();
    fs::write(
        ext_self.join("foo/Cargo.toml"),
        "[package]\nname = \"ext-foo\"\nversion = \"0.1.0\"\n[dependencies]\next-helper = { path = \"../self/helper\" }\n",
    ).unwrap();
    fs::write(ext_self.join("helper/Cargo.toml"), "[package]\nname = \"ext-helper\"\nversion = \"0.1.0\"\n").unwrap();
    std::os::unix::fs::symlink(".", ext_self.join("self")).unwrap();
    fs::create_dir_all(sw_ws.join("ext-caller/src")).unwrap();
    fs::write(
        sw_ws.join("ext-caller/Cargo.toml"),
        "[package]\nname = \"ext-caller\"\nversion = \"0.1.0\"\n[dependencies]\next-foo = { path = \"../../ext-self-ws/foo\" }\n",
    ).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_ext_self_scan = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w_ext_self_scan.is_empty() && u_run.exists(), "external workspace self-link (scan) must stay warm: {w_ext_self_scan:?}");
    fs::write(
        sw_ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"demo\"]\n[workspace.dependencies]\next-foo = { path = \"../ext-self-ws/foo\" }\n",
    ).unwrap();
    let w_ext_self_seed = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w_ext_self_seed.is_empty() && u_run.exists(), "external workspace self-link (seed) must stay warm: {w_ext_self_seed:?}");
    let _ = fs::remove_dir_all(sw_ws.join("ext-caller"));
    let _ = fs::remove_dir_all(&ext_self);
    fs::write(sw_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\n").unwrap();
    // Symlinked repo root (`sym_ctx`: `sym-parent/alias-repo -> ws`) combined with external dir
    // symlink AND internal shortcut must preserve lexical `base` rebase onto `lex_root`.
    let ext_elsewhere = sw.0.join("elsewhere-sym");
    fs::create_dir_all(ext_elsewhere.join("src")).unwrap();
    fs::write(
        ext_elsewhere.join("Cargo.toml"),
        "[package]\nname = \"ext-elsewhere\"\nversion = \"0.1.0\"\nworkspace = \"../../../ext-inherit-ws\"\n[dependencies]\nver-pkg.workspace = true\n",
    ).unwrap();
    std::os::unix::fs::symlink(&ext_elsewhere, sw_ws.join("ext-linked")).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_sym_ext_link = CargoAdapter.verify_unbumpable(&sym_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_sym_ext_link.is_empty() && !u_run.exists(), "symlinked repo root + external dir link must preserve lex_root rebase: {w_sym_ext_link:?}");
    let _ = fs::remove_file(sw_ws.join("ext-linked"));
    fs::create_dir_all(sw_ws.join("deep/inner/sub/tools/src")).unwrap();
    fs::write(
        sw_ws.join("deep/inner/sub/tools/Cargo.toml"),
        "[package]\nname = \"deep-tools\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../../../ext-sibling-ws/app\" }\n",
    ).unwrap();
    std::os::unix::fs::symlink("deep/inner/sub", sw_ws.join("short-a")).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_sym_in_alias = CargoAdapter.verify_unbumpable(&sym_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_sym_in_alias.is_empty() && !u_run.exists(), "symlinked repo root + internal shortcut must preserve lex_root rebase: {w_sym_in_alias:?}");
    let _ = fs::remove_file(sw_ws.join("short-a"));
    let _ = fs::remove_dir_all(sw_ws.join("deep"));
    // Nested excluding workspaces with shared `Rc<WsNode>` ancestor cache stay warm and bounded.
    let mut nest = sw_ws.join("nest-excl");
    for d in 0..16 {
        fs::create_dir_all(&nest).unwrap();
        fs::write(nest.join("Cargo.toml"), format!("[workspace]\nmembers = []\nexclude = [\"d{d}\"]\n")).unwrap();
        nest = nest.join(format!("d{d}"));
    }
    for i in 0..20 {
        let leaf = nest.join(format!("mid/a/b/c/leaf{i}"));
        fs::create_dir_all(leaf.join("src")).unwrap();
        fs::write(leaf.join("Cargo.toml"), format!("[package]\nname = \"nest-leaf-{i}\"\nversion = \"0.1.0\"\n")).unwrap();
    }
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_nested_excl_warm = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w_nested_excl_warm.is_empty() && u_run.exists(), "nested excluding workspaces must stay warm with bounded cache: {w_nested_excl_warm:?}");
    let _ = fs::remove_dir_all(sw_ws.join("nest-excl"));

    // Direct manifest references respect queue bounds (fail closed without unbounded allocation).
    let mut fan_toml = String::from("[package]\nname = \"fan\"\nversion = \"0.1.0\"\n[dependencies]\n");
    for i in 0..600 {
        fan_toml.push_str(&format!("d{i} = {{ path = \"sub/d{i}\" }}\n"));
    }
    let shared_fan = sw_ws.join("fan-shared.toml");
    fs::write(&shared_fan, &fan_toml).unwrap();
    for i in 0..10 {
        let pd = sw_ws.join(format!("fan/p{i}"));
        fs::create_dir_all(&pd).unwrap();
        std::os::unix::fs::symlink(&shared_fan, pd.join("Cargo.toml")).unwrap();
    }
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_fan_cap = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_fan_cap.is_empty() && !u_run.exists(), "excessive direct manifest references must fail closed at queue cap: {w_fan_cap:?}");
    let _ = fs::remove_dir_all(sw_ws.join("fan"));
    let _ = fs::remove_file(&shared_fan);

    // (d) Non-regular FIFO `scratch/Cargo.toml` fails closed without stalling.
    fs::create_dir_all(sw_ws.join("scratch")).unwrap();
    let fifo = sw_ws.join("scratch/Cargo.toml");
    assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    fs::create_dir_all(&u_run).unwrap();
    fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
    let w_fifo = CargoAdapter.verify_unbumpable(&sw_ctx, &["shared/link".into()], &[]).unwrap();
    assert!(!w_fifo.is_empty() && !u_run.exists(), "FIFO Cargo.toml must fail closed without stalling: {w_fifo:?}");
}

#[cfg(unix)]
#[test]
fn cargo_watch_cycle_and_cascade_soundness() {
    use crate::adapters::cargo::CargoAdapter;
    use crate::adapters::{CacheAdapter, RelocateContext};
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("layr-{tag}-{}", rand::random::<u64>()));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }
    let mk_fixture = || -> (TempDir, PathBuf, PathBuf, RelocateContext) {
        let tmp = TempDir::new("cargo_cycle_cascade");
        let ws = tmp.0.join("ws");
        let cache = ws.join("build");
        fs::create_dir_all(ws.join("demo/src")).unwrap();
        fs::create_dir_all(ws.join("shared")).unwrap();
        fs::write(ws.join("shared/v1"), "OLD").unwrap();
        std::os::unix::fs::symlink("v1", ws.join("shared/link")).unwrap();
        fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\n").unwrap();
        fs::write(ws.join("demo/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"1.0.0\"\n").unwrap();
        fs::write(ws.join("demo/src/lib.rs"), "").unwrap();
        let u_run = cache.join("debug/.fingerprint/ver-pkg-bbbbbbbbbbbbbbbb");
        fs::create_dir_all(&u_run).unwrap();
        fs::create_dir_all(cache.join("debug/deps")).unwrap();
        fs::write(
            cache.join("debug/libver_pkg.d"),
            format!("lib: {}/demo/src/lib.rs\n", ws.display()),
        ).unwrap();
        fs::write(cache.join("debug/deps/libver_pkg-bbbbbbbbbbbbbbbb.d"), "lib: demo/src/lib.rs\n").unwrap();
        fs::write(u_run.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
        let ctx = RelocateContext {
            old_root: None, new_root: ws.clone(), cache_dir: cache,
            cache_rel_path: "build".into(), baseline_mtime: 100, origin: None,
        };
        (tmp, ws, u_run, ctx)
    };

    // 1. Isolated literal repeated self-links (direct & seeded) with zero leftover ambient `max_up`:
    // target is ONLY reachable via `self/self/...` (not via any top-level external dir symlink).
    for seeded in [false, true] {
        let (tmp, ws, u_run, ctx) = mk_fixture();
        let ext = tmp.0.join("ext-lit");
        fs::create_dir_all(ext.join("app/src")).unwrap();
        fs::write(ext.join("app/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n").unwrap();
        std::os::unix::fs::symlink(".", ext.join("self")).unwrap();
        if seeded {
            fs::write(
                ws.join("Cargo.toml"),
                "[workspace]\nmembers = [\"demo\"]\n[workspace.dependencies]\nver-pkg = { path = \"../ext-lit/self/self/app\" }\n",
            ).unwrap();
        } else {
            fs::create_dir_all(ws.join("tools/src")).unwrap();
            fs::write(
                ws.join("tools/Cargo.toml"),
                "[package]\nname = \"tools\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../../ext-lit/self/self/self/app\" }\n",
            ).unwrap();
        }
        let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
        assert!(!w.is_empty() && !u_run.exists(), "isolated literal repeated self-link (seeded={seeded}) must fail closed: {w:?}");
    }

    // 2. Multi-hop transitive `..` cascade (2-hop scan & seed).
    for mode in ["scan", "seed"] {
        let (tmp, ws, u_run, ctx) = mk_fixture();
        let ext = tmp.0.join("ext-casc");
        std::os::unix::fs::symlink(".", { fs::create_dir_all(&ext).unwrap(); ext.join("self") }).unwrap();
        fs::create_dir_all(ext.join("sibling/src")).unwrap();
        fs::write(ext.join("sibling/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n").unwrap();
        fs::create_dir_all(ext.join("foo/src")).unwrap();
        fs::create_dir_all(ext.join("helper/src")).unwrap();
        fs::create_dir_all(ext.join("leaf/src")).unwrap();
        fs::write(ext.join("foo/Cargo.toml"), "[package]\nname = \"foo\"\nversion = \"0.1.0\"\n[dependencies]\nhelper = { path = \"../../helper\" }\n").unwrap();
        fs::write(ext.join("helper/Cargo.toml"), "[package]\nname = \"helper\"\nversion = \"0.1.0\"\n[dependencies]\nleaf = { path = \"../../leaf\" }\n").unwrap();
        fs::write(ext.join("leaf/Cargo.toml"), "[package]\nname = \"leaf\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../sibling\" }\n").unwrap();
        if mode == "seed" {
            fs::write(
                ws.join("Cargo.toml"),
                "[workspace]\nmembers = [\"demo\"]\n[workspace.dependencies]\na = { package = \"foo\", path = \"../ext-casc/self/foo\" }\nb = { package = \"foo\", path = \"../ext-casc/self/self/foo\" }\n",
            ).unwrap();
        } else {
            fs::create_dir_all(ws.join("a-short/src")).unwrap();
            fs::create_dir_all(ws.join("b-long/src")).unwrap();
            fs::write(ws.join("a-short/Cargo.toml"), "[package]\nname = \"a-short\"\nversion = \"0.1.0\"\n[dependencies]\nfoo = { path = \"../../ext-casc/self/foo\" }\n").unwrap();
            fs::write(ws.join("b-long/Cargo.toml"), "[package]\nname = \"b-long\"\nversion = \"0.1.0\"\n[dependencies]\nfoo = { path = \"../../ext-casc/self/self/foo\" }\n").unwrap();
        }
        let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
        assert!(!w.is_empty() && !u_run.exists(), "multi-hop cascade ({mode}) must fail closed: {w:?}");
    }

    // 3. Pin all four literal-cut invariants non-vacuously:
    // - `seen_req`: a distinct alias of the same canonical dir is not a reduction;
    // - `late_seed` & `late_scan`: a cut occurs before any symlink pop, then a later hop pops the guard symlink;
    // - `guard_in_x`: a reduction suffix `X` with no symlink component cannot be cut.
    {
        let pkg = |dir: &Path, name: &str, deps: &str| {
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("Cargo.toml"), format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\n[dependencies]\n{deps}")).unwrap();
        };
        for case in ["seen_req", "late_seed", "late_scan", "guard_in_x"] {
            let (tmp, ws, u_run, ctx) = mk_fixture();
            let e = tmp.0.join("ext");
            fs::create_dir_all(&e).unwrap();
            let deps = match case {
                "seen_req" => {
                    std::os::unix::fs::symlink(".", e.join("self")).unwrap();
                    fs::create_dir_all(e.join("m0/d1")).unwrap();
                    fs::write(e.join("m0/d1/Cargo.toml"), "[workspace]\n").unwrap();
                    pkg(&e.join("m0/d1/d2/app"), "app", "x = { path = \"../../x\" }\n");
                    pkg(&e.join("m0/d1/x"), "x", "");
                    fs::create_dir_all(e.join("k")).unwrap();
                    std::os::unix::fs::symlink("../m0/d1/d2", e.join("k/L")).unwrap();
                    pkg(&e.join("k/x"), "ver-pkg", "");
                    std::os::unix::fs::symlink(e.join("m0"), ws.join("bM")).unwrap();
                    std::os::unix::fs::symlink(&e, ws.join("ext")).unwrap();
                    "a = { package = \"app\", path = \"bM/d1/d2/app\" }\nb = { package = \"app\", path = \"ext/self/k/L/app\" }\n"
                }
                "late_seed" | "late_scan" => {
                    fs::write(e.join("Cargo.toml"), "[workspace]\n").unwrap();
                    std::os::unix::fs::symlink(".", e.join("self")).unwrap();
                    fs::create_dir_all(e.join("real")).unwrap();
                    fs::write(e.join("real/Cargo.toml"), "[workspace]\n").unwrap();
                    std::os::unix::fs::symlink("real", e.join("L")).unwrap();
                    pkg(&e.join("real/t"), "t", "u = { path = \"../u\" }\n");
                    pkg(&e.join("real/u"), "u", "vp = { package = \"ver-pkg\", path = \"../../../y\" }\n");
                    pkg(&e.join("y"), "ver-pkg", "");
                    std::os::unix::fs::symlink(&e, ws.join("bridge")).unwrap();
                    "a = { package = \"t\", path = \"bridge/L/t\" }\nb = { package = \"t\", path = \"bridge/self/L/t\" }\n"
                }
                _ => {
                    fs::write(e.join("Cargo.toml"), "[workspace]\n").unwrap();
                    fs::create_dir_all(e.join("d")).unwrap();
                    std::os::unix::fs::symlink(".", e.join("d/self")).unwrap();
                    pkg(&e.join("d/t"), "t", "vp = { package = \"ver-pkg\", path = \"../../x\" }\n");
                    pkg(&e.join("d/x"), "ver-pkg", "");
                    std::os::unix::fs::symlink(&e, ws.join("bridge")).unwrap();
                    "a = { package = \"t\", path = \"bridge/d/t\" }\nb = { package = \"t\", path = \"bridge/d/self/t\" }\n"
                }
            };
            if case == "late_scan" {
                let scan_deps = deps.replace("path = \"", "path = \"../");
                pkg(&ws.join("tools"), "tools", &scan_deps);
                let raw = fs::read_to_string(ws.join("tools/Cargo.toml")).unwrap();
                fs::write(ws.join("tools/Cargo.toml"), raw.replace("[dependencies]", "[workspace]\n[dependencies]")).unwrap();
            } else {
                fs::write(ws.join("Cargo.toml"), format!("[workspace]\nmembers = [\"demo\"]\n[workspace.dependencies]\n{deps}")).unwrap();
            }
            let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
            assert!(!w.is_empty() && !u_run.exists(), "literal-cut invariant ({case}) must fail closed: {w:?}");
        }
    }

    // 4. `find_workspace_owner` symlink-crossing jump (`max_up == 1`).
    {
        let (tmp, ws, u_run, ctx) = mk_fixture();
        let sub = tmp.0.join("ext-wsjump/sub");
        fs::create_dir_all(sub.join("d1/foo/src")).unwrap();
        fs::create_dir_all(sub.join("a/src")).unwrap();
        std::os::unix::fs::symlink("..", sub.join("d1/back")).unwrap();
        fs::write(sub.join("Cargo.toml"), "[package]\nname = \"ext-sub\"\nversion = \"0.1.0\"\n[dependencies]\nver-pkg = { path = \"../foo\" }\n").unwrap();
        fs::write(sub.join("d1/Cargo.toml"), "[workspace]\nmembers = [\"back/a\"]\n[workspace.dependencies]\next-sub = { path = \"..\" }\n").unwrap();
        fs::write(sub.join("d1/foo/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n").unwrap();
        fs::write(sub.join("a/Cargo.toml"), "[package]\nname = \"ext-a\"\nversion = \"0.1.0\"\n[dependencies]\next-sub.workspace = true\n").unwrap();
        fs::create_dir_all(ws.join("a-short/src")).unwrap();
        fs::create_dir_all(ws.join("b-long/src")).unwrap();
        fs::write(ws.join("a-short/Cargo.toml"), "[package]\nname = \"a-short\"\nversion = \"0.1.0\"\n[dependencies]\next-a = { path = \"../../ext-wsjump/sub/d1/back/a\" }\n").unwrap();
        fs::write(ws.join("b-long/Cargo.toml"), "[package]\nname = \"b-long\"\nversion = \"0.1.0\"\n[dependencies]\next-a = { path = \"../../ext-wsjump/sub/d1/back/d1/back/a\" }\n").unwrap();
        let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
        assert!(!w.is_empty() && !u_run.exists(), "find_workspace_owner symlink-crossing jump must fail closed: {w:?}");
    }

    // 5. Unix literal backslash in package dir (`pkg\demo` vs `pkg/demo`) must not collapse into
    // one `PkgRoot::Workspace` root.
    {
        let (_tmp, ws, _u_run, ctx) = mk_fixture();
        fs::create_dir_all(ws.join("pkg/demo/src")).unwrap();
        fs::write(ws.join("pkg/demo/Cargo.toml"), "[package]\nname = \"other-pkg\"\nversion = \"1.0.0\"\n").unwrap();
        fs::write(ws.join("pkg/demo/src/lib.rs"), "").unwrap();
        let bs_dir = ws.join(r"pkg\demo");
        fs::create_dir_all(bs_dir.join("src")).unwrap();
        fs::write(bs_dir.join("Cargo.toml"), "[package]\nname = \"bs-demo\"\nversion = \"1.0.0\"\n").unwrap();
        fs::write(bs_dir.join("src/lib.rs"), "").unwrap();
        std::os::unix::fs::symlink("../shared/link", bs_dir.join("alias")).unwrap();
        fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\", \"pkg/demo\"]\n[workspace.dependencies]\nbs-demo = { path = 'pkg\\demo' }\n").unwrap();
        let u_bs = ctx.cache_dir.join("debug/.fingerprint/bs-demo-cccccccccccccccc");
        fs::create_dir_all(&u_bs).unwrap();
        fs::write(
            ctx.cache_dir.join("debug/libbs_demo.d"),
            format!("lib: {}/pkg\\demo/src/lib.rs\n", ws.display()),
        ).unwrap();
        fs::write(ctx.cache_dir.join("debug/deps/libbs_demo-cccccccccccccccc.d"), "lib: pkg\\demo/src/lib.rs\n").unwrap();
        fs::write(u_bs.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#).unwrap();
        let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
        assert!(!w.is_empty() && !u_bs.exists(), "Unix literal backslash dir `pkg\\demo` must not collapse into `pkg/demo`: {w:?}");
    }

    // 6. Warm controls:
    // - Multiple distinct self-links (`self0..self3 -> .`), non-matching `workspace.exclude`,
    //   a symlinked member dir, and an unrelated linked standalone external crate stay warm.
    // - Subdirectory self-link (`crates/self -> .`) with member `crates/sub` stays warm.
    {
        let (tmp, ws, u_run, ctx) = mk_fixture();
        let mut deps = String::new();
        for i in 0..4 {
            std::os::unix::fs::symlink(".", ws.join(format!("self{i}"))).unwrap();
            fs::create_dir_all(ws.join(format!("h{i}/src"))).unwrap();
            fs::write(ws.join(format!("h{i}/Cargo.toml")), format!("[package]\nname = \"h{i}\"\nversion = \"0.1.0\"\n")).unwrap();
            deps.push_str(&format!("h{i} = {{ path = \"../self{i}/h{i}\" }}\n"));
        }
        std::os::unix::fs::symlink("h0", ws.join("h0-link")).unwrap();
        let ext_sa = tmp.0.join("ext-standalone");
        fs::create_dir_all(ext_sa.join("src")).unwrap();
        fs::write(ext_sa.join("Cargo.toml"), "[package]\nname = \"ext-sa\"\nversion = \"0.1.0\"\n").unwrap();
        std::os::unix::fs::symlink(&ext_sa, ws.join("ext-sa-link")).unwrap();
        fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\nexclude = [\"examples\"]\n").unwrap();
        fs::write(ws.join("demo/Cargo.toml"), format!("[package]\nname = \"ver-pkg\"\nversion = \"1.0.0\"\n[dependencies]\n{deps}")).unwrap();
        let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
        assert!(w.is_empty() && u_run.exists(), "self0..self3 + non-matching exclude + linked member + linked external standalone must stay warm: {w:?}");
    }
    {
        let (_tmp, ws, u_run, ctx) = mk_fixture();
        fs::create_dir_all(ws.join("crates/sub/src")).unwrap();
        fs::write(ws.join("crates/sub/Cargo.toml"), "[package]\nname = \"sub\"\nversion = \"0.1.0\"\n").unwrap();
        std::os::unix::fs::symlink(".", ws.join("crates/self")).unwrap();
        std::os::unix::fs::symlink(".", ws.join("crates/self0")).unwrap();
        fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\", \"crates/sub\"]\nexclude = [\"examples\"]\n").unwrap();
        let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
        assert!(w.is_empty() && u_run.exists(), "multiple subdir self-links (`crates/self`, `crates/self0`) + disjoint exclude must stay warm: {w:?}");
    }
    {
        let (_tmp, ws, u_run, ctx) = mk_fixture();
        fs::create_dir_all(ws.join("ca")).unwrap();
        fs::create_dir_all(ws.join("cb/m/src")).unwrap();
        fs::write(ws.join("cb/m/Cargo.toml"), "[package]\nname = \"m\"\nversion = \"0.1.0\"\n").unwrap();
        std::os::unix::fs::symlink("../cb", ws.join("ca/x")).unwrap();
        std::os::unix::fs::symlink("../ca", ws.join("cb/y")).unwrap();
        fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\", \"cb/m\"]\n").unwrap();
        let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
        assert!(w.is_empty() && u_run.exists(), "mutual in-repo dir links (`ca/x -> ../cb`, `cb/y -> ../ca`) must stay warm: {w:?}");
    }

    // 7. Manifest-file `workspace.exclude` (`exclude = ["tools/Cargo.toml"]`) must reach parent
    // workspace's colliding `ver-pkg` v2.0.0.
    {
        let (tmp, ws, u_run, ctx) = mk_fixture();
        fs::write(tmp.0.join("Cargo.toml"), "[workspace]\nmembers = [\"outer-vp\"]\n").unwrap();
        fs::create_dir_all(tmp.0.join("outer-vp/src")).unwrap();
        fs::write(tmp.0.join("outer-vp/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n").unwrap();
        fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\nexclude = [\"tools/Cargo.toml\"]\n").unwrap();
        fs::create_dir_all(ws.join("tools/src")).unwrap();
        fs::write(ws.join("tools/Cargo.toml"), "[package]\nname = \"tools\"\nversion = \"0.1.0\"\n").unwrap();
        let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
        assert!(!w.is_empty() && !u_run.exists(), "manifest-file exclude `tools/Cargo.toml` must reach parent workspace: {w:?}");
    }

    // 8. Chained outer/inner cuts must preserve physical symlink guards across lexical prefix
    // rewrites (both seed & scan, and both `allow_plain_owner` and strict `[workspace]` paths,
    // including Case ii stripping a strictly guarded `s_1` in either order).
    for case in ["chained_lex", "chained_plain_downgrade", "chained_case_ii_fwd", "chained_case_ii_rev"] {
        let (tmp, ws, u_run, ctx) = mk_fixture();
        let e = tmp.0.join("ext");
        fs::create_dir_all(&e).unwrap();
        std::os::unix::fs::symlink(".", e.join("self_out")).unwrap();
        let deps = if case == "chained_lex" {
            std::os::unix::fs::symlink(".", e.join("s_a")).unwrap();
            fs::create_dir_all(e.join("mid/sub/x/src")).unwrap();
            fs::write(e.join("mid/sub/x/Cargo.toml"), "[workspace]\n[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n").unwrap();
            std::os::unix::fs::symlink("..", e.join("mid/sub/back")).unwrap();
            fs::create_dir_all(e.join("mid/real/a/src")).unwrap();
            fs::create_dir_all(e.join("mid/real/b/src")).unwrap();
            fs::write(e.join("mid/real/a/Cargo.toml"), "[workspace]\n[package]\nname = \"a\"\nversion = \"0.1.0\"\n[dependencies]\nb = { path = \"../b\" }\n").unwrap();
            fs::write(e.join("mid/real/b/Cargo.toml"), "[workspace]\n[package]\nname = \"b\"\nversion = \"0.1.0\"\n[dependencies]\nx = { path = \"../../../x\" }\n").unwrap();
            std::os::unix::fs::symlink("real", e.join("mid/L")).unwrap();
            "c1 = { package = \"b\", path = \"../ext/s_a/mid/L/b\" }\nc2 = { package = \"a\", path = \"../ext/self_out/s_a/mid/L/a\" }\nc3 = { package = \"a\", path = \"../ext/self_out/s_a/mid/sub/back/L/a\" }\n"
        } else if case == "chained_plain_downgrade" {
            fs::write(tmp.0.join("Cargo.toml"), "[workspace]\n").unwrap();
            fs::create_dir_all(e.join("sub/vp/src")).unwrap();
            fs::write(e.join("sub/vp/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n").unwrap();
            fs::write(e.join("sub/Cargo.toml"), "[workspace]\nmembers = [\"vp\"]\n").unwrap();
            std::os::unix::fs::symlink("..", e.join("sub/back")).unwrap();
            fs::create_dir_all(e.join("real/a/src")).unwrap();
            fs::create_dir_all(e.join("real/b/src")).unwrap();
            fs::write(e.join("real/a/Cargo.toml"), "[workspace]\n[package]\nname = \"a\"\nversion = \"0.1.0\"\n[dependencies]\nb = { path = \"../b\" }\n").unwrap();
            fs::write(e.join("real/b/Cargo.toml"), "[package]\nname = \"b\"\nversion = \"0.1.0\"\n").unwrap();
            std::os::unix::fs::symlink("real", e.join("L")).unwrap();
            "c1 = { package = \"b\", path = \"../ext/L/b\" }\nc2 = { package = \"a\", path = \"../ext/self_out/L/a\" }\nc3 = { package = \"a\", path = \"../ext/self_out/sub/back/L/a\" }\n"
        } else {
            fs::write(tmp.0.join("Cargo.toml"), "[workspace]\n").unwrap();
            fs::create_dir_all(e.join("sub/vp/src")).unwrap();
            fs::write(e.join("sub/vp/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n").unwrap();
            fs::write(e.join("sub/Cargo.toml"), "[workspace]\nmembers = [\"vp\"]\n").unwrap();
            std::os::unix::fs::symlink("..", e.join("sub/back")).unwrap();
            std::os::unix::fs::symlink(".", e.join("s1")).unwrap();
            std::os::unix::fs::symlink("real", e.join("s2")).unwrap();
            fs::create_dir_all(e.join("real/a/src")).unwrap();
            fs::create_dir_all(e.join("real/b/src")).unwrap();
            fs::write(e.join("real/a/Cargo.toml"), "[workspace]\n[package]\nname = \"a\"\nversion = \"0.1.0\"\n[dependencies]\nb = { path = \"../b\" }\n").unwrap();
            fs::write(e.join("real/b/Cargo.toml"), "[package]\nname = \"b\"\nversion = \"0.1.0\"\n").unwrap();
            if case == "chained_case_ii_fwd" {
                "c1 = { package = \"b\", path = \"../ext/s2/b\" }\nc2 = { package = \"a\", path = \"../ext/s1/s2/a\" }\nc3 = { package = \"a\", path = \"../ext/sub/back/s1/s2/a\" }\n"
            } else {
                "c1 = { package = \"b\", path = \"../ext/s2/b\" }\nc2 = { package = \"b\", path = \"../ext/s1/s2/b\" }\nc3 = { package = \"a\", path = \"../ext/s1/s2/a\" }\nc4 = { package = \"a\", path = \"../ext/sub/back/s1/s2/a\" }\n"
            }
        };
        fs::write(ws.join("Cargo.toml"), format!("[workspace]\nmembers = [\"demo\"]\n[workspace.dependencies]\n{deps}")).unwrap();
        let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
        if case == "alias_in_s_ctl" {
            assert!(w.is_empty() && u_run.exists(), "{case} must stay warm: {w:?}");
        } else {
            assert!(!w.is_empty() && !u_run.exists(), "{case} must fail closed: {w:?}");
        }
    }

    // 9. `push_in_repo_aliases` canonical ancestor inside `S` (including external symlink target
    // pinning `is_sym_by_idx[i + 1]`) and guard path rewrite under `workspace.exclude`.
    for case in ["alias_in_s_ext", "alias_in_s_ctl", "alias_excl_L", "alias_excl_self"] {
        let (tmp, ws, u_run, ctx) = mk_fixture();
        let ext_tmp = TempDir::new("cargo_alias_in_s_ext");
        fs::write(tmp.0.join("Cargo.toml"), "[workspace]\nmembers = [\"outer-vp\"]\n").unwrap();
        fs::create_dir_all(tmp.0.join("outer-vp/src")).unwrap();
        fs::write(tmp.0.join("outer-vp/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n").unwrap();
        fs::create_dir_all(ws.join("sub_ws/target_dir")).unwrap();
        fs::write(ws.join("sub_ws/Cargo.toml"), "[workspace]\n").unwrap();
        if case.starts_with("alias_in_s") {
            let ext_real = ext_tmp.0.join("ext-real/pkg");
            fs::create_dir_all(ext_real.join("src")).unwrap();
            fs::write(ext_real.join("Cargo.toml"), "[package]\nname = \"leaf\"\nversion = \"0.1.0\"\n").unwrap();
            let excl = if case == "alias_in_s_ext" { "exclude = [\"d1\"]\n" } else { "" };
            fs::write(ws.join("Cargo.toml"), format!("[workspace]\nmembers = [\"demo\"]\n{excl}")).unwrap();
            fs::create_dir_all(ws.join("sub_ws/target_dir/sub")).unwrap();
            std::os::unix::fs::symlink("..", ws.join("sub_ws/target_dir/sub/back")).unwrap();
            std::os::unix::fs::symlink(ext_tmp.0.join("ext-real"), ws.join("sub_ws/target_dir/L")).unwrap();
            fs::create_dir_all(ws.join("d1/d2/plain_dir")).unwrap();
            std::os::unix::fs::symlink("../../../sub_ws/target_dir/sub", ws.join("d1/d2/plain_dir/alias")).unwrap();
            fs::create_dir_all(ws.join("holder/src")).unwrap();
            fs::write(ws.join("holder/Cargo.toml"), "[workspace]\n[package]\nname = \"holder\"\nversion = \"0.1.0\"\n[dependencies]\na = { package = \"leaf\", path = \"../sub_ws/target_dir/L/pkg\" }\nb = { package = \"leaf\", path = \"../sub_ws/target_dir/sub/back/L/pkg\" }\n").unwrap();
        } else {
            fs::create_dir_all(ws.join("sub_ws/target_dir/real/pkg/src")).unwrap();
            fs::write(ws.join("sub_ws/target_dir/real/pkg/Cargo.toml"), "[package]\nname = \"leaf\"\nversion = \"0.1.0\"\n").unwrap();
            fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"demo\"]\nexclude = [\"excl_ws\"]\n").unwrap();
            fs::create_dir_all(ws.join("excl_ws/d")).unwrap();
            let excl_pat = if case == "alias_excl_self" { "d/alias/self/self" } else { "d/alias/self" };
            fs::write(ws.join("excl_ws/Cargo.toml"), format!("[workspace]\nexclude = [\"{excl_pat}\"]\n")).unwrap();
            std::os::unix::fs::symlink(".", ws.join("sub_ws/target_dir/self")).unwrap();
            std::os::unix::fs::symlink("../../sub_ws/target_dir", ws.join("excl_ws/d/alias")).unwrap();
            fs::create_dir_all(ws.join("holder/src")).unwrap();
            let deps = if case == "alias_excl_L" {
                std::os::unix::fs::symlink("real", ws.join("sub_ws/target_dir/L")).unwrap();
                "a = { package = \"leaf\", path = \"../sub_ws/target_dir/L/pkg\" }\nb = { package = \"leaf\", path = \"../sub_ws/target_dir/self/L/pkg\" }\n"
            } else {
                fs::create_dir_all(ws.join("sub_ws/target_dir/pkg/src")).unwrap();
                fs::write(ws.join("sub_ws/target_dir/pkg/Cargo.toml"), "[package]\nname = \"leaf\"\nversion = \"0.1.0\"\n").unwrap();
                "a = { package = \"leaf\", path = \"../sub_ws/target_dir/self/pkg\" }\nb = { package = \"leaf\", path = \"../sub_ws/target_dir/self/self/pkg\" }\n"
            };
            fs::write(ws.join("holder/Cargo.toml"), format!("[workspace]\n[package]\nname = \"holder\"\nversion = \"0.1.0\"\n[dependencies]\n{deps}")).unwrap();
        }
        let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
        if case == "alias_in_s_ctl" {
            assert!(w.is_empty() && u_run.exists(), "{case} must stay warm: {w:?}");
        } else {
            assert!(!w.is_empty() && !u_run.exists(), "{case} must fail closed: {w:?}");
        }
    }

    // 10. Pin all six owner-walk guard invariants + their warm controls (`sym_base`,
    // `plain_s_manifest`, `late_owner`, `guard_idx`, `excl_block`, `excl_late`).
    {
        let put = |p: &Path, s: &str| { fs::create_dir_all(p.parent().unwrap()).unwrap(); fs::write(p, s).unwrap(); };
        let pkg = |dir: &Path, name: &str, extra: &str| {
            put(&dir.join("Cargo.toml"), &format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\n{extra}"));
        };
        let ws_vp = |path: &str| format!("[workspace]\n[workspace.dependencies]\nvp = {{ package = \"ver-pkg\", path = \"{path}\" }}\n");
        for (case, with_cut) in ["sym_base", "plain_s_manifest", "late_owner", "guard_idx", "excl_block", "excl_late"]
            .into_iter()
            .flat_map(|c| [(c, true), (c, false)])
        {
            let (tmp, ws_base, _u_base, _ctx_base) = mk_fixture();
            let ext_tmp = TempDir::new("cargo_owner_pin_ext");
            let excl = case.starts_with("excl");
            let ws = if excl { tmp.0.join("outer/ws") } else { ws_base };
            let cache = ws.join("build");
            if excl {
                put(&ws.join("shared/v1"), "OLD");
                std::os::unix::fs::symlink("v1", ws.join("shared/link")).unwrap();
                pkg(&ws.join("demo"), "ver-pkg", "");
                put(&ws.join("demo/src/lib.rs"), "");
                let u_run_ex = cache.join("debug/.fingerprint/ver-pkg-bbbbbbbbbbbbbbbb");
                fs::create_dir_all(&u_run_ex).unwrap();
                put(&cache.join("debug/libver_pkg.d"), &format!("lib: {}/demo/src/lib.rs\n", ws.display()));
                put(&cache.join("debug/deps/libver_pkg-bbbbbbbbbbbbbbbb.d"), "lib: demo/src/lib.rs\n");
                put(&u_run_ex.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#);
            }
            let u_run = cache.join("debug/.fingerprint/ver-pkg-bbbbbbbbbbbbbbbb");
            let e = ext_tmp.0.join("ext");
            fs::create_dir_all(&e).unwrap();
            std::os::unix::fs::symlink(".", e.join("self")).unwrap();
            std::os::unix::fs::symlink(&e, ws.join("bridge")).unwrap();
            put(&e.join("y/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n");
            let t_deps = "[dependencies]\nvp = { workspace = true }\n";
            let (short, long) = match case {
                "sym_base" => {
                    put(&e.join("Cargo.toml"), &ws_vp("../y"));
                    pkg(&e.join("real/t"), "t", t_deps);
                    std::os::unix::fs::symlink("real/t", e.join("Lt")).unwrap();
                    ("bridge/Lt", "bridge/self/Lt")
                }
                "plain_s_manifest" | "late_owner" => {
                    put(&e.join("Cargo.toml"), &ws_vp("../y"));
                    pkg(&e.join("real/t"), "t", t_deps);
                    std::os::unix::fs::symlink("real", e.join("L")).unwrap();
                    if case == "late_owner" {
                        pkg(&e.join("real/w"), "w", "[workspace]\n[dependencies]\nt = { path = \"../t\" }\n");
                        ("bridge/L/w", "bridge/self/L/w")
                    } else {
                        ("bridge/L/t", "bridge/self/L/t")
                    }
                }
                "guard_idx" => {
                    put(&e.join("p/Cargo.toml"), &ws_vp("../../y"));
                    pkg(&e.join("p/real/t"), "t", t_deps);
                    std::os::unix::fs::symlink("real", e.join("p/L")).unwrap();
                    ("bridge/p/L/t", "bridge/self/p/L/t")
                }
                _ => {
                    put(&tmp.0.join("outer/Cargo.toml"), &ws_vp(&e.join("y").display().to_string()));
                    pkg(&e.join("real/t"), "t", t_deps);
                    std::os::unix::fs::symlink("real", e.join("L")).unwrap();
                    if case == "excl_late" {
                        pkg(&e.join("real/w"), "w", "[workspace]\n[dependencies]\nt = { path = \"../t\" }\n");
                        ("bridge/L/w", "bridge/self/L/w")
                    } else {
                        ("bridge/L/t", "bridge/self/L/t")
                    }
                }
            };
            let name = if short.ends_with('w') { "w" } else { "t" };
            put(&ws.join("Cargo.toml"), &format!(
                "[workspace]\nmembers = [\"demo\"]\n{}[workspace.dependencies]\nta = {{ package = \"{name}\", path = \"{short}\" }}\n{}",
                if excl { "exclude = [\"bridge/self\"]\n" } else { "" },
                if with_cut { format!("tb = {{ package = \"{name}\", path = \"{long}\" }}\n") } else { String::new() },
            ));
            let ctx = RelocateContext {
                old_root: None, new_root: ws.clone(), cache_dir: cache,
                cache_rel_path: "build".into(), baseline_mtime: 100, origin: None,
            };
            let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
            if with_cut {
                assert!(!w.is_empty() && !u_run.exists(), "owner-guard invariant ({case}/cut) must fail closed: {w:?}");
            } else {
                assert!(w.is_empty() && u_run.exists(), "owner-guard warm control ({case}/ctl) must stay warm: {w:?}");
            }
        }
    }

    // 11. Pure self-link cuts (`S = self^m`, guard `self`, `allow_plain_owner == true`) still
    // depend on `saw_excl`, late exclude crossings and `guard_idx == j + 1`; pin them with warm controls.
    {
        let put = |p: &Path, s: &str| { fs::create_dir_all(p.parent().unwrap()).unwrap(); fs::write(p, s).unwrap(); };
        let pkg = |dir: &Path, name: &str, extra: &str| {
            put(&dir.join("Cargo.toml"), &format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\n{extra}"));
        };
        let ws_vp = |path: &str| format!("[workspace]\n[workspace.dependencies]\nvp = {{ package = \"ver-pkg\", path = \"{path}\" }}\n");
        for (case, with_cut) in ["pure_excl_block", "pure_excl_late", "pure_idx"]
            .into_iter()
            .flat_map(|c| [(c, true), (c, false)])
        {
            let (tmp, ws_base, _u_base, _ctx_base) = mk_fixture();
            let ext_tmp = TempDir::new("cargo_pure_pin_ext");
            let excl = case.starts_with("pure_excl");
            let ws = if excl { tmp.0.join("outer/ws") } else { ws_base };
            let cache = ws.join("build");
            if excl {
                put(&ws.join("shared/v1"), "OLD");
                std::os::unix::fs::symlink("v1", ws.join("shared/link")).unwrap();
                pkg(&ws.join("demo"), "ver-pkg", "");
                put(&ws.join("demo/src/lib.rs"), "");
                let u_run_ex = cache.join("debug/.fingerprint/ver-pkg-bbbbbbbbbbbbbbbb");
                fs::create_dir_all(&u_run_ex).unwrap();
                put(&cache.join("debug/libver_pkg.d"), &format!("lib: {}/demo/src/lib.rs\n", ws.display()));
                put(&cache.join("debug/deps/libver_pkg-bbbbbbbbbbbbbbbb.d"), "lib: demo/src/lib.rs\n");
                put(&u_run_ex.join("run-build-script-b.json"), r#"{"local":[{"RerunIfChanged":{"paths":["."]}}]}"#);
                put(&tmp.0.join("outer/Cargo.toml"), &ws_vp(&ext_tmp.0.join("ext/y").display().to_string()));
            }
            let u_run = cache.join("debug/.fingerprint/ver-pkg-bbbbbbbbbbbbbbbb");
            let e = ext_tmp.0.join("ext");
            fs::create_dir_all(&e).unwrap();
            std::os::unix::fs::symlink(".", e.join("self")).unwrap();
            std::os::unix::fs::symlink(&e, ws.join("bridge")).unwrap();
            put(&e.join("y/Cargo.toml"), "[package]\nname = \"ver-pkg\"\nversion = \"2.0.0\"\n");
            pkg(&e.join("t"), "t", "[dependencies]\nvp = { workspace = true }\n");
            let (short, long) = match case {
                "pure_excl_block" => ("bridge/self/t", "bridge/self/self/t"),
                "pure_excl_late" => {
                    pkg(&e.join("w"), "w", "[workspace]\n[dependencies]\nt = { path = \"../t\" }\n");
                    ("bridge/self/w", "bridge/self/self/w")
                }
                _ => {
                    put(&e.join("p/Cargo.toml"), &ws_vp("../../y"));
                    std::os::unix::fs::symlink("..", e.join("p/up")).unwrap();
                    ("bridge/p/up/self/t", "bridge/self/p/up/self/t")
                }
            };
            let name = if short.ends_with('w') { "w" } else { "t" };
            put(&ws.join("Cargo.toml"), &format!(
                "[workspace]\nmembers = [\"demo\"]\n{}[workspace.dependencies]\nta = {{ package = \"{name}\", path = \"{short}\" }}\n{}",
                if excl { "exclude = [\"bridge/self/self\"]\n" } else { "" },
                if with_cut { format!("tb = {{ package = \"{name}\", path = \"{long}\" }}\n") } else { String::new() },
            ));
            let ctx = RelocateContext {
                old_root: None, new_root: ws.clone(), cache_dir: cache,
                cache_rel_path: "build".into(), baseline_mtime: 100, origin: None,
            };
            let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
            if with_cut {
                assert!(!w.is_empty() && !u_run.exists(), "pure self-link guard ({case}/cut) must fail closed: {w:?}");
            } else {
                assert!(w.is_empty() && u_run.exists(), "pure self-link warm control ({case}/ctl) must stay warm: {w:?}");
            }
        }
    }

    // 12. Alias fan-out over a workspace with a large `workspace.exclude` list shares one cached
    // `DirWs` by canonical directory and stays warm without duplicating exclusion lists.
    {
        let (_tmp, ws, u_run, ctx) = mk_fixture();
        for i in 0..7 {
            fs::create_dir_all(ws.join(format!("d{i}"))).unwrap();
            std::os::unix::fs::symlink(format!("../d{}", i + 1), ws.join(format!("d{i}/left"))).unwrap();
            std::os::unix::fs::symlink(format!("../d{}", i + 1), ws.join(format!("d{i}/right"))).unwrap();
        }
        fs::create_dir_all(ws.join("d7/pkg/src")).unwrap();
        let excl: Vec<String> = (0..1024).map(|i| format!("\"tool{i}\"")).collect();
        fs::write(ws.join("d7/Cargo.toml"), format!("[workspace]\nmembers = [\"pkg\"]\nexclude = [{}]\n", excl.join(", "))).unwrap();
        fs::write(ws.join("d7/pkg/Cargo.toml"), "[package]\nname = \"fan-pkg\"\nversion = \"0.1.0\"\n").unwrap();
        let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
        assert!(w.is_empty() && u_run.exists(), "alias fan-out over large exclude list must stay warm: {w:?}");
    }
}
