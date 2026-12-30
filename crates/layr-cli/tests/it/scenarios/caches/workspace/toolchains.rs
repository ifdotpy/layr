//! Saved, live, and check inputs use the toolchain of the selected workspace.
// # ci: macos overlayfs
use anyhow::Result;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

fn run(home: &Path, cwd: &Path, args: &[&str], success: bool) -> String {
    let path =
        std::env::join_paths(std::iter::once(home.join("bin")).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())))
            .unwrap();
    let out = Command::new(crate::support::layr_bin())
        .current_dir(cwd)
        .env("LAYR_HOME", home)
        .env("LAYR_ROOT", home.join("root"))
        .env("PATH", path)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.success(), success, "{args:?} {out:?}");
    String::from_utf8(if success || !out.stdout.is_empty() { out.stdout } else { out.stderr }).unwrap()
}

#[cfg(unix)]
fn tool(path: &Path, version: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, format!("#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho {version}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn compiler_roll_is_cold_until_the_matching_version_returns() -> Result<()> {
    let home = std::env::temp_dir().join(format!("toolchain-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let lines = repo.project_dir.join("lines");
    let root = lines.join("main");
    let bin = home.join("bin");
    fs::create_dir(&bin)?;
    let cli = |args: &[&str]| run(&home, &root, args, true);
    fs::write(
        root.join("layr.toml"),
        r#"
[caches.build]
adapter = "gn"
path = "out"
[checks.unit]
tools = ["python3", "clang++"]
command = "true"
inputs = ["source"]
"#,
    )?;
    fs::write(root.join("source"), "unchanged")?;
    cli(&["snap", "-m", "base"]);
    let graph = root.join("out/Default");
    fs::create_dir_all(&graph)?;
    fs::write(graph.join("build.ninja"), "build x: phony\n")?;
    fs::write(graph.join("x"), "built by A")?;
    for name in ["clang", "clang++", "python3"] {
        tool(&bin.join(name), "18.0.0-A")?;
    }
    let fork = |name, live| -> String {
        let opts = if live { &["--from-line", "main"][..] } else { &[][..] };
        let report: Value =
            serde_json::from_str(&cli(&[&["fork", name, "--mount", "build", "--json"][..], opts].concat())).unwrap();
        report["caches"]["build"].as_str().unwrap().into()
    };
    // An unmarked cold build now saves cleanly without cold-seeding, and a toolchain roll
    // refuses relabeling and restores cold until the matching compiler returns.
    cli(&["cache", "save", "build"]);
    tool(&bin.join("clang"), "18.0.1-B")?;
    for opts in [&["--erofs-only"][..], &[][..]] {
        let args = [&["cache", "save", "build"][..], opts].concat();
        assert!(run(&home, &root, &args, false).contains("Skipped cache 'build'"));
    }
    assert_eq!(repo.db.read(|c| Ok(c.query_row("SELECT count(*) FROM cache_entries", [], |r| r.get::<_, i64>(0))?))?, 1);
    for (name, live) in [("saved", false), ("copied", true)] {
        let result = fork(name, live);
        assert!(result.contains("toolchain_changed"), "{result}");
        assert!(!lines.join(name).join("out/Default/x").exists());
    }
    assert_eq!(fs::read(graph.join("x"))?, b"built by A");
    tool(&bin.join("clang"), "18.0.0-A")?;
    assert_eq!(fork("again", false), "exact");
    let check = || -> Value { serde_json::from_str(&cli(&["run", "--check", "unit", "--json"])).unwrap() };
    let a = check();
    assert!(a["run"]["fingerprint"].is_string(), "{a}");
    assert_eq!(check()["skipped"], true);
    // A replacement may print the same version but execute different code.
    tool(&bin.join("python3"), "A # replacement")?;
    let b = check();
    assert_ne!(a["run"]["fingerprint"], b["run"]["fingerprint"]);
    assert_ne!(b["skipped"], true);

    // Reject unknown metadata in nested configurations and leave no partial checkout.
    let mut deps = b"# ninjadeps\n".to_vec();
    deps.extend(99u32.to_le_bytes());
    fs::write(graph.join(".ninja_deps"), deps)?;
    cli(&["cache", "save", "build"]);
    assert!(fork("future", false).contains("unsupported_format"));
    assert!(!lines.join("future/out/Default/x").exists());
    let report: Value = serde_json::from_str(&cli(&["run", "--json", "--", "true"]))?;
    assert!(report["signal_lines"].to_string().contains("unsupported_format"), "{report}");
    fs::remove_dir_all(home)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn saved_provenance_applies_to_live_builds_and_manual_warm() -> Result<()> {
    let home = std::env::temp_dir().join(format!("live-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let lines = repo.project_dir.join("lines");
    let root = lines.join("main");
    let bin = home.join("bin");
    fs::create_dir(&bin)?;
    let run = |cwd: &Path, args: &[&str], ok| run(&home, cwd, args, ok);
    fs::write(
        root.join("layr.toml"),
        r#"
[caches.graph]
path = "out"
adapter = "ninja"
[caches.py]
path = "python-build"
adapter = "python3"
[caches.rs]
path = "target"
adapter = "cargo"
"#,
    )?;
    run(&root, &["snap", "-m", "base"], true);
    for name in ["clang", "clang++", "python3", "rustc"] {
        tool(&bin.join(name), "18.0.0-A")?;
    }
    run(&root, &["cache", "warm"], true);
    let caches = [("py", "python-build"), ("rs", "target"), ("graph", "out")];
    for (_, path) in caches {
        fs::create_dir_all(root.join(path))?;
        fs::write(root.join(path).join("result"), "A")?;
    }
    fs::write(root.join("out/build.ninja"), "build x: phony\n")?;
    run(&root, &["cache", "save"], true);
    let restored = lines.join("restored");
    run(&root, &["fork", "restored", "--mount", "all"], true);
    for (name, path) in caches {
        assert_eq!(fs::read(restored.join(path).join("result"))?, b"A", "{name}");
    }
    // Only the C++ driver changes. C and C++ need not be aliases.
    for name in ["clang++", "python3", "rustc"] {
        tool(&bin.join(name), "18.0.1-B")?;
    }
    let live: Value =
        serde_json::from_str(&run(&root, &["fork", "live", "--from-line", "main", "--mount", "all", "--json"], true))?;
    for (name, path) in caches {
        assert!(live["caches"][name].as_str().unwrap().contains("toolchain_changed"), "{live}");
        assert!(!lines.join("live").join(path).join("result").exists());
        for line in [&root, &restored] {
            let metadata = line.join(path).join(".layr-cache-meta.json");
            let before = fs::read(&metadata)?;
            let error = run(line, &["cache", "warm", name], false);
            assert!(error.contains("toolchain_changed") && error.contains("clean"), "{error}");
            assert_eq!(fs::read(line.join(path).join("result"))?, b"A");
            assert_eq!(fs::read(metadata)?, before);
        }
    }

    // An older Layr created this link. Only this line's own backing is writable.
    tool(&bin.join("clang++"), "18.0.0-A")?;
    let backing = layr_cache::cache_native_dir(&repo.project_dir, "main", "graph", "out");
    fs::create_dir_all(backing.parent().unwrap())?;
    fs::rename(root.join("out"), &backing)?;
    std::os::unix::fs::symlink(&backing, root.join("out"))?;
    run(&root, &["cache", "save", "graph"], true);
    assert!(run(&root, &["cache", "warm", "graph"], true).contains("exact"));
    assert_eq!(fs::read_link(root.join("out"))?, backing);
    fs::remove_file(root.join("out"))?;
    std::os::unix::fs::symlink(restored.join("out"), root.join("out"))?;
    for op in ["warm", "save"] {
        assert!(run(&root, &["cache", op, "graph"], false).contains("unsafe cache dir"));
    }
    fs::remove_dir_all(&home)?;
    Ok(())
}

#[test]
fn warming_a_graph_keeps_a_physical_cargo_build_out_of_date() -> Result<()> {
    let home = std::env::temp_dir().join(format!("mixed-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let root = repo.project_dir.join("lines/main");
    let cli = |args: &[&str]| run(&home, &root, args, true);
    fs::write(
        root.join("layr.toml"),
        r#"
[caches.rs]
path = "target"
adapter = "cargo"
[caches.graph]
path = "out"
adapter = "gn"
"#,
    )?;
    fs::write(root.join("Cargo.toml"), "[workspace]\n[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n")?;
    fs::create_dir(root.join("src"))?;
    let source = root.join("src/main.rs");
    let build = || -> Result<Vec<u8>> {
        let out = Command::new("cargo")
            .current_dir(&root)
            .args(["run", "--quiet", "--offline", "--target-dir", "target"])
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .output()?;
        assert!(out.status.success(), "{out:?}");
        Ok(out.stdout)
    };
    fs::write(&source, r#"fn main() { print!("one"); }"#)?;
    assert_eq!(build()?, b"one");
    fs::write(&source, r#"fn main() { print!("two"); }"#)?;
    cli(&["snap", "-m", "edit without rebuilding"]);
    cli(&["cache", "warm", "graph"]);
    let out = root.join("out");
    fs::create_dir_all(&out)?;
    fs::write(out.join("build.ninja"), "build x: phony\n")?;
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    fs::File::create(out.join("x"))?.set_modified(old)?;
    cli(&["cache", "save", "graph"]);
    let result = cli(&["cache", "warm"]);
    assert!(result.contains("exact") && result.contains("preserved"), "{result}");
    assert_eq!(build()?, b"two");
    fs::remove_dir_all(&home)?;
    Ok(())
}

#[test]
fn external_build_belongs_to_the_clean_git_root() -> Result<()> {
    let home = std::env::temp_dir().join(format!("git-build-{}", uuid::Uuid::now_v7()));
    let root = home.join("checkout");
    let sub = root.join("sub");
    fs::create_dir_all(sub.join("out"))?;
    fs::write(root.join("input"), "original")?;
    fs::write(sub.join("layr.toml"), "[caches.graph]\npath='out'\nadapter='gn'\n")?;
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&root)
            .args(["-c", "user.name=Tester", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    fs::write(root.join("layr.toml"), "[caches.graph]\npath='sub/out'\nadapter='gn'\n")?;
    git(&["init", "-q"]);
    git(&["add", "input", "sub/layr.toml", "layr.toml"]);
    git(&["commit", "-qm", "base"]);
    let args = ["cache", "save", "graph", "--workspace", "."];
    assert!(run(&home, &sub, &args, false).contains("Git root"));
    let save = |ok| run(&home, &root, &args, ok);
    // An empty graph needs no history. Saving it records when the build starts.
    assert!(save(true).contains("Saved"));
    fs::write(sub.join("out/result"), "original")?;
    assert!(save(true).contains("Saved"));
    fs::write(root.join("input"), "changed")?;
    assert!(save(false).contains("uncommitted"));
    git(&["add", "input"]);
    assert!(save(false).contains("uncommitted"));
    git(&["commit", "-qm", "edit"]);
    // The graph was built before the edit, so it is published for the new commit only with the
    // edited input, at the time it was written.
    assert!(save(true).contains("Saved"));
    let owed = layr_cache::CacheOriginMeta::load(&sub.join("out"))?.and_then(|m| m.obligations).unwrap_or_default();
    assert!(owed.get("input").is_some_and(|s| *s != (0, 0)), "{owed:?}");
    fs::remove_dir_all(home)?;
    Ok(())
}

#[test]
fn moving_a_graph_changes_what_relative_inputs_mean() -> Result<()> {
    let home = std::env::temp_dir().join(format!("move-graph-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let root = repo.project_dir.join("lines/main");
    let cli = |args: &[&str]| run(&home, &root, args, true);
    let declare = |path| fs::write(root.join("layr.toml"), format!("[caches.graph]\npath='{path}'\nadapter='gn'\n"));
    fs::create_dir_all(root.join("sub/out"))?;
    fs::write(root.join("input"), "one")?;
    fs::write(root.join("sub/input"), "two")?;
    declare("sub/out")?;
    cli(&["snap", "-m", "base"]);
    cli(&["cache", "save", "graph"]);
    fs::write(root.join("sub/out/build.ninja"), "rule copy\n  command = cp $in $out\nbuild result: copy ../input\n")?;
    fs::write(root.join("sub/out/result"), "two")?;
    cli(&["cache", "save", "graph"]);
    fs::rename(root.join("sub/out"), home.join("saved"))?;
    declare("out")?;
    cli(&["snap", "-m", "move graph"]);
    let report = cli(&["fork", "relocated", "--mount", "graph", "--json"]);
    assert!(report.contains("cache_path_changed"), "{report}");
    assert!(!root.with_file_name("relocated").join("out/result").exists());
    fs::rename(home.join("saved"), root.join("out"))?;
    assert!(
        run(&home, &root, &["cache", "save", "graph"], false)
            .contains("Skipped cache 'graph': its toolchain, adapter or path changed")
    );
    assert_eq!(fs::read_to_string(root.join("out/result"))?, "two");
    fs::remove_dir_all(home)?;
    Ok(())
}

#[test]
#[cfg(unix)]
fn cache_stats_count_parallel_compiler_processes() -> Result<()> {
    let home = std::env::temp_dir().join(format!("parallel-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let root = repo.project_dir.join("lines/main");
    let wrapper = home.join("layr-cc");
    std::os::unix::fs::symlink(crate::support::layr_bin(), &wrapper)?;
    let compiler = home.join("compiler");
    tool(&compiler, "test")?;
    let mut children = Vec::new();
    for _ in 0..16 {
        children.push(
            Command::new(&wrapper)
                .current_dir(&root)
                .env("LAYR_HOME", &home)
                .env("LAYR_ROOT", home.join("root"))
                .arg(&compiler)
                .arg("--version")
                .stdout(std::process::Stdio::null())
                .spawn()?,
        );
    }
    for mut child in children {
        assert!(child.wait()?.success());
    }
    let stats: Value = serde_json::from_str(&run(&home, &root, &["cache", "stats", "--json"], true))?;
    assert_eq!(stats["action_cache"]["passthroughs"], 16);
    fs::remove_dir_all(home)?;
    Ok(())
}

#[test]
fn a_build_from_a_clock_ahead_cannot_hide_source_edits() -> Result<()> {
    use std::time::{Duration, SystemTime};
    let home = std::env::temp_dir().join(format!("skew-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let root = repo.project_dir.join("lines/main");
    let cli = |args: &[&str]| run(&home, &root, args, true);
    fs::write(root.join("layr.toml"), "[caches.graph]\npath='out'\nadapter='gn'\n")?;
    fs::write(root.join("input"), "original")?;
    cli(&["snap", "-m", "base"]);
    cli(&["cache", "warm", "graph"]);
    fs::create_dir_all(root.join("out"))?;
    fs::write(root.join("out/build.ninja"), "build x: phony\n")?;
    let output = root.join("out/result");
    fs::write(&output, "original")?;
    fs::File::open(&output)?.set_modified(SystemTime::now() + Duration::from_secs(300))?;
    cli(&["cache", "save", "graph"]);
    fs::write(root.join("input"), "modified")?;
    cli(&["snap", "-m", "edit"]);
    for (name, from) in [("saved", &[][..]), ("live", &["--from-line", "main"][..])] {
        let report = cli(&[&["fork", name, "--mount", "graph", "--json"][..], from].concat());
        assert!(report.contains("mtime_unavailable"), "{report}");
        assert!(!root.with_file_name(name).join("out/result").exists());
    }
    assert!(run(&home, &root, &["cache", "warm", "graph"], false).contains("mtime_unavailable"));
    assert_eq!(fs::read_to_string(output)?, "original");
    fs::remove_dir_all(home)?;
    Ok(())
}
