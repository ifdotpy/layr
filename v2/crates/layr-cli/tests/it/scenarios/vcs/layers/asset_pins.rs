use std::fs;
use std::process::Command;
use crate::support::{assert_ok, run_layr, tmp_dir};

#[test]
fn cli_v2_6_asset_layer_pins_from_git_and_continuous_remote() {
    let home = tmp_dir("v2-6-cli");
    assert_ok(&run_layr(&home, None, &["new", "studio"]), "layr new studio");
    let main_dir = home.join("projects/studio/lines/main");
    fs::write(main_dir.join("README.md"), "# Studio\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "init"]), "layr snap init");

    // 1. Asset layer creation with --visibility asset & --max-cache-gb
    let create_asset = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &[
                "layer",
                "create",
                "assets",
                "--visibility",
                "asset",
                "--paths",
                "assets/**",
                "--max-cache-gb",
                "25",
            ],
        ),
        "layr layer create assets",
    );
    assert!(
        create_asset.contains("asset layer 'assets'") && create_asset.contains("25GiB"),
        "unexpected create asset output: {create_asset}"
    );
    let list_out = assert_ok(&run_layr(&home, Some(&main_dir), &["layer", "ls"]), "layr layer ls");
    assert!(
        list_out.contains("assets") && list_out.contains("asset") && list_out.contains("max_cache_gb=25GiB"),
        "layer ls should show asset layer & max_cache_gb: {list_out}"
    );

    // Reject invalid --max-cache-gb on private layer
    let bad_cap = run_layr(
        &home,
        Some(&main_dir),
        &["layer", "create", "badpriv", "--visibility", "private", "--max-cache-gb", "5"],
    );
    assert!(!bad_cap.status.success(), "--max-cache-gb must be rejected for private layer");

    // 2. Pin / pins (--json) / unpin
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["layer", "pin", "assets", "assets/hero.glb"]),
        "layr layer pin",
    );
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["layer", "pin", "assets", "assets/models/"]),
        "layr layer pin dir",
    );
    let pins_json = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "layer", "pins", "assets"]),
        "layr layer pins --json",
    );
    let parsed_pins: serde_json::Value = serde_json::from_str(&pins_json).unwrap();
    assert_eq!(parsed_pins.as_array().unwrap().len(), 2);

    assert_ok(
        &run_layr(&home, Some(&main_dir), &["layer", "unpin", "assets", "assets/hero.glb"]),
        "layr layer unpin",
    );
    let pins_after = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "layer", "pins"]),
        "layr layer pins after unpin",
    );
    let parsed_after: serde_json::Value = serde_json::from_str(&pins_after).unwrap();
    assert_eq!(parsed_after.as_array().unwrap().len(), 1);

    // 3. Import an existing local Git repository via `layr layer create --from-git`
    let src_git = tmp_dir("v2-6-from-git");
    assert!(Command::new("git").args(["init", "-b", "main"]).current_dir(&src_git).status().unwrap().success());
    assert!(Command::new("git").args(["config", "user.name", "Test"]).current_dir(&src_git).status().unwrap().success());
    assert!(Command::new("git").args(["config", "user.email", "test@layr.local"]).current_dir(&src_git).status().unwrap().success());
    fs::create_dir_all(src_git.join("internal")).unwrap();
    fs::write(src_git.join("internal/secret_sauce.txt"), "top-tier algorithm\n").unwrap();
    assert!(Command::new("git").args(["add", "."]).current_dir(&src_git).status().unwrap().success());
    assert!(Command::new("git").args(["commit", "-m", "initial internal"]).current_dir(&src_git).status().unwrap().success());

    let import_out = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &[
                "layer",
                "create",
                "internal",
                "--from-git",
                src_git.to_str().unwrap(),
                "--paths",
                "internal/**",
            ],
        ),
        "layr layer create --from-git",
    );
    assert!(
        import_out.contains("git-backed access layer 'internal'") && import_out.contains("imported tip="),
        "unexpected --from-git output: {import_out}"
    );

    // 4. `layr trust remote add --sync continuous` and `layr trust remote list`
    let add_remote = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &[
                "trust",
                "remote",
                "add",
                "studio-peer",
                "peer://127.0.0.1:7420",
                "--sync",
                "continuous",
                "--local",
            ],
        ),
        "layr trust remote add --sync continuous",
    );
    assert!(add_remote.contains("sync=continuous"), "add remote output: {add_remote}");

    let list_remotes = assert_ok(
        &run_layr(&home, Some(&main_dir), &["trust", "remote", "list"]),
        "layr trust remote list",
    );
    assert!(
        list_remotes.contains("studio-peer") && list_remotes.contains("sync=continuous"),
        "remote list should display sync=continuous: {list_remotes}"
    );

    // Verify workspace version matches compiled package version
    let ver = assert_ok(&run_layr(&home, Some(&main_dir), &["sys", "version"]), "layr sys version");
    assert!(
        ver.contains(env!("CARGO_PKG_VERSION")),
        "expected version {}, got: {ver}",
        env!("CARGO_PKG_VERSION")
    );

    let _ = fs::remove_dir_all(&src_git);
    let _ = fs::remove_dir_all(&home);
}
