//! Cargo dep-info selection and per-unit invalidation on restore.
use crate::adapters::workspace_cache;
use crate::{CacheManager, MaterializeReport, PlatformKey};
use layr_core::{CommitOptions, Repo};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const DTRACE: &[u8] =
    b"provider RACCompoundDisposable {\n    probe added(char *, char *, long);\n    probe removed(char *, char *, long);\n};\n";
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
    fn fork(&self, name: &str) -> (MaterializeReport, PathBuf) {
        self.fork_with(name, |_| {})
    }

    // `checkout` changes the line's workspace before the restore.
    fn fork_with(&self, name: &str, checkout: impl FnOnce(&Path)) -> (MaterializeReport, PathBuf) {
        self.write("README.md", name.as_bytes());
        let commit = self.commit(name);
        let line = PathBuf::from(self.repo.line_new(name, Some(&commit), None).unwrap().path);
        checkout(&line);
        let platform = PlatformKey::for_adapter("cargo");
        let decl = workspace_cache(None);
        let rep =
            CacheManager::materialize_into_line_with_platform(&self.repo, name, "target", &decl, &commit, &platform).unwrap();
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
    project
        .write(&format!("target/debug/deps/app-{H1}.d"), dep_info(&format!("{p}/target/debug/deps/libapp-{H1}.rlib")).as_bytes());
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

const SCRIPT_OUTPUTS: [&str; 2] =
    ["target/debug/build/app-fedcba9876543210/out", "target/release/build/app/fedcba9876543210/out"];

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
        assert_eq!(
            fs::read(out.join("squirrel-mac-port/reactiveobjc/ReactiveObjC/RACCompoundDisposableProvider.d")).unwrap(),
            DTRACE
        );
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
    assert!(
        diagnostic.contains(&format!(
            "invalidated cargo unit release/build/broken/{bad}/fingerprint: corrupted Cargo dep-info (NUL byte)"
        )),
        "{diagnostic}"
    );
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
    project.write(
        "build.rs",
        br#"fn main() {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(out.join("x.d"), "provider p { probe a(); };\n").unwrap();
    std::fs::create_dir_all(out.join("obj")).unwrap();
    std::fs::write(out.join("obj/a.d"), format!("obj/a.o: {}/a.c\n", out.display())).unwrap();
    println!("cargo:rerun-if-changed=build.rs");
}"#,
    );
    let build = |dir: &Path| {
        let out = Command::new("cargo")
            .args(["build", "--offline", "--message-format=json"])
            .env("CARGO_TARGET_DIR", dir.join("target"))
            .env("RUSTC_WRAPPER", "")
            .env("CARGO_BUILD_RUSTC_WRAPPER", "")
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| {
                let v: serde_json::Value = serde_json::from_str(line).unwrap();
                v["reason"] == "compiler-artifact" && v["fresh"] == false
            })
            .count()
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
    let out = Command::new("cargo")
        .args([cmd, "--offline", "-q"])
        .env("CARGO_TARGET_DIR", dir.join("target"))
        .env("RUSTC_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "")
        .current_dir(dir)
        .output()
        .unwrap();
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
    project.write(
        "build.rs",
        br#"fn main() {
        println!("cargo:rerun-if-changed=watched");
        println!("cargo:rustc-env=DATA={}", std::path::Path::new("watched/a").exists());
    }"#,
    );
    project.write("watched/a", b"a");
    project.write("watched/b", b"b");
    let commit = project.commit("A");
    assert_eq!(cargo(&project.main, "run"), "true");
    project.save(&commit);

    fs::remove_file(project.main.join("watched/a")).unwrap();
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    let (rep, target) =
        project.fork_with("agent", |line| fs::File::open(line.join("watched")).unwrap().set_modified(old).unwrap());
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
                let (path, meta) = {
                    let e = entry.unwrap();
                    (e.path(), e.metadata().unwrap())
                };
                if meta.is_dir() {
                    stack.push(path);
                } else if !path.ends_with(crate::CACHE_META_FILE) {
                    found.push((path.strip_prefix(target).unwrap().to_path_buf(), meta.modified().unwrap()));
                }
            }
        }
        found.sort();
        found
    };
    let saved: Vec<_> =
        times(&project.main.join("target")).into_iter().filter(|(rel, _)| !rel.starts_with("debug/incremental")).collect();
    project.save(&commit);

    project.write("src/main.rs", br#"fn main() { print!("B"); }"#);
    let (rep, target) = project.fork("agent");
    assert!(rep.warm_hit && !rep.cold_fallback, "{:?}", rep.diagnostic);
    assert!(!target.join("debug/incremental").exists(), "saved cargo cache must omit profile incremental/");
    assert_eq!(times(&target), saved, "every non-incremental target file keeps its time");
    assert_eq!(cargo(target.parent().unwrap(), "run"), "B");
}

#[test]
fn cargo_skip_dir_drops_profile_incremental_and_keeps_custom_profiles_and_tools() {
    use crate::adapters::{CacheAdapter, CargoAdapter};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-skip-dir-{}", rand::random::<u64>())));
    let target = root.0.join("target");
    for d in [
        "debug/.fingerprint/pkg-0123456789abcdef",
        "debug/incremental/s-1",
        "release/incremental/s-2",
        "x86_64-unknown-linux-musl/debug/incremental/s-3",
        "build-dir-only/incremental/s-5",
        "incremental/deps",
        "incremental/incremental/s-4",
        "doc/incremental",
        "custom-tool/incremental",
    ] {
        fs::create_dir_all(target.join(d)).unwrap();
    }
    for f in [
        "release/.cargo-lock",
        "x86_64-unknown-linux-musl/debug/.cargo-lock",
        "build-dir-only/.cargo-build-lock",
        "incremental/.cargo-lock",
    ] {
        fs::write(target.join(f), b"").unwrap();
    }
    assert!(CargoAdapter.skip_dir(&target.join("debug/incremental")));
    assert!(CargoAdapter.skip_dir(&target.join("release/incremental")));
    assert!(CargoAdapter.skip_dir(&target.join("x86_64-unknown-linux-musl/debug/incremental")));
    assert!(CargoAdapter.skip_dir(&target.join("build-dir-only/incremental")));
    assert!(CargoAdapter.skip_dir(&target.join("incremental/incremental")));
    assert!(!CargoAdapter.skip_dir(&target.join("incremental")));
    assert!(!CargoAdapter.skip_dir(&target.join("doc/incremental")));
    assert!(!CargoAdapter.skip_dir(&target.join("custom-tool/incremental")));
}

