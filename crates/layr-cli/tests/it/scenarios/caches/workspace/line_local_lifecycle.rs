//! Line-local CoW reflink adoption on `layr fork`, safe cache promotion on `layr land`,
//! and ownership/reachability GC on `layr cache gc`.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::Result;
use serde_json::Value;

use crate::support::RepoFixture;

fn cargo_available() -> bool {
    Command::new("cargo").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn run_cargo_build(dir: &Path) -> Result<String> {
    let out = Command::new("cargo")
        .current_dir(dir)
        .args(["build", "--offline", "-v"])
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "cargo build failed in {}:\nstdout:\n{}\nstderr:\n{}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    Ok(String::from_utf8_lossy(&out.stderr).into_owned())
}

/// `layr fork` CoW-reflinks `adapter = "none"` SDK trees (with read-only files and nested subdirs),
/// isolates child mutations from the parent, and `layr close` leaves zero orphaned cache dirs.
#[cfg(unix)]
#[test]
fn fork_reflinks_noop_sdk_cache_isolates_and_close_leaves_zero_orphans() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let fx = RepoFixture::init("fork-noop-sdk", "app");
    fs::write(fx.main.join("layr.toml"), "[caches.sdk]\npath = \".sdk\"\nadapter = \"none\"\n")?;
    fs::write(fx.main.join("README.md"), "sdk demo\n")?;
    fx.layr(&fx.main, ["snap", "-m", "init"]).ok()?;

    // Populate an SDK-like tree directly in `main` (no `layr cache save`, no limit_gb/history).
    let sdk = fx.main.join(".sdk");
    fs::create_dir_all(sdk.join("include/sub"))?;
    fs::create_dir_all(sdk.join("ro_sub"))?;
    fs::write(sdk.join("include/sub/api.h"), "#define SDK_VER 1\n")?;
    fs::write(sdk.join("ro_sub/lib.a"), "RO-ARCHIVE")?;
    fs::write(sdk.join("manifest.json"), "{\"sdk\":1}\n")?;
    fs::set_permissions(sdk.join("include/sub/api.h"), fs::Permissions::from_mode(0o444))?;
    fs::set_permissions(sdk.join("ro_sub/lib.a"), fs::Permissions::from_mode(0o444))?;
    fs::set_permissions(sdk.join("ro_sub"), fs::Permissions::from_mode(0o555))?;

    // 1. Default `layr fork child` adopts `.sdk` via CoW reflink into `caches/child/...` with zero central store.
    let rep: Value = fx.layr(&fx.main, ["fork", "child", "--json"]).json()?;
    assert_eq!(rep["caches"]["sdk"].as_str(), Some("exact"), "{rep}");
    let child = fx.line("child");
    assert!(child.join(".sdk").is_symlink(), "expected managed symlink for child/.sdk");
    assert_eq!(fs::read_to_string(child.join(".sdk/include/sub/api.h"))?, "#define SDK_VER 1\n");
    assert_eq!(fs::read_to_string(child.join(".sdk/ro_sub/lib.a"))?, "RO-ARCHIVE");
    assert_eq!(fs::metadata(child.join(".sdk/include/sub/api.h"))?.permissions().mode() & 0o777, 0o444);
    assert_eq!(fs::metadata(child.join(".sdk/ro_sub"))?.permissions().mode() & 0o777, 0o555);
    let project_dir = fx.sb.home().join("projects").join(&fx.project);
    assert!(!project_dir.join("caches/_unpacked").exists(), "must not require central _unpacked store");

    // 2. Mutating and deleting inside `child/.sdk` never mutates `main/.sdk`.
    fs::write(child.join(".sdk/manifest.json"), "{\"sdk\":999}\n")?;
    fs::remove_file(child.join(".sdk/include/sub/api.h"))?;
    assert_eq!(fs::read_to_string(fx.main.join(".sdk/manifest.json"))?, "{\"sdk\":1}\n");
    assert_eq!(fs::read_to_string(fx.main.join(".sdk/include/sub/api.h"))?, "#define SDK_VER 1\n");

    // 3. `layr fork child2 --from-line child` also isolates cleanly from a managed-symlink parent.
    let rep2: Value = fx.layr(&fx.main, ["fork", "child2", "--from-line", "child", "--json"]).json()?;
    assert_eq!(rep2["caches"]["sdk"].as_str(), Some("preserved"), "{rep2}");
    let child2 = fx.line("child2");
    assert_eq!(fs::read_to_string(child2.join(".sdk/manifest.json"))?, "{\"sdk\":999}\n");
    fs::write(child2.join(".sdk/manifest.json"), "{\"sdk\":222}\n")?;
    assert_eq!(fs::read_to_string(child.join(".sdk/manifest.json"))?, "{\"sdk\":999}\n");

    // 4. `layr close` immediately removes line cache dirs and leaves zero orphans.
    fx.layr(&fx.main, ["close", "child"]).ok()?;
    fx.layr(&fx.main, ["close", "child2"]).ok()?;
    assert!(!project_dir.join("caches/child").exists(), "caches/child must be removed on close");
    assert!(!project_dir.join("caches/child2").exists(), "caches/child2 must be removed on close");
    Ok(())
}

