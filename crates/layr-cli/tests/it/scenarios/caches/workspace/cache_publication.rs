//! A successful command can lose a cache save. A failed gate must never publish one.
// # ci: macos overlayfs
use std::{fs, process::Command};

#[test]
fn cache_roots_publish_as_one_after_the_last_check() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("publish-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let line = |name| repo.project_dir.join("lines").join(name);
    let run = |name, args: &[&str], success| {
        let out = Command::new(crate::support::layr_bin())
            .current_dir(line(name))
            .arg("--home")
            .arg(&home)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), success, "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let count = || repo.db.read(|conn| Ok(conn.query_row("SELECT count(*) FROM cache_entries", [], |row| row.get::<_, i64>(0))?));
    fs::write(
        line("main").join("layr.toml"),
        r#"
[checks.build]
command = 'echo built > a/output && echo built > b/output && echo build >> "$LAYR_HOME/trace"'
[checks.verify]
command = "test -f ready && test -f a/output && test -f b/output"
[caches.a]
path = "a"
[caches.b]
path = "b"
"#,
    )?;
    run("main", &["snap", "-m", "base"], true);
    let reject = || {
        repo.db.write(|tx| {
            Ok(tx.execute_batch(
                "CREATE TRIGGER reject_second BEFORE INSERT ON cache_entries WHEN NEW.cache_name='b'
         BEGIN SELECT RAISE(FAIL, 'injected save failure'); END;",
            )?)
        })
    };
    let accept = || repo.db.write(|tx| Ok(tx.execute_batch("DROP TRIGGER reject_second")?));
    reject()?;
    let report: serde_json::Value =
        serde_json::from_str(&run("main", &["run", "--check", "build", "--save-caches", "--json"], true))?;
    assert_eq!(count()?, 0);
    assert_eq!(report["state"], "passed");
    assert_eq!(report["run"]["cache_save_skipped"], true);
    assert!(report["signal_lines"].to_string().contains("injected save failure"));
    accept()?;

    let mut gate = layr_run::GateCaches::default();
    let revision = repo.get_line("main")?.unwrap().layer_heads["main"].clone();
    gate.run(
        &repo,
        layr_run::RunSpec { rev: revision, check_name: Some("build".into()), save_caches: true, ..Default::default() },
    )?;
    let roots = gate.roots();
    assert_eq!(roots.len(), 2);
    assert_eq!(count()?, 0);
    layr_core::Repo::gc_all_projects(&home, std::time::Duration::ZERO)?;
    assert!(roots.iter().all(|r| repo.pool.has_blob(&r.tree_id)));
    drop(gate);

    repo.protect_ref("refs/heads/main", vec!["build".into(), "verify".into()], false)?;
    run("main", &["fork", "topic"], true);
    fs::write(line("topic").join("input"), "edited")?;
    run("topic", &["snap", "-m", "edit"], true);
    run("topic", &["land"], false);
    assert_eq!(count()?, 0);
    // A prior passing build can have no surviving outputs after a rejected gate.
    fs::write(home.join("trace"), "")?;
    run("topic", &["land"], false);
    assert_eq!(fs::read_to_string(home.join("trace"))?, "build\n");
    assert_eq!(count()?, 0);
    run("topic", &["land", "--queue"], true);
    let outcomes = layr_run::drain_merge_queue(&repo)?;
    assert!(!outcomes[0].merged && outcomes[0].reason.contains("verify"));
    assert_eq!(count()?, 0);

    fs::write(line("topic").join("ready"), "ok")?;
    run("topic", &["snap", "-m", "ready"], true);
    let head = || repo.get_ref("main", "refs/heads/main").map(|r| r.unwrap().target_oid);
    let old = head()?;
    reject()?;
    run("topic", &["land"], false);
    assert_eq!(head()?, old);
    assert_eq!(count()?, 0);
    accept()?;

    // A fully attested candidate needs no checks on a publication retry.
    fs::write(home.join("trace"), "")?;
    run("topic", &["land"], true);
    assert_eq!(fs::read_to_string(home.join("trace"))?, "");

    fs::write(line("topic").join("input"), "next")?;
    run("topic", &["snap", "-m", "next"], true);
    run("topic", &["land"], true);
    assert_eq!(count()?, 2);
    fs::remove_dir_all(&home)?;
    Ok(())
}

