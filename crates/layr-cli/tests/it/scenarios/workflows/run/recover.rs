//! Replay an unsaved input after the caller moved on and GC ran.
// # ci: macos overlayfs
use layr_core::{CommitOptions, Repo};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

#[test]
fn recover_retained_work_by_id() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("recover-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "demo")?;
    let root = repo.project_dir.join("lines/main");
    let cli = |args: &[&str]| {
        let mut c = Command::new(crate::support::layr_bin());
        c.current_dir(&root).arg("--home").arg(&home).arg("--json").args(args);
        c
    };

    repo.create_private_layer("private", vec!["local".into()])?;
    fs::write(root.join("input"), "original")?;
    fs::write(root.join("removed"), "old")?;
    let snap = |layer: &str| {
        repo.commit("main", CommitOptions { layer: Some(layer.into()), message: "baseline".into(), ..Default::default() })
    };
    let head = snap("main")?[0].oid.clone();
    fs::write(root.join("local"), "first")?;
    let private = snap("private")?[0].oid.clone();
    fs::write(root.join("input"), "staged")?;
    assert!(Command::new("git").current_dir(&root).args(["add", "input"]).status()?.success());
    // A staged gitlink needs no .gitmodules file. Its contents are a separate tree.
    fs::create_dir(root.join("module"))?;
    fs::write(root.join("module/nested"), "untracked")?;
    assert!(
        Command::new("git")
            .current_dir(&root)
            .args(["update-index", "--add", "--cacheinfo", &format!("160000,{head},module")])
            .status()?
            .success()
    );
    let index = fs::read(layr_core::resolve_line_git_dir(&root)?.join("index"))?;
    // Live forks reset the index. Refuse to silently lose a staged submodule.
    assert!(repo.line_fork("main", "live").unwrap_err().to_string().contains("staged submodules"));
    assert!(repo.get_line("live")?.is_none());
    fs::write(root.join("input"), "captured")?;
    fs::write(root.join("extra"), "new")?;
    fs::remove_file(root.join("removed"))?;
    let restricted: Value = serde_json::from_slice(&cli(&["run", "--work", "--no-private", "--", "true"]).output()?.stdout)?;
    let public = format!("run:{}", restricted["run"]["id"].as_str().unwrap());
    let manifest = repo.project_dir.join("layrfs2-project.json");
    let empty = json!({ "objectsRoot": home.join("objects"), "lines": [], "runs": [] }).to_string();
    fs::write(&manifest, &empty)?;
    let copy = cli(&["fork", "public", "--from", &public]).output()?;
    assert!(copy.status.success(), "{copy:?}");
    assert_eq!(repo.get_line("public")?.unwrap().mount_kind, "native");
    assert_eq!(fs::read_to_string(manifest)?, empty);
    assert_eq!(repo.get_line("public")?.unwrap().layer_heads.len(), 1);
    assert!(!root.with_file_name("public").join("local").exists());
    let run: Value = serde_json::from_slice(
        &cli(&["run", "--work", "--", "sh", "-c", "git ls-files --stage module && exit 1"]).output()?.stdout,
    )?;
    assert_eq!(run["tail"][0], format!("160000 {head} 0\tmodule"), "{run}");
    let id = run["run"]["id"].as_str().unwrap();
    let from = format!("run:{id}");
    assert_eq!(run["state"], "failed");
    assert!(!run.to_string().contains(&private));

    fs::write(root.join("input"), "later")?;
    fs::write(root.join("local"), "second")?;
    snap("private")?;
    Repo::gc_all_projects(&home, Duration::ZERO)?;
    let result = cli(&["fork", "a", "--from", &from]).output()?;
    assert!(result.status.success(), "{result:?}");
    let mut mcp = cli(&["mcp", "serve"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let request = json!({"jsonrpc":"2.0", "id":1, "method":"tools/call",
        "params":{"name":"layr_fork", "arguments":{"name":"b", "from":from}}});
    writeln!(mcp.stdin.take().unwrap(), "{request}")?;
    let reply: Value = serde_json::from_slice(&mcp.wait_with_output()?.stdout)?;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    for name in ["a", "b"] {
        let line = repo.get_line(name)?.unwrap();
        assert_eq!(line.layer_heads["main"], head);
        assert_eq!(line.layer_heads["private"], private);
        let path = root.with_file_name(name);
        assert_eq!(fs::read(path.join("input"))?, b"captured");
        assert_eq!(fs::read(path.join("extra"))?, b"new");
        assert!(!path.join("removed").exists());
        assert_eq!(fs::read(path.join("local"))?, b"first");
        assert!(path.join("module").is_dir());
        assert!(!path.join("module/nested").exists());
        assert!(repo.matches_work_tree(name, run["run"]["tree"].as_str().unwrap(), &line.layer_heads)?);
        fs::write(path.join("input"), name)?;
    }
    assert_eq!(repo.get_line("main")?.unwrap().layer_heads["main"], head);
    assert_eq!(fs::read(root.join("input"))?, b"later");
    assert_eq!(fs::read(layr_core::resolve_line_git_dir(&root)?.join("index"))?, index);

    assert!(!cli(&["fork", "filtered", "--from", &from, "--no-private"]).output()?.status.success());
    repo.db.write(|tx| {
        tx.execute("UPDATE layers SET wrapped_keys_json='[]' WHERE name='private'", [])?;
        Ok(())
    })?;
    assert!(!cli(&["fork", "unreadable", "--from", &from]).output()?.status.success());
    assert!(repo.get_line("unreadable")?.is_none());
    repo.db.write(|tx| {
        for _ in 0..31 {
            tx.execute("INSERT INTO run_logs(commit_oid,object_id) VALUES ('','')", [])?;
        }
        Ok(())
    })?;
    assert!(cli(&["run", "--", "true"]).output()?.status.success());
    let expired = cli(&["fork", "expired", "--from", &from]).output()?;
    assert!(!expired.status.success() && String::from_utf8_lossy(&expired.stderr).contains("input_expired"), "{expired:?}");
    assert!(repo.get_line("expired")?.is_none());
    fs::remove_dir_all(home)?;
    Ok(())
}

#[test]
fn a_sibling_config_cannot_hide_work_files() -> anyhow::Result<()> {
    let home = std::env::temp_dir().join(format!("isolate-{}", uuid::Uuid::now_v7()));
    let repo = Repo::init(&home, "demo")?;
    let main = repo.project_dir.join("lines/main");
    fs::create_dir(main.join("src"))?;
    fs::write(main.join("src/input"), "original")?;
    repo.commit("main", CommitOptions { message: "base".into(), ..Default::default() })?;
    let topic = repo.line_new("topic", Some("main"), None)?;
    let cli = |args: &[&str]| -> anyhow::Result<_> {
        let out =
            Command::new(crate::support::layr_bin()).current_dir(&topic.path).arg("--home").arg(&home).args(args).output()?;
        assert!(out.status.success(), "{args:?} {out:?}");
        Ok(out.stdout)
    };
    let run = || -> anyhow::Result<Value> {
        Ok(serde_json::from_slice(&cli(&["run", "--json", "--work", "--", "cat", "src/input"])?)?)
    };
    let first = run()?;
    fs::write(main.join("layr.toml"), "[caches.elsewhere]\npath='src'")?;
    assert!(cli(&["diff", "HEAD", "--", "src/input"])?.is_empty());
    assert_eq!(run()?["run"]["tree"], first["run"]["tree"]);
    Repo::gc_all_projects(&home, Duration::ZERO)?;
    cli(&["fork", "copy", "--from", &format!("run:{}", first["run"]["id"].as_str().unwrap())])?;
    assert_eq!(fs::read(main.with_file_name("copy").join("src/input"))?, b"original");
    fs::remove_dir_all(&home)?;
    Ok(())
}
