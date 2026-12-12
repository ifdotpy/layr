//! A successful command can lose a cache save. A failed gate must never publish one.
// # ci: macos overlayfs
use std::{fs, process::Command};

#[test]
fn cache_roots_publish_as_one_after_the_last_check() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("publish-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo")?;
    let line = |name| repo.project_dir.join("lines").join(name);
    let run = |name, args: &[&str], success| {
        let out = Command::new(env!("CARGO_BIN_EXE_layr")).current_dir(line(name))
            .arg("--home").arg(&home).args(args).output().unwrap();
        assert_eq!(out.status.success(), success, "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let count = || repo.db.read(|conn| Ok(conn.query_row(
        "SELECT count(*) FROM cache_entries", [], |row| row.get::<_, i64>(0))?));
    fs::write(line("main").join("layr.toml"), r#"
[checks.build]
command = 'echo built > a/output && echo built > b/output && echo build >> "$LAYR_HOME/trace"'
[checks.verify]
command = "test -f ready && test -f a/output && test -f b/output"
[caches.a]
path = "a"
[caches.b]
path = "b"
"#)?;
    run("main", &["snap", "-m", "base"], true);
    let reject = || repo.db.write(|tx| Ok(tx.execute_batch(
        "CREATE TRIGGER reject_second BEFORE INSERT ON cache_entries WHEN NEW.cache_name='b'
         BEGIN SELECT RAISE(FAIL, 'injected save failure'); END;")?));
    let accept = || repo.db.write(|tx| Ok(tx.execute_batch("DROP TRIGGER reject_second")?));
    reject()?;
    let report: serde_json::Value = serde_json::from_str(&run(
        "main", &["run", "--check", "build", "--save-caches", "--json"], true))?;
    assert_eq!(count()?, 0);
    assert_eq!(report["state"], "passed");
    assert_eq!(report["run"]["cache_save_skipped"], true);
    assert!(report["signal_lines"].to_string().contains("injected save failure"));
    accept()?;

    let mut gate = layr_run::GateCaches::default();
    let revision = repo.get_line("main")?.unwrap().layer_heads["main"].clone();
    gate.run(&repo, layr_run::RunSpec {
        rev: revision, check_name: Some("build".into()), save_caches: true, ..Default::default()
    })?;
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