/// A graph restored from an older commit is published for HEAD, by a check or a manual save,
/// only with every input changed since its commit: a fork rebuilds what they changed.
#[test]
fn a_restored_graph_publishes_for_head_with_its_changed_inputs() -> anyhow::Result<()> {
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: ninja unavailable");
        return Ok(());
    }
    let home = std::env::temp_dir().join(format!("relabel-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let line = |name| repo.project_dir.join("lines").join(name);
    let run = |name, args: &[&str]| {
        let out = Command::new(crate::support::layr_bin())
            .current_dir(line(name))
            .arg("--home")
            .arg(&home)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let ninja = |name, targets: &[&str]| {
        let out = Command::new("ninja").arg("-C").arg(line(name).join("out")).args(targets).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    fs::write(
        line("main").join("layr.toml"),
        r#"
[checks.unrelated]
command = "test -f input"
[caches.graph]
path = "out"
adapter = "gn"
"#,
    )?;
    fs::write(line("main").join("input"), "A")?;
    run("main", &["snap", "-m", "A"]);
    let head = || repo.get_line("main").unwrap().unwrap().layer_heads["main"].clone();
    let a = head();
    run("main", &["cache", "warm", "graph"]);
    fs::create_dir_all(line("main").join("out"))?;
    fs::write(
        line("main").join("out/build.ninja"),
        "rule copy\n  command = cp $in $out\nbuild result: copy ../input\nbuild other: copy ../layr.toml\n",
    )?;
    // Only `result` is built at A, so a later build of `other` runs a real action.
    ninja("main", &["result"]);
    run("main", &["cache", "save", "graph"]);
    fs::write(line("main").join("input"), "B")?;
    run("main", &["snap", "-m", "B"]);
    let b = head();

    let rows = || repo.db.read(|conn| Ok(conn.query_row("SELECT count(*) FROM cache_entries", [], |r| r.get::<_, i64>(0))?));
    // The check restores the graph saved at A and passes without running Ninja. It publishes the
    // graph for B with the input changed since A, and so does each partial build after it: neither
    // part of a build nor a rewritten or removed record drops that obligation.
    let check = run("main", &["run", "--check", "unrelated", "--save-caches", "--json"]);
    let skips = |run: &serde_json::Value| run["skipped_caches"].as_array().map_or(0, Vec::len);
    assert_eq!(skips(&serde_json::from_str(&check)?), 0, "{check}");
    let claim = format!(
        r#"perl -0pi -e 's/"{a}"/"{b}"/; s/"obligations": \{{.*?\n  \}}/"obligations": {{}}/s' out/.layr-cache-meta.json && grep -q '"obligations": {{}}' out/.layr-cache-meta.json && grep -q '"{b}"' out/.layr-cache-meta.json"#
    );
    let other = "test ! -e out/other && ninja -C out other && cmp out/other layr.toml && test \"$(cat out/result)\" = A";
    let owed = || -> anyhow::Result<_> {
        let row = layr_cache::CacheManager::stats(&repo)?.entries.into_iter().find(|e| e.commit_oid == b).unwrap();
        let tree = layr_cache::ensure_unpacked_tree(&repo, &row.tree_id)?;
        Ok(layr_cache::CacheOriginMeta::load(&tree)?.and_then(|m| m.obligations).unwrap_or_default())
    };
    assert!(owed()?.contains_key("input"));
    for producer in [other, "rm out/.layr-cache-meta.json", &claim] {
        let partial: serde_json::Value =
            serde_json::from_str(&run("main", &["run", "--save-caches", "--json", "--", "sh", "-c", producer]))?;
        assert_eq!((&partial["exit_code"], skips(&partial)), (&0.into(), 0), "{producer}: {partial}");
        assert_eq!(rows()?, 2, "{producer}");
        assert!(owed()?.contains_key("input"), "{producer}");
    }
    let report = run("main", &["fork", "next", "--mount", "graph"]);
    assert!(report.contains("exact"), "{report}");
    let log = ninja("next", &[]);
    assert_eq!(fs::read_to_string(line("next").join("out/result"))?, "B", "{check}\n{report}\n{log}");
    // The rebuilt graph publishes for B, and the next fork has no work.
    assert!(run("next", &["cache", "save", "graph"]).contains("Saved"));
    run("main", &["fork", "last", "--mount", "graph"]);
    assert!(ninja("last", &[]).contains("no work to do"));
    fs::remove_dir_all(&home)?;
    Ok(())
}

/// A later check replaces the roots it saves and carries the inputs it wrote.
#[test]
fn a_later_check_replaces_the_roots_it_saves() -> anyhow::Result<()> {
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: ninja unavailable");
        return Ok(());
    }
    let home = std::env::temp_dir().join(format!("staged-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    fs::write(
        main.join("layr.toml"),
        r#"
[checks.build]
command = "mkdir -p a out && echo 1 >a/output && cp build.ninja out/ && ninja -C out"
[checks.touch]
command = "echo 2 >a/output && echo C >input"
[caches.a]
path = "a"
[caches.graph]
path = "out"
adapter = "gn"
"#,
    )?;
    fs::write(main.join("input"), "A")?;
    fs::write(main.join("build.ninja"), "rule copy\n  command = cp $in $out\nbuild result: copy ../input\n")?;
    let out = Command::new(crate::support::layr_bin())
        .current_dir(&main)
        .arg("--home")
        .arg(&home)
        .args(["snap", "-m", "A"])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    let rev = repo.get_line("main")?.unwrap().layer_heads["main"].clone();
    let mut gate = layr_run::GateCaches::default();
    let check = |gate: &mut layr_run::GateCaches, name: &str| {
        gate.run(
            &repo,
            layr_run::RunSpec { rev: rev.clone(), check_name: Some(name.into()), save_caches: true, ..Default::default() },
        )
    };
    assert_eq!(check(&mut gate, "build")?.exit_code, 0);
    let built = gate.roots();
    assert_eq!(built.len(), 2);
    // The second check writes an input of the graph, so the graph is staged again with it.
    let touched = check(&mut gate, "touch")?;
    assert!(touched.skipped_caches.is_empty(), "{:?}", touched.skipped_caches);
    let roots = gate.roots();
    assert_eq!(roots.len(), 2);
    let tree = |roots: &[layr_core::db::WarmCacheAttach], name: &str| {
        roots.iter().find(|r| r.cache_name == name).map(|r| r.tree_id).unwrap()
    };
    assert_ne!(tree(&roots, "graph"), tree(&built, "graph"));
    assert_ne!(tree(&roots, "a"), tree(&built, "a"));
    let graph = roots.iter().find(|r| r.cache_name == "graph").unwrap();
    let staged = layr_cache::ensure_unpacked_tree(&repo, &graph.tree_id)?;
    let owed = layr_cache::CacheOriginMeta::load(&staged)?.and_then(|m| m.obligations).unwrap_or_default();
    assert!(owed.contains_key("input"), "{owed:?}");
    fs::remove_dir_all(&home)?;
    Ok(())
}

#[test]
fn cache_save_distinguishes_undeclared_caches_from_missing_dirs() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("cache-save-diag-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    let run = |args: &[&str]| {
        let out =
            Command::new(crate::support::layr_bin()).current_dir(&main).arg("--home").arg(&home).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    // 1. `.layrattributes` with `regenerable`, but no `[caches.*]` in `layr.toml`.
    fs::write(main.join(".layrattributes"), "target/** regenerable\n")?;
    fs::create_dir_all(main.join("target"))?;
    run(&["snap", "-m", "init"]);
    let run_fail = |args: &[&str]| {
        let out =
            Command::new(crate::support::layr_bin()).current_dir(&main).arg("--home").arg(&home).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "expected exit 1 for {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let empty_out = run_fail(&["cache", "save"]);
    assert!(empty_out.contains("[caches.cargo]"), "{empty_out}");
    assert!(empty_out.contains("path = \"target\""), "{empty_out}");
    assert!(empty_out.contains("adapter = \"cargo\""), "{empty_out}");
    assert!(empty_out.contains(".layrattributes") && empty_out.contains("regenerable"), "{empty_out}");

    // 2. `[caches.cargo]` declared, but `target/` does not exist on disk; unknown name filter also distinct.
    fs::remove_dir_all(main.join("target"))?;
    fs::write(main.join("layr.toml"), "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n")?;
    run(&["snap", "-m", "declare cache"]);
    let missing_out = run_fail(&["cache", "save"]);
    assert!(missing_out.contains("do not exist on disk"), "{missing_out}");
    assert!(!missing_out.contains("[caches.cargo]"), "{missing_out}");
    let missing_json: serde_json::Value = serde_json::from_str(&run_fail(&["cache", "save", "--json"]))?;
    assert_eq!(missing_json["saved"], serde_json::json!([]));
    assert_eq!(missing_json["missing"], serde_json::json!([{ "cache": "cargo", "path": "target" }]));
    let unknown = Command::new(crate::support::layr_bin())
        .current_dir(&main)
        .arg("--home")
        .arg(&home)
        .args(["cache", "save", "nope"])
        .output()
        .unwrap();
    assert!(!unknown.status.success(), "unknown cache name must fail: {unknown:?}");
    let unknown_err = String::from_utf8_lossy(&unknown.stderr);
    assert!(unknown_err.contains("no cache named 'nope'"), "{unknown_err}");

    fs::remove_dir_all(&home)?;
    Ok(())
}
