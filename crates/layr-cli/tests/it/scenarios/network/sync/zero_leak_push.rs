use std::fs;
use std::process::Command;

use anyhow::Result;
use layr_testkit::fixtures::init_bare_git_repo;

use crate::support::RepoFixture;

/// `layr push` to a `git://` remote filters `private` layers and never leaks private blobs or paths.
#[test]
fn git_remote_push_filters_private_layer_zero_leak() -> Result<()> {
    let fx = RepoFixture::init("net-zero-leak-push", "app");
    let bare = fx.sb.dir().join("origin.git");
    init_bare_git_repo(&bare)?;

    // Configure private layer and public + private commits.
    fx.layr(&fx.main, ["layer", "create", "private", "--visibility", "private", "--paths", ".env.secret,notes/private/**"])
        .ok()?;
    fs::write(fx.main.join("public.txt"), "public-ok\n")?;
    fx.layr(&fx.main, ["snap", "-m", "feat: add public file"]).ok()?;

    fs::create_dir_all(fx.main.join("notes/private"))?;
    fs::write(fx.main.join(".env.secret"), "TOP_SECRET_TOKEN_9981=1\n")?;
    fs::write(fx.main.join("notes/private/memo.md"), "private-only\n")?;
    fx.layr(&fx.main, ["snap", "--layer", "private", "-m", "chore: private secrets"]).ok()?;

    // Register remote, verify peer identity, and push.
    fx.layr(&fx.main, ["trust", "remote", "add", "origin", &bare.display().to_string(), "--local"]).ok()?;
    let id: serde_json::Value = fx.layr(&fx.main, ["trust", "id", "--json"]).json()?;
    assert!(id["id"].as_str().is_some_and(|s| !s.is_empty()), "expected peer id: {id}");

    let pushed: serde_json::Value = fx.layr(&fx.main, ["push", "origin", "--json"]).json()?;
    let filtered = pushed["filtered_layers"].as_array().cloned().unwrap_or_default();
    assert!(filtered.iter().any(|v| v.as_str() == Some("private")), "expected private filtered: {pushed}");

    // Verify bare Git remote contains public.txt and ZERO private paths or secret payloads.
    let tree =
        Command::new("git").args(["--git-dir", &bare.display().to_string(), "ls-tree", "-r", "--name-only", "main"]).output()?;
    assert!(tree.status.success(), "git ls-tree failed: {}", String::from_utf8_lossy(&tree.stderr));
    let names = String::from_utf8_lossy(&tree.stdout);
    assert!(names.contains("public.txt"), "missing public.txt in remote tree: {names}");
    assert!(!names.contains(".env.secret") && !names.contains("notes/private"), "private path leaked: {names}");

    let pickaxe = Command::new("git")
        .args(["--git-dir", &bare.display().to_string(), "log", "--all", "-S", "TOP_SECRET_TOKEN_9981", "--oneline"])
        .output()?;
    assert!(pickaxe.status.success());
    assert!(pickaxe.stdout.is_empty(), "private payload leaked into git history");
    Ok(())
}
