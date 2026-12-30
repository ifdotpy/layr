//! A build entered with -C must be able to walk back up into its own checkout.
// # ci: macos overlayfs
use std::fs;
use std::path::Path;
use std::process::Command;

use crate::support::Host;

fn layr_cmd(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(crate::support::layr_bin());
    cmd.current_dir(cwd).env("LAYR_HOME", home).env("LAYR_ROOT", home.join("root"));
    cmd
}

fn run_layr(home: &Path, cwd: &Path, args: &[&str]) -> String {
    let out = layr_cmd(home, cwd).args(args).output().unwrap();
    assert!(out.status.success(), "{args:?} {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// Give every file and directory under `dir` the time `when`, as if Ninja had built it then.
/// `.ninja_log` records that time too: a restore refuses a record after the log's last write.
fn age_sources(root: &Path, when: std::time::SystemTime) -> anyhow::Result<()> {
    for e in fs::read_dir(root)? {
        let p = e?.path();
        if p.file_name().is_some_and(|n| n == ".git" || n == "out") {
            continue;
        }
        if p.symlink_metadata()?.is_file() {
            fs::File::options().write(true).open(&p)?.set_modified(when)?;
        }
    }
    Ok(())
}

fn age_outputs(dir: &Path, when: std::time::SystemTime) -> anyhow::Result<()> {
    for e in fs::read_dir(dir)? {
        let (e, path) = {
            let e = e?;
            (e.file_type()?, e.path())
        };
        if e.is_dir() {
            age_outputs(&path, when)?;
            fs::File::open(&path)?.set_modified(when)?;
        }
        if !e.is_file() {
            continue;
        }
        if path.ends_with(".ninja_log") {
            let ns = when.duration_since(std::time::UNIX_EPOCH)?.as_nanos().to_string();
            let log: String = fs::read_to_string(&path)?
                .lines()
                .enumerate()
                .map(|(i, line)| {
                    let mut fields: Vec<&str> = line.split('\t').collect();
                    if i > 0 && fields.len() > 2 {
                        fields[2] = &ns;
                    }
                    fields.join("\t") + "\n"
                })
                .collect();
            fs::write(&path, log)?;
        }
        fs::File::options().write(true).open(&path)?.set_modified(when)?;
    }
    Ok(())
}

fn run_ninja(dir: &Path) -> String {
    let out = Command::new("ninja").arg("-C").arg(dir).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn close_after_land_uses_status_ignore_rules() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("close-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    let run = |cwd: &Path, args: &[&str]| run_layr(&home, cwd, args);
    fs::write(main.join("tracked"), "initial")?;
    run(&main, &["snap", "-m", "base"]);
    fs::write(main.join(".gitignore"), "__pycache__/\ntarget/\n.env\ntracked\n")?;
    run(&main, &["snap", "-m", "ignore build files"]);
    let exercise = |kind: &str| -> anyhow::Result<()> {
        for auto in [false, true] {
            let name = format!("{kind}-{auto}");
            run(&main, &["fork", &name]);
            let line = main.with_file_name(&name);
            assert_eq!(repo.get_line(&name)?.unwrap().mount_kind, kind);
            fs::write(line.join("tracked"), &name)?;
            run(&line, &["snap", "-m", "edit"]);
            for rel in ["__pycache__/generated.pyc", "target/debug/app", ".env"] {
                let file = line.join(rel);
                fs::create_dir_all(file.parent().unwrap())?;
                fs::write(file, "ignored")?;
            }
            if auto {
                run(&main, &["land", &name, "--close"]);
            } else {
                run(&line, &["land"]);
                assert!(run(&line, &["status"]).contains("Working copy clean"));
                fs::write(line.join("tracked"), "edited again")?;
                assert!(!layr_cmd(&home, &main).args(["close", &name]).status()?.success());
                fs::write(line.join("tracked"), &name)?;
                run(&main, &["close", &name]);
            }
            assert!(repo.get_line(&name)?.is_none() && !line.exists());
            assert_eq!(fs::read_to_string(main.join("tracked"))?, name);
        }
        Ok(())
    };
    exercise("native")?;
    if cfg!(target_os = "linux") && Path::new("/dev/fuse").exists() {
        let _host = Host::start(layr_cmd(&home, &main), &home)?;
        exercise("fuse")?;
    }
    crate::support::wait_for_trash_reapers(&home);
    fs::remove_dir_all(&home)?;
    Ok(())
}

#[test]
fn all_restored_graphs_share_one_source_clock() -> anyhow::Result<()> {
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping relative build test: ninja unavailable");
        return Ok(());
    }
    let home = std::env::temp_dir().join(format!("multi-cache-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    let command = || layr_cmd(&home, &main);
    let run = |args: &[&str]| run_layr(&home, &main, args);
    fs::write(
        main.join("layr.toml"),
        r#"
[caches.a]
path = "out/one"
adapter = "gn"
[caches.b]
path = "out/two"
adapter = "gn"
"#,
    )?;
    fs::write(main.join("extra"), "base")?;
    fs::write(main.join("replacement"), "new")?;
    let build = |line: &Path, dir: &str| run_ninja(&line.join("out").join(dir));
    for (name, value) in [("a", "one"), ("b", "two")] {
        fs::write(main.join("input"), value)?;
        let old = (name == "a").then(|| std::time::SystemTime::now() - std::time::Duration::from_secs(60));
        if let Some(t) = old {
            age_sources(&main, t - std::time::Duration::from_secs(1))?;
        }
        run(&["snap", "-m", value]);
        run(&["cache", "warm", name]);
        let cache = main.join("out").join(value);
        fs::create_dir_all(&cache)?;
        fs::write(
            cache.join("build.ninja"),
            r#"rule copy
  command = cp $in $out
build result: copy ../../input
build extra: copy ../../extra
"#,
        )?;
        build(&main, value);
        if let Some(t) = old {
            // Force distinct baselines even when both snapshots are saved
            // in the same second. The unchanged edge must remain clean.
            fs::File::open(cache.join("extra"))?.set_modified(t)?;
        }
        run(&["cache", "save", name]);
    }
    let retarget = |kind: &str| -> anyhow::Result<()> {
        // Ninja stats the target. Bumping a tracked in-workspace target keeps
        // warm caches valid and forces Ninja to rebuild; external and directory
        // links still fail closed as `mtime_unavailable`.
        fs::rename(main.join("input"), main.join("original"))?;
        std::os::unix::fs::symlink("original", main.join("input"))?;
        run(&["snap", "-m", "use a link"]);
        build(&main, "two");
        run(&["cache", "save", "b"]);
        for case in ["live", "snapshot", "committed"] {
            let parent = format!("{kind}-parent-{case}");
            let child = format!("{kind}-link-{case}");
            let dir = main.with_file_name(&parent);
            run(&["fork", &parent, "--mount", "b"]);
            assert_eq!(repo.get_line(&parent)?.unwrap().mount_kind, kind);
            fs::remove_file(dir.join("input"))?;
            std::os::unix::fs::symlink("extra", dir.join("input"))?;
            if case == "snapshot" {
                fs::remove_dir_all(dir.join("out/two"))?;
            } else if case == "committed" {
                let output = command().current_dir(&dir).args(["snap", "-m", "redirect"]).output()?;
                assert!(output.status.success(), "{output:?}");
            }
            let mount_sel = if case == "committed" { "all" } else { "b" };
            let report = run(&["fork", &child, "--from-line", &parent, "--mount", mount_sel]);
            assert!(!report.contains("mtime_unavailable"), "{report}");
            let child_dir = main.with_file_name(&child);
            assert!(child_dir.join("out/two/result").exists(), "{report}");
            assert!(
                child_dir.join("extra").metadata()?.modified()? > child_dir.join("out/two/result").metadata()?.modified()?,
                "target 'extra' must stay newer than cached outputs after finish()"
            );
            build(&child_dir, "two");
            assert_eq!(fs::read_to_string(child_dir.join("out/two/result"))?, "base");
            assert!(build(&child_dir, "two").contains("no work to do"));
            if case == "committed" {
                build(&child_dir, "one");
                assert_eq!(fs::read_to_string(child_dir.join("out/one/result"))?, "base");
            }
        }
        fs::remove_file(main.join("input"))?;
        std::os::unix::fs::symlink("extra", main.join("input"))?;
        let warm = command().args(["cache", "warm", "b"]).output()?;
        assert!(warm.status.success(), "{warm:?}");
        build(&main, "two");
        assert_eq!(fs::read_to_string(main.join("out/two/result"))?, "base");
        run(&["snap", "-m", "redirect input"]);
        let name = format!("{kind}-link");
        let text = run(&["fork", &name, "--mount", "b"]);
        let line = repo.project_dir.join("lines").join(&name);
        assert!(!text.contains("mtime_unavailable"), "{text}");
        assert!(line.join("out/two/result").exists());
        assert_eq!(fs::read_link(line.join("input"))?, Path::new("extra"));
        build(&line, "two");
        assert_eq!(fs::read_to_string(line.join("out/two/result"))?, "base");

        // External and directory targets must still fail closed.
        let outside = home.join(format!("{kind}-outside-input"));
        fs::write(&outside, "outside")?;
        fs::create_dir_all(main.join("link_dir"))?;
        for (tag, target) in [("ext", outside.as_path()), ("dir", Path::new("link_dir"))] {
            fs::remove_file(main.join("input"))?;
            std::os::unix::fs::symlink(target, main.join("input"))?;
            let blocked = command().args(["cache", "warm", "b"]).output()?;
            assert!(
                !blocked.status.success() && String::from_utf8_lossy(&blocked.stderr).contains("mtime_unavailable"),
                "{tag}: {blocked:?}"
            );
        }
        let _ = fs::remove_dir(main.join("link_dir"));
        fs::remove_file(main.join("input"))?;
        fs::rename(main.join("original"), main.join("input"))?;
        run(&["snap", "-m", "restore input"]);
        Ok(())
    };
    let exercise = |kind: &str| -> anyhow::Result<()> {
        for selection in ["all", "a", "b"] {
            let name = format!("{kind}-{selection}");
            let report = run(&["fork", &name, "--mount", selection, "--json"]);
            let line = repo.project_dir.join("lines").join(&name);
            assert_eq!(repo.get_line(&name)?.unwrap().mount_kind, kind);
            assert_eq!(line.join("out/one").exists(), selection != "b");
            assert_eq!(line.join("out/two").exists(), selection != "a");
            if selection != "a" {
                assert!(report.contains("exact"), "{report}");
            }
            if selection == "a" {
                // A later restore must not hide a rebuild already pending in
                // the live graph, either in a copy or in the original line (native and FUSE alike).
                let mixed = format!("{kind}-mixed");
                run(&["fork", &mixed, "--from-line", &name, "--mount", "b"]);
                let child = repo.project_dir.join("lines").join(&mixed);
                assert!(child.join("out/two/result").exists());
                build(&child, "one");
                assert_eq!(fs::read_to_string(child.join("out/one/result"))?, "two");
                let warm = command().current_dir(&line).args(["cache", "warm", "b"]).output()?;
                assert!(warm.status.success(), "{warm:?}");
            }
            if selection != "b" {
                assert!(report.contains("ancestor"), "{report}");
                let log = build(&line, "one");
                assert_eq!(fs::read_to_string(line.join("out/one/result"))?, "two", "{report} {log}");
                assert!(!log.contains("../../extra"), "{log}");
            }
            if selection == "b" {
                assert!(build(&line, "two").contains("no work to do"));
                #[cfg(unix)]
                {
                    // This line's sources predate the outputs. The first
                    // restore must still invalidate its inputs if b fails.
                    let external = home.join(format!("{kind}-external"));
                    fs::create_dir(&external)?;
                    fs::remove_dir_all(line.join("out/two"))?;
                    std::os::unix::fs::symlink(&external, line.join("out/two"))?;
                    let failed = command().current_dir(&line).args(["cache", "warm"]).output()?;
                    assert!(!failed.status.success(), "{failed:?}");
                    assert!(line.join("out/two").is_symlink());
                    assert!(fs::read_dir(external)?.next().is_none());
                    build(&line, "one");
                    assert_eq!(fs::read_to_string(line.join("out/one/result"))?, "two");
                }
            }
        }
        // A rename keeps the old timestamp from the warm checkout. Both
        // live and committed replacements (including read-only 0444 sources)
        // must invalidate the copied build.
        for stage in ["dirty", "committed"] {
            let parent = format!("{kind}-move-{stage}");
            let child = format!("{parent}-copy");
            run(&["fork", &parent, "--mount", "b"]);
            let dir = main.with_file_name(&parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(dir.join("replacement"), fs::Permissions::from_mode(0o444))?;
            }
            fs::rename(dir.join("replacement"), dir.join("input"))?;
            if stage == "committed" {
                let out = command().current_dir(&dir).args(["snap", "-m", "replace"]).output()?;
                assert!(out.status.success(), "{out:?}");
            }
            let report = run(&["fork", &child, "--from-line", &parent, "--mount", "b"]);
            assert!(report.contains("preserved"), "{report}");
            let copy = main.with_file_name(&child);
            let log = build(&copy, "two");
            assert_eq!(fs::read_to_string(copy.join("out/two/result"))?, "new", "{log}");
            assert_eq!(fs::read_to_string(copy.join("out/two/extra"))?, "base");
            assert!(build(&copy, "two").contains("no work to do"));
        }
        let check = "ninja -C out/one && cmp input out/one/result && cmp extra out/one/extra";
        run(&["run", "--", "sh", "-c", check]);
        fs::write(main.join("extra"), "work")?;
        run(&["run", "--work", "--", "sh", "-c", check]);
        fs::write(main.join("extra"), "base")?;
        Ok(())
    };
    exercise("native")?;
    if cfg!(target_os = "linux") && Path::new("/dev/fuse").exists() {
        let host = Host::start(command(), &home)?;
        exercise("fuse")?;
        // A protected lower input cannot take the timestamp required by a.
        // An exact hit (b) and a policy on an unrelated path still work.
        let guarded = repo.project_dir.join("lines/guarded");
        let manual = repo.project_dir.join("lines/manual");
        let allowed = repo.project_dir.join("lines/allowed");
        let blocked = run(&["fork", "guarded", "--mount", "a", "--deny-write", "input"]);
        assert!(blocked.contains("cold: mtime_unavailable") && blocked.contains("Rebuild required"), "{blocked}");
        run(&["fork", "manual", "--mount", "b", "--deny-write", "input"]);
        assert!(build(&manual, "two").contains("no work to do"));
        fs::rename(manual.join("out/two"), manual.join("out/one"))?;
        fs::write(manual.join("out/one/sentinel"), "local")?;
        let warm = command().current_dir(&manual).args(["cache", "warm", "a"]).output()?;
        assert!(!warm.status.success() && String::from_utf8_lossy(&warm.stderr).contains("mtime_unavailable"), "{warm:?}");
        run(&["fork", "allowed", "--mount", "a", "--deny-write", "extra"]);
        let verify = || -> anyhow::Result<()> {
            for path in [&guarded, &manual] {
                assert!(fs::write(path.join("input"), "overwrite").is_err());
                assert_eq!(fs::read_to_string(path.join("input"))?, "two");
            }
            assert!(!guarded.join("out/one/result").exists());
            assert_eq!(fs::read_to_string(manual.join("out/one/sentinel"))?, "local");
            assert_eq!(fs::read_to_string(manual.join("out/one/result"))?, "two");
            assert!(fs::write(allowed.join("extra"), "overwrite").is_err());
            assert!(allowed.join("input").metadata()?.modified()? > allowed.join("out/one/result").metadata()?.modified()?);
            Ok(())
        };
        verify()?;
        drop(host);
        let _restarted = Host::start(command(), &home)?;
        verify()?;
        build(&allowed, "one");
        assert_eq!(fs::read_to_string(allowed.join("out/one/result"))?, "two");
    }
    retarget("native")?;
    if cfg!(target_os = "linux") && Path::new("/dev/fuse").exists() {
        let _host = Host::start(command(), &home)?;
        retarget("fuse")?;
    }
    fs::remove_dir_all(&home)?;
    Ok(())
}

#[test]
fn relative_build_graph_survives_restore_and_fork() -> anyhow::Result<()> {
    for tool in ["ninja", "clang++"] {
        if !Command::new(tool).arg("--version").output().is_ok_and(|o| o.status.success()) {
            eprintln!("skipping relative build test: {tool} unavailable");
            return Ok(());
        }
    }
    let temp = std::env::temp_dir().join(format!("workspace-cache-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&temp)?;
    let home = temp.join("alias");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&temp, &home)?;
    let repo = layr_core::Repo::init(&home, "demo")?;
    let line = |name: &str| repo.project_dir.join("lines").join(name);
    let command = |name: &str| layr_cmd(&home, &line(name));
    let run = |name: &str, args: &[&str], success| {
        let out = command(name).args(args).output().unwrap();
        assert_eq!(out.status.success(), success, "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let build = |name: &str, warm| {
        let out = Command::new("ninja").args(["-C", "out/Default", "-d", "explain"]).current_dir(line(name)).output().unwrap();
        assert!(out.status.success(), "{name}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).contains("no work to do"), warm, "{name}: {out:?}");
    };
    let base = "int value() { return 1; }\n";
    let edit = "int value() { return 2; }\n";
    fs::write(line("main/b.cc"), base)?;
    fs::write(line("main/.gitignore"), "ignored.tmp\n")?;
    fs::write(
        line("main/layr.toml"),
        r#"
[caches.objects]
path = "out/Default"
adapter = "gn"
[checks.compile]
command = "ninja -C out/Default"
[checks.verify]
command = "test -f ready"
"#,
    )?;
    run("main", &["snap", "-m", "base"], true);
    run("main", &["cache", "warm", "objects"], true);
    fs::create_dir_all(line("main/out/Default"))?;
    fs::write(
        line("main/out/Default/build.ninja"),
        r#"rule cxx
  command = clang++ -MMD -MF $out.d -c $in -o $out
  depfile = $out.d
  deps = gcc
build test.o: cxx ../../b.cc
"#,
    )?;
    build("main", false);
    run("main", &["cache", "save", "objects"], true);
    run("main", &["fork", "other", "--mount", "unrelated"], true);
    let other = line("other/out/Default");
    assert!(!other.exists());
    fs::create_dir_all(&other)?;
    fs::write(other.join("local"), "unsaved")?;
    let preserved = run("other", &["cache", "warm", "objects"], true);
    assert!(preserved.contains("unverified_toolchain"), "{preserved}");
    assert_eq!(fs::read_to_string(other.join("local"))?, "unsaved");
    #[cfg(unix)]
    {
        fs::rename(&other, home.join("outside"))?;
        std::os::unix::fs::symlink(home.join("outside"), &other)?;
        run("other", &["cache", "warm", "objects"], false);
        assert!(other.is_symlink() && !other.join("build.ninja").exists());
    }
    let exercise = |kind: &str| -> anyhow::Result<()> {
        let live = format!("{kind}-live");
        let report = run("main", &["fork", kind, "--mount", "objects", "--json"], true);
        assert!(report.contains("exact"), "{report}");
        assert!(line(kind).join("out/Default").symlink_metadata()?.is_dir());
        build(kind, true);
        run(kind, &["fork", &live, "--from-line", kind, "--mount", "objects"], true);
        build(&live, true);
        fs::write(line(&live).join("b.cc"), edit)?;
        build(&live, false);
        build(&live, true);
        // Publishing a dirty build as HEAD would let a clean fork accept
        // the wrong object without invoking the compiler.
        let rejected = command(&live).args(["cache", "save", "objects"]).output()?;
        assert!(!rejected.status.success() && String::from_utf8_lossy(&rejected.stderr).contains("snap"), "{rejected:?}");
        let verified = format!("{kind}-verified");
        run("main", &["fork", &verified, "--mount", "objects"], true);
        build(&verified, true);
        let object = |name| fs::read(line(name).join("out/Default/test.o"));
        assert_ne!(object(&live)?, object(&verified)?);
        assert_eq!(object(kind)?, object(&verified)?);
        build(kind, true);
        let command = ["--", "ninja", "-C", "out/Default"];
        for flags in [&["run"][..], &["run", "--work"]] {
            let result = run("main", &[flags, &command].concat(), true);
            assert!(result.contains("no work to do"), "{result}");
        }
        fs::write(line(kind).join("b.cc"), edit)?;
        let result = run(kind, &[&["run", "--work"][..], &command].concat(), true);
        assert!(result.contains("clang++"), "{result}");
        build(kind, false);
        build(kind, true);
        Ok(())
    };
    exercise("native")?;
    run("native", &["snap", "-m", "edit"], true);
    if cfg!(target_os = "linux") && Path::new("/dev/fuse").exists() {
        let _host = Host::start(command("main"), &home)?;
        assert!(run("main", &["host", "status"], true).contains("linux-fuse3"));
        exercise("fuse")?;
        assert_eq!(repo.get_line("fuse")?.unwrap().mount_kind, "fuse");
        run("main", &["close", "fuse"], false);
        run("main", &["fork", "clean", "--mount", "objects"], true);
        run("main", &["close", "clean"], true);
        run("main", &["fork", "older", "--from", "native", "--mount", "objects"], true);
        build("older", false);
        build("older", true);
        let source = line("older/b.cc");
        fs::remove_file(&source)?;
        run("main", &["close", "older"], false);
        fs::write(&source, edit)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&source, fs::Permissions::from_mode(0o755))?;
            run("main", &["close", "older"], false);
            fs::set_permissions(&source, fs::Permissions::from_mode(0o644))?;
        }
        fs::write(line("older/ignored.tmp"), "generated")?;
        fs::write(line("older/unsaved"), "local")?;
        run("main", &["close", "older"], false);
        fs::remove_file(line("older/unsaved"))?;
        run("main", &["close", "older"], true);
        let report = run("main", &["fork", "inspect", "--read-only", "--mount", "objects"], true);
        assert!(report.contains("read_only"), "{report}");
        assert!(!line("inspect/out/Default").exists());
        assert!(fs::write(line("inspect/b.cc"), edit).is_err());
    }

    // A failed gate publishes nothing. A passed gate that restored an ancestor graph publishes it
    // for the landed commit with the inputs changed since, which the next restore replays: the
    // graph its check built is warm there.
    repo.protect_ref("refs/heads/main", vec!["compile".into(), "verify".into()], false)?;
    let inherited = run("main", &["fork", "inherited", "--from", "native", "--mount", "objects"], true);
    assert!(inherited.contains("ancestor"), "{inherited}");
    build("inherited", false);
    build("inherited", true);
    run("native", &["land"], false);
    assert_eq!(layr_cache::CacheManager::stats(&repo)?.cache_entry_count, 1);
    fs::write(line("native/ready"), "ok")?;
    run("native", &["snap", "-m", "ready"], true);
    run("native", &["land"], true);
    assert_eq!(layr_cache::CacheManager::stats(&repo)?.cache_entry_count, 2);
    let landed = run("main", &["fork", "landed", "--mount", "objects", "--json"], true);
    assert!(landed.contains("exact"), "{landed}");
    build("landed", true);
    for subdir in ["runs", "caches", "vfs-state", "git"] {
        if let Ok(mut dirs) = fs::read_dir(repo.project_dir.join(subdir)) {
            assert!(!dirs.any(|e| e.unwrap().file_name().to_string_lossy().starts_with("run-")));
        }
    }
    fs::remove_dir_all(&temp)?;
    Ok(())
}

#[test]
fn siso_relocates_its_own_state_in_the_final_directory() -> anyhow::Result<()> {
    if !Command::new("siso").args(["fs", "relocate", "-h"]).output().is_ok_and(|o| {
        String::from_utf8_lossy(&o.stderr).contains("-from") || String::from_utf8_lossy(&o.stdout).contains("-from")
    }) {
        eprintln!("skipping Siso test, siso fs relocate unavailable");
        return Ok(());
    }
    let home = std::env::temp_dir().join(format!("siso-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let root = repo.project_dir.join("lines/main");
    fs::create_dir_all(root.join("build/config/siso"))?;
    fs::write(
        root.join("build/config/siso/main.star"),
        r#"load("@builtin//struct.star", "module")
def init(ctx):
    return module("config", step_config = "{}", filegroups = {}, handlers = {})
"#,
    )?;
    fs::write(root.join("input"), "original")?;
    fs::write(root.join("layr.toml"), "[caches.graph]\npath='out'\nadapter='siso'\n")?;
    let command = || layr_cmd(&home, &root);
    let cli = |args: &[&str]| run_layr(&home, &root, args);
    cli(&["snap", "-m", "base"]);
    cli(&["cache", "warm", "graph"]);
    fs::create_dir_all(root.join("out/Default"))?;
    fs::write(root.join("out/Default/build.ninja"), "rule cp\n  command = cp $in $out\nbuild copy: cp ../../input\n")?;
    let build = |ws: &Path, warm| {
        let out = Command::new("siso").current_dir(ws).args(["ninja", "-C", "out/Default", "copy"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = [out.stdout, out.stderr].concat();
        assert_eq!(String::from_utf8_lossy(&text).contains("no work to do"), warm, "{}", String::from_utf8_lossy(&text));
    };
    build(&root, false);
    build(&root, true);
    cli(&["cache", "save", "graph"]);
    let state = root.join("out/Default/.siso_fs_state");
    let original = fs::read(&state)?;
    let exercise = |kind: &str| -> anyhow::Result<()> {
        let report = cli(&["fork", kind, "--mount", "graph", "--json"]);
        assert!(report.contains("exact"), "{report}");
        assert_eq!(repo.get_line(kind)?.unwrap().mount_kind, kind);
        let child = root.with_file_name(kind);
        build(&child, true);
        fs::write(child.join("input"), "modified")?;
        build(&child, false);
        assert_eq!(fs::read(child.join("out/Default/copy"))?, b"modified");
        assert_eq!(fs::read(&state)?, original);
        Ok(())
    };
    exercise("native")?;
    if cfg!(target_os = "linux") && Path::new("/dev/fuse").exists() {
        let _host = Host::start(command(), &home)?;
        exercise("fuse")?;
    }
    fs::remove_dir_all(home)?;
    Ok(())
}

#[test]
fn close_from_inside_cwd_recovers_offline_and_retires_cache_fast() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("close-root-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    fs::write(main.join(".gitignore"), "*.ign\ntarget/\n")?;
    fs::write(main.join("layr.toml"), "[caches.target]\npath = \"target\"\n")?;
    fs::write(main.join("src.txt"), "base\n")?;
    let command = || layr_cmd(&home, &main);
    let run = |dir: &Path, args: &[&str]| run_layr(&home, dir, args);
    run(&main, &["snap", "-m", "base"]);

    if cfg!(target_os = "linux") && Path::new("/dev/fuse").exists() {
        let mut host = Host::start(command(), &home)?;

        // 1. Land + close from INSIDE the live FUSE line CWD while another process holds CWD too.
        run(&main, &["fork", "topic"]);
        let topic = repo.project_dir.join("lines/topic");
        assert_eq!(repo.get_line("topic")?.unwrap().mount_kind, "fuse");
        fs::write(topic.join("src.txt"), "updated\n")?;
        fs::write(topic.join("scratch.ign"), "ignored\n")?;
        run(&topic, &["snap", "-m", "topic edit"]);
        let mut holder = Command::new("sleep").arg("30").current_dir(&topic).spawn()?;
        run(&topic, &["land", "--close"]);
        assert!(holder.try_wait()?.is_none(), "land --close must return without blocking on CWD holder");
        assert!(repo.get_line("topic")?.is_none());
        let _ = holder.kill();
        let _ = holder.wait();

        // 2a. Clean offline FUSE line with non-ManagedLink journal ops auto-recovers and closes without --force.
        run(&main, &["fork", "offline-clean"]);
        let off = repo.project_dir.join("lines/offline-clean");
        fs::write(off.join("temp.ign"), "ignored-op\n")?;
        let host_json: serde_json::Value = serde_json::from_slice(&fs::read(home.join("host.json"))?)?;
        let addr = host_json["control_addr"].as_str().unwrap();
        let resp = layr_net::LocalLoopbackClient::new(std::time::Duration::from_secs(2), std::time::Duration::from_secs(10))?
            .post_json(addr, "/_host/unmount", &serde_json::json!({ "project": "demo", "line_name": "offline-clean" }))?;
        assert!(resp.status().is_success());
        assert!(repo.vfs_offline(&repo.get_line("offline-clean")?.unwrap()));
        run(&main, &["close", "offline-clean"]);
        assert!(repo.get_line("offline-clean")?.is_none());

        // 2b. Dirty offline FUSE line auto-recovers, refuses close without --force, and preserves the edit.
        run(&main, &["fork", "offline-dirty"]);
        let off_dirty = repo.project_dir.join("lines/offline-dirty");
        fs::write(off_dirty.join("keep.txt"), "unsaved-work\n")?;
        let resp = layr_net::LocalLoopbackClient::new(std::time::Duration::from_secs(2), std::time::Duration::from_secs(10))?
            .post_json(addr, "/_host/unmount", &serde_json::json!({ "project": "demo", "line_name": "offline-dirty" }))?;
        assert!(resp.status().is_success());
        let refused = command().current_dir(&main).args(["close", "offline-dirty"]).output()?;
        assert!(!refused.status.success(), "dirty offline line must refuse close without --force");
        assert_eq!(fs::read_to_string(off_dirty.join("keep.txt"))?, "unsaved-work\n");
        run(&main, &["close", "--force", "offline-dirty"]);

        // 3. Production line creation stamps `.layr-owner` automatically and retires caches/<line> to
        // `.layr-trash/` in O(1), while unrelated files and matching regular files in `.layr-trash/` survive.
        let trash_dir = repo.project_dir.join(".layr-trash");
        fs::create_dir_all(&trash_dir)?;
        fs::write(trash_dir.join("unrelated.keep"), b"preserve")?;
        fs::write(trash_dir.join("0123456789abcdef0123456789abcdef-cache"), b"not-a-dir")?;
        run(&main, &["fork", "fast-close"]);
        assert!(repo.project_dir.join("caches/fast-close/.layr-owner").is_file());
        let cache_dir = repo.project_dir.join("caches/fast-close/target/sub");
        fs::create_dir_all(&cache_dir)?;
        for i in 0..50 {
            fs::write(cache_dir.join(format!("obj-{i}.o")), b"data")?;
        }
        run(&main, &["close", "--force", "fast-close"]);
        assert!(!repo.project_dir.join("caches/fast-close").exists());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let expected_kept =
            vec![std::ffi::OsString::from("0123456789abcdef0123456789abcdef-cache"), std::ffi::OsString::from("unrelated.keep")];
        while std::time::Instant::now() < deadline {
            let mut names: Vec<_> = fs::read_dir(&trash_dir)?.flatten().map(|e| e.file_name()).collect();
            names.sort();
            if names == expected_kept {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let mut remaining: Vec<_> = fs::read_dir(&trash_dir)?.flatten().map(|e| e.file_name()).collect();
        remaining.sort();
        assert_eq!(remaining, expected_kept);
        for name in expected_kept {
            fs::remove_file(trash_dir.join(name))?;
        }

        // 4. Crashed host (`SIGKILL`) with a busy CWD inside the disconnected mount still recovers cleanly.
        run(&main, &["fork", "crash-busy"]);
        let crash_dir = repo.project_dir.join("lines/crash-busy");
        fs::write(crash_dir.join("temp.ign"), "ignored-before-crash\n")?;
        let mut crash_holder = Command::new("sleep").arg("30").current_dir(&crash_dir).spawn()?;
        host.kill_and_disarm();
        let _ = fs::remove_file(home.join("host.json"));
        let _host2 = Host::start(command(), &home)?;
        run(&main, &["close", "crash-busy"]);
        assert!(repo.get_line("crash-busy")?.is_none());
        let _ = crash_holder.kill();
        let _ = crash_holder.wait();
    }

    fs::remove_dir_all(home)?;
    Ok(())
}

#[test]
fn close_cache_owner_and_trash_safety_invariants() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("close-safety-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    fs::write(main.join(".gitignore"), "target/\n")?;
    fs::write(main.join("layr.toml"), "[caches.target]\npath = \"target\"\n")?;
    fs::write(main.join("src.txt"), "base\n")?;
    let run = |dir: &Path, args: &[&str]| run_layr(&home, dir, args);
    run(&main, &["snap", "-m", "base"]);

    // 1. Daemonless close retires in O(1) to `.layr-trash` and spawns a detached trash sweeper.
    run(&main, &["fork", "daemonless-close"]);
    let dcache = repo.project_dir.join("caches/daemonless-close/target");
    fs::create_dir_all(&dcache)?;
    fs::write(dcache.join("a.o"), b"data")?;
    run(&main, &["close", "--force", "daemonless-close"]);
    assert!(!repo.project_dir.join("caches/daemonless-close").exists());
    let trash_dir = repo.project_dir.join(".layr-trash");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        if trash_dir.read_dir().map(|mut it| it.next().is_none()).unwrap_or(true) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(trash_dir.read_dir().map(|mut it| it.next().is_none()).unwrap_or(true));

    // 2. Legacy project DB at `.layr-trash/meta.sqlite` blocks sweeping completely.
    fs::create_dir_all(&trash_dir)?;
    fs::copy(repo.project_dir.join("meta.sqlite"), trash_dir.join("meta.sqlite"))?;
    let fake_entry = trash_dir.join("0123456789abcdef0123456789abcdef-cache");
    fs::create_dir_all(&fake_entry)?;
    assert_eq!(layr_core::Repo::sweep_all_projects_trash(&home, None, None), 0);
    assert!(fake_entry.is_dir() && trash_dir.join("meta.sqlite").is_file());

    // 3. A non-project directory (even reachable via `projects/` symlink) is never swept.
    let outside = home.join("outside-app");
    let outside_entry = outside.join(".layr-trash/0123456789abcdef0123456789abcdef-cache");
    fs::create_dir_all(&outside_entry)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, home.join("projects/not-a-project"))?;
    assert_eq!(layr_core::Repo::sweep_all_projects_trash(&home, None, None), 0);
    assert!(outside_entry.is_dir());

    // 4. Explicit `layr cache warm` on a legacy unmarked line never stamps `.layr-owner`, symlinked
    // `.layr-owner` is never overwritten, and malformed project `layr.toml` falls back to deep scan.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        repo.line_new("legacy-parent", None, None)?;
        let legacy_child = repo.line_fork("legacy-parent", "legacy-child")?;
        let pcache = repo.project_dir.join("caches/legacy-parent/target");
        fs::create_dir_all(&pcache)?;
        fs::write(pcache.join("shared.o"), b"shared")?;
        let deep = Path::new(&legacy_child.path).join("target/a/b/c/nested");
        fs::create_dir_all(&deep)?;
        symlink(&pcache, deep.join("link"))?;
        run(&repo.project_dir.join("lines/legacy-parent"), &["cache", "warm", "target"]);
        assert!(!repo.project_dir.join("caches/legacy-parent/.layr-owner").exists());
        run(&main, &["close", "--force", "legacy-parent"]);
        assert!(pcache.join("shared.o").is_file(), "legacy warm must not break deep child symlink");

        let victim = home.join("victim.txt");
        fs::write(&victim, "untouched")?;
        let cdir = repo.project_dir.join("caches/legacy-child");
        fs::create_dir_all(&cdir)?;
        symlink(&victim, cdir.join(".layr-owner"))?;
        repo.mark_line_cache_owner(&repo.get_line("legacy-child")?.unwrap());
        assert_eq!(fs::read_to_string(&victim)?, "untouched");

        run(&main, &["fork", "stamped-parent"]);
        let sp = repo.project_dir.join("caches/stamped-parent/target");
        fs::create_dir_all(&sp)?;
        fs::write(sp.join("keep.o"), b"keep")?;
        assert!(repo.project_dir.join("caches/stamped-parent/.layr-owner").is_file());
        let deep2 = Path::new(&legacy_child.path).join("other/x/y/z");
        fs::create_dir_all(&deep2)?;
        symlink(&sp, deep2.join("deep-link"))?;
        fs::write(repo.project_dir.join("layr.toml"), "[[[ malformed toml")?;
        run(&main, &["close", "--force", "stamped-parent"]);
        assert!(sp.join("keep.o").is_file(), "malformed project layr.toml must fall back to deep scan");
        fs::remove_file(repo.project_dir.join("layr.toml"))?;
    }

    // 5. Deferred deletion preserves nested legacy `checkpoints/<sid>/child/meta.sqlite` in place,
    // and nested Layr DBs inside `.layr-cache/.git/team/` are caught on non-forced close.
    let ck_line = repo.line_new("ck-deferred", None, None)?;
    let ck_child = repo.project_dir.join("checkpoints").join(ck_line.storage_key()).join("child");
    fs::create_dir_all(&ck_child)?;
    fs::copy(repo.project_dir.join("meta.sqlite"), ck_child.join("meta.sqlite"))?;
    repo.line_delete("ck-deferred", false)?;
    assert!(ck_child.join("meta.sqlite").is_file(), "deferred close must not relocate nested checkpoint DB");

    let db_in_git = repo.line_new("db-in-git", None, None)?;
    let hidden_db = Path::new(&db_in_git.path).join(".layr-cache/.git/team");
    fs::create_dir_all(&hidden_db)?;
    fs::copy(repo.project_dir.join("meta.sqlite"), hidden_db.join("meta.sqlite"))?;
    assert!(repo.line_delete("db-in-git", false).is_err(), "nested DB inside .git must block close");
    repo.line_delete("db-in-git", true)?;

    fs::remove_dir_all(home)?;
    Ok(())
}

/// Saves Ninja graph `a` (`out/one`) at commit `first` and graph `b` (`out/two`) at commit
/// `second`. Each copies `input`, and their outputs are `older_age` and `newer_age` seconds old.
fn save_two_graphs(home: &Path, main: &Path, older_age: u64, newer_age: u64) -> anyhow::Result<()> {
    fs::write(
        main.join("layr.toml"),
        "[caches.a]\npath = \"out/one\"\nadapter = \"gn\"\n[caches.b]\npath = \"out/two\"\nadapter = \"gn\"\n",
    )?;
    fs::write(main.join("extra"), "base")?;
    for (name, dir, value, age) in [("a", "one", "first", older_age), ("b", "two", "second", newer_age)] {
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
        fs::write(main.join("input"), value)?;
        age_sources(main, when - std::time::Duration::from_secs(1))?;
        run_layr(home, main, &["snap", "-m", value]);
        run_layr(home, main, &["cache", "warm", name]);
        let cache = main.join("out").join(dir);
        fs::create_dir_all(&cache)?;
        fs::write(
            cache.join("build.ninja"),
            "rule copy\n  command = cp $in $out\nbuild result: copy ../../input\nbuild extra: copy ../../extra\n",
        )?;
        run_ninja(&cache);
        // Give the saved outputs a known baseline, as if built `age` secs ago.
        age_outputs(&cache, when)?;
        run_layr(home, main, &["cache", "save", name]);
    }
    Ok(())
}

/// Two caches restored from two commits in one fork. A source that changed since one
/// cache's commit but not since the other's must look clean to the second graph and
/// changed to the first, when both baselines allow one timestamp for it.
#[test]
fn each_restored_graph_sees_its_own_unchanged_sources() -> anyhow::Result<()> {
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: ninja unavailable");
        return Ok(());
    }
    // `older` is the cache whose commit is older; `age` is how old its outputs are.
    for (older_age, newer_age) in [(300u64, 100u64), (100, 300)] {
        let home = std::env::temp_dir().join(format!("per-cache-clock-{}", uuid::Uuid::now_v7()));
        let repo = layr_core::Repo::init(&home, "demo")?;
        let main = repo.project_dir.join("lines/main");
        let build = |line: &Path, dir: &str| run_ninja(&line.join("out").join(dir));
        save_two_graphs(&home, &main, older_age, newer_age)?;
        let report = run_layr(&home, &main, &["fork", "f", "--mount", "all"]);
        assert!(report.contains("Cache 'a': ancestor") && report.contains("Cache 'b': exact"), "{report}");
        let line = repo.project_dir.join("lines/f");
        let two = build(&line, "two");
        if older_age > newer_age {
            // `input` is unchanged since b's commit and newer than a's outputs: b stays fresh.
            assert!(two.contains("no work to do"), "{two}");
        } else {
            // a's outputs are newer than b's: no single time fits, so b rebuilds (fail-closed).
            assert!(!two.contains("no work to do"), "{two}");
        }
        assert_eq!(fs::read_to_string(line.join("out/two/result"))?, "second");
        let one = build(&line, "one");
        assert!(!one.contains("no work to do"), "a must rebuild its changed input: {one}");
        assert_eq!(fs::read_to_string(line.join("out/one/result"))?, "second");
        assert!(build(&line, "one").contains("no work to do"));
        fs::remove_dir_all(&home)?;
    }
    Ok(())
}

/// A fresh FUSE lower gives every source one old time, so the restore skips the source scan.
/// A source bumped for an ancestor graph must still be lowered for an exact graph whose commit
/// has the same file, as on a native line.
#[test]
fn a_fresh_fuse_lower_keeps_an_exact_graph_warm_next_to_an_ancestor() -> anyhow::Result<()> {
    if !(cfg!(target_os = "linux") && Path::new("/dev/fuse").exists())
        || !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success())
    {
        eprintln!("skipping: FUSE or ninja unavailable");
        return Ok(());
    }
    let home = std::env::temp_dir().join(format!("fuse-sparse-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    let build = |line: &Path, dir: &str| run_ninja(&line.join("out").join(dir));
    save_two_graphs(&home, &main, 300, 100)?;
    let host = Host::start(layr_cmd(&home, &main), &home)?;
    let report = run_layr(&home, &main, &["fork", "f", "--mount", "all"]);
    assert_eq!(repo.get_line("f")?.unwrap().mount_kind, "fuse");
    assert!(report.contains("Cache 'a': ancestor") && report.contains("Cache 'b': exact"), "{report}");
    let line = repo.project_dir.join("lines/f");
    // `input` is unchanged since b's commit and newer than a's outputs: b stays fresh.
    let two = build(&line, "two");
    let one = build(&line, "one");
    assert_eq!(fs::read_to_string(line.join("out/one/result"))?, "second");
    drop(host);
    let _ = fs::remove_dir_all(&home);
    assert!(two.contains("no work to do"), "{report}\n{two}");
    assert!(!one.contains("no work to do"), "a must rebuild its changed input: {one}");
    Ok(())
}

/// #486 follow-up: an inherited cache entry with no output files must not keep changed
/// sources at the checkout time. The graph saved at the fork commit must stay fresh, and
/// no unchanged source may be newer than its baseline.
#[test]
fn empty_ancestor_cache_does_not_dirty_an_exact_graph() -> anyhow::Result<()> {
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: ninja unavailable");
        return Ok(());
    }
    let home = std::env::temp_dir().join(format!("empty-ancestor-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    let run = |cwd: &Path, args: &[&str]| run_layr(&home, cwd, args);
    let build = |line: &Path| run_ninja(&line.join("out/two"));
    fs::write(
        main.join("layr.toml"),
        "[caches.a]\npath = \"out/one\"\nadapter = \"cargo\"\n[caches.b]\npath = \"out/two\"\nadapter = \"gn\"\n",
    )?;
    fs::write(main.join("extra"), "base")?;
    fs::write(main.join("input"), "first")?;
    run(&main, &["snap", "-m", "first"]);
    run(&main, &["cache", "warm", "a"]);
    fs::create_dir_all(main.join("out/one"))?;
    run(&main, &["cache", "save", "a"]);

    let baseline = std::time::SystemTime::now() - std::time::Duration::from_secs(100);
    fs::write(main.join("input"), "second")?;
    age_sources(&main, baseline - std::time::Duration::from_secs(1))?;
    run(&main, &["snap", "-m", "second"]);
    run(&main, &["cache", "warm", "b"]);
    let two = main.join("out/two");
    fs::create_dir_all(&two)?;
    fs::write(
        two.join("build.ninja"),
        "rule copy\n  command = cp $in $out\nbuild result: copy ../../input\nbuild extra: copy ../../extra\n",
    )?;
    build(&main);
    age_outputs(&two, baseline)?;
    run(&main, &["cache", "save", "b"]);

    let report = run(&main, &["fork", "f", "--mount", "all"]);
    assert!(report.contains("Cache 'a': ancestor") && report.contains("Cache 'b': exact"), "{report}");
    let line = repo.project_dir.join("lines/f");
    for source in ["input", "extra", "layr.toml"] {
        let time = fs::metadata(line.join(source))?.modified()?;
        assert!(time < baseline, "{source} is newer than the exact entry's baseline");
    }
    let out = build(&line);
    assert!(out.contains("no work to do"), "{out}");
    fs::remove_dir_all(&home)?;
    Ok(())
}

/// An ancestor graph with outputs in folders, and an exact graph. The restore creates the
/// folders and links at fork time, which must not make the ancestor look newer than the exact
/// graph. Sources added after the ancestor commit must be older than the exact outputs.
#[test]
#[cfg(unix)]
fn folders_of_an_ancestor_cache_do_not_dirty_an_exact_graph() -> anyhow::Result<()> {
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: ninja unavailable");
        return Ok(());
    }
    let home = std::env::temp_dir().join(format!("ancestor-folders-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    let run = |cwd: &Path, args: &[&str]| run_layr(&home, cwd, args);
    let build = |line: &Path, out_dir: &str| run_ninja(&line.join(out_dir));
    let rules = |input: &str| format!("rule copy\n  command = cp $in $out\nbuild sub/deep/result: copy ../../{input}\n");
    let t1 = std::time::SystemTime::now() - std::time::Duration::from_secs(300);
    fs::write(
        main.join("layr.toml"),
        "[caches.a]\npath = \"out/one\"\nadapter = \"gn\"\n[caches.b]\npath = \"out/two\"\nadapter = \"gn\"\n",
    )?;
    fs::write(main.join("shared"), "first")?;
    age_sources(&main, t1 - std::time::Duration::from_secs(1))?;
    run(&main, &["snap", "-m", "first"]);
    run(&main, &["cache", "warm", "a"]);
    let (one, two) = (main.join("out/one"), main.join("out/two"));
    fs::create_dir_all(&one)?;
    fs::write(one.join("build.ninja"), rules("shared"))?;
    build(&main, "out/one");
    std::os::unix::fs::symlink("sub", one.join("link"))?;
    std::os::unix::fs::symlink("sub/deep/result", one.join("latest"))?;
    age_outputs(&one, t1)?;
    run(&main, &["cache", "save", "a"]);

    let baseline = std::time::SystemTime::now() - std::time::Duration::from_secs(100);
    fs::write(main.join("added"), "second")?;
    fs::write(main.join("shared"), "changed")?;
    age_sources(&main, baseline - std::time::Duration::from_secs(1))?;
    run(&main, &["snap", "-m", "second"]);
    run(&main, &["cache", "warm", "b"]);
    fs::create_dir_all(&two)?;
    fs::write(two.join("build.ninja"), rules("added"))?;
    build(&main, "out/two");
    age_outputs(&two, baseline)?;
    run(&main, &["cache", "save", "b"]);

    let report = run(&main, &["fork", "f", "--mount", "all"]);
    assert!(report.contains("Cache 'a': ancestor") && report.contains("Cache 'b': exact"), "{report}");
    let line = repo.project_dir.join("lines/f");
    for source in ["added", "shared", "layr.toml"] {
        let time = fs::metadata(line.join(source))?.modified()?;
        assert!(time < baseline, "{source} is newer than the exact entry's baseline");
    }
    assert!(build(&line, "out/two").contains("no work to do"));
    // `shared` changed after the ancestor commit, so that graph must rebuild.
    assert!(!build(&line, "out/one").contains("no work to do"));
    assert_eq!(fs::read_to_string(line.join("out/one/sub/deep/result"))?, "changed");
    fs::remove_dir_all(&home)?;
    Ok(())
}

/// Unrelated workspace symlinks keep all 5 Cargo caches warm while referenced symlinks invalidate only their unit.
#[test]
#[cfg(unix)]
fn five_cargo_caches_stay_warm_after_unrelated_workspace_symlink_is_committed() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("five-cargo-symlink-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    let run = |cwd: &Path, args: &[&str]| run_layr(&home, cwd, args);
    fs::write(
        main.join("layr.toml"),
        concat!(
            "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n",
            "[caches.cargo_runtime]\npath = \"runtime/target\"\nadapter = \"cargo\"\n",
            "[caches.cargo_runtime_attar]\npath = \"runtime/attar/target\"\nadapter = \"cargo\"\n",
            "[caches.cargo_placement]\npath = \"compiler/placement/target\"\nadapter = \"cargo\"\n",
            "[caches.cargo_keytar_fixture]\npath = \"tools/tests/fixtures/keytar-runtime-owner/target\"\nadapter = \"cargo\"\n",
        ),
    )?;
    fs::create_dir_all(main.join("runtime/ui/attar-host"))?;
    fs::write(main.join("runtime/ui/attar-host/native-sink.js"), "export const ok = true;\n")?;
    fs::write(main.join("src.rs"), "pub fn main() {}\n")?;
    run(&main, &["snap", "-m", "base"]);

    let (h1, h2) = ("0123456789abcdef", "fedcba9876543210");
    let names = [
        ("cargo", "target"),
        ("cargo_runtime", "runtime/target"),
        ("cargo_runtime_attar", "runtime/attar/target"),
        ("cargo_placement", "compiler/placement/target"),
        ("cargo_keytar_fixture", "tools/tests/fixtures/keytar-runtime-owner/target"),
    ];
    for (cname, rel) in names {
        run(&main, &["cache", "warm", cname]);
        let dbg = main.join(rel).join("debug");
        for (k, h, dep) in [("app", h1, "src.rs"), ("reader", h2, "ext-data.txt")] {
            fs::create_dir_all(dbg.join("deps"))?;
            fs::create_dir_all(dbg.join(format!(".fingerprint/{k}-{h}")))?;
            fs::write(dbg.join(format!("deps/{k}-{h}.d")), format!("deps/{k}-{h}.rlib: {dep}\n"))?;
            fs::write(dbg.join(format!(".fingerprint/{k}-{h}/lib-{k}.json")), r#"{"local":[]}"#)?;
        }
        run(&main, &["cache", "save", cname]);
    }

    // Commit unrelated relative, directory, chained, dangling, and external symlinks.
    let outside = home.join("ext-unrelated.js");
    fs::write(&outside, "export const ext = 1;\n")?;
    let link_path = main.join("ports/etcher/port/ui/attar-host/native-sink.js");
    fs::create_dir_all(link_path.parent().unwrap())?;
    std::os::unix::fs::symlink("../../../../../runtime/ui/attar-host/native-sink.js", &link_path)?;
    std::os::unix::fs::symlink("../../runtime/ui", main.join("ports/etcher/ui-dir"))?;
    std::os::unix::fs::symlink("port/ui/attar-host/native-sink.js", main.join("ports/etcher/chained.js"))?;
    std::os::unix::fs::symlink("missing/dangling.js", main.join("ports/etcher/dangling.js"))?;
    std::os::unix::fs::symlink(&outside, main.join("ports/etcher/external.js"))?;
    run(&main, &["snap", "-m", "add unrelated etcher symlinks"]);

    let report = run(&main, &["--json", "fork", "feature", "--mount", "all"]);
    assert!(!report.contains("mtime_unavailable"), "{report}");
    let v: serde_json::Value = serde_json::from_str(&report)?;
    let caches = v["caches"].as_object().expect("caches object in fork --json");
    assert_eq!(caches.len(), 5, "{report}");
    for (cname, c) in caches {
        assert!(c.as_str().is_some_and(|s| s.starts_with("ancestor ")), "expected warm hit for {cname}: {c}");
    }

    // Now commit an external symlink referenced ONLY by `reader`'s `.d` file: `cargo` stays warm,
    // invalidating `reader` surgically while keeping `app` intact.
    let ext_data = home.join("ext-data-target.txt");
    fs::write(&ext_data, "data\n")?;
    std::os::unix::fs::symlink(&ext_data, main.join("ext-data.txt"))?;
    run(&main, &["snap", "-m", "add referenced external symlink"]);
    let rep2 = run(&main, &["--json", "fork", "surgical", "--mount", "cargo"]);
    assert!(!rep2.contains("mtime_unavailable"), "{rep2}");
    let v2: serde_json::Value = serde_json::from_str(&rep2)?;
    assert!(v2["caches"]["cargo"].as_str().is_some_and(|s| s.starts_with("ancestor ")), "{rep2}");
    let target = repo.project_dir.join("lines/surgical/target/debug/.fingerprint");
    assert!(!target.join(format!("reader-{h2}")).exists(), "referenced unit must be invalidated");
    assert!(target.join(format!("app-{h1}/lib-app.json")).is_file(), "unrelated unit must stay warm");

    fs::remove_dir_all(&home)?;
    Ok(())
}

/// A `run --work` slot is saved on every backend, including runs in a FUSE3 mount, and keeps
/// the paths an inherited restore changed newer than the outputs a partial command left behind.
fn run_work_slot_keeps_inherited_changes_newer(backend: layr_testkit::Backend) {
    let sb = crate::support::sandbox_for("run-work-slot-inherit", backend);
    sb.layr(crate::support::layr_bin(), None, ["init", "app"]).ok().unwrap();
    let main = sb.home().join("projects/app/lines/main");
    let daemon = backend.caps().contains(layr_testkit::Caps::NEEDS_DAEMON);
    let _host = daemon.then(|| {
        let mut cmd = Command::new(crate::support::layr_bin());
        cmd.env("LAYR_HOME", sb.home()).env("LAYR_ROOT", sb.layr_root());
        Host::start(cmd, sb.home()).unwrap()
    });
    let run = |args: &[&str]| sb.layr(crate::support::layr_bin(), Some(&main), args).ok().unwrap();
    fs::write(main.join("layr.toml"), "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n").unwrap();
    fs::write(main.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::create_dir_all(main.join("src")).unwrap();
    fs::write(main.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
    run(&["snap", "-m", "A"]);
    let build = run(&["run", "--save-caches", "--", "sh", "-c", "mkdir -p target/debug && cp src/lib.rs target/debug/out"]);
    assert!(build.stderr.contains("caches_saved=1"), "{}", build.stderr);
    fs::write(main.join("src/lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
    run(&["snap", "-m", "B"]);

    // Like `cargo check`, this command at B leaves the output built at A in place.
    let check = run(&["run", "--work", "--", "sh", "-c", "touch target/debug/check"]);
    assert!(check.stderr.contains("work_slots_saved=1"), "{}", check.stderr);
    assert_eq!(daemon, check.stderr.contains("[layr run/fuse3]"), "{}", check.stderr);
    // Each later slot cycle still holds both outputs, the inherited one with A's bytes, and keeps
    // src/lib.rs newer than it. `find -newer` compares nanoseconds; the `test -nt` of the macOS
    // /bin/sh (bash 3.2) compares whole seconds and fails when the run takes under a second.
    for cycle in 0..2 {
        let next = sb.layr(crate::support::layr_bin(), Some(&main), [
            "run", "--work", "--", "sh", "-c",
            "test -f target/debug/check && test -f target/debug/out && test -n \"$(find src/lib.rs -newer target/debug/out)\" && cat target/debug/out",
        ]).run().unwrap();
        assert!(next.success, "cycle {cycle}: the slot must be warm and keep src/lib.rs newer than out: {}", next.stderr);
        assert_eq!(next.stdout, "pub fn v() -> i32 { 1 }\n", "cycle {cycle}: {}", next.stderr);
    }
}

layr_testkit::backends!(
    run_work_slot_keeps_inherited_changes,
    [plain, btrfs, overlayfs, fuse, apfs],
    run_work_slot_keeps_inherited_changes_newer
);

/// Repeated `layr run --work` reuses its isolated per-line `run-work` cache slot (even across
/// Cargo exit-101 iterations) without mutating the source line's workspace cache, and keeps
/// previously dirty files fresh if reverted on a subsequent run.
#[test]
fn run_work_slot_warms_repeats_without_touching_source_cache() -> anyhow::Result<()> {
    let fx = crate::support::RepoFixture::init("run-work-slot", "app");
    fs::write(fx.main.join("layr.toml"), "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n")?;
    fs::write(fx.main.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")?;
    fs::create_dir_all(fx.main.join("src"))?;
    fs::write(fx.main.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n")?;
    fx.layr(&fx.main, ["snap", "-m", "init"]).ok()?;

    // Dirty `src/lib.rs` and run a simulated Cargo exit-101 build that populates `target/dep.rlib`.
    fs::write(fx.main.join("src/lib.rs"), "pub fn v() -> i32 { 2 }\n")?;
    let r1 = fx
        .layr(
            &fx.main,
            ["run", "--work", "--", "sh", "-c", "mkdir -p target/debug && echo dep > target/debug/dep.rlib && exit 101"],
        )
        .run()?;
    assert_eq!(r1.status_code, Some(101));
    assert!(!fx.main.join("target/debug/dep.rlib").exists(), "run --work must never mutate source line target/");

    // Second `run --work` sees the warmed `dep.rlib` from the isolated work slot AND keeps
    // clean untouched `Cargo.toml` strictly older than `dep.rlib` (not falsely marked dirty on cold start!).
    let r2 = fx.layr(&fx.main, [
        "run", "--work", "--", "sh", "-c",
        "test -f target/debug/dep.rlib && test -n \"$(find target/debug/dep.rlib -newer Cargo.toml)\" && cat target/debug/dep.rlib",
    ]).ok()?;
    assert!(r2.stdout.contains("dep"), "expected warmed run-work slot artifact, got: {}", r2.stdout);

    // Reverting `src/lib.rs` back to HEAD must keep `src/lib.rs` newer than `dep.rlib` (`D_1 ∪ D_2`),
    // run after run.
    fs::write(fx.main.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n")?;
    for _ in 0..2 {
        let r3 = fx.layr(&fx.main, [
            "run", "--work", "--", "sh", "-c",
            "test -f src/lib.rs && test -f target/debug/dep.rlib && test -n \"$(find src/lib.rs -newer target/debug/dep.rlib)\"",
        ]).run()?;
        assert!(r3.success, "reverted previously-dirty file must stay newer than cached output: {}", r3.stderr);
        fs::write(fx.main.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n")?;
    }

    // Closing a line and running `sys gc` with no `run-*` dirs prunes its work slots.
    fx.layr(&fx.main, ["fork", "temp"]).ok()?;
    let temp = fx.line("temp");
    fx.layr(&temp, ["run", "--work", "--", "sh", "-c", "mkdir -p target/debug && echo t > target/debug/t.rlib"]).ok()?;
    let slots_root = fx.sb.home().join("projects/app/caches").join(layr_core::WORK_SLOTS_DIR);
    let before = fs::read_dir(&slots_root)?.count();
    assert_eq!(before, 2, "expected 2 line work-slot dirs (main + temp)");
    fx.layr(&fx.main, ["close", "temp"]).ok()?;
    fx.layr(&fx.main, ["sys", "gc", "--grace-secs", "0"]).ok()?;
    let after = fs::read_dir(&slots_root)?.count();
    assert_eq!(after, 1, "sys gc must prune deleted line's work slots even with no run-* dirs");
    Ok(())
}

/// Nested `node_modules` caches (`web-npm/node_modules`) stay warm across unrelated symlinks and
/// degrade cleanly when the subproject's `web-npm/package-lock.json` changes.
#[cfg(unix)]
#[test]
fn nested_node_lockfile_invalidates_cached_node_modules() -> anyhow::Result<()> {
    let fx = crate::support::RepoFixture::init("nested-node-lock-it", "app");
    fs::write(fx.main.join("layr.toml"), "[caches.npm]\npath = \"web-npm/node_modules\"\nadapter = \"npm\"\n")?;
    // An npm install: the lockfile, npm's record of it and the installed package.
    let lock = r#"{"name":"web","lockfileVersion":3,"packages":{"node_modules/demo":{"version":"1.0.0"}}}"#;
    fs::create_dir_all(fx.main.join("web-npm/node_modules/demo"))?;
    fs::write(fx.main.join("web-npm/package-lock.json"), lock)?;
    fs::write(fx.main.join("web-npm/node_modules/.package-lock.json"), lock)?;
    fs::write(fx.main.join("web-npm/node_modules/demo/package.json"), r#"{"name":"demo","version":"1.0.0"}"#)?;
    fs::write(fx.main.join("README.md"), "root\n")?;
    fx.layr(&fx.main, ["snap", "-m", "init"]).ok()?;

    let base_path = std::env::var("PATH").unwrap_or_default();
    let shims = fx.sb.dir().join("shims");
    layr_testkit::fixtures::write_tool_shim(&shims, "npm", "10.5.1")?;
    layr_testkit::fixtures::write_tool_shim(&shims, "node", "v22.0.0")?;
    let path_env = format!("{}:{base_path}", shims.display());

    let save = fx.layr(&fx.main, ["cache", "save", "npm"]).env("PATH", &path_env).ok()?;
    assert!(save.stdout.contains("Saved cache 'npm'"), "{}", save.stdout);

    // Unrelated symlink keeps the nested npm cache warm (`ancestor`).
    std::os::unix::fs::symlink("README.md", fx.main.join("unrelated_link"))?;
    fx.layr(&fx.main, ["snap", "-m", "unrelated symlink"]).ok()?;
    let warm: serde_json::Value =
        fx.layr(&fx.main, ["fork", "warm-sub", "--mount", "npm", "--json"]).env("PATH", &path_env).json()?;
    assert!(
        warm["caches"]["npm"].as_str().is_some_and(|s| s.starts_with("ancestor")),
        "expected warm ancestor nested npm cache after unrelated symlink: {warm}"
    );

    // Editing `web-npm/package-lock.json` must trigger lockfile-stale cold fallback.
    fs::write(fx.main.join("web-npm/package-lock.json"), lock.replace(r#""name":"web""#, r#""name":"web","rev":2"#))?;
    fx.layr(&fx.main, ["snap", "-m", "bump nested lockfile"]).ok()?;
    let stale: serde_json::Value =
        fx.layr(&fx.main, ["fork", "stale-sub", "--mount", "npm", "--json"]).env("PATH", &path_env).json()?;
    let npm_status = stale["caches"]["npm"].as_str().unwrap_or("");
    assert!(
        npm_status.contains("cold") && npm_status.contains("lockfile stale"),
        "expected stale nested lockfile cold fallback, got: {stale}"
    );
    Ok(())
}

/// Warming one cache on a native line must not lower inputs below an unselected sibling whose
/// sidecar names a timestamp graph, even if `layr.toml` declares a non-mtime adapter for it.
#[test]
fn native_warm_protects_sibling_with_conflicting_non_mtime_declaration() -> anyhow::Result<()> {
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: ninja unavailable");
        return Ok(());
    }
    let home = std::env::temp_dir().join(format!("conflict-sib-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    let run = |args: &[&str]| run_layr(&home, &main, args);
    let gn_cfg = "[caches.one]\npath = \"out/one\"\nadapter = \"gn\"\n[caches.two]\npath = \"out/two\"\nadapter = \"gn\"\n";
    let npm_cfg = "[caches.one]\npath = \"out/one\"\nadapter = \"npm\"\n[caches.two]\npath = \"out/two\"\nadapter = \"gn\"\n";
    fs::write(main.join("layr.toml"), gn_cfg)?;
    fs::write(main.join("input"), "B")?;
    run(&["snap", "-m", "B"]);
    run(&["cache", "warm", "one"]);
    run(&["cache", "warm", "two"]);
    let ninja = "rule copy\n  command = cp $in $out\nbuild result: copy ../../input\n";
    fs::write(main.join("out/one/build.ninja"), ninja)?;
    fs::write(main.join("out/two/build.ninja"), ninja)?;
    run_ninja(&main.join("out/two"));
    run(&["cache", "save", "two"]);
    // Build `one` from A, then restore B so `one` owes a rebuild while status stays clean.
    fs::write(main.join("input"), "A")?;
    run_ninja(&main.join("out/one"));
    assert_eq!(fs::read_to_string(main.join("out/one/result"))?, "A");
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(main.join("input"), "B")?;
    // Switch `one`'s declaration to `npm` (conflicting with its `gn` sidecar), then warm `two`.
    fs::write(main.join("layr.toml"), npm_cfg)?;
    let warm: serde_json::Value = serde_json::from_str(&run(&["--json", "cache", "warm", "two"]))?;
    assert!(warm["two"].as_str().is_some_and(|s| s.starts_with("exact")), "{warm}");
    fs::write(main.join("layr.toml"), gn_cfg)?;
    assert!(run(&["status"]).contains("Working copy clean"));
    run_ninja(&main.join("out/one"));
    assert_eq!(fs::read_to_string(main.join("out/one/result"))?, "B");
    let _ = fs::remove_dir_all(&home);
    Ok(())
}