/// `layr land` promotes warm `target/` and `.sdk/` from the feature line into `main` via CoW
/// reflink before closing, so the next `layr fork` from `main` hits 100% Fresh without any central save.
#[cfg(unix)]
#[test]
fn land_promotes_cargo_and_sdk_caches_and_next_fork_is_100pct_fresh() -> Result<()> {
    if !cargo_available() {
        eprintln!("skipping: cargo not available");
        return Ok(());
    }
    let fx = RepoFixture::init("land-promote-fresh", "app");
    fs::write(
        fx.main.join("layr.toml"),
        "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n[caches.sdk]\npath = \".sdk\"\nadapter = \"none\"\n",
    )?;
    fs::write(fx.main.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")?;
    fs::create_dir_all(fx.main.join("src"))?;
    fs::write(fx.main.join("src/lib.rs"), "pub fn value() -> i32 { 1 }\n")?;
    fx.layr(&fx.main, ["snap", "-m", "init"]).ok()?;

    // Build initial target/ and .sdk/ on main with ZERO `layr cache save`.
    fs::create_dir_all(fx.main.join(".sdk"))?;
    fs::write(fx.main.join(".sdk/version"), "v1\n")?;
    let initial = run_cargo_build(&fx.main)?;
    assert!(initial.contains("Compiling demo"), "initial build should compile demo:\n{initial}");
    // Commit Cargo.lock generated by the first build and verify main is clean + warm.
    fx.layr(&fx.main, ["snap", "-m", "chore: lockfile"]).ok()?;
    let main_clean = run_cargo_build(&fx.main)?;
    assert!(!main_clean.contains("Compiling"), "main after lockfile snap should be fresh:\n{main_clean}");

    // Fork `feat` from `main` -> adopts both caches via reflink with 0 central entries.
    fx.layr(&fx.main, ["fork", "feat"]).ok()?;
    let feat = fx.line("feat");
    let feat_fresh = run_cargo_build(&feat)?;
    assert!(!feat_fresh.contains("Compiling"), "first fork must be 100% Fresh:\n{feat_fresh}");

    // Modify source and SDK in `feat`, snap, and rebuild in `feat`.
    fs::write(feat.join("src/lib.rs"), "pub fn value() -> i32 { 2 }\n")?;
    fx.layr(&feat, ["snap", "-m", "feat: update value"]).ok()?;
    let feat_rebuild = run_cargo_build(&feat)?;
    assert!(feat_rebuild.contains("Compiling demo"), "edited crate must compile:\n{feat_rebuild}");
    fs::write(feat.join(".sdk/version"), "v2\n")?;

    // Land `feat` into `main` and close `feat`.
    fx.layr(&feat, ["land", "--close"]).ok()?;
    let project_dir = fx.sb.home().join("projects").join(&fx.project);
    assert!(!project_dir.join("caches/feat").exists(), "closed feature line cache dir must be removed");
    assert_eq!(fs::read_to_string(fx.main.join(".sdk/version"))?, "v2\n");

    // Verify `main` itself is 100% Fresh after landing.
    let main_after = run_cargo_build(&fx.main)?;
    assert!(!main_after.contains("Compiling"), "main must be 100% Fresh after land promotion:\n{main_after}");

    // Fork `feat2` from `main` with STILL zero central `cache_entries` -> 100% Fresh hit!
    let stats: Value = fx.layr(&fx.main, ["cache", "stats", "--json"]).json()?;
    assert_eq!(stats["caches"]["cache_entry_count"].as_u64(), Some(0), "no central cache save needed: {stats}");
    fx.layr(&fx.main, ["fork", "feat2"]).ok()?;
    let feat2 = fx.line("feat2");
    assert_eq!(fs::read_to_string(feat2.join(".sdk/version"))?, "v2\n");
    let feat2_fresh = run_cargo_build(&feat2)?;
    assert!(!feat2_fresh.contains("Compiling"), "next fork after land must be 100% Fresh:\n{feat2_fresh}");

    // `layr cache save` succeeds on promoted + adopted caches (proving `meta.platform` and
    // v3 origin evidence are populated cleanly instead of skipping with `changed`).
    let save_cargo: Value = fx.layr(&feat2, ["cache", "save", "cargo", "--json"]).json()?;
    assert!(
        save_cargo["skipped"].as_array().is_none_or(Vec::is_empty),
        "cargo save after promote+adopt must succeed: {save_cargo}"
    );
    let save_sdk: Value = fx.layr(&feat2, ["cache", "save", "sdk", "--json"]).json()?;
    assert!(save_sdk["skipped"].as_array().is_none_or(Vec::is_empty), "sdk save after promote+adopt must succeed: {save_sdk}");
    Ok(())
}

/// Conflicted lands and corrupt source caches fail closed without overwriting `main`'s working cache.
#[cfg(unix)]
#[test]
fn land_cache_promotion_fails_closed_on_conflict_and_corrupt_source() -> Result<()> {
    let fx = RepoFixture::init("land-fail-closed", "app");
    fs::write(
        fx.main.join("layr.toml"),
        "[caches.graph]\npath = \"out\"\nadapter = \"gn\"\n[caches.sdk]\npath = \".sdk\"\nadapter = \"none\"\n",
    )?;
    fs::write(fx.main.join("file.txt"), "base\n")?;
    fx.layr(&fx.main, ["snap", "-m", "base"]).ok()?;

    // Seed valid caches on `main`.
    fs::create_dir_all(fx.main.join("out"))?;
    fs::write(fx.main.join("out/build.ninja"), "build x: phony\n")?;
    fs::write(fx.main.join("out/x"), "main-good-graph")?;
    fs::create_dir_all(fx.main.join(".sdk"))?;
    fs::write(fx.main.join(".sdk/tag"), "main-sdk")?;

    // 1. Conflicted land: must fail and leave main's caches completely untouched.
    fx.layr(&fx.main, ["fork", "conflict-branch"]).ok()?;
    let cb = fx.line("conflict-branch");
    fs::write(cb.join("file.txt"), "branch-edit\n")?;
    fx.layr(&cb, ["snap", "-m", "branch edit"]).ok()?;
    fs::write(cb.join(".sdk/tag"), "conflict-sdk")?;

    fs::write(fx.main.join("file.txt"), "main-edit\n")?;
    fx.layr(&fx.main, ["snap", "-m", "main edit"]).ok()?;

    let err = fx.layr(&cb, ["land"]).run()?;
    assert!(!err.success, "conflicting land must fail");
    assert_eq!(fs::read_to_string(fx.main.join(".sdk/tag"))?, "main-sdk");
    assert_eq!(fs::read_to_string(fx.main.join("out/x"))?, "main-good-graph");
    fx.layr(&fx.main, ["close", "conflict-branch", "--force"]).ok()?;

    // 2. Clean land with a corrupt Ninja graph in feature line: code lands cleanly, valid sdk
    // promotes, and corrupt graph fails closed without overwriting main's `out/x`.
    fx.layr(&fx.main, ["fork", "corrupt-cache"]).ok()?;
    let cc = fx.line("corrupt-cache");
    fs::write(cc.join("new.txt"), "clean change\n")?;
    fx.layr(&cc, ["snap", "-m", "clean change"]).ok()?;
    fs::create_dir_all(cc.join("out"))?;
    fs::write(cc.join("out/build.ninja"), "build x: phony\n")?;
    fs::write(cc.join("out/x"), "corrupt-graph")?;
    let mut bad_deps = b"# ninjadeps\n".to_vec();
    bad_deps.extend(99u32.to_le_bytes());
    fs::write(cc.join("out/.ninja_deps"), &bad_deps)?;
    fs::write(cc.join(".sdk/tag"), "promoted-sdk")?;

    fx.layr(&cc, ["land", "--close"]).ok()?;
    assert_eq!(fs::read_to_string(fx.main.join("new.txt"))?, "clean change\n");
    assert_eq!(fs::read_to_string(fx.main.join(".sdk/tag"))?, "promoted-sdk");
    assert_eq!(fs::read_to_string(fx.main.join("out/x"))?, "main-good-graph", "corrupt cache must not overwrite main");
    Ok(())
}

/// `layr cache gc` defaults to reachability mode (keeping every cache reachable from `main` and
/// open lines with zero `limit_gb`/`history`), supports `--dry-run`, and keeps `--max-gb` working.
#[cfg(unix)]
#[test]
fn cache_gc_reachable_preserves_open_lines_and_keeps_max_gb_compat() -> Result<()> {
    let fx = RepoFixture::init("cache-gc-reach", "app");
    fs::write(fx.main.join("layr.toml"), "[caches.sdk]\npath = \".sdk\"\nadapter = \"none\"\n")?;
    fs::create_dir_all(fx.main.join(".sdk"))?;

    // Create commits C0 -> C1 -> C2 -> C3, saving a cache at each.
    for i in 0..4 {
        fs::write(fx.main.join("ver.txt"), format!("{i}\n"))?;
        fx.layr(&fx.main, ["snap", "-m", &format!("c{i}")]).ok()?;
        fs::write(fx.main.join(".sdk/ver"), format!("sdk-{i}"))?;
        fx.layr(&fx.main, ["cache", "save", "sdk"]).ok()?;
    }

    // Open a feature line anchored at the C1 commit (HEAD~2 on main).
    let c1 = fx.layr(&fx.main, ["git", "rev-parse", "HEAD~2"]).ok()?.stdout.trim().to_string();
    fx.layr(&fx.main, ["fork", "open-feat", "--from", &c1]).ok()?;

    // Backdate all cache_entries beyond EVICT_PROTECT_RECENT_SECS so reachability governs eviction.
    let repo = layr_core::Repo::open(fx.sb.home(), &fx.project)?;
    let old_ts = layr_core::now_unix() - layr_cache::EVICT_PROTECT_RECENT_SECS - 120;
    repo.db.write(|tx| {
        tx.execute("UPDATE cache_entries SET created_at = ?1, last_used_at = ?1", [old_ts])?;
        Ok(())
    })?;

    // Dry-run sees C0 unreachable while keeping C1 (open-feat), C2 (main parent), and C3 (main HEAD),
    // and creates ZERO files or directories on disk.
    let project_dir = fx.sb.home().join("projects").join(&fx.project);
    let snap_dir = |root: &Path| -> std::collections::BTreeSet<std::path::PathBuf> {
        let mut out = std::collections::BTreeSet::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if let Ok(rel) = p.strip_prefix(root) {
                    out.insert(rel.to_path_buf());
                }
                if e.file_type().is_ok_and(|ft| !ft.is_symlink() && ft.is_dir()) {
                    stack.push(p);
                }
            }
        }
        out
    };
    let before_dry = snap_dir(&project_dir);
    let dry: Value = fx.layr(&fx.main, ["cache", "gc", "--dry-run", "--json"]).json()?;
    let after_dry = snap_dir(&project_dir);
    assert_eq!(before_dry, after_dry, "layr cache gc --dry-run must create zero files on disk");
    assert_eq!(dry["mode"].as_str(), Some("reachable"), "{dry}");
    assert_eq!(dry["dry_run"].as_bool(), Some(true), "{dry}");
    assert_eq!(dry["kept_cache_entries"].as_u64(), Some(3), "{dry}");
    assert_eq!(dry["evicted_cache_entries"].as_u64(), Some(1), "{dry}");

    // Default `layr cache gc` (no `--max-gb`) runs reachability GC and sweeps only C0.
    let gc: Value = fx.layr(&fx.main, ["cache", "gc", "--json"]).json()?;
    assert_eq!(gc["mode"].as_str(), Some("reachable"), "{gc}");
    assert_eq!(gc["kept_cache_entries"].as_u64(), Some(3), "{gc}");
    assert_eq!(gc["evicted_cache_entries"].as_u64(), Some(1), "{gc}");

    // Closing `open-feat` makes C1 unreachable on the next `layr cache gc`.
    fx.layr(&fx.main, ["close", "open-feat"]).ok()?;
    let gc2: Value = fx.layr(&fx.main, ["cache", "gc", "--reachable", "--json"]).json()?;
    assert_eq!(gc2["kept_cache_entries"].as_u64(), Some(2), "{gc2}");
    assert_eq!(gc2["evicted_cache_entries"].as_u64(), Some(1), "{gc2}");

    // Explicit `--max-gb` remains backwards-compatible (legacy LRU mode).
    let lru: Value = fx.layr(&fx.main, ["cache", "gc", "--max-gb", "1", "--json"]).json()?;
    assert!(lru.get("evicted_cache_entries").is_some() && lru.get("remaining_bytes").is_some(), "{lru}");
    Ok(())
}