#[cfg(unix)]
#[test]
fn verify_unbumpable_cargo_binary_dep_rerun_manifest_and_ninja_edges() {
    use crate::adapters::{CacheAdapter, CargoAdapter, NinjaAdapter, RelocateContext};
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
    let push_str = |v: &mut Vec<u8>, s: &str| {
        v.extend_from_slice(&(s.len() as u32).to_le_bytes());
        v.extend_from_slice(s.as_bytes());
    };
    bin.extend_from_slice(&1u32.to_le_bytes());
    bin.extend_from_slice(b"\xff\x01");
    bin.extend_from_slice(&2u32.to_le_bytes());
    bin.push(1);
    push_str(&mut bin, &format!("{}/crates/chain/src/../data/a.txt", old_ws.display()));
    bin.push(1);
    bin.extend_from_slice(&42u64.to_le_bytes());
    push_str(&mut bin, "deadbeef");
    bin.push(0);
    push_str(&mut bin, "src/lib.rs");
    bin.push(0);
    bin.extend_from_slice(&0u32.to_le_bytes());

    let (u_bin, u_rerun, u_clean) = (
        cache.join(format!("debug/.fingerprint/chain-{H1}")),
        cache.join(format!("debug/.fingerprint/app-{H2}")),
        cache.join("debug/.fingerprint/clean-1111111111111111"),
    );
    let u_app_bs = cache.join("debug/.fingerprint/app-3333333333333333");
    for u in [&u_bin, &u_rerun, &u_clean, &u_app_bs] {
        fs::create_dir_all(u).unwrap();
    }
    fs::create_dir_all(cache.join("debug/deps")).unwrap();
    fs::create_dir_all(cache.join("debug/build/app-3333333333333333")).unwrap();
    fs::write(new_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
    fs::write(new_ws.join("crates/chain/Cargo.toml"), "[package]\nname = \"chain\"\n").unwrap();
    fs::write(new_ws.join("crates/app/Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
    fs::write(cache.join(format!("debug/deps/libchain-{H1}.d")), "libchain.rlib: crates/chain/src/lib.rs\n").unwrap();
    fs::write(cache.join("debug/build/app-3333333333333333/build-script-build.d"), "bs: crates/app/build.rs\n").unwrap();
    let app_h: u64 = 0x0807_0605_0403_0201;
    let mut app_bin = Vec::new();
    app_bin.extend_from_slice(&1u32.to_le_bytes());
    app_bin.extend_from_slice(b"\xff\x01");
    app_bin.extend_from_slice(&1u32.to_le_bytes());
    app_bin.push(0);
    push_str(&mut app_bin, "build.rs");
    app_bin.push(0);
    app_bin.extend_from_slice(&0u32.to_le_bytes());
    fs::write(u_app_bs.join("dep-build-script-build"), &app_bin).unwrap();
    fs::write(u_app_bs.join("build-script-build"), format!("{:016x}", app_h.swap_bytes())).unwrap();
    fs::write(u_bin.join("dep-lib-chain"), &bin).unwrap();
    fs::write(
        u_rerun.join("run-build-script-b.json"),
        format!(r#"{{"local":[{{"RerunIfChanged":{{"paths":["assets"]}}}}],"deps":[[0,"build_script_build",false,{app_h}]]}}"#),
    )
    .unwrap();
    fs::write(u_clean.join("lib-clean.json"), r#"{"local":[{"Precalculated":"0.6.2"}]}"#).unwrap();
    let ctx = RelocateContext {
        old_root: Some(old_ws.clone()),
        new_root: new_ws.clone(),
        cache_dir: cache.clone(),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };

    // 1. Relocate rewrites kind=1 absolute old_ws path in binary dep-* while preserving checksum & format.
    CargoAdapter.relocate(&ctx).unwrap();
    let relocated = fs::read(u_bin.join("dep-lib-chain")).unwrap();
    assert!(relocated.windows(new_ws.to_string_lossy().len()).any(|w| w == new_ws.to_string_lossy().as_bytes()));
    assert!(!relocated.windows(old_ws.to_string_lossy().len()).any(|w| w == old_ws.to_string_lossy().as_bytes()));

    // 2. Unrelated symlink & sibling crate under shared `crates/` stay intact; `.cargo` fails closed;
    // chained symlink, direct retarget (`bumped_links`), and subdir `RerunIfChanged` invalidate only their units.
    fs::write(u_clean.join("dep-lib-clean"), {
        let mut d = Vec::new();
        d.extend_from_slice(&1u32.to_le_bytes());
        d.extend_from_slice(b"\xff\x01");
        d.extend_from_slice(&1u32.to_le_bytes());
        d.push(2);
        push_str(&mut d, "crates/unrelated/src/lib.rs");
        d.push(0);
        d.extend_from_slice(&0u32.to_le_bytes());
        d
    })
    .unwrap();
    assert!(CargoAdapter.verify_unbumpable(&ctx, &["ui/unrelated.js".into()], &[]).unwrap().is_empty());
    assert!(CargoAdapter.verify_unbumpable(&ctx, &[".cargo".into()], &[]).is_err());
    let w =
        CargoAdapter.verify_unbumpable(&ctx, &["crates/app/assets/link".into()], &["crates/chain/data/b.txt".into()]).unwrap();
    assert_eq!(w.len(), 2, "{w:?}");
    assert!(w.iter().any(|w| w.contains("(retargeted link 'crates/chain/data/b.txt')")), "{w:?}");
    assert!(w.iter().any(|w| w.contains("(unbumpable input 'crates/app/assets/link')")), "{w:?}");
    assert!(!u_bin.exists() && !u_rerun.exists() && u_clean.exists());

    // 3. Ninja: unrelated stays warm; mid-token `$` continuation, `|` without spaces, arbitrary `subninja` extension,
    // exact root symlink target, chained symlink, retained `.d`, and `.siso_fs_state` fail closed.
    fs::create_dir_all(ncache.join("obj")).unwrap();
    std::os::unix::fs::symlink(&new_ws, new_ws.join("ws_root_alias")).unwrap();
    fs::write(
        ncache.join("build.ninja"),
        "build note.txt: copy ../nd$\n    ata/n.txt|../ws_root_alias/hdr.h\nsubninja obj/edges.inc\n",
    )
    .unwrap();
    fs::write(ncache.join("obj/edges.inc"), "build o.o: cc ../ninc/chain.h\n").unwrap();
    fs::write(ncache.join("o.o.d"), "o.o: ../inc/h.h\n").unwrap();
    let nctx = RelocateContext {
        old_root: None,
        new_root: new_ws.clone(),
        cache_dir: ncache.clone(),
        cache_rel_path: "out".into(),
        baseline_mtime: 100,
        origin: None,
    };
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
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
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
        )
        .unwrap();
    }
    let ctx = RelocateContext {
        old_root: None,
        new_root: ws.clone(),
        cache_dir: cache.clone(),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    let warnings = CargoAdapter.verify_unbumpable(&ctx, &["shared/active.txt".into()], &[]).unwrap();
    assert_eq!(warnings, vec!["invalidated 12 units (unbumpable input 'shared/active.txt')"]);

    let mut inputs = Vec::new();
    for i in 0..5 {
        let hash = format!("aa{i:014x}");
        let rel = format!("shared/in_{i}.txt");
        fs::write(ws.join(&rel), "x").unwrap();
        fs::create_dir_all(cache.join(format!("debug/.fingerprint/m{i}-{hash}"))).unwrap();
        fs::write(cache.join(format!("debug/deps/libm{i}-{hash}.d")), format!("libm{i}.rlib: {}/{rel}\n", ws.display())).unwrap();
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
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-scope-{}", rand::random::<u64>())));
    let (ws, cache, ext) = (root.0.join("ws"), root.0.join("target"), root.0.join("ext_git"));
    for d in ["crates/alpha/src", "crates/beta/src", "crates/common/src", "crates/pkg/src", "shared", "web/assets"] {
        fs::create_dir_all(ws.join(d)).unwrap();
    }
    fs::create_dir_all(ext.join("src")).unwrap();
    fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
    fs::write(ws.join("crates/alpha/Cargo.toml"), "[package]\nname = \"alpha\"\n").unwrap();
    fs::write(ws.join("crates/beta/Cargo.toml"), "[package]\nname = \"beta\"\n").unwrap();
    fs::write(ws.join("crates/common/Cargo.toml"), "[package]\nname = \"common\"\n").unwrap();
    fs::write(ws.join("crates/pkg/Cargo.toml"), "[package]\nname = \"some-pkg\"\n").unwrap();
    fs::write(ext.join("Cargo.toml"), "[package]\nname = \"ext_git\"\n").unwrap();
    fs::write(ws.join("shared/target.txt"), "v1").unwrap();
    std::os::unix::fs::symlink("target.txt", ws.join("shared/link")).unwrap();
    std::os::unix::fs::symlink("assets", ws.join("web/assets_link")).unwrap();

    // Helper: write a valid Cargo binary dep-info v1 with BinDepKind::Package entries.
    let bin_dep = |rels: &[&str]| -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(b"\xff\x01");
        out.extend_from_slice(&(rels.len() as u32).to_le_bytes());
        for r in rels {
            out.push(0); // BinDepKind::Package
            out.extend_from_slice(&(r.len() as u32).to_le_bytes());
            out.extend_from_slice(r.as_bytes());
            out.push(0); // no checksum
        }
        out.extend_from_slice(&0u32.to_le_bytes()); // 0 env vars
        out
    };

    // Classic layout compile units + build-script compile/run pair (alpha has run-build-script).
    let bs_hash_u64: u64 = 0x1122_3344_5566_7788;
    let bs_hash_hex = format!("{:016x}", bs_hash_u64.swap_bytes());
    let u_alpha_bs = cache.join("debug/.fingerprint/alpha-aaaa111111111111");
    let u_alpha_run = cache.join(format!("debug/.fingerprint/alpha-{H1}"));
    let u_beta_bs = cache.join("debug/.fingerprint/beta-bbbb222222222222");
    let u_beta_run = cache.join(format!("debug/.fingerprint/beta-{H2}"));
    let u_ext_bs = cache.join("debug/.fingerprint/ext_git-3333000000000000");
    let u_ext_run = cache.join("debug/.fingerprint/ext_git-3333333333333333");
    let u_pkg_lib = cache.join("debug/.fingerprint/some-pkg-4444444444444444");
    for u in [&u_alpha_bs, &u_alpha_run, &u_beta_bs, &u_beta_run, &u_ext_bs, &u_ext_run, &u_pkg_lib] {
        fs::create_dir_all(u).unwrap();
    }
    fs::create_dir_all(cache.join("debug/deps")).unwrap();
    fs::create_dir_all(cache.join("debug/build/alpha-aaaa111111111111")).unwrap();
    fs::create_dir_all(cache.join("debug/build/beta-bbbb222222222222")).unwrap();
    fs::create_dir_all(cache.join("debug/build/ext_git-3333000000000000")).unwrap();
    fs::create_dir_all(cache.join("debug/build/some-pkg-4444444444444444")).unwrap();

    // alpha build script compile + run (Precalculated)
    fs::write(
        cache.join("debug/build/alpha-aaaa111111111111/build-script-build.d"),
        "build-script-build: crates/alpha/build.rs\n",
    )
    .unwrap();
    fs::write(u_alpha_bs.join("dep-build-script-build"), bin_dep(&["build.rs"])).unwrap();
    fs::write(u_alpha_bs.join("build-script-build"), &bs_hash_hex).unwrap();
    fs::write(
        u_alpha_run.join("run-build-script-build.json"),
        format!(r#"{{"local":[{{"Precalculated":"12345s (alpha)"}}],"deps":[[0,"build_script_build",false,{bs_hash_u64}]]}}"#),
    )
    .unwrap();

    // beta build script compile + run (RerunIfChanged("."))
    let beta_bs_u64: u64 = 0x2233_4455_6677_8899;
    fs::write(cache.join("debug/build/beta-bbbb222222222222/build-script-build.d"), "build-script-build: crates/beta/build.rs\n")
        .unwrap();
    fs::write(u_beta_bs.join("dep-build-script-build"), bin_dep(&["build.rs"])).unwrap();
    fs::write(u_beta_bs.join("build-script-build"), format!("{:016x}", beta_bs_u64.swap_bytes())).unwrap();
    fs::write(
        u_beta_run.join("run-build-script-build.json"),
        format!(r#"{{"local":[{{"RerunIfChanged":{{"paths":["."]}}}}],"deps":[[1,"build_script_build",false,{beta_bs_u64}]]}}"#),
    )
    .unwrap();

    // ext_git build script compile + run (absolute .d + RerunIfChanged("."))
    let ext_bs_u64: u64 = 0x3344_5566_7788_99aa;
    fs::write(
        cache.join("debug/build/ext_git-3333000000000000/build-script-build.d"),
        format!("build-script-build: {}/build.rs\n", ext.display()),
    )
    .unwrap();
    fs::write(u_ext_bs.join("dep-build-script-build"), bin_dep(&["build.rs"])).unwrap();
    fs::write(u_ext_bs.join("build-script-build"), format!("{:016x}", ext_bs_u64.swap_bytes())).unwrap();
    fs::write(
        u_ext_run.join("run-build-script-build.json"),
        format!(r#"{{"local":[{{"RerunIfChanged":{{"paths":["."]}}}}],"deps":[[2,"build_script_build",false,{ext_bs_u64}]]}}"#),
    )
    .unwrap();

    // some-pkg lib unit (Cargo 1.97 deps/<crate>-<hash>.d + BinDepKind::Package)
    fs::write(cache.join("debug/deps/libsome_pkg-4444444444444444.d"), "libsome_pkg.rlib: crates/pkg/src/lib.rs\n").unwrap();
    fs::write(u_pkg_lib.join("dep-lib-some_pkg"), bin_dep(&["src/lib.rs"])).unwrap();

    // Cargo 1.100 layout unit for common (build/<pkg>/<hash>/out/*.d + fingerprint/dep-*)
    let u_common_fp = cache.join("debug/build/common/5555555555555555/fingerprint");
    let u_common_out = cache.join("debug/build/common/5555555555555555/out");
    fs::create_dir_all(&u_common_fp).unwrap();
    fs::create_dir_all(&u_common_out).unwrap();
    fs::write(u_common_out.join("libcommon.d"), "libcommon.rlib: crates/common/src/lib.rs\n").unwrap();
    fs::write(u_common_fp.join("dep-lib-common"), bin_dep(&["src/lib.rs"])).unwrap();

    let ctx = RelocateContext {
        old_root: None,
        new_root: ws.clone(),
        cache_dir: cache.clone(),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };

    // Unrelated symlink in shared/ must NOT invalidate any proved unit (alpha, beta, ext_git, some-pkg, common).
    let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w.is_empty(), "unrelated symlink must stay warm: {w:?}");

    // Symlink inside crates/alpha pointing to shared/target.txt MUST invalidate alpha (and its build script) only!
    std::os::unix::fs::symlink("../../shared/target.txt", ws.join("crates/alpha/escape")).unwrap();
    let w2 = CargoAdapter.verify_unbumpable(&ctx, &["shared/target.txt".into()], &[]).unwrap();
    assert!(!w2.is_empty(), "package-scoped symlink escape must invalidate alpha");
    assert!(!u_alpha_run.exists(), "alpha run-build-script must be invalidated");
    assert!(u_beta_run.exists(), "beta must remain warm");
    assert!(u_ext_run.exists(), "ext_git must remain warm");
    assert!(u_pkg_lib.exists(), "some-pkg must remain warm");
    assert!(u_common_fp.exists(), "common must remain warm");

    // External symlink pointing back into workspace MUST invalidate ext_git only!
    std::os::unix::fs::symlink(ws.join("shared/target.txt"), ext.join("back_into_ws")).unwrap();
    let w3 = CargoAdapter.verify_unbumpable(&ctx, &["shared/target.txt".into()], &[]).unwrap();
    assert!(!w3.is_empty(), "external symlink pointing into workspace must invalidate ext_git");
    assert!(!u_ext_run.exists(), "ext_git must be invalidated");
    assert!(u_beta_run.exists(), "beta must still remain warm");
}

#[cfg(unix)]
#[test]
fn cargo_watch_fail_closed_invariants() {
    use super::{CacheAdapter, CargoAdapter, RelocateContext};
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let bin_dep = |rels: &[&str]| -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(b"\xff\x01");
        out.extend_from_slice(&(rels.len() as u32).to_le_bytes());
        for r in rels {
            out.push(0);
            out.extend_from_slice(&(r.len() as u32).to_le_bytes());
            out.extend_from_slice(r.as_bytes());
            out.push(0);
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    };
    let setup_case = |label: &str, setup: &dyn Fn(&Path, &Path)| -> (Cleanup, Vec<String>, bool) {
        let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-fc-{label}-{}", rand::random::<u64>())));
        let (ws, cache) = (root.0.join("ws"), root.0.join("target"));
        fs::create_dir_all(ws.join("crates/app/src")).unwrap();
        fs::create_dir_all(ws.join("shared")).unwrap();
        fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
        fs::write(ws.join("crates/app/Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        fs::write(ws.join("shared/t.txt"), "v1").unwrap();
        std::os::unix::fs::symlink("t.txt", ws.join("shared/link")).unwrap();
        let u_bs = cache.join("debug/.fingerprint/app-1111111111111111");
        let u_run = cache.join("debug/.fingerprint/app-2222222222222222");
        fs::create_dir_all(&u_bs).unwrap();
        fs::create_dir_all(&u_run).unwrap();
        fs::create_dir_all(cache.join("debug/build/app-1111111111111111")).unwrap();
        let h_u64: u64 = 0xaaaa_bbbb_cccc_dddd;
        fs::write(cache.join("debug/build/app-1111111111111111/build-script-build.d"), "bs: crates/app/build.rs\n").unwrap();
        fs::write(u_bs.join("dep-build-script-build"), bin_dep(&["build.rs"])).unwrap();
        fs::write(u_bs.join("build-script-build"), format!("{:016x}", h_u64.swap_bytes())).unwrap();
        fs::write(
            u_run.join("run-build-script-build.json"),
            format!(r#"{{"local":[{{"RerunIfChanged":{{"paths":["."]}}}}],"deps":[[0,"build_script_build",false,{h_u64}]]}}"#),
        )
        .unwrap();
        setup(&ws, &root.0);
        let ctx = RelocateContext {
            old_root: None,
            new_root: ws,
            cache_dir: cache,
            cache_rel_path: "target".into(),
            baseline_mtime: 100,
            origin: None,
        };
        let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
        (root, w, !u_run.exists())
    };

    // 1. Control: clean workspace stays warm.
    let (_r, w, inv) = setup_case("ctrl", &|_, _| {});
    assert!(w.is_empty() && !inv, "clean workspace control must stay warm: {w:?}");

    // 2. Duplicate package name inside repo fails closed.
    let (_r, w, inv) = setup_case("dup", &|ws, _| {
        fs::create_dir_all(ws.join("other/app")).unwrap();
        fs::write(ws.join("other/app/Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
    });
    assert!(!w.is_empty() && inv, "duplicate package name must fail closed");

    // 3. In-repo directory symlink aliasing a Cargo.toml directory fails closed.
    let (_r, w, inv) = setup_case("alias", &|ws, _| {
        std::os::unix::fs::symlink("crates/app", ws.join("app_alias")).unwrap();
    });
    assert!(!w.is_empty() && inv, "directory symlink aliasing package must fail closed");

    // 4. Cargo.lock with local + registry same-name package fails closed.
    let (_r, w, inv) = setup_case("lock", &|ws, _| {
        fs::write(ws.join("Cargo.lock"),
            "[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"app\"\nversion = \"0.2.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        ).unwrap();
    });
    assert!(!w.is_empty() && inv, "Cargo.lock local + registry name collision must fail closed");

    // 5. External path dep with duplicate package name fails closed.
    let (_r, w, inv) = setup_case("extdup", &|ws, root| {
        let ext = root.join("ext_dup");
        fs::create_dir_all(&ext).unwrap();
        fs::write(ext.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        fs::write(
            ws.join("crates/app/Cargo.toml"),
            format!("[package]\nname = \"app\"\n[dependencies]\ne = {{ path = \"{}\" }}\n", ext.display()),
        )
        .unwrap();
    });
    assert!(!w.is_empty() && inv, "external path dep name collision must fail closed");

    // 6. FIFO Cargo.toml must fail closed without blocking.
    let (_r, w, inv) = setup_case("fifo", &|ws, _| {
        let fifo_dir = ws.join("fifo_pkg");
        fs::create_dir_all(&fifo_dir).unwrap();
        let c = std::ffi::CString::new(fifo_dir.join("Cargo.toml").as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    });
    assert!(!w.is_empty() && inv, "FIFO Cargo.toml must fail closed without hanging");

    // 7. Unix literal backslash directory in workspace members fails closed safely.
    let (_r, w, inv) = setup_case("bslash", &|ws, _| {
        fs::create_dir_all(ws.join(r"pkg\demo")).unwrap();
        fs::write(ws.join(r"pkg\demo/Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\", \"pkg\\\\demo\"]\n").unwrap();
    });
    assert!(!w.is_empty() && inv, "literal backslash member pattern must fail closed");

    // 8. Symlinked workspace root (sym_ws -> real_ws) stays warm on unrelated symlink.
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-symroot-{}", rand::random::<u64>())));
    let (real_ws, sym_ws, cache) = (root.0.join("real_ws"), root.0.join("sym_ws"), root.0.join("target"));
    fs::create_dir_all(real_ws.join("crates/app/src")).unwrap();
    fs::create_dir_all(real_ws.join("shared")).unwrap();
    fs::write(real_ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
    fs::write(real_ws.join("crates/app/Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
    fs::write(real_ws.join("shared/t.txt"), "v1").unwrap();
    std::os::unix::fs::symlink("t.txt", real_ws.join("shared/link")).unwrap();
    std::os::unix::fs::symlink(&real_ws, &sym_ws).unwrap();
    let u_bs = cache.join("debug/.fingerprint/app-1111111111111111");
    let u_run = cache.join("debug/.fingerprint/app-2222222222222222");
    fs::create_dir_all(&u_bs).unwrap();
    fs::create_dir_all(&u_run).unwrap();
    fs::create_dir_all(cache.join("debug/build/app-1111111111111111")).unwrap();
    let h_u64: u64 = 0x1234_5678_9abc_def0;
    fs::write(cache.join("debug/build/app-1111111111111111/build-script-build.d"), "bs: crates/app/build.rs\n").unwrap();
    fs::write(u_bs.join("dep-build-script-build"), bin_dep(&["build.rs"])).unwrap();
    fs::write(u_bs.join("build-script-build"), format!("{:016x}", h_u64.swap_bytes())).unwrap();
    fs::write(
        u_run.join("run-build-script-build.json"),
        format!(r#"{{"local":[{{"RerunIfChanged":{{"paths":["."]}}}}],"deps":[[0,"build_script_build",false,{h_u64}]]}}"#),
    )
    .unwrap();
    let ctx = RelocateContext {
        old_root: None,
        new_root: sym_ws,
        cache_dir: cache,
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    let w = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w.is_empty() && u_run.exists(), "symlinked workspace root must stay warm on unrelated symlink: {w:?}");
}

#[cfg(unix)]
#[test]
fn real_cargo_per_unit_scoping_and_unrelated_symlink() {
    use super::{CacheAdapter, CargoAdapter, RelocateContext};
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-real-scope-{}", rand::random::<u64>())));
    let (ws, ext) = (root.0.join("ws"), root.0.join("ext_dep"));
    for d in ["crates/alpha/src", "crates/beta/src", "shared"] {
        fs::create_dir_all(ws.join(d)).unwrap();
    }
    fs::create_dir_all(ext.join("src")).unwrap();
    fs::write(ws.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n").unwrap();
    fs::write(ext.join("Cargo.toml"), "[package]\nname = \"ext_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(ext.join("build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=.\"); }\n").unwrap();
    fs::write(ext.join("src/lib.rs"), "pub fn ext_val() -> i32 { 7 }\n").unwrap();
    fs::write(ws.join("crates/alpha/Cargo.toml"), format!(
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\next_dep = {{ path = \"{}\" }}\n",
        ext.display()
    )).unwrap();
    fs::write(ws.join("crates/alpha/build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=.\"); }\n").unwrap();
    fs::write(ws.join("crates/alpha/src/lib.rs"), "pub fn a() -> i32 { ext_dep::ext_val() }\n").unwrap();
    fs::write(
        ws.join("crates/beta/Cargo.toml"),
        "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"custom_bs.rs\"\n",
    )
    .unwrap();
    fs::write(ws.join("crates/beta/custom_bs.rs"), "fn main() { println!(\"cargo:rerun-if-changed=.\"); }\n").unwrap();
    fs::write(ws.join("crates/beta/src/lib.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();
    fs::write(ws.join("shared/target.txt"), "v1").unwrap();
    std::os::unix::fs::symlink("target.txt", ws.join("shared/link")).unwrap();

    let status = std::process::Command::new("cargo")
        .args(["build", "--offline", "--workspace"])
        .current_dir(&ws)
        .env("CARGO_TARGET_DIR", ws.join("target"))
        .status()
        .unwrap();
    assert!(status.success(), "real cargo build failed");

    let ctx = RelocateContext {
        old_root: None,
        new_root: ws.clone(),
        cache_dir: ws.join("target"),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    let w1 = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w1.is_empty(), "unrelated symlink must stay warm on real Cargo target: {w1:?}");

    std::os::unix::fs::symlink("../../shared/target.txt", ws.join("crates/beta/escape.txt")).unwrap();
    let w2 = CargoAdapter.verify_unbumpable(&ctx, &["shared/target.txt".into()], &[]).unwrap();
    assert!(!w2.is_empty(), "package-scoped symlink in beta must invalidate real Cargo beta unit");

    // Empty `[workspace]` under an unrelated directory alias (`alias -> fixtures`) stays warm.
    fs::create_dir_all(ws.join("fixtures")).unwrap();
    fs::write(ws.join("fixtures/Cargo.toml"), "[workspace]\n").unwrap();
    std::os::unix::fs::symlink("fixtures", ws.join("alias")).unwrap();
    let w3 = CargoAdapter.verify_unbumpable(&ctx, &["shared/link".into()], &[]).unwrap();
    assert!(w3.is_empty(), "unrelated alias to empty [workspace] must stay warm: {w3:?}");
}

#[cfg(unix)]
#[test]
fn real_cargo_nested_ws_symlinked_roots_links_and_skipped_dir() {
    use super::{CacheAdapter, CargoAdapter, RelocateContext};
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let run_cargo = |dir: &Path, target: &Path, args: &[&str]| {
        let st = std::process::Command::new("cargo")
            .args(args)
            .current_dir(dir)
            .env("CARGO_TARGET_DIR", target)
            .env("CARGO_INCREMENTAL", "0")
            .status()
            .unwrap();
        assert!(st.success(), "cargo {args:?} failed in {}", dir.display());
    };

    // 1. Subdirectory workspace sharing repo-root target (no root Cargo.toml) MUST fail closed.
    let r1 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-nested-{}", rand::random::<u64>())));
    let (repo, nested, target) = (r1.0.join("repo"), r1.0.join("repo/nested"), r1.0.join("repo/target"));
    for d in ["nested/src", "shared1"] {
        fs::create_dir_all(repo.join(d)).unwrap();
    }
    fs::write(repo.join("shared1/input.txt"), "OLD").unwrap();
    std::os::unix::fs::symlink("../shared1", nested.join("data")).unwrap();
    fs::write(nested.join("Cargo.toml"), "[package]\nname = \"foo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(nested.join("build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=data/input.txt\"); }\n").unwrap();
    fs::write(nested.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    run_cargo(&nested, &target, &["check", "--offline"]);
    let ctx1 = RelocateContext {
        old_root: None,
        new_root: repo,
        cache_dir: target,
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    let w1 = CargoAdapter.verify_unbumpable(&ctx1, &["shared1/input.txt".into()], &[]).unwrap();
    assert!(!w1.is_empty(), "nested workspace without root Cargo.toml must fail closed");

    // 2. Symlinked workspace member -> external pkg + external symlinked path dep + node_modules glob.
    let r2 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-sympkg-{}", rand::random::<u64>())));
    let (ws, deep_m, deep_d, links) = (r2.0.join("ws"), r2.0.join("deep/ext_m"), r2.0.join("deep/ext_d"), r2.0.join("links"));
    for d in ["crates/watched_dir", "shared", "node_modules", "crates/nm_app/src"] {
        fs::create_dir_all(ws.join(d)).unwrap();
    }
    for d in [&deep_m, &deep_d] {
        fs::create_dir_all(d.join("src")).unwrap();
    }
    fs::create_dir_all(&links).unwrap();
    fs::write(ws.join("shared/secret.txt"), "v1").unwrap();
    std::os::unix::fs::symlink("../../shared/secret.txt", ws.join("crates/watched_dir/link.txt")).unwrap();
    std::os::unix::fs::symlink(&deep_m, ws.join("crates/ext_member")).unwrap();
    std::os::unix::fs::symlink(&deep_d, links.join("ext_link")).unwrap();
    std::os::unix::fs::symlink("../crates/nm_app", ws.join("node_modules/alias")).unwrap();
    fs::write(deep_m.join("Cargo.toml"), "[package]\nname = \"ext_m\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(deep_m.join("build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=../watched_dir\"); }\n").unwrap();
    fs::write(deep_m.join("src/lib.rs"), "pub fn m() {}\n").unwrap();
    fs::write(deep_d.join("Cargo.toml"), "[package]\nname = \"ext_d\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(deep_d.join("build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=../../ws/shared/secret.txt\"); }\n")
        .unwrap();
    fs::write(deep_d.join("src/lib.rs"), "pub fn e() {}\n").unwrap();
    fs::write(ws.join("crates/nm_app/Cargo.toml"), format!(
        "[package]\nname = \"nm_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\next_d = {{ path = \"{}\" }}\n",
        links.join("ext_link").display()
    )).unwrap();
    fs::write(ws.join("crates/nm_app/build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=../crates/watched_dir\"); }\n")
        .unwrap();
    fs::write(ws.join("crates/nm_app/src/lib.rs"), "pub fn n() { ext_d::e(); }\n").unwrap();
    fs::write(ws.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"crates/ext_*\", \"node_modules/alias*\"]\n")
        .unwrap();
    run_cargo(&ws, &ws.join("target"), &["check", "--offline", "--workspace"]);
    let ctx2 = RelocateContext {
        old_root: None,
        new_root: ws.clone(),
        cache_dir: ws.join("target"),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    let w2 = CargoAdapter.verify_unbumpable(&ctx2, &["shared/secret.txt".into()], &[]).unwrap();
    assert!(!w2.is_empty(), "symlinked pkg root and node_modules glob must fail closed");
    // All 3 packages (ext_m, ext_d, nm_app) must have their run-build-script fingerprints removed!
    let mut left_runs = Vec::new();
    let mut stack = vec![ws.join("target")];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if e.file_name().to_str().is_some_and(|n| n.starts_with("run-build-script-")) {
                left_runs.push(p);
            }
        }
    }
    assert!(left_runs.is_empty(), "every symlinked/node_modules build script must be invalidated, left: {left_runs:?}");

    // 3. Build script depending on a `links` crate stays warm on unrelated change, invalidates on own change.
    let r3 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-links-{}", rand::random::<u64>())));
    let ws3 = r3.0.join("ws");
    for d in ["sys/src", "wrap/src", "other"] {
        fs::create_dir_all(ws3.join(d)).unwrap();
    }
    fs::write(ws3.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"sys\", \"wrap\"]\n").unwrap();
    fs::write(
        ws3.join("sys/Cargo.toml"),
        "[package]\nname = \"sys\"\nversion = \"0.1.0\"\nedition = \"2021\"\nlinks = \"zzfoo\"\n",
    )
    .unwrap();
    fs::write(ws3.join("sys/build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }\n").unwrap();
    fs::write(ws3.join("sys/src/lib.rs"), "").unwrap();
    fs::write(
        ws3.join("wrap/Cargo.toml"),
        "[package]\nname = \"wrap\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nsys = { path = \"../sys\" }\n",
    )
    .unwrap();
    fs::write(ws3.join("wrap/build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }\n").unwrap();
    fs::write(ws3.join("wrap/src/lib.rs"), "").unwrap();
    fs::write(ws3.join("other/unrelated.txt"), "x").unwrap();
    run_cargo(&ws3, &ws3.join("target"), &["build", "--offline", "--workspace"]);
    let ctx3 = RelocateContext {
        old_root: None,
        new_root: ws3.clone(),
        cache_dir: ws3.join("target"),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    assert!(
        CargoAdapter.verify_unbumpable(&ctx3, &["other/unrelated.txt".into()], &[]).unwrap().is_empty(),
        "links-dep build script must stay warm"
    );
    assert!(
        !CargoAdapter.verify_unbumpable(&ctx3, &["wrap/build.rs".into()], &[]).unwrap().is_empty(),
        "links-dep build script must invalidate on own build.rs"
    );
}

#[cfg(unix)]
#[test]
fn real_cargo_r28_abs_include_node_modules_alias_ancestor_watch_and_registry_warm() {
    use super::{CacheAdapter, CargoAdapter, RelocateContext};
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let set_old_mtime = |p: &Path| {
        layr_objects::fsutil::set_mtime(
            &fs::File::open(p).unwrap(),
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000),
        )
        .unwrap();
    };
    let run_test_bin = |dir: &Path, target: &Path, extra: &[&str]| -> String {
        let mut cmd = std::process::Command::new("cargo");
        cmd.args(["test", "--offline", "--no-run"])
            .args(extra)
            .current_dir(dir)
            .env("CARGO_TARGET_DIR", target)
            .env("CARGO_INCREMENTAL", "0");
        assert!(cmd.status().unwrap().success(), "cargo test --no-run failed in {}", dir.display());
        let mut cmd2 = std::process::Command::new("cargo");
        cmd2.args(["test", "--offline"])
            .args(extra)
            .args(["--", "--nocapture"])
            .current_dir(dir)
            .env("CARGO_TARGET_DIR", target)
            .env("CARGO_INCREMENTAL", "0");
        let out = cmd2.output().unwrap();
        assert!(out.status.success(), "cargo test failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // 1. Absolute `include_str!` to a same-named sibling package must NOT supply a false root.
    let r1 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-absinc-{}", rand::random::<u64>())));
    let (repo1, pkg1, copy1, target1) = (r1.0.join("r"), r1.0.join("r/pkg"), r1.0.join("r/copy"), r1.0.join("r/target"));
    for d in ["pkg/src", "pkg/shared", "copy/src"] {
        fs::create_dir_all(repo1.join(d)).unwrap();
    }
    let (f_old, f_new) = (r1.0.join("OLD"), r1.0.join("NEW"));
    fs::write(&f_old, "OLD").unwrap();
    set_old_mtime(&f_old);
    fs::write(&f_new, "NEW!").unwrap();
    set_old_mtime(&f_new);
    std::os::unix::fs::symlink(&f_old, pkg1.join("shared/data")).unwrap();
    std::os::unix::fs::symlink("shared/data", pkg1.join("alias")).unwrap();
    fs::write(copy1.join("Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(copy1.join("build.rs"), "fn main() {}\n").unwrap();
    fs::write(copy1.join("src/lib.rs"), "").unwrap();
    fs::write(pkg1.join("Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(pkg1.join("build.rs"),
        "const _: &str = include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../copy/build.rs\"));\nfn main() { println!(\"cargo:rerun-if-changed=alias\"); println!(\"cargo:rustc-env=VAL={}\", std::fs::read_to_string(\"alias\").unwrap()); }\n"
    ).unwrap();
    fs::write(pkg1.join("src/main.rs"), "fn main() { println!(\"{}\", env!(\"VAL\")); }\n#[test] fn probe() { main(); }\n")
        .unwrap();
    assert!(run_test_bin(&pkg1, &target1, &[]).contains("OLD"));
    fs::remove_file(pkg1.join("shared/data")).unwrap();
    std::os::unix::fs::symlink(&f_new, pkg1.join("shared/data")).unwrap();
    let ctx1 = RelocateContext {
        old_root: None,
        new_root: repo1,
        cache_dir: target1.clone(),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    let w1 = CargoAdapter.verify_unbumpable(&ctx1, &["pkg/shared/data".into()], &[]).unwrap();
    assert!(!w1.is_empty(), "abs include_str! to duplicate sibling must not hide unproved pkg");
    assert!(run_test_bin(&pkg1, &target1, &[]).contains("NEW!"));

    // 2. Visible directory symlink into `node_modules` concealing a duplicate package must fail closed.
    let r2 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-nmalias-{}", rand::random::<u64>())));
    let (repo2, target2) = (r2.0.join("r"), r2.0.join("r/target"));
    for d in ["app/src", "app/data", "shared", "node_modules/tool/src", "node_modules/tool/nested/app/src"] {
        fs::create_dir_all(repo2.join(d)).unwrap();
    }
    fs::write(repo2.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"app\", \"alias*\"]\n").unwrap();
    std::os::unix::fs::symlink("node_modules/tool", repo2.join("alias")).unwrap();
    fs::write(
        repo2.join("node_modules/tool/Cargo.toml"),
        "[package]\nname = \"tool\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(repo2.join("node_modules/tool/src/lib.rs"), "").unwrap();
    fs::write(repo2.join("node_modules/tool/nested/Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"app\"]\n").unwrap();
    let bs_src = "fn main() { println!(\"cargo:rerun-if-changed=data/watch\"); println!(\"cargo:rustc-env=X={}\", std::fs::read_to_string(\"data/watch\").unwrap()); }\n";
    let main_src = "fn main() { println!(\"{}\", env!(\"X\")); }\n#[test] fn probe() { main(); }\n";
    for app_dir in [repo2.join("app"), repo2.join("node_modules/tool/nested/app")] {
        fs::write(app_dir.join("Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        fs::write(app_dir.join("build.rs"), bs_src).unwrap();
        fs::write(app_dir.join("src/main.rs"), main_src).unwrap();
    }
    fs::write(repo2.join("app/data/watch"), "DECOY").unwrap();
    fs::write(repo2.join("shared/watch"), "OLD").unwrap();
    set_old_mtime(&repo2.join("shared/watch"));
    std::os::unix::fs::symlink("../../../../shared", repo2.join("node_modules/tool/nested/app/data")).unwrap();
    assert!(run_test_bin(&repo2, &target2, &["--manifest-path", "alias/nested/Cargo.toml", "-p", "app"]).contains("OLD"));
    fs::write(repo2.join("shared/watch"), "NEW").unwrap();
    set_old_mtime(&repo2.join("shared/watch"));
    let ctx2 = RelocateContext {
        old_root: None,
        new_root: repo2.clone(),
        cache_dir: target2.clone(),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    let w2 = CargoAdapter.verify_unbumpable(&ctx2, &["shared/watch".into()], &[]).unwrap();
    assert!(!w2.is_empty(), "visible symlink into node_modules concealing duplicate pkg must invalidate");
    assert!(run_test_bin(&repo2, &target2, &["--manifest-path", "alias/nested/Cargo.toml", "-p", "app"]).contains("NEW"));

    // 3. External sibling path dep watching `..` (strict ancestor of `canon_root`) must invalidate.
    let r3 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-ancwatch-{}", rand::random::<u64>())));
    let (ws3, ext3) = (r3.0.join("ws"), r3.0.join("ext_sib"));
    for d in ["src", "shared"] {
        fs::create_dir_all(ws3.join(d)).unwrap();
    }
    fs::create_dir_all(ext3.join("src")).unwrap();
    fs::write(ws3.join("shared/secret.txt"), "V1").unwrap();
    fs::write(ext3.join("Cargo.toml"), "[package]\nname = \"ext_sib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(ext3.join("build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=..\"); }\n").unwrap();
    fs::write(ext3.join("src/lib.rs"), "pub fn v() {}\n").unwrap();
    fs::write(ws3.join("Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\next_sib = { path = \"../ext_sib\" }\n").unwrap();
    fs::write(ws3.join("src/lib.rs"), "pub fn f() { ext_sib::v(); }\n").unwrap();
    assert!(
        std::process::Command::new("cargo")
            .args(["check", "--offline"])
            .current_dir(&ws3)
            .env("CARGO_TARGET_DIR", ws3.join("target"))
            .status()
            .unwrap()
            .success()
    );
    let ctx3 = RelocateContext {
        old_root: None,
        new_root: ws3.clone(),
        cache_dir: ws3.join("target"),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    assert!(
        !CargoAdapter.verify_unbumpable(&ctx3, &["shared/secret.txt".into()], &[]).unwrap().is_empty(),
        "watching strict ancestor of canon_root must invalidate"
    );

    // 4. Offline vendored registry crate (0-entry `dep-build-script-build`) stays warm on unrelated symlink.
    let r4 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-regwarm-{}", rand::random::<u64>())));
    let (ws4, vend4) = (r4.0.join("ws"), r4.0.join("vendor/regcrate-0.1.0"));
    for d in ["src", ".cargo", "docs"] {
        fs::create_dir_all(ws4.join(d)).unwrap();
    }
    fs::create_dir_all(vend4.join("src")).unwrap();
    fs::write(vend4.join("Cargo.toml"), "[package]\nname = \"regcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(vend4.join("build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }\n").unwrap();
    fs::write(vend4.join("src/lib.rs"), "pub fn k() -> u32 { 42 }\n").unwrap();
    fs::write(vend4.join(".cargo-checksum.json"), r#"{"files":{}}"#).unwrap();
    fs::write(
        ws4.join(".cargo/config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = \"vendored\"\n[source.vendored]\ndirectory = \"{}\"\n",
            r4.0.join("vendor").display()
        ),
    )
    .unwrap();
    fs::write(
        ws4.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nregcrate = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(ws4.join("src/lib.rs"), "pub fn g() -> u32 { regcrate::k() }\n").unwrap();
    fs::write(ws4.join("docs/x"), "x").unwrap();
    std::os::unix::fs::symlink("x", ws4.join("docs/y")).unwrap();
    assert!(
        std::process::Command::new("cargo")
            .args(["build", "--offline"])
            .current_dir(&ws4)
            .env("CARGO_TARGET_DIR", ws4.join("target"))
            .status()
            .unwrap()
            .success()
    );
    let ctx4 = RelocateContext {
        old_root: None,
        new_root: ws4.clone(),
        cache_dir: ws4.join("target"),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    let w4 = CargoAdapter.verify_unbumpable(&ctx4, &["docs/y".into()], &[]).unwrap();
    assert!(w4.is_empty(), "vendored/registry build script must stay warm on unrelated symlink: {w4:?}");

    // 5. In-repo `vendor/` crate stays warm on unrelated symlink and invalidates on watched input.
    let r5 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-inrepovend-{}", rand::random::<u64>())));
    let (ws5, vend5, target5) = (r5.0.join("ws"), r5.0.join("ws/vendor/regcrate-0.1.0"), r5.0.join("ws/target"));
    for d in ["src", ".cargo", "docs", "shared"] {
        fs::create_dir_all(ws5.join(d)).unwrap();
    }
    fs::create_dir_all(vend5.join("src")).unwrap();
    let (o5, n5) = (r5.0.join("OLD"), r5.0.join("NEW"));
    fs::write(&o5, "OLD").unwrap();
    set_old_mtime(&o5);
    fs::write(&n5, "NEW").unwrap();
    set_old_mtime(&n5);
    std::os::unix::fs::symlink(&o5, ws5.join("shared/data")).unwrap();
    std::os::unix::fs::symlink("../../shared/data", vend5.join("alias")).unwrap();
    fs::write(vend5.join("Cargo.toml"), "[package]\nname = \"regcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(vend5.join("build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=alias\"); println!(\"cargo:rustc-env=VAL={}\", std::fs::read_to_string(\"alias\").unwrap()); }\n").unwrap();
    fs::write(vend5.join("src/lib.rs"), "pub const V: &str = env!(\"VAL\");\n").unwrap();
    fs::write(vend5.join(".cargo-checksum.json"), r#"{"files":{}}"#).unwrap();
    fs::write(
        ws5.join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored\"\n[source.vendored]\ndirectory = \"vendor\"\n",
    )
    .unwrap();
    fs::write(
        ws5.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nregcrate = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(ws5.join("src/main.rs"), "fn main() { println!(\"{}\", regcrate::V); }\n#[test] fn probe() { main(); }\n").unwrap();
    fs::write(ws5.join("docs/x"), "x").unwrap();
    std::os::unix::fs::symlink("x", ws5.join("docs/y")).unwrap();
    assert!(run_test_bin(&ws5, &target5, &[]).contains("OLD"));
    let ctx5 = RelocateContext {
        old_root: None,
        new_root: ws5.clone(),
        cache_dir: target5.clone(),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    assert!(
        CargoAdapter.verify_unbumpable(&ctx5, &["docs/y".into()], &[]).unwrap().is_empty(),
        "in-repo vendor build script must stay warm on unrelated symlink"
    );
    fs::remove_file(ws5.join("shared/data")).unwrap();
    std::os::unix::fs::symlink(&n5, ws5.join("shared/data")).unwrap();
    assert!(
        !CargoAdapter.verify_unbumpable(&ctx5, &["shared/data".into()], &[]).unwrap().is_empty(),
        "in-repo vendor build script must invalidate on watched symlink"
    );
    assert!(run_test_bin(&ws5, &target5, &[]).contains("NEW"));

    // 6. Vendored crate with `build = "nested/build.rs"` + nested same-name `nested/Cargo.toml` MUST fail closed.
    let r6 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-vendnest-{}", rand::random::<u64>())));
    let (ws6, vend6, target6) = (r6.0.join("ws"), r6.0.join("vendor/regcrate-0.1.0"), r6.0.join("ws/target"));
    for d in ["src", ".cargo", "shared"] {
        fs::create_dir_all(ws6.join(d)).unwrap();
    }
    for d in ["src", "nested/src"] {
        fs::create_dir_all(vend6.join(d)).unwrap();
    }
    let (o6, n6) = (r6.0.join("OLD"), r6.0.join("NEW"));
    fs::write(&o6, "OLD").unwrap();
    set_old_mtime(&o6);
    fs::write(&n6, "NEW").unwrap();
    set_old_mtime(&n6);
    std::os::unix::fs::symlink(&o6, ws6.join("shared/data")).unwrap();
    std::os::unix::fs::symlink(ws6.join("shared/data"), vend6.join("alias")).unwrap();
    fs::write(
        vend6.join("Cargo.toml"),
        "[package]\nname = \"regcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"nested/build.rs\"\n",
    )
    .unwrap();
    fs::write(vend6.join(".cargo-checksum.json"), r#"{"files":{}}"#).unwrap();
    fs::write(vend6.join("src/lib.rs"), "pub const V: &str = env!(\"VAL\");\n").unwrap();
    fs::write(vend6.join("nested/Cargo.toml"), "[package]\nname = \"regcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
        .unwrap();
    fs::write(vend6.join("nested/src/lib.rs"), "").unwrap();
    fs::write(vend6.join("nested/build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=alias\"); println!(\"cargo:rustc-env=VAL={}\", std::fs::read_to_string(\"alias\").unwrap()); }\n").unwrap();
    fs::write(
        ws6.join(".cargo/config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = \"vendored\"\n[source.vendored]\ndirectory = \"{}\"\n",
            r6.0.join("vendor").display()
        ),
    )
    .unwrap();
    fs::write(
        ws6.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nregcrate = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(ws6.join("src/main.rs"), "fn main() { println!(\"{}\", regcrate::V); }\n#[test] fn probe() { main(); }\n").unwrap();
    assert!(run_test_bin(&ws6, &target6, &[]).contains("OLD"));
    fs::remove_file(ws6.join("shared/data")).unwrap();
    std::os::unix::fs::symlink(&n6, ws6.join("shared/data")).unwrap();
    let ctx6 = RelocateContext {
        old_root: None,
        new_root: ws6.clone(),
        cache_dir: target6.clone(),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    assert!(
        !CargoAdapter.verify_unbumpable(&ctx6, &["shared/data".into()], &[]).unwrap().is_empty(),
        "nested same-name manifest in vendored crate must fail closed"
    );
    assert!(run_test_bin(&ws6, &target6, &[]).contains("NEW"));

    // 7. Explicitly watched directory containing `.git/alias` symlink MUST NOT skip `.git`.
    let r7 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-watchgit-{}", rand::random::<u64>())));
    let (ws7, vend7, target7) = (r7.0.join("ws"), r7.0.join("vendor/regcrate-0.1.0"), r7.0.join("ws/target"));
    for d in ["src", ".cargo", "shared"] {
        fs::create_dir_all(ws7.join(d)).unwrap();
    }
    for d in ["src", ".git"] {
        fs::create_dir_all(vend7.join(d)).unwrap();
    }
    let (o7, n7) = (r7.0.join("OLD"), r7.0.join("NEW"));
    fs::write(&o7, "OLD").unwrap();
    set_old_mtime(&o7);
    fs::write(&n7, "NEW").unwrap();
    set_old_mtime(&n7);
    std::os::unix::fs::symlink(&o7, ws7.join("shared/data")).unwrap();
    std::os::unix::fs::symlink(ws7.join("shared/data"), vend7.join(".git/alias")).unwrap();
    fs::write(vend7.join("Cargo.toml"), "[package]\nname = \"regcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(vend7.join(".cargo-checksum.json"), r#"{"files":{}}"#).unwrap();
    fs::write(vend7.join("src/lib.rs"), "pub const V: &str = env!(\"VAL\");\n").unwrap();
    fs::write(vend7.join("build.rs"), "fn main() { println!(\"cargo:rerun-if-changed=.\"); println!(\"cargo:rustc-env=VAL={}\", std::fs::read_to_string(\".git/alias\").unwrap()); }\n").unwrap();
    fs::write(
        ws7.join(".cargo/config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = \"vendored\"\n[source.vendored]\ndirectory = \"{}\"\n",
            r7.0.join("vendor").display()
        ),
    )
    .unwrap();
    fs::write(
        ws7.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nregcrate = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(ws7.join("src/main.rs"), "fn main() { println!(\"{}\", regcrate::V); }\n#[test] fn probe() { main(); }\n").unwrap();
    assert!(run_test_bin(&ws7, &target7, &[]).contains("OLD"));
    fs::remove_file(ws7.join("shared/data")).unwrap();
    std::os::unix::fs::symlink(&n7, ws7.join("shared/data")).unwrap();
    let ctx7 = RelocateContext {
        old_root: None,
        new_root: ws7.clone(),
        cache_dir: target7.clone(),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    assert!(
        !CargoAdapter.verify_unbumpable(&ctx7, &["shared/data".into()], &[]).unwrap().is_empty(),
        "watched dir must traverse .git/alias symlink"
    );
    assert!(run_test_bin(&ws7, &target7, &[]).contains("NEW"));

    // 8. Vendored build script with implicit watch (version-only `Precalculated` on run unit):
    // unrelated link stays warm, retargeted workspace symlink invalidates on same-path restore.
    let r8 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-vendimpl-{}", rand::random::<u64>())));
    let (ws8, vend8, target8) = (r8.0.join("ws"), r8.0.join("ws/vendor/regcrate-0.1.0"), r8.0.join("ws/target"));
    for d in ["src", ".cargo", "docs", "shared"] {
        fs::create_dir_all(ws8.join(d)).unwrap();
    }
    fs::create_dir_all(vend8.join("src")).unwrap();
    let (o8, n8) = (r8.0.join("OLD"), r8.0.join("NEW"));
    fs::write(&o8, "OLD").unwrap();
    set_old_mtime(&o8);
    fs::write(&n8, "NEW").unwrap();
    set_old_mtime(&n8);
    std::os::unix::fs::symlink(&o8, ws8.join("shared/data")).unwrap();
    std::os::unix::fs::symlink("../../shared/data", vend8.join("alias")).unwrap();
    fs::write(vend8.join("Cargo.toml"), "[package]\nname = \"regcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(vend8.join(".cargo-checksum.json"), r#"{"files":{}}"#).unwrap();
    fs::write(vend8.join("src/lib.rs"), "pub const V: &str = env!(\"VAL\");\n").unwrap();
    fs::write(
        vend8.join("build.rs"),
        "fn main() { println!(\"cargo:rustc-env=VAL={}\", std::fs::read_to_string(\"alias\").unwrap()); }\n",
    )
    .unwrap();
    fs::write(
        ws8.join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored\"\n[source.vendored]\ndirectory = \"vendor\"\n",
    )
    .unwrap();
    fs::write(
        ws8.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nregcrate = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(ws8.join("src/main.rs"), "fn main() { println!(\"{}\", regcrate::V); }\n#[test] fn probe() { main(); }\n").unwrap();
    fs::write(ws8.join("docs/x"), "x").unwrap();
    std::os::unix::fs::symlink("x", ws8.join("docs/y")).unwrap();
    assert!(run_test_bin(&ws8, &target8, &[]).contains("OLD"));
    let ctx8 = RelocateContext {
        old_root: Some(ws8.clone()),
        new_root: ws8.clone(),
        cache_dir: target8.clone(),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    assert!(
        CargoAdapter.verify_unbumpable(&ctx8, &[], &["docs/y".into()]).unwrap().is_empty(),
        "vendored implicit-watch build script must stay warm on unrelated symlink"
    );
    fs::remove_file(ws8.join("shared/data")).unwrap();
    std::os::unix::fs::symlink(&n8, ws8.join("shared/data")).unwrap();
    CargoAdapter.relocate(&ctx8).unwrap();
    assert!(
        !CargoAdapter.verify_unbumpable(&ctx8, &[], &["shared/data".into()]).unwrap().is_empty(),
        "vendored implicit-watch build script must invalidate on retargeted symlink"
    );
    assert!(run_test_bin(&ws8, &target8, &[]).contains("NEW"));
}

fn encode_bin_dep(items: &[(u8, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(b"\xff\x01");
    out.extend_from_slice(&(items.len() as u32).to_le_bytes());
    for (kind, path) in items {
        out.push(*kind);
        out.extend_from_slice(&(path.len() as u32).to_le_bytes());
        out.extend_from_slice(path.as_bytes());
        out.push(0);
    }
    out.extend_from_slice(&0u32.to_le_bytes());
    out
}

fn cargo_version_at_least(major: u32, minor: u32) -> bool {
    let Ok(out) = Command::new("cargo").arg("--version").output() else { return false };
    if !out.status.success() {
        return false;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let Some(ver) = s.split_whitespace().nth(1) else { return false };
    let mut parts = ver.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse::<u32>().ok());
    matches!((parts.next(), parts.next()), (Some(maj), Some(min)) if (maj, min) >= (major, minor))
}

#[test]
fn bin_dep_parses_unix_windows_drive_and_unc_absolute_paths() {
    use super::bin_dep::{BinDepKind, parse_cargo_binary_dep};

    let cases = [
        (1u8, "/unix/path/lib.rs", BinDepKind::Absolute),
        (1, r"C:\foo\bar", BinDepKind::Absolute),
        (1, "D:/foo/bar", BinDepKind::Absolute),
        (1, r"\\server\share\foo", BinDepKind::Absolute),
        (1, "debug/build/app-0123456789abcdef/out/gen.rs", BinDepKind::Target),
        (1, "C:rel/path.rs", BinDepKind::Target),
        (0, "src/lib.rs", BinDepKind::Package),
        (2, "crates/shared/src/lib.rs", BinDepKind::Workspace),
    ];
    let raw = encode_bin_dep(&cases.iter().map(|(k, p, _)| (*k, *p)).collect::<Vec<_>>());
    let parsed = parse_cargo_binary_dep(&raw).expect("valid binary dep-info");
    assert_eq!(parsed.len(), cases.len());
    for ((got_kind, range), (_, path, want_kind)) in parsed.iter().zip(cases.iter()) {
        assert_eq!(got_kind, want_kind, "path={path}");
        assert_eq!(&raw[range.clone()], path.as_bytes());
    }

    // Absolute Windows/UNC paths with Package (0) or Workspace (2) kind must fail closed.
    for bad_kind in [0u8, 2] {
        for abs_path in [r"C:\foo\bar", "D:/foo/bar", r"\\server\share\foo"] {
            assert!(
                parse_cargo_binary_dep(&encode_bin_dep(&[(bad_kind, abs_path)])).is_none(),
                "kind={bad_kind} path={abs_path} must be rejected"
            );
        }
    }
}

#[test]
fn custom_incremental_profile_is_not_ignored_while_profile_incremental_is() {
    use super::{CargoDirState, CargoFileKind, collect_cargo_metadata_files};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-inc-profile-{}", rand::random::<u64>())));
    let target = root.0.join("target");
    let files = [
        ("incremental/deps/app-0123456789abcdef.d", CargoFileKind::DepInfo),
        ("incremental/.fingerprint/app-0123456789abcdef/lib-app.json", CargoFileKind::FingerprintJson),
        ("incremental/libapp.rlib", CargoFileKind::Artifact),
        ("incremental/incremental/app-123/s-1/dep-graph.bin", CargoFileKind::Ignored),
        ("debug/incremental/app-123/s-1/dep-graph.bin", CargoFileKind::Ignored),
        ("x86_64-unknown-linux-musl/incremental/deps/app-0123456789abcdef.d", CargoFileKind::DepInfo),
        ("x86_64-unknown-linux-musl/debug/incremental/app-123/dep-graph.bin", CargoFileKind::Ignored),
    ];
    for (rel, _) in &files {
        let p = target.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"data").unwrap();
    }
    let mut work = Vec::new();
    collect_cargo_metadata_files(&target, CargoDirState::Root, &mut work).unwrap();
    let by_rel: std::collections::HashMap<PathBuf, CargoFileKind> =
        work.into_iter().map(|(p, k)| (p.strip_prefix(&target).unwrap().to_path_buf(), k)).collect();
    for (rel, want) in &files {
        assert_eq!(by_rel.get(Path::new(rel)), Some(want), "unexpected classification for {rel}");
    }
}

#[cfg(unix)]
#[test]
fn cargo_input_floor_workspace_dep_and_precalculated_fail_closed_invariants() {
    use super::{CacheAdapter, CargoAdapter};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // 1. Valid [workspace] + existing Workspace-kind dep stays scoped; missing path fails global.
    let r1 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-wsdep-{}", rand::random::<u64>())));
    let (ws, target) = (r1.0.join("ws"), r1.0.join("ws/target"));
    fs::create_dir_all(ws.join("crates/shared/src")).unwrap();
    fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
    fs::write(ws.join("crates/shared/Cargo.toml"), "[package]\nname = \"shared\"\n").unwrap();
    fs::write(ws.join("crates/shared/src/lib.rs"), "pub fn x() {}\n").unwrap();
    let fp = target.join(format!("debug/.fingerprint/shared-{H1}"));
    fs::create_dir_all(&fp).unwrap();
    fs::write(fp.join("dep-lib-shared"), encode_bin_dep(&[(2, "crates/shared/src/lib.rs")])).unwrap();
    let f_ok = CargoAdapter.input_floor(&target, Some(&ws), "target").unwrap().unwrap();
    assert!(f_ok.global.is_none(), "valid workspace dep should stay scoped: {f_ok:?}");
    assert!(f_ok.files.contains_key("crates/shared/src/lib.rs"), "missing file floor: {f_ok:?}");

    // Missing path in Workspace-kind dep must fail closed to global.
    fs::write(fp.join("dep-lib-shared"), encode_bin_dep(&[(2, "crates/missing/src/lib.rs")])).unwrap();
    let f_missing = CargoAdapter.input_floor(&target, Some(&ws), "target").unwrap().unwrap();
    assert!(f_missing.global.is_some(), "missing workspace dep must fail closed to global: {f_missing:?}");

    // Non-workspace [package] Cargo.toml at root must fail closed to global on Workspace-kind dep.
    fs::write(ws.join("Cargo.toml"), "[package]\nname = \"solo\"\nversion = \"0.1.0\"\n").unwrap();
    fs::write(fp.join("dep-lib-shared"), encode_bin_dep(&[(2, "crates/shared/src/lib.rs")])).unwrap();
    let f_non_ws = CargoAdapter.input_floor(&target, Some(&ws), "target").unwrap().unwrap();
    assert!(f_non_ws.global.is_some(), "non-workspace Cargo.toml must fail closed to global: {f_non_ws:?}");

    // Member cache path where member Cargo.toml has only [package] must fail closed to global.
    fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
    let member_target = ws.join("crates/shared/target");
    let mfp = member_target.join(format!("debug/.fingerprint/shared-{H1}"));
    fs::create_dir_all(&mfp).unwrap();
    fs::write(mfp.join("dep-lib-shared"), encode_bin_dep(&[(2, "src/lib.rs")])).unwrap();
    let f_member = CargoAdapter.input_floor(&member_target, Some(&ws), "crates/shared/target").unwrap().unwrap();
    assert!(f_member.global.is_some(), "member Cargo.toml without [workspace] must fail closed: {f_member:?}");

    // 2. P2-1: registry version-string Precalculated on non-run unit skips dir_escapes_scope,
    // while timestamp ("s (") and run-build-script Precalculated still fail closed when unproved.
    let r2 = Cleanup(std::env::temp_dir().join(format!("layr-cargo-precalc-{}", rand::random::<u64>())));
    let (ws2, t2) = (r2.0.join("ws"), r2.0.join("ws/target"));
    fs::create_dir_all(ws2.join("src")).unwrap();
    fs::write(ws2.join("Cargo.toml"), "[workspace]\nmembers = [\".\"]\n[package]\nname = \"app\"\n").unwrap();
    fs::write(ws2.join("src/lib.rs"), "").unwrap();
    let reg_fp = t2.join(format!("debug/.fingerprint/bigreg-{H1}"));
    fs::create_dir_all(&reg_fp).unwrap();
    fs::write(reg_fp.join("lib-bigreg.json"), r#"{"local":[{"Precalculated":"0.59.0"}]}"#).unwrap();
    let f_reg = CargoAdapter.input_floor(&t2, Some(&ws2), "target").unwrap().unwrap();
    assert!(f_reg.global.is_none(), "registry version Precalculated must not fail global: {f_reg:?}");

    fs::write(reg_fp.join("lib-bigreg.json"), r#"{"local":[{"Precalculated":"12345s (src/lib.rs)"}]}"#).unwrap();
    let f_ts = CargoAdapter.input_floor(&t2, Some(&ws2), "target").unwrap().unwrap();
    assert!(f_ts.global.is_some(), "timestamp Precalculated on unproved unit must fail global: {f_ts:?}");

    fs::remove_file(reg_fp.join("lib-bigreg.json")).unwrap();
    fs::write(reg_fp.join("run-build-script-build.json"), r#"{"local":[{"Precalculated":"0.1.0"}]}"#).unwrap();
    let f_run = CargoAdapter.input_floor(&t2, Some(&ws2), "target").unwrap().unwrap();
    assert!(f_run.global.is_some(), "run-build-script Precalculated on unproved unit must fail global: {f_run:?}");
}

#[cfg(unix)]
#[test]
fn real_cargo_out_dir_symlink_to_workspace_file_captures_obligation_and_recompiles() {
    use super::{CacheAdapter, CargoAdapter};
    use layr_objects::{GitObjKind, git_hash};
    use std::collections::BTreeMap;
    use std::time::{Duration, UNIX_EPOCH};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-outdir-sym-{}", rand::random::<u64>())));
    let ws = root.0.join("ws");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(ws.join("src/secret.rs"), "pub fn val() -> u32 { 1 }\n").unwrap();
    fs::write(
        ws.join("src/main.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/linked.rs\"));\nfn main() { print!(\"{}\", val()); }\n",
    )
    .unwrap();
    fs::write(
        ws.join("build.rs"),
        "use std::{env, fs, os::unix::fs::symlink, path::PathBuf};\n\
         fn main() {\n\
             println!(\"cargo:rerun-if-changed=build.rs\");\n\
             let out = PathBuf::from(env::var(\"OUT_DIR\").unwrap()).canonicalize().unwrap();\n\
             let manifest = PathBuf::from(env::var(\"CARGO_MANIFEST_DIR\").unwrap()).canonicalize().unwrap();\n\
             let depth = out.strip_prefix(&manifest).unwrap().components().count();\n\
             let mut rel = PathBuf::new();\n\
             for _ in 0..depth { rel.push(\"..\"); }\n\
             rel.push(\"src/secret.rs\");\n\
             let dst = out.join(\"linked.rs\");\n\
             let _ = fs::remove_file(&dst);\n\
             symlink(&rel, &dst).unwrap();\n\
         }\n",
    )
    .unwrap();
    let target = ws.join("target");
    assert_eq!(cargo(&ws, "run"), "1");

    // Verify input_floor catches the workspace target reached through OUT_DIR/linked.rs.
    let floor = CargoAdapter.input_floor(&target, Some(&ws), "target").unwrap().unwrap();
    assert!(
        floor.global.is_some() || floor.files.contains_key("src/secret.rs"),
        "OUT_DIR symlink to workspace file must record floor on src/secret.rs or global: {floor:?}"
    );

    // Edit src/secret.rs after the build (without rebuilding), capture obligations, lower all
    // non-owed files below baseline, and confirm Cargo still recompiles to "2".
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(ws.join("src/secret.rs"), "pub fn val() -> u32 { 2 }\n").unwrap();

    let mut tracked = BTreeMap::new();
    for rel in ["Cargo.toml", "build.rs", "src/main.rs", "src/secret.rs"] {
        let bytes = fs::read(ws.join(rel)).unwrap();
        tracked.insert(rel.to_owned(), (git_hash(GitObjKind::Blob, &bytes), false));
    }
    let owed = crate::inputs::capture_obligations(&ws, &tracked, &floor, None, None, false, 100).unwrap();
    assert!(owed.contains_key("src/secret.rs"), "edited workspace target of OUT_DIR symlink must be owed: {owed:?}");

    // Simulate a restore lowering non-owed files below the build baseline while keeping `owed`.
    let baseline = floor.min_output.0.saturating_sub(2);
    let old = UNIX_EPOCH + Duration::from_secs(baseline.max(1) as u64);
    for rel in tracked.keys() {
        if !owed.contains_key(rel) {
            fs::File::options().write(true).open(ws.join(rel)).unwrap().set_modified(old).unwrap();
        }
    }
    assert_eq!(cargo(&ws, "run"), "2", "Cargo must recompile after editing workspace file reached via OUT_DIR symlink");

    // Dangling OUT_DIR symlink referenced by BinDepKind::Target must fail closed to global.
    let mut stack = vec![target.join("debug/build")];
    let mut linked_path = None;
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                stack.push(p);
            } else if e.file_name() == "linked.rs" {
                linked_path = Some(p);
                break;
            }
        }
    }
    let linked_path = linked_path.expect("found OUT_DIR/linked.rs");
    fs::remove_file(&linked_path).unwrap();
    std::os::unix::fs::symlink("missing_target.rs", &linked_path).unwrap();
    let f_dangling = CargoAdapter.input_floor(&target, Some(&ws), "target").unwrap().unwrap();
    assert!(f_dangling.global.is_some(), "dangling OUT_DIR symlink must fail closed to global: {f_dangling:?}");
}

#[cfg(unix)]
#[test]
fn real_cargo_rerun_if_changed_scans_node_modules_symlink_escape_and_recompiles() {
    use super::{CacheAdapter, CargoAdapter};
    use layr_objects::{GitObjKind, git_hash};
    use std::collections::BTreeMap;
    use std::time::{Duration, UNIX_EPOCH};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-nm-escape-{}", rand::random::<u64>())));
    let ws = root.0.join("ws");
    for d in ["crates/app/src", "crates/app/frontend/node_modules/@app", "packages/ui"] {
        fs::create_dir_all(ws.join(d)).unwrap();
    }
    // Also declare frontend/node_modules as a sibling cache in layr.toml to verify
    // dir_escapes_scope does not skip sibling caches or node_modules inside watched dirs.
    fs::write(
        ws.join("layr.toml"),
        "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n[caches.nm]\npath = \"crates/app/frontend/node_modules\"\nadapter = \"npm\"\n",
    ).unwrap();
    fs::write(ws.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"crates/app\"]\n").unwrap();
    fs::write(ws.join("crates/app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(ws.join("packages/ui/banner.txt"), "v1").unwrap();
    std::os::unix::fs::symlink("../../../../../packages/ui", ws.join("crates/app/frontend/node_modules/@app/ui")).unwrap();
    fs::write(
        ws.join("crates/app/build.rs"),
        "fn main() {\n\
             println!(\"cargo:rerun-if-changed=frontend\");\n\
             let text = std::fs::read_to_string(\"frontend/node_modules/@app/ui/banner.txt\").unwrap();\n\
             println!(\"cargo:rustc-env=BANNER={}\", text.trim());\n\
         }\n",
    )
    .unwrap();
    fs::write(ws.join("crates/app/src/main.rs"), "fn main() { print!(\"{}\", env!(\"BANNER\")); }\n").unwrap();

    let target = ws.join("target");
    assert_eq!(cargo(&ws, "run"), "v1");

    // dir_escapes_scope must NOT skip frontend/node_modules and must fail closed to global.
    let floor = CargoAdapter.input_floor(&target, Some(&ws), "target").unwrap().unwrap();
    assert!(floor.global.is_some(), "symlink escape inside watched frontend/node_modules must fail closed to global: {floor:?}");

    // Edit packages/ui/banner.txt after build (without rebuilding), capture obligations,
    // lower non-owed files below baseline, and verify Cargo recompiles to "v2".
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(ws.join("packages/ui/banner.txt"), "v2").unwrap();

    let mut tracked = BTreeMap::new();
    for rel in ["Cargo.toml", "crates/app/Cargo.toml", "crates/app/build.rs", "crates/app/src/main.rs", "packages/ui/banner.txt"]
    {
        let bytes = fs::read(ws.join(rel)).unwrap();
        tracked.insert(rel.to_owned(), (git_hash(GitObjKind::Blob, &bytes), false));
    }
    let owed = crate::inputs::capture_obligations(&ws, &tracked, &floor, None, None, false, 100).unwrap();
    assert!(owed.contains_key("packages/ui/banner.txt"), "edited file in packages/ui must be owed: {owed:?}");

    let baseline = floor.min_output.0.saturating_sub(2);
    let old = UNIX_EPOCH + Duration::from_secs(baseline.max(1) as u64);
    for rel in tracked.keys() {
        if !owed.contains_key(rel) {
            fs::File::options().write(true).open(ws.join(rel)).unwrap().set_modified(old).unwrap();
        }
    }
    assert_eq!(cargo(&ws, "run"), "v2", "Cargo must recompile after editing packages/ui reached via frontend/node_modules");
}

#[test]
fn hotness_tier_and_dir_state_handle_1100_layout_and_edge_crate_names() {
    use super::{
        CacheAdapter, CargoAdapter, CargoDirState, CargoFileKind, HOTNESS_TIER_ARTIFACT, HOTNESS_TIER_COLD, HOTNESS_TIER_DEPS,
        HOTNESS_TIER_METADATA, collect_cargo_metadata_files,
    };

    // `ancestors` is ordered parent-first (matching `layr-node/src/erofs.rs::file_hotness_tier`).
    // Classic `.fingerprint` and Cargo 1.100+/1.101+ `build/<pkg>/<hash>/fingerprint/` both get tier 0,
    // while a crate named `fingerprint`, `out/fingerprint/`, or `[profile.fingerprint]` stay out of tier 0.
    assert_eq!(
        CargoAdapter.hotness_tier(&["app-0123456789abcdef", ".fingerprint", "debug"], "lib-app.json"),
        HOTNESS_TIER_METADATA
    );
    assert_eq!(CargoAdapter.hotness_tier(&["fingerprint", H1, "app", "build", "debug"], "lib-app.json"), HOTNESS_TIER_METADATA);
    assert_eq!(CargoAdapter.hotness_tier(&["fingerprint", H1, "app", "build", "debug"], "dep-lib-app"), HOTNESS_TIER_METADATA);
    assert_eq!(
        CargoAdapter.hotness_tier(&["fingerprint", H1, "fingerprint", "build", "debug"], "lib-fingerprint.json"),
        HOTNESS_TIER_METADATA
    );
    assert_eq!(
        CargoAdapter.hotness_tier(&["out", H1, "fingerprint", "build", "debug"], "libfingerprint.rlib"),
        HOTNESS_TIER_ARTIFACT
    );
    assert_eq!(CargoAdapter.hotness_tier(&["fingerprint", "out", H1, "p", "build", "debug"], "file.rlib"), HOTNESS_TIER_ARTIFACT);
    assert_eq!(CargoAdapter.hotness_tier(&["deps", "fingerprint"], "libapp.rlib"), HOTNESS_TIER_ARTIFACT);
    assert_eq!(CargoAdapter.hotness_tier(&["out", H1, "app", "build", "debug"], "libapp.d"), HOTNESS_TIER_DEPS);
    assert_eq!(CargoAdapter.hotness_tier(&["out", H1, "app", "build", "debug"], "libapp.rmeta"), HOTNESS_TIER_DEPS);
    assert_eq!(CargoAdapter.hotness_tier(&["run", H1, "app", "build", "debug"], "output"), HOTNESS_TIER_DEPS);
    assert_eq!(CargoAdapter.hotness_tier(&["out", H1, "app", "build", "debug"], "generated.bin"), HOTNESS_TIER_COLD);

    // CargoDirState must classify a 1.100+/1.101+ crate whose name ends in `-<16 hex>`,
    // `*.trim-paths.json` sidecars, and a custom `[profile.fingerprint]` with target triple.
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-hashpkg-{}", rand::random::<u64>())));
    let target = root.0.join("target");
    let pkg = format!("foo-{H1}");
    let files = [
        (format!("debug/build/{pkg}/{H2}/fingerprint/lib-foo.json"), CargoFileKind::FingerprintJson),
        (format!("debug/build/{pkg}/{H2}/fingerprint/dep-lib-foo"), CargoFileKind::Timestamp),
        (format!("debug/build/{pkg}/{H2}/out/foo-{H2}.d"), CargoFileKind::DepInfo),
        (format!("debug/build/{pkg}/{H2}/out/foo.trim-paths.json"), CargoFileKind::TrimPathsJson),
        ("debug/foo.trim-paths.json".to_string(), CargoFileKind::TrimPathsJson),
        (format!("debug/build/{pkg}/{H1}/run/output"), CargoFileKind::RootOutput),
        (format!("debug/build/{pkg}/{H1}/out/gen.rs"), CargoFileKind::Ignored),
        (format!("debug/build/{pkg}/{H1}/out/foreign.trim-paths.json"), CargoFileKind::Ignored),
        (format!("x86_64-unknown-linux-gnu/fingerprint/build/{pkg}/{H1}/run/root-output"), CargoFileKind::RootOutput),
        (format!("x86_64-unknown-linux-gnu/fingerprint/build/{pkg}/{H1}/out/CMakeCache.txt"), CargoFileKind::StaleBuildCache),
    ];
    for (rel, _) in &files {
        let p = target.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"data").unwrap();
    }
    let mut work = Vec::new();
    collect_cargo_metadata_files(&target, CargoDirState::Root, &mut work).unwrap();
    let by_rel: std::collections::HashMap<PathBuf, CargoFileKind> =
        work.into_iter().map(|(p, k)| (p.strip_prefix(&target).unwrap().to_path_buf(), k)).collect();
    for (rel, want) in &files {
        assert_eq!(by_rel.get(Path::new(rel)), Some(want), "unexpected classification for {rel}");
    }
}

fn rustc_host_triple() -> String {
    let out = Command::new("rustc").arg("-vV").output().unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).lines().find_map(|l| l.strip_prefix("host: ")).expect("rustc -vV host").trim().to_owned()
}

#[test]
fn real_cargo_fingerprint_profile_with_target_triple_relocates_build_script_and_cmake() {
    let triple = rustc_host_triple();
    let project = Project::new("fp-profile");
    project.write(
        "Cargo.toml",
        b"[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[profile.fingerprint]\ninherits = \"dev\"\n",
    );
    project.write("input.txt", b"old");
    project.write(
        "build.rs",
        b"use std::{env, fs, path::PathBuf};\n\
          fn main() {\n\
              println!(\"cargo:rerun-if-changed=build.rs\");\n\
              let ws = env::current_dir().unwrap();\n\
              let out = PathBuf::from(env::var(\"OUT_DIR\").unwrap());\n\
              fs::write(out.join(\"CMakeCache.txt\"), format!(\"CMAKE_HOME_DIRECTORY:INTERNAL={}\\n\", ws.display())).unwrap();\n\
              println!(\"cargo:rustc-env=EXTRA={}/input.txt\", ws.display());\n\
          }\n",
    );
    project.write("src/main.rs", b"fn main() { print!(\"v1 {}\", include_str!(env!(\"EXTRA\"))); }\n");
    let commit = project.commit("init");

    let run = |dir: &Path| -> String {
        let out = Command::new("cargo")
            .args(["run", "--target", &triple, "--profile", "fingerprint", "--offline", "-q"])
            .env("CARGO_TARGET_DIR", dir.join("target"))
            .env("RUSTC_WRAPPER", "")
            .env("CARGO_BUILD_RUSTC_WRAPPER", "")
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    assert_eq!(run(&project.main), "v1 old");
    project.save(&commit);

    let (rep, forked_target) = project.fork("longer-fingerprint-profile-line");
    assert!(rep.warm_hit && !rep.cold_fallback, "{:?}", rep.diagnostic);
    assert_eq!(rep.diagnostic, None);
    let forked_root = forked_target.parent().unwrap();

    // CMakeCache.txt carrying the old workspace prefix must have been cleaned up during relocation.
    let mut stack = vec![forked_target.clone()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                stack.push(p);
            } else {
                assert_ne!(e.file_name(), "CMakeCache.txt", "stale CMakeCache.txt left at {}", p.display());
            }
        }
    }

    // Edit destination input.txt and main.rs literal while keeping the original checkout intact;
    // the rebuilt binary must read destination `input.txt` ("v2 new"), NOT the old line ("v2 old").
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(forked_root.join("input.txt"), b"new").unwrap();
    fs::write(forked_root.join("src/main.rs"), b"fn main() { print!(\"v2 {}\", include_str!(env!(\"EXTRA\"))); }\n").unwrap();
    assert_eq!(run(forked_root), "v2 new", "[profile.fingerprint] + --target must relocate build-script env paths");
}

#[test]
fn real_cargo_1101_trim_paths_and_build_profile_relocate_fresh() {
    if !cargo_version_at_least(1, 101) {
        eprintln!("SKIP: real_cargo_1101_trim_paths_and_build_profile_relocate_fresh requires cargo >= 1.101");
        return;
    }

    let check_fresh_then_edit = |name: &str,
                                 config_toml: Option<&str>,
                                 cargo_toml: &str,
                                 expect_profile_dir: &str,
                                 expect_trim_sidecar: bool| {
        let project = Project::new(name);
        // Create an external sibling crate whose directory name shares the `lines/main` prefix
        // (`lines/main-other`) to verify `*.trim-paths.json` preserves external sibling remaps.
        let sib_dir = project.main.with_file_name("main-other");
        fs::create_dir_all(sib_dir.join("src")).unwrap();
        fs::write(sib_dir.join("Cargo.toml"), "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        fs::write(sib_dir.join("src/lib.rs"), "pub fn tag() -> &'static str { \"sib\" }\n").unwrap();
        let sib_path_str = sib_dir.display().to_string();

        if let Some(cfg) = config_toml {
            project.write(".cargo/config.toml", cfg.as_bytes());
        }
        project.write("Cargo.toml", cargo_toml.as_bytes());
        project.write("input.txt", b"old");
        project.write(
            "build.rs",
            b"fn main() {\n\
                  println!(\"cargo:rerun-if-changed=build.rs\");\n\
                  println!(\"cargo:rustc-env=EXTRA={}/input.txt\", std::env::current_dir().unwrap().display());\n\
              }\n",
        );
        project.write("src/main.rs", b"fn main() { print!(\"v1 {} {}\", other::tag(), include_str!(env!(\"EXTRA\"))); }\n");
        let commit = project.commit("init");

        let run_pinned = |dir: &Path, args: &[&str]| -> std::process::Output {
            Command::new("cargo")
                .args(args)
                .env("CARGO_TARGET_DIR", dir.join("target"))
                .env("CARGO_PROFILE_DEV_DEBUG", "2")
                .env("CARGO_PROFILE_FAST_DEBUG", "2")
                .env("RUSTC_WRAPPER", "")
                .env("CARGO_BUILD_RUSTC_WRAPPER", "")
                .current_dir(dir)
                .output()
                .unwrap()
        };
        let out0 = run_pinned(&project.main, &["run", "--offline", "-q"]);
        assert!(out0.status.success(), "{name}: {}", String::from_utf8_lossy(&out0.stderr));
        assert_eq!(String::from_utf8_lossy(&out0.stdout), "v1 sib old");
        assert!(project.main.join("target").join(expect_profile_dir).is_dir(), "expected target/{expect_profile_dir} for {name}");
        project.save(&commit);

        let (rep, forked_target) = project.fork("longer-relocated-line-name");
        assert!(rep.warm_hit && !rep.cold_fallback, "{name}: {:?}", rep.diagnostic);
        assert_eq!(rep.diagnostic, None, "{name}: unexpected diagnostic");
        let forked_root = forked_target.parent().unwrap();
        let old_prefix = project.prefix();
        let old_canon = fs::canonicalize(&project.main).unwrap_or_else(|_| project.main.clone()).display().to_string();
        let new_prefix = forked_root.display().to_string();
        let new_canon = fs::canonicalize(forked_root).unwrap_or_else(|_| forked_root.to_path_buf()).display().to_string();
        let sib_canon = fs::canonicalize(&sib_dir).unwrap_or_else(|_| sib_dir.clone()).display().to_string();

        // Parse each Cargo 1.101 `*.trim-paths.json` sidecar: workspace paths must move to
        // `new_prefix` (or its canonical path on macOS), while the external `../main-other`
        // sibling remap must remain intact.
        let mut trim_sidecars = 0usize;
        let mut stack = vec![forked_target.clone()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if e.file_type().unwrap().is_dir() {
                    stack.push(p);
                } else if e.file_name().to_string_lossy().ends_with(".trim-paths.json") {
                    trim_sidecars += 1;
                    let val: serde_json::Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
                    if let Some(ws) = val.get("workspace_root").and_then(serde_json::Value::as_str) {
                        assert!(
                            ws == new_prefix || ws == new_canon,
                            "{name}: workspace_root not relocated in {}: got '{ws}', expected '{new_prefix}' or '{new_canon}'",
                            p.display()
                        );
                    }
                    let mut saw_sibling = false;
                    for item in val.get("remaps").and_then(serde_json::Value::as_array).into_iter().flatten() {
                        if let Some(to) = item.get("to").and_then(serde_json::Value::as_str) {
                            assert!(
                                !to.starts_with(&format!("{old_prefix}/"))
                                    && to != old_prefix
                                    && !to.starts_with(&format!("{old_canon}/"))
                                    && to != old_canon,
                                "{name}: stale workspace remap '{to}' in {}",
                                p.display()
                            );
                            if to == sib_path_str || to == sib_canon {
                                saw_sibling = true;
                            }
                        }
                    }
                    assert!(saw_sibling, "{name}: sibling remap '{sib_path_str}' corrupted in {}: {val}", p.display());
                }
            }
        }
        if expect_trim_sidecar {
            assert!(trim_sidecars > 0, "{name}: expected at least one *.trim-paths.json sidecar");
        }

        // `other` and `build.rs` have no compile-time env-dep referencing old_root and must stay
        // 100% Fresh; `app` captures `old_root` via `env!("EXTRA")` so relocation invalidates only
        // `app` and Cargo recompiles it against the relocated `build.rs` output without re-running `build.rs`.
        let build_out = run_pinned(forked_root, &["build", "--offline", "-v"]);
        assert!(build_out.status.success(), "{name} build failed: {}", String::from_utf8_lossy(&build_out.stderr));
        let stderr = String::from_utf8_lossy(&build_out.stderr);
        assert!(
            !stderr.lines().any(|l| {
                let t = l.trim_start();
                (t.starts_with("Compiling ") && !t.starts_with("Compiling app ")) || t.contains("build-script-build")
            }),
            "{name} expected `other` and `build.rs` 100% Fresh after relocation, got:\n{stderr}"
        );
        let build_out2 = run_pinned(forked_root, &["build", "--offline", "-v"]);
        assert!(build_out2.status.success(), "{name} 2nd build failed: {}", String::from_utf8_lossy(&build_out2.stderr));
        let stderr2 = String::from_utf8_lossy(&build_out2.stderr);
        assert!(
            !stderr2.lines().any(|l| l.trim_start().starts_with("Compiling ")),
            "{name} expected 100% Fresh on repeat build, got:\n{stderr2}"
        );

        // Editing both input.txt and main.rs must read destination input.txt ("v2 sib new"), proving
        // the adapter relocated build-script metadata (not just Cargo's relative fingerprints).
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(forked_root.join("input.txt"), b"new").unwrap();
        fs::write(
            forked_root.join("src/main.rs"),
            b"fn main() { print!(\"v2 {} {}\", other::tag(), include_str!(env!(\"EXTRA\"))); }\n",
        )
        .unwrap();
        let out2 = run_pinned(forked_root, &["run", "--offline", "-q"]);
        assert!(out2.status.success(), "{name}: {}", String::from_utf8_lossy(&out2.stderr));
        assert_eq!(
            String::from_utf8_lossy(&out2.stdout),
            "v2 sib new",
            "{name}: edited source must read relocated destination input"
        );
    };

    check_fresh_then_edit(
        "trim-object",
        None,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nother = { path = \"../main-other\" }\n\n[profile.dev]\ntrim-paths = \"object\"\n",
        "debug",
        true,
    );
    check_fresh_then_edit(
        "trim-all",
        None,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nother = { path = \"../main-other\" }\n\n[profile.dev]\ntrim-paths = \"all\"\n",
        "debug",
        false,
    );
    check_fresh_then_edit(
        "build-profile",
        Some("[build]\nprofile = \"fast\"\n"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nother = { path = \"../main-other\" }\n\n[profile.fast]\ninherits = \"dev\"\ntrim-paths = \"object\"\n",
        "fast",
        true,
    );
}

#[cfg(unix)]
#[test]
fn hardlinked_trim_paths_sidecars_relocate_without_race_and_preserve_sibling_prefix() {
    use super::{CacheAdapter, CargoAdapter, RelocateContext};
    use std::time::{Duration, UNIX_EPOCH};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-hl-trim-{}", rand::random::<u64>())));
    let old_ws = root.0.join("lines/main");
    let new_ws = root.0.join("lines/longer-fork");
    let sib_ws = root.0.join("lines/main-other");
    fs::create_dir_all(&new_ws).unwrap();
    let old_s = old_ws.display().to_string();
    let new_s = new_ws.display().to_string();
    let sib_s = sib_ws.display().to_string();
    let orig_json = serde_json::json!({
        "workspace_root": old_s,
        "remaps": [
            { "from": "/cargo/ws", "to": old_s },
            { "from": "/cargo/target", "to": format!("{old_s}/target/debug") },
            { "from": "/cargo/deps/other-0.1.0", "to": sib_s }
        ]
    });
    let orig_bytes = serde_json::to_vec(&orig_json).unwrap();
    let stamp = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    // Repeat 25 times across parallel Rayon workers with hard-linked profile + unit sidecars.
    for iter in 0..25 {
        let target = root.0.join(format!("t-{iter}"));
        let p_top = target.join("debug/app.trim-paths.json");
        let p_unit = target.join(format!("debug/build/app/{H1}/out/app.trim-paths.json"));
        fs::create_dir_all(p_unit.parent().unwrap()).unwrap();
        fs::write(&p_top, &orig_bytes).unwrap();
        fs::File::open(&p_top).unwrap().set_modified(stamp).unwrap();
        fs::hard_link(&p_top, &p_unit).unwrap();

        let rctx = RelocateContext {
            old_root: Some(old_ws.clone()),
            new_root: new_ws.clone(),
            cache_dir: target.clone(),
            cache_rel_path: "target".into(),
            baseline_mtime: 1_750_000_000,
            origin: None,
        };
        CargoAdapter.relocate(&rctx).unwrap();

        for p in [&p_top, &p_unit] {
            assert_eq!(fs::metadata(p).unwrap().modified().unwrap(), stamp, "mtime must be preserved");
            let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap();
            assert_eq!(v["workspace_root"], new_s);
            assert_eq!(v["remaps"][0]["to"], new_s);
            assert_eq!(v["remaps"][1]["to"], format!("{new_s}/target/debug"));
            assert_eq!(v["remaps"][2]["to"], sib_s, "sibling path sharing checkout prefix must be preserved");
        }
    }
}

#[cfg(unix)]
#[test]
fn real_cargo_verify_unbumpable_and_input_floor_symmetry() {
    use super::{CacheAdapter, CargoAdapter, RelocateContext};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-sym-{}", rand::random::<u64>())));
    let ws = root.0.join("ws");
    let ext = root.0.join("ext");
    for d in ["crates/a/src", "crates/a/watched/.git", "crates/b/src", "shared"] {
        fs::create_dir_all(ws.join(d)).unwrap();
    }
    fs::create_dir_all(&ext).unwrap();
    fs::write(ws.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"crates/a\", \"crates/b\"]\n").unwrap();
    fs::write(ws.join("crates/a/Cargo.toml"), "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
        .unwrap();
    fs::write(ws.join("crates/b/Cargo.toml"), "[package]\nname = \"crate_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
        .unwrap();
    fs::write(ws.join("crates/a/src/msg.txt"), "hello").unwrap();
    fs::write(ws.join("shared/secret.txt"), "s1").unwrap();
    fs::write(ext.join("ext.txt"), "e1").unwrap();
    std::os::unix::fs::symlink("../../../../shared/secret.txt", ws.join("crates/a/watched/.git/alias.txt")).unwrap();
    fs::write(
        ws.join("crates/a/build.rs"),
        "fn main() {\n\
             println!(\"cargo:rerun-if-changed=watched\");\n\
             let s = std::fs::read_to_string(\"watched/.git/alias.txt\").unwrap();\n\
             println!(\"cargo:rustc-env=SECRET={}\", s.trim());\n\
         }\n",
    )
    .unwrap();
    fs::write(
        ws.join("crates/a/src/lib.rs"),
        "pub fn msg() -> &'static str { concat!(include_str!(\"msg.txt\"), env!(\"SECRET\")) }\n",
    )
    .unwrap();
    fs::write(ws.join("crates/b/src/lib.rs"), "pub fn b() -> u32 { 42 }\n").unwrap();

    let target = ws.join("target");
    assert_eq!(cargo(&ws, "build"), "");

    // Both `input_floor` (global due to watched/.git/alias.txt escaping crates/a/watched) AND
    // `verify_unbumpable` (invalidates crate_a on shared/secret.txt) must agree!
    let floor = CargoAdapter.input_floor(&target, Some(&ws), "target").unwrap().unwrap();
    assert!(floor.global.is_some(), "watched/.git/alias.txt escape must fail floor closed to global: {floor:?}");
    assert!(floor.files.contains_key("crates/a/src/msg.txt"), "include_str! file must be tracked: {floor:?}");
    assert!(floor.files.contains_key("crates/b/src/lib.rs"), "sibling crate file must be tracked: {floor:?}");
    let rctx = RelocateContext {
        old_root: Some(ws.clone()),
        new_root: ws.clone(),
        cache_dir: target.clone(),
        cache_rel_path: "target".into(),
        baseline_mtime: 0,
        origin: None,
    };
    let hit_escape = CargoAdapter.verify_unbumpable(&rctx, &["shared/secret.txt".into()], &[]).unwrap();
    assert!(
        !hit_escape.is_empty(),
        "verify_unbumpable must invalidate crate_a on shared/secret.txt via watched/.git/alias.txt: {hit_escape:?}"
    );

    // Removing the escape symlink makes `input_floor` stay scoped AND leaves unrelated `shared/secret.txt`
    // warm in `verify_unbumpable`, while `crates/a/src/msg.txt` is tracked in both.
    fs::remove_file(ws.join("crates/a/watched/.git/alias.txt")).unwrap();
    fs::write(
        ws.join("crates/a/build.rs"),
        "fn main() { println!(\"cargo:rerun-if-changed=watched\"); println!(\"cargo:rustc-env=SECRET=plain\"); }\n",
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(cargo(&ws, "build"), "");

    let floor_clean = CargoAdapter.input_floor(&target, Some(&ws), "target").unwrap().unwrap();
    assert!(floor_clean.global.is_none(), "clean watched dir without escape must stay scoped: {floor_clean:?}");
    assert!(floor_clean.files.contains_key("crates/a/src/msg.txt"), "msg.txt tracked in clean floor");
    assert!(floor_clean.subtrees.contains_key("crates/a/watched"), "watched subtree tracked in clean floor");
    assert!(!floor_clean.files.contains_key("shared/secret.txt"), "unrelated file must not be in clean floor");

    let warm = CargoAdapter.verify_unbumpable(&rctx, &["shared/secret.txt".into()], &[]).unwrap();
    assert!(warm.is_empty(), "unrelated file must not invalidate any unit in clean workspace: {warm:?}");
    let hit = CargoAdapter.verify_unbumpable(&rctx, &["crates/a/src/msg.txt".into()], &[]).unwrap();
    assert!(!hit.is_empty(), "tracked include_str! file must invalidate its unit: {hit:?}");
}

#[test]
fn relocate_preserves_env_dep_values_and_invalidates_only_affected_units() {
    use super::{CacheAdapter, CargoAdapter, RelocateContext};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-envdep-unit-{}", rand::random::<u64>())));
    let old_ws = root.0.join("runs/run-1");
    let new_ws = root.0.join("runs/run-2");
    let cache = root.0.join("target");
    fs::create_dir_all(&new_ws).unwrap();
    let old_s = old_ws.display().to_string();
    let new_s = new_ws.display().to_string();

    // Helper: Cargo binary dep-info v1 with file entries AND trailing env-dep entries.
    let encode_bin_dep = |files: &[(u8, &str)], envs: &[(&str, Option<&str>)]| -> Vec<u8> {
        let push_str = |v: &mut Vec<u8>, s: &str| {
            v.extend_from_slice(&(s.len() as u32).to_le_bytes());
            v.extend_from_slice(s.as_bytes());
        };
        let mut out = Vec::new();
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(b"\xff\x01");
        out.extend_from_slice(&(files.len() as u32).to_le_bytes());
        for (kind, path) in files {
            out.push(*kind);
            push_str(&mut out, path);
            out.push(0);
        }
        out.extend_from_slice(&(envs.len() as u32).to_le_bytes());
        for (k, v) in envs {
            push_str(&mut out, k);
            match v {
                Some(val) => {
                    out.push(1);
                    push_str(&mut out, val);
                }
                None => out.push(0),
            }
        }
        out
    };

    // 1. Unit with CARGO_BIN_EXE_* and custom env!() in `.d` (Cargo 1.100+ layout).
    let bin_unit = cache.join(format!("debug/build/it_bin/{H1}"));
    fs::create_dir_all(bin_unit.join("fingerprint")).unwrap();
    fs::create_dir_all(bin_unit.join("out")).unwrap();
    let bin_d = bin_unit.join(format!("out/it_bin-{H1}.d"));
    fs::write(
        &bin_d,
        format!(
            "{old_s}/target/debug/build/it_bin/{H1}/out/it_bin-{H1}: it_bin/tests/it.rs\n\
         \n\
         # env-dep:CARGO_BIN_EXE_mybin={old_s}/target/debug/mybin\n\
         # env-dep:MY_CUSTOM_ENV={old_s}/custom/data\n"
        ),
    )
    .unwrap();
    fs::write(bin_unit.join("fingerprint/test-integration-test-it.json"), b"{}").unwrap();

    // 2. Pure sibling unit with a path-boundary near-miss (`run-10` must NOT match `run-1`).
    let pure_unit = cache.join(format!("debug/build/pure/{H2}"));
    fs::create_dir_all(pure_unit.join("fingerprint")).unwrap();
    fs::create_dir_all(pure_unit.join("out")).unwrap();
    let pure_d = pure_unit.join(format!("out/pure-{H2}.d"));
    let near_miss = format!("{old_s}0/other");
    fs::write(
        &pure_d,
        format!(
            "{old_s}/target/debug/build/pure/{H2}/out/libpure-{H2}.rlib: pure/src/lib.rs\n\
         \n\
         # env-dep:OTHER_DIR={near_miss}\n"
        ),
    )
    .unwrap();
    fs::write(pure_unit.join("fingerprint/lib-pure.json"), b"{}").unwrap();

    // 3. `OUT_DIR` include-only crate (like serde_core) stays Fresh; runtime-only `OUT_DIR` invalidates.
    let ser_h = "1111222233334444";
    let ser_unit = cache.join(format!("debug/build/ser/{ser_h}"));
    fs::create_dir_all(ser_unit.join("fingerprint")).unwrap();
    fs::create_dir_all(ser_unit.join("out")).unwrap();
    let ser_out_dir = format!("{old_s}/target/debug/build/ser/aaaa111122223333/out");
    let ser_d = ser_unit.join(format!("out/ser-{ser_h}.d"));
    fs::write(
        &ser_d,
        format!(
            "{old_s}/target/debug/build/ser/{ser_h}/out/libser-{ser_h}.rlib: ser/src/lib.rs {ser_out_dir}/private.rs\n\
         \n\
         # env-dep:OUT_DIR={ser_out_dir}\n"
        ),
    )
    .unwrap();
    fs::write(ser_unit.join("fingerprint/lib-ser.json"), b"{}").unwrap();

    let rt_h = "5555666677778888";
    let rt_unit = cache.join(format!("debug/build/rt_out/{rt_h}"));
    fs::create_dir_all(rt_unit.join("fingerprint")).unwrap();
    fs::create_dir_all(rt_unit.join("out")).unwrap();
    let rt_d = rt_unit.join(format!("out/rt_out-{rt_h}.d"));
    fs::write(
        &rt_d,
        format!(
            "{old_s}/target/debug/build/rt_out/{rt_h}/out/librt_out-{rt_h}.rlib: rt_out/src/lib.rs\n\
         \n\
         # env-dep:OUT_DIR={old_s}/target/debug/build/rt_out/bbbb111122223333/out\n"
        ),
    )
    .unwrap();
    fs::write(rt_unit.join("fingerprint/lib-rt_out.json"), b"{}").unwrap();

    // 4. Classic layout `.d` with CARGO_MANIFEST_DIR env-dep invalidates its `.fingerprint/<pkg>-<hash>` unit.
    let classic_h = "aaaa111122223333";
    let classic_fp = cache.join(format!("debug/.fingerprint/classic_env-{classic_h}"));
    fs::create_dir_all(&classic_fp).unwrap();
    fs::create_dir_all(cache.join("debug/deps")).unwrap();
    fs::write(classic_fp.join("lib-classic_env.json"), b"{}").unwrap();
    fs::write(
        cache.join(format!("debug/deps/classic_env-{classic_h}.d")),
        format!(
            "{old_s}/target/debug/deps/libclassic_env-{classic_h}.rlib: classic_env/src/lib.rs\n\
         \n\
         # env-dep:CARGO_MANIFEST_DIR={old_s}/classic_env\n"
        ),
    )
    .unwrap();

    // 5. Binary `dep-*` with BOTH an absolute file path AND `CARGO_BIN_EXE_*` / custom env values,
    // plus fingerprint JSON with BOTH `RerunIfChanged` and `RerunIfEnvChanged`.
    let dep_fp = cache.join("debug/.fingerprint/envbin-9999000011112222");
    fs::create_dir_all(&dep_fp).unwrap();
    let bin_dep_path = dep_fp.join("dep-lib-envbin");
    let abs_file = format!("{old_s}/src/generated.rs");
    let bin_exe_val = format!("{old_s}/target/debug/app");
    let custom_val = format!("{old_s}/custom/file");
    fs::write(
        &bin_dep_path,
        encode_bin_dep(
            &[(1, &abs_file), (0, "src/lib.rs")],
            &[("CARGO_BIN_EXE_app", Some(&bin_exe_val)), ("MY_CUSTOM_ENV", Some(&custom_val))],
        ),
    )
    .unwrap();
    let json_path = dep_fp.join("run-build-script-build.json");
    fs::write(&json_path, format!(
        r#"{{"local":[{{"RerunIfChanged":{{"output":"out","paths":["{old_s}/watched"]}}}},{{"RerunIfEnvChanged":{{"var":"MY_BS_ENV","val":"{old_s}/bs_val"}}}}]}}"#
    )).unwrap();

    let ctx = RelocateContext {
        old_root: Some(old_ws),
        new_root: new_ws,
        cache_dir: cache.clone(),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    let rep = CargoAdapter.relocate(&ctx).unwrap();
    assert!(rep.warnings.is_empty(), "unexpected warnings: {:?}", rep.warnings);

    // 1. `.d` `# env-dep:` lines must NOT be rewritten; only affected units invalidated.
    let bin_d_after = fs::read_to_string(&bin_d).unwrap();
    assert!(bin_d_after.contains(&format!("{new_s}/target/debug/build/it_bin/{H1}/out/it_bin-{H1}:")), "{bin_d_after}");
    assert!(bin_d_after.contains(&format!("# env-dep:CARGO_BIN_EXE_mybin={old_s}/target/debug/mybin")), "{bin_d_after}");
    assert!(bin_d_after.contains(&format!("# env-dep:MY_CUSTOM_ENV={old_s}/custom/data")), "{bin_d_after}");
    assert!(!bin_unit.join("fingerprint").exists(), "unit with CARGO_BIN_EXE_* env-dep must be invalidated");

    // 2. Pure sibling unit stays Fresh.
    assert!(pure_unit.join("fingerprint/lib-pure.json").is_file(), "pure sibling unit must stay Fresh");

    // 3. Include-only OUT_DIR stays Fresh (with `# env-dep:OUT_DIR` un-rewritten); runtime-only OUT_DIR invalidates.
    assert!(ser_unit.join("fingerprint/lib-ser.json").is_file(), "include-only OUT_DIR unit must stay Fresh");
    let ser_d_after = fs::read_to_string(&ser_d).unwrap();
    assert!(ser_d_after.contains(&format!("# env-dep:OUT_DIR={ser_out_dir}")), "{ser_d_after}");
    assert!(!rt_unit.join("fingerprint").exists(), "runtime-only OUT_DIR unit must be invalidated");

    // 4. Classic layout `.fingerprint/<pkg>-<hash>` unit with CARGO_MANIFEST_DIR env-dep is invalidated.
    assert!(!classic_fp.exists(), "classic layout unit with CARGO_MANIFEST_DIR env-dep must be invalidated");

    // 5. Binary `dep-*` rewrites absolute file path ONLY and preserves env-dep entries byte-for-byte.
    let dep_after = fs::read(&bin_dep_path).unwrap();
    let expected_bin_dep = encode_bin_dep(
        &[(1, &format!("{new_s}/src/generated.rs")), (0, "src/lib.rs")],
        &[("CARGO_BIN_EXE_app", Some(&bin_exe_val)), ("MY_CUSTOM_ENV", Some(&custom_val))],
    );
    assert_eq!(dep_after, expected_bin_dep, "binary dep-* env-dep values must never be rewritten to new_root");

    // 6. Fingerprint JSON rewrites RerunIfChanged path ONLY and preserves RerunIfEnvChanged.val.
    let json_after: serde_json::Value = serde_json::from_str(&fs::read_to_string(&json_path).unwrap()).unwrap();
    assert_eq!(json_after["local"][0]["RerunIfChanged"]["paths"][0], format!("{new_s}/watched"));
    assert_eq!(json_after["local"][1]["RerunIfEnvChanged"]["val"], format!("{old_s}/bs_val"));
}

#[test]
fn real_relocate_recompiles_env_dep_after_origin_deleted_and_keeps_pure_fresh() {
    let project = Project::new("env-dep-e2e");
    project.write("Cargo.toml", b"[workspace]\nresolver = \"2\"\nmembers = [\"crate_pure\", \"crate_env\"]\n");
    project.write("crate_pure/Cargo.toml", b"[package]\nname = \"crate_pure\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    project
        .write("crate_pure/src/lib.rs", b"pub fn answer() -> i32 { 42 }\n#[test] fn pure_ok() { assert_eq!(answer(), 42); }\n");
    project.write("crate_env/Cargo.toml", b"[package]\nname = \"crate_env\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ncrate_pure = { path = \"../crate_pure\" }\n");
    project.write("crate_env/fixture.txt", b"INITIAL\n");
    project.write(
        "crate_env/src/lib.rs",
        br#"
#[test]
fn reads_manifest_dir_fixture() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let text = std::fs::read_to_string(std::path::Path::new(dir).join("fixture.txt"))
        .unwrap_or_else(|e| panic!("failed reading {dir}/fixture.txt: {e}"));
    println!("FIXTURE_DIR={dir} FIXTURE_TEXT={}", text.trim());
    assert_eq!(crate_pure::answer(), 42);
}
"#,
    );
    let commit = project.commit("workspace");

    // 1. Fork ephemeral dir A, build and run `cargo test`, save cache via `layr-cache`.
    let dir_a = PathBuf::from(project.repo.line_new("run-a", Some(&commit), None).unwrap().path);
    fs::write(dir_a.join("crate_env/fixture.txt"), "FROM_DIR_A\n").unwrap();
    let run_a = Command::new("cargo")
        .args(["test", "--offline", "--workspace", "--", "--nocapture"])
        .env("CARGO_TARGET_DIR", dir_a.join("target"))
        .env("CARGO_INCREMENTAL", "0")
        .env("RUSTC_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "")
        .current_dir(&dir_a)
        .output()
        .unwrap();
    assert!(run_a.status.success(), "dir A cargo test failed: {}", String::from_utf8_lossy(&run_a.stderr));
    assert!(String::from_utf8_lossy(&run_a.stdout).contains("FIXTURE_TEXT=FROM_DIR_A"));

    let platform = PlatformKey::for_adapter("cargo");
    CacheManager::save_seed(&project.repo, &commit, "target", &dir_a.join("target"), "cargo", &platform).unwrap();

    // 2. Delete dir A completely (simulating ephemeral `layr run` directory teardown).
    fs::remove_dir_all(&dir_a).unwrap();
    assert!(!dir_a.exists(), "dir A must be deleted before restoring into dir B");

    // 3. Restore and relocate cache into dir B with its own `fixture.txt`.
    let dir_b = PathBuf::from(project.repo.line_new("run-b", Some(&commit), None).unwrap().path);
    fs::write(dir_b.join("crate_env/fixture.txt"), "FROM_DIR_B\n").unwrap();
    let decl = workspace_cache(None);
    let rep =
        CacheManager::materialize_into_line_with_platform(&project.repo, "run-b", "target", &decl, &commit, &platform).unwrap();
    assert!(rep.warm_hit && !rep.cold_fallback, "expected warm cache hit in dir B: {:?}", rep.diagnostic);

    // 4. Verify `crate_pure` stays Fresh while `crate_env` recompiles.
    let build_b = Command::new("cargo")
        .args(["test", "--offline", "--workspace", "--no-run", "--message-format=json"])
        .env("CARGO_TARGET_DIR", dir_b.join("target"))
        .env("CARGO_INCREMENTAL", "0")
        .env("RUSTC_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "")
        .current_dir(&dir_b)
        .output()
        .unwrap();
    assert!(build_b.status.success(), "dir B cargo test --no-run failed: {}", String::from_utf8_lossy(&build_b.stderr));
    let mut pure_artifacts = Vec::new();
    let mut env_recompiled = false;
    for line in String::from_utf8_lossy(&build_b.stdout).lines() {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        if v["reason"] == "compiler-artifact" {
            let name = v["target"]["name"].as_str().unwrap_or("");
            let fresh = v["fresh"].as_bool().unwrap_or(false);
            if name == "crate_pure" {
                pure_artifacts.push(fresh);
            } else if name == "crate_env" && !fresh {
                env_recompiled = true;
            }
        }
    }
    assert!(!pure_artifacts.is_empty(), "expected compiler-artifact entries for crate_pure");
    assert!(pure_artifacts.iter().all(|&f| f), "crate_pure must stay Fresh (not recompiled): {pure_artifacts:?}");
    assert!(env_recompiled, "crate_env must recompile after relocating away from deleted dir A");

    // 5. Run `cargo test` in dir B: must pass, read dir B's fixture, and not reference deleted dir A.
    let run_b = Command::new("cargo")
        .args(["test", "--offline", "--workspace", "--", "--nocapture"])
        .env("CARGO_TARGET_DIR", dir_b.join("target"))
        .env("CARGO_INCREMENTAL", "0")
        .env("RUSTC_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "")
        .current_dir(&dir_b)
        .output()
        .unwrap();
    let stdout_b = String::from_utf8_lossy(&run_b.stdout);
    let stderr_b = String::from_utf8_lossy(&run_b.stderr);
    assert!(run_b.status.success(), "dir B cargo test failed:\nstdout:\n{stdout_b}\nstderr:\n{stderr_b}");
    assert!(stdout_b.contains("FIXTURE_TEXT=FROM_DIR_B"), "expected dir B fixture content, got:\n{stdout_b}");
    let dir_a_str = dir_a.display().to_string();
    assert!(!stdout_b.contains(&dir_a_str), "dir B test output must not reference deleted dir A:\n{stdout_b}");
}

#[test]
fn relocate_env_dep_review_edge_cases() {
    use super::{CacheAdapter, CargoAdapter, RelocateContext};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-envdep-edges-{}", rand::random::<u64>())));
    let old_ws = root.0.join("old_nospace");
    let new_ws = root.0.join("new with space");
    let cache = root.0.join("target");
    fs::create_dir_all(&new_ws).unwrap();
    let old_s = old_ws.display().to_string();
    let new_esc = new_ws.display().to_string().replace(' ', "\\ ");

    // 1. Multi-line `# env-dep:` with escaped `\n` before old_root + bracketed value.
    let ml_unit = cache.join(format!("debug/build/ml/{H1}"));
    fs::create_dir_all(ml_unit.join("fingerprint")).unwrap();
    fs::create_dir_all(ml_unit.join("out")).unwrap();
    let ml_d = ml_unit.join(format!("out/ml-{H1}.d"));
    fs::write(
        &ml_d,
        format!(
            "{old_s}/target/debug/build/ml/{H1}/out/libml-{H1}.rlib: {old_s}/ml/src/lib.rs\n\
         \n\
         # env-dep:MULTILINE_ENV=header\\n{old_s}/line2\n"
        ),
    )
    .unwrap();
    fs::write(ml_unit.join("fingerprint/lib-ml.json"), b"{}").unwrap();

    let br_unit = cache.join(format!("debug/build/br/{H2}"));
    fs::create_dir_all(br_unit.join("fingerprint")).unwrap();
    fs::create_dir_all(br_unit.join("out")).unwrap();
    fs::write(
        br_unit.join(format!("out/br-{H2}.d")),
        format!(
            "{old_s}/target/debug/build/br/{H2}/out/libbr-{H2}.rlib: {old_s}/br/src/lib.rs\n\
         \n\
         # env-dep:JSON_ENV={{\"p\":[{old_s}]}}\n"
        ),
    )
    .unwrap();
    fs::write(br_unit.join("fingerprint/lib-br.json"), b"{}").unwrap();

    // 2. Classic Cargo hash collision: two `.fingerprint/*-<hash>` dirs share one hash.
    let col_h = "cccc111122223333";
    let col_a = cache.join(format!("debug/.fingerprint/alpha-{col_h}"));
    let col_b = cache.join(format!("debug/.fingerprint/beta-{col_h}"));
    fs::create_dir_all(&col_a).unwrap();
    fs::create_dir_all(&col_b).unwrap();
    fs::create_dir_all(cache.join("debug/deps")).unwrap();
    fs::write(col_a.join("lib-alpha.json"), b"{}").unwrap();
    fs::write(col_b.join("lib-beta.json"), b"{}").unwrap();
    fs::write(
        cache.join(format!("debug/deps/alpha-{col_h}.d")),
        format!(
            "{old_s}/target/debug/deps/libalpha-{col_h}.rlib: alpha/src/lib.rs\n\
         \n\
         # env-dep:CARGO_MANIFEST_DIR={old_s}/alpha\n"
        ),
    )
    .unwrap();

    // 3. Pure unit relocated from no-space old_root into space-containing new_root:
    // non-comment `.d` paths must be Makefile-escaped (`\ `).
    let sp_h = "dddd111122223333";
    let sp_unit = cache.join(format!("debug/build/sp/{sp_h}"));
    fs::create_dir_all(sp_unit.join("fingerprint")).unwrap();
    fs::create_dir_all(sp_unit.join("out")).unwrap();
    let sp_d = sp_unit.join(format!("out/sp-{sp_h}.d"));
    fs::write(&sp_d, format!("{old_s}/target/debug/build/sp/{sp_h}/out/libsp-{sp_h}.rlib: {old_s}/sp/src/lib.rs\n")).unwrap();
    fs::write(sp_unit.join("fingerprint/lib-sp.json"), b"{}").unwrap();

    let ctx = RelocateContext {
        old_root: Some(old_ws.clone()),
        new_root: new_ws.clone(),
        cache_dir: cache.clone(),
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    let rep = CargoAdapter.relocate(&ctx).unwrap();
    assert!(rep.warnings.is_empty(), "unexpected warnings: {:?}", rep.warnings);
    assert!(!ml_unit.join("fingerprint").exists(), "multiline env-dep after escaped \\n must invalidate");
    assert!(!br_unit.join("fingerprint").exists(), "bracketed env-dep must invalidate");
    assert!(!col_a.exists() && !col_b.exists(), "all colliding classic .fingerprint/*-<hash> dirs must be invalidated");
    assert!(sp_unit.join("fingerprint/lib-sp.json").is_file(), "pure unit must stay Fresh");
    let sp_d_after = fs::read_to_string(&sp_d).unwrap();
    assert!(sp_d_after.contains(&format!("{new_esc}/sp/src/lib.rs")), "new_root spaces must be Makefile-escaped: {sp_d_after}");
    let ml_d_after = fs::read_to_string(&ml_d).unwrap();
    assert!(ml_d_after.contains(&format!("# env-dep:MULTILINE_ENV=header\\n{old_s}/line2")), "{ml_d_after}");

    // 4. Uplifted `target/debug/examples/demo.d` (no hash suffix) with stale env-dep must not
    // fail relocate or emit an unmapped warning, while its companion hashed unit `.d` invalidates
    // the owning fingerprint dir cleanly.
    let ex_cache = root.0.join("target_examples");
    let ex_fp = ex_cache.join(format!("debug/.fingerprint/demo-{H1}"));
    fs::create_dir_all(&ex_fp).unwrap();
    fs::create_dir_all(ex_cache.join("debug/examples")).unwrap();
    fs::write(ex_fp.join("example-demo.json"), b"{}").unwrap();
    fs::write(
        ex_cache.join("debug/examples/demo.d"),
        format!(
            "{old_s}/target/debug/examples/demo: examples/demo.rs\n\
         \n\
         # env-dep:CARGO_MANIFEST_DIR={old_s}/demo\n"
        ),
    )
    .unwrap();
    fs::write(
        ex_cache.join(format!("debug/examples/demo-{H1}.d")),
        format!(
            "{old_s}/target/debug/examples/demo-{H1}: examples/demo.rs\n\
         \n\
         # env-dep:CARGO_MANIFEST_DIR={old_s}/demo\n"
        ),
    )
    .unwrap();
    let ex_rep = CargoAdapter
        .relocate(&RelocateContext {
            old_root: Some(old_ws.clone()),
            new_root: new_ws.clone(),
            cache_dir: ex_cache,
            cache_rel_path: "target".into(),
            baseline_mtime: 100,
            origin: None,
        })
        .unwrap();
    assert!(ex_rep.warnings.is_empty(), "uplifted examples/demo.d must not warn: {:?}", ex_rep.warnings);
    assert!(!ex_fp.exists(), "companion hashed examples/demo-<hash>.d must invalidate owning fingerprint dir");

    // 5. Unmappable 1-to-1 unit `.d` (no `-<16hex>` suffix in `deps/`) with stale env-dep fails closed.
    let bad_cache = root.0.join("target_unmapped");
    fs::create_dir_all(bad_cache.join("debug/deps")).unwrap();
    fs::write(
        bad_cache.join("debug/deps/unhashed.d"),
        format!(
            "{old_s}/target/debug/deps/unhashed.rlib: src/lib.rs\n\
         \n\
         # env-dep:CARGO_MANIFEST_DIR={old_s}/pkg\n"
        ),
    )
    .unwrap();
    let bad_ctx = RelocateContext {
        old_root: Some(old_ws),
        new_root: new_ws,
        cache_dir: bad_cache,
        cache_rel_path: "target".into(),
        baseline_mtime: 100,
        origin: None,
    };
    let err = CargoAdapter.relocate(&bad_ctx).expect_err("unmappable 1-to-1 unit .d with stale env-dep must fail closed");
    assert!(format!("{err:#}").contains("cannot map Cargo unit dep-info"), "{err:#}");

    // 6. Windows verbatim prefix and drive-letter ASCII case normalization + empty needle safety.
    assert!(!super::env_dep::env_val_references_root("/old/root/foo", ""));
    assert_eq!(super::env_dep::norm_win_for_match(r"\\?\C:\Old\Root\pkg"), "c:/Old/Root/pkg");
    assert_eq!(super::env_dep::norm_win_for_match(r"\\?\UNC\srv\share\old"), "//srv/share/old");
}

#[test]
fn nested_workspace_member_globs_preserve_per_unit_floor() {
    use super::{CacheAdapter, CargoAdapter};
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Cleanup(std::env::temp_dir().join(format!("layr-cargo-nested-glob-{}", rand::random::<u64>())));
    let ws = root.0.join("ws");
    let target = ws.join("target");
    fs::create_dir_all(ws.join("crates/domain/a/src")).unwrap();
    fs::create_dir_all(ws.join("crates/app/b/src")).unwrap();
    fs::write(ws.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*/*\"]\n").unwrap();
    fs::write(ws.join("crates/domain/a/Cargo.toml"), "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
        .unwrap();
    fs::write(ws.join("crates/domain/a/src/lib.rs"), "pub fn val() -> u32 { 1 }\n").unwrap();
    fs::write(
        ws.join("crates/app/b/Cargo.toml"),
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\na = { path = \"../../domain/a\" }\n",
    )
    .unwrap();
    fs::write(ws.join("crates/app/b/src/lib.rs"), "pub fn use_a() -> u32 { a::val() }\n").unwrap();

    let out = std::process::Command::new("cargo")
        .current_dir(&ws)
        .env("CARGO_TARGET_DIR", &target)
        .args(["check", "--offline", "--workspace"])
        .output()
        .unwrap();
    assert!(out.status.success(), "cargo check failed: {}", String::from_utf8_lossy(&out.stderr));
    let floor = CargoAdapter.input_floor(&target, Some(&ws), "target").unwrap().expect("cargo floor");
    assert!(floor.global.is_none(), "multi-level glob members must avoid global floor fallback: {floor:?}");
    assert!(
        floor.files.contains_key("crates/domain/a/src/lib.rs"),
        "expected crates/domain/a/src/lib.rs in floor.files: {floor:?}"
    );
    assert!(floor.files.contains_key("crates/app/b/src/lib.rs"), "expected crates/app/b/src/lib.rs in floor.files: {floor:?}");

    // Fail-closed: a skipped directory (`node_modules`) under a multi-level glob anchor must fall back to global floor.
    fs::create_dir_all(ws.join("crates/node_modules/hidden")).unwrap();
    let floor_skipped = CargoAdapter.input_floor(&target, Some(&ws), "target").unwrap().expect("cargo floor");
    assert!(
        floor_skipped.global.is_some(),
        "skipped dir under multi-level glob anchor must fail closed to global floor: {floor_skipped:?}"
    );
    fs::remove_dir_all(ws.join("crates/node_modules")).unwrap();

    // Fail-closed: a directory symlink under a multi-level glob anchor (e.g. crates/link -> ../vendor) must fail closed.
    #[cfg(unix)]
    {
        fs::create_dir_all(root.0.join("vendor/node_modules")).unwrap();
        fs::write(root.0.join("vendor/node_modules/Cargo.toml"), "[package]\nname = \"a\"\nversion = \"0.1.0\"\n").unwrap();
        std::os::unix::fs::symlink(root.0.join("vendor"), ws.join("crates/link")).unwrap();
        let floor_link = CargoAdapter.input_floor(&target, Some(&ws), "target").unwrap().expect("cargo floor");
        assert!(floor_link.global.is_some(), "dir symlink under multi-level glob anchor must fail closed: {floor_link:?}");
        fs::remove_file(ws.join("crates/link")).unwrap();
    }

    // Fail-closed: dot-wildcard component (`.*/*`) can match `..` and must fail closed.
    fs::write(ws.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*/*\", \".*/*\"]\n").unwrap();
    let floor_dot = CargoAdapter.input_floor(&target, Some(&ws), "target").unwrap().expect("cargo floor");
    assert!(floor_dot.global.is_some(), "dot-wildcard member glob must fail closed: {floor_dot:?}");
}