/// Saving external `--workspace` caches across commits and running reachability GC preserves aged entries.
#[cfg(unix)]
fn git_in(sb: &layr_testkit::Sandbox, dir: &std::path::Path, args: &[&str]) -> Result<String> {
    Ok(sb
        .cmd("git", Some(dir), args)
        .env("GIT_AUTHOR_NAME", "T")
        .env("GIT_AUTHOR_EMAIL", "t@e")
        .env("GIT_COMMITTER_NAME", "T")
        .env("GIT_COMMITTER_EMAIL", "t@e")
        .ok()?
        .stdout)
}

#[cfg(unix)]
#[test]
fn external_workspace_caches_survive_reachability_gc() -> Result<()> {
    let sb = layr_testkit::Sandbox::new("ext-ws-gc")?;
    let ws = sb.dir().join("extapp");
    fs::create_dir_all(ws.join("out"))?;
    fs::write(ws.join("layr.toml"), "[caches.build]\npath = \"out\"\nadapter = \"none\"\n")?;
    git_in(&sb, &ws, &["init", "-q"])?;
    fs::write(ws.join("out/a.bin"), b"commit-a")?;
    git_in(&sb, &ws, &["add", "layr.toml"])?;
    git_in(&sb, &ws, &["commit", "-qm", "A"])?;
    let sha_a = git_in(&sb, &ws, &["rev-parse", "HEAD"])?.trim().to_string();
    sb.layr(crate::support::layr_bin(), Some(&ws), ["cache", "save", "build", "--workspace", "."]).ok()?;

    let repo = layr_core::Repo::open(sb.home(), "extapp")?;
    let old_ts = layr_core::now_unix() - layr_cache::EVICT_PROTECT_RECENT_SECS - 120;
    repo.db.write(|tx| {
        tx.execute("UPDATE cache_entries SET created_at = ?1, last_used_at = ?1", [old_ts])?;
        Ok(())
    })?;

    fs::write(ws.join("file.txt"), b"b")?;
    fs::write(ws.join("out/a.bin"), b"commit-b")?;
    git_in(&sb, &ws, &["add", "file.txt"])?;
    git_in(&sb, &ws, &["commit", "-qm", "B"])?;
    let sha_b = git_in(&sb, &ws, &["rev-parse", "HEAD"])?.trim().to_string();
    sb.layr(crate::support::layr_bin(), Some(&ws), ["cache", "save", "build", "--workspace", "."]).ok()?;
    sb.layr(crate::support::layr_bin(), Some(&ws), ["-p", "extapp", "cache", "gc", "--json"]).ok()?;
    sb.layr(crate::support::layr_bin(), Some(&ws), ["sys", "gc", "--grace-secs", "0", "--json"]).ok()?;

    let commits: std::collections::BTreeSet<String> =
        layr_cache::CacheManager::stats(&repo)?.entries.into_iter().map(|e| e.commit_oid).collect();
    assert!(commits.contains(&sha_a) && commits.contains(&sha_b), "external caches must survive GC: {commits:?}");
    Ok(())
}

/// `layr cache save --workspace <line_dir>` invoked from outside recognizes registered Layr lines and managed symlinks.
#[cfg(unix)]
#[test]
fn workspace_flag_on_registered_line_saves_managed_symlink_cache() -> Result<()> {
    let sb = layr_testkit::Sandbox::new("ws-reg-line")?;
    let bin = crate::support::layr_bin();
    sb.layr(&bin, Some(sb.dir()), ["new", "demo"]).ok()?;
    let main_dir = sb.home().join("projects/demo/lines/main");
    fs::write(main_dir.join("layr.toml"), "[caches.build]\npath = \"out\"\nadapter = \"none\"\n")?;
    fs::create_dir_all(main_dir.join("sub"))?;
    fs::write(main_dir.join("sub/a.txt"), "v1")?;
    sb.layr(&bin, Some(&main_dir), ["snap", "-m", "init"]).ok()?;
    sb.layr(&bin, Some(&main_dir), ["fork", "feat", "--from", "main"]).ok()?;
    let feat_dir = sb.home().join("projects/demo/lines/feat");
    assert!(feat_dir.join("out").symlink_metadata()?.file_type().is_symlink(), "fork should link managed cache dir");
    fs::write(feat_dir.join("out/artifact.bin"), b"ok-bytes")?;

    // Invoked from outside without -p: recognizes project `demo` and line `feat` (managed symlink + save-ext4).
    let feat_s = feat_dir.to_str().unwrap();
    let saved = sb.layr(&bin, Some(sb.dir()), ["cache", "save", "build", "--workspace", feat_s, "--json"]).ok()?;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&saved.stdout)?["saved"].as_array().map(Vec::len), Some(1));
    let img = sb.dir().join("pg.ext4");
    fs::write(&img, vec![0u8; 4096])?;
    sb.layr(&bin, Some(sb.dir()), ["cache", "save-ext4", "pg", img.to_str().unwrap(), "--workspace", feat_s]).ok()?;
    assert_eq!(layr_core::Repo::list_projects(sb.home())?, vec!["demo".to_string()]);
    for (args, needle) in [
        (vec!["cache", "save", "build", "--workspace", feat_dir.join("sub").to_str().unwrap()], "line root"),
        (vec!["-p", "other", "cache", "save", "build", "--workspace", feat_s], "belongs to project 'demo'"),
        (vec!["-l", "main", "cache", "save", "build", "--workspace", feat_s], "belongs to line 'feat'"),
    ] {
        let out = sb.layr(&bin, Some(sb.dir()), args).run()?;
        assert!(!out.success && out.stderr.contains(needle), "expected {needle:?}, got: {}", out.stderr);
    }
    // Nested independent Git repo inside a line and standalone external checkout with `.layr-project` both use external path.
    for (dir, args) in [
        (feat_dir.join("vendor/nested"), vec!["-p", "nest", "cache", "save", "build", "--workspace"]),
        (sb.dir().join("ext-marked"), vec!["cache", "save", "build", "--workspace"]),
    ] {
        fs::create_dir_all(dir.join("out"))?;
        fs::write(dir.join("layr.toml"), "[caches.build]\npath = \"out\"\nadapter = \"none\"\n")?;
        fs::write(dir.join("out/n.bin"), b"ext")?;
        for a in [&["init", "-q"][..], &["add", "layr.toml"], &["commit", "-qm", "init"]] {
            git_in(&sb, &dir, a)?;
        }
        if dir.ends_with("ext-marked") {
            fs::write(dir.join(".layr-project"), "markerproj:main\n")?;
        }
        let mut full = args;
        full.push(dir.to_str().unwrap());
        sb.layr(&bin, Some(if dir.ends_with("ext-marked") { &dir } else { sb.dir() }), full).ok()?;
    }
    assert!(layr_core::Repo::list_projects(sb.home())?.iter().any(|p| p == "markerproj"));
    // Explicit `--home` isolation, implicit Cargo fallback without `.gitignore`, tracked cache-dir dirtiness, & `-p` guard.
    sb.layr(&bin, Some(sb.dir()), ["new", "plain"]).ok()?;
    let plain_main = sb.home().join("projects/plain/lines/main");
    let plain_s = plain_main.to_str().unwrap();
    fs::create_dir_all(plain_main.join("target/debug"))?;
    fs::write(plain_main.join("target/lib.rs"), "pub fn v() -> u8 { 1 }\n")?;
    sb.layr(&bin, Some(&plain_main), ["snap", "-m", "init"]).ok()?;
    fs::write(plain_main.join("target/debug/out.o"), b"obj")?;
    let (other_home, fake_user) = (sb.dir().join("home-b"), sb.dir().join("user-home"));
    fs::create_dir_all(&other_home)?;
    fs::create_dir_all(&fake_user)?;
    layr_core::GlobalConfig::load_or_init(sb.home())?;
    sb.cmd(&bin, Some(sb.dir()), ["--home", other_home.to_str().unwrap(), "cache", "save", "target", "--workspace", plain_s])
        .env("HOME", &fake_user)
        .env_remove("LAYR_HOME")
        .ok()?;
    assert_eq!(layr_core::Repo::list_projects(&other_home)?, vec!["main".to_string()]);
    assert!(layr_cache::CacheManager::stats(&layr_core::Repo::open(sb.home(), "plain")?)?.entries.is_empty());
    sb.layr(&bin, Some(sb.dir()), ["cache", "save", "target", "--workspace", plain_s]).ok()?;
    // Modifying or deleting a tracked file inside a cache dir must still be refused as unsaved changes.
    fs::write(plain_main.join("target/lib.rs"), "pub fn v() -> u8 { 2 }\n")?;
    let mod_err = sb.layr(&bin, Some(sb.dir()), ["cache", "save", "target", "--workspace", plain_s]).run()?;
    assert!(!mod_err.success && mod_err.stderr.contains("unsaved changes"), "mod: {}", mod_err.stderr);
    fs::remove_file(plain_main.join("target/lib.rs"))?;
    let del_err = sb.layr(&bin, Some(sb.dir()), ["cache", "save", "target", "--workspace", plain_s]).run()?;
    assert!(!del_err.success && del_err.stderr.contains("unsaved changes"), "del: {}", del_err.stderr);
    let mismatch = sb
        .cmd(&bin, Some(sb.dir()), ["-p", "foreign", "cache", "save", "build", "--workspace", feat_s])
        .env("HOME", &fake_user)
        .env_remove("LAYR_HOME")
        .run()?;
    assert!(!mismatch.success && mismatch.stderr.contains("belongs to project 'demo'"), "mismatch: {}", mismatch.stderr);
    fs::write(feat_dir.join("sub/a.txt"), "v2")?;
    for a in [&["add", "sub/a.txt"][..], &["commit", "-qm", "native"]] {
        git_in(&sb, &feat_dir, a)?;
    }
    assert!(!sb.layr(&bin, Some(sb.dir()), ["cache", "save", "build", "--workspace", feat_s]).run()?.success);
    Ok(())
}
