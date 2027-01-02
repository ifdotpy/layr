//! Functional safety invariants preserved from the legacy line scenarios:
//! racy-edit `stat_cache` detection, same-head checkpoint rollback permissions,
//! directory-to-symlink `undo`, encrypted layer widening isolation, and nested Cargo glob promotion.

use std::fs;

use layr_testkit::{Cost, fixtures};

use crate::support::RepoFixture;

fn require_trusted_ctime(fx: &RepoFixture, test_name: &str) -> bool {
    if layr_objects::fsutil::path_has_trusted_ctime(&fx.main) {
        return true;
    }
    assert!(
        layr_testkit::TestConfig::current().tmpfs_lane,
        "`{test_name}` requires a trusted-ctime filesystem (got {}); run on disk or under --profile ci-tmpfs",
        fx.main.display()
    );
    false
}

fn advance_fs_tick(fx: &RepoFixture) {
    let tick = fx.sb.home().join(".tick");
    fs::write(&tick, "").unwrap();
    layr_objects::fsutil::advance_clock_marker(&tick).unwrap();
}

/// A cached stat never hides a change made right after the scan that cached it: an edit in the
/// same second, a size- and mtime-preserving edit, `chmod +x`, and a replaced inode.
#[test]
fn stat_cache_detects_immediate_changes_that_keep_size_and_mtime() {
    use std::os::unix::fs::PermissionsExt;
    let fx = RepoFixture::init("stat-cache-racy-edits", "demo");
    if !require_trusted_ctime(&fx, "stat_cache_detects_immediate_changes_that_keep_size_and_mtime") {
        return;
    }
    fixtures::seed_synthetic_rs_tree(&fx.main, 20).unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    let warm = |fx: &RepoFixture| {
        advance_fs_tick(fx);
        fx.layr(&fx.main, ["status"]).ok().unwrap();
        let (_, c) = fx.layr(&fx.main, ["status"]).measure().unwrap();
        assert_eq!(c.get(Cost::FilesHashed), 0);
    };
    let assert_dirty = |fx: &RepoFixture, rel: &str| {
        let out = fx.layr(&fx.main, ["status"]).ok().unwrap().stdout;
        assert!(out.contains(rel), "status must report {rel}:\n{out}");
    };
    let same_size_edit = |path: &std::path::Path, from: &str, to: &str| {
        let mtime = fs::metadata(path).unwrap().modified().unwrap();
        let text = fs::read_to_string(path).unwrap().replace(from, to);
        fs::write(path, text).unwrap();
        fs::File::options().write(true).open(path).unwrap().set_modified(mtime).unwrap();
    };

    warm(&fx);
    let a = fx.main.join("pkg_00/f_001.rs");
    let before = fs::metadata(&a).unwrap();
    same_size_edit(&a, "= 1;", "= 9;");
    let after = fs::metadata(&a).unwrap();
    assert_eq!((before.len(), before.modified().unwrap()), (after.len(), after.modified().unwrap()));
    assert_dirty(&fx, "pkg_00/f_001.rs");

    warm(&fx);
    let b = fx.main.join("pkg_00/f_002.rs");
    fs::set_permissions(&b, fs::Permissions::from_mode(0o755)).unwrap();
    assert_dirty(&fx, "pkg_00/f_002.rs");

    warm(&fx);
    let c = fx.main.join("pkg_00/f_003.rs");
    let mtime = fs::metadata(&c).unwrap().modified().unwrap();
    let tmp = fx.main.join("pkg_00/f_003.rs.tmp");
    fs::write(&tmp, fs::read_to_string(&c).unwrap().replace("= 3;", "= 8;")).unwrap();
    fs::File::options().write(true).open(&tmp).unwrap().set_modified(mtime).unwrap();
    fs::rename(&tmp, &c).unwrap();
    assert_dirty(&fx, "pkg_00/f_003.rs");

    advance_fs_tick(&fx);
    fx.layr(&fx.main, ["status"]).ok().unwrap();
    let (out, last) = fx.layr(&fx.main, ["status"]).measure().unwrap();
    assert_eq!(last.get(Cost::FilesHashed), 0);
    for rel in ["pkg_00/f_001.rs", "pkg_00/f_002.rs", "pkg_00/f_003.rs"] {
        assert!(out.stdout.contains(rel), "status must still report {rel}:\n{}", out.stdout);
    }
}

/// Same-head checkpoint rollback survives dirty `layr.toml` re-routing and preserves `0600` perms.
#[test]
fn same_heads_checkpoint_rollback_preserves_rerouted_files_and_private_perms() {
    use std::os::unix::fs::PermissionsExt;
    let fx = RepoFixture::init("cp-rb-safety", "demo");
    fs::create_dir_all(fx.main.join("src")).unwrap();
    fs::write(fx.main.join("src/a.txt"), "main-content\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "init"]).ok().unwrap();
    fx.layr(&fx.main, ["layer", "create", "sec", "--visibility", "private", "--paths", "secrets/**"]).ok().unwrap();
    fx.layr(&fx.main, ["snap", "-m", "add sec layer"]).ok().unwrap();
    fs::create_dir_all(fx.main.join("secrets")).unwrap();
    let sec_file = fx.main.join("secrets/key.txt");
    fs::write(&sec_file, "top-secret\n").unwrap();
    fs::set_permissions(&sec_file, fs::Permissions::from_mode(0o600)).unwrap();
    fx.layr(&fx.main, ["snap", "--layer", "sec", "-m", "commit secret"]).ok().unwrap();

    fx.layr(&fx.main, ["snap", "--checkpoint"]).ok().unwrap();
    let mut cfg = fs::read_to_string(fx.main.join("layr.toml")).unwrap();
    cfg.push_str("\n[layers.rerouted]\nvisibility = \"private\"\npaths = [\"src/**\"]\n");
    fs::write(fx.main.join("layr.toml"), cfg).unwrap();
    fs::remove_file(&sec_file).unwrap();

    fx.layr(&fx.main, ["undo", "--checkpoint", "1"]).ok().unwrap();
    assert_eq!(fs::read_to_string(fx.main.join("src/a.txt")).unwrap(), "main-content\n");
    assert_eq!(fs::read_to_string(&sec_file).unwrap(), "top-secret\n");
    assert_eq!(fs::metadata(&sec_file).unwrap().permissions().mode() & 0o777, 0o600);
}

/// Directory-to-symlink swap followed by `undo` restores the tracked directory while refusing untracked symlink ancestors.
#[test]
fn directory_to_symlink_swap_undo_restores_directory_and_refuses_untracked_ancestor() {
    use std::os::unix::fs::symlink;
    let fx = RepoFixture::init("dir-symlink-undo", "demo");
    fs::create_dir_all(fx.main.join(".vscode/sub")).unwrap();
    fs::create_dir_all(fx.main.join(".zed")).unwrap();
    fs::write(fx.main.join(".vscode/extensions.json"), "{\"rec\":[\"a\"]}\n").unwrap();
    fs::write(fx.main.join(".vscode/sub/nested.json"), "{\"n\":1}\n").unwrap();
    fs::write(fx.main.join(".zed/extensions.json"), "{\"rec\":[\"z\"]}\n").unwrap();
    fs::write(fx.main.join(".zed/sub"), "obstructing regular file in target\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "init dirs"]).ok().unwrap();

    fs::remove_dir_all(fx.main.join(".vscode")).unwrap();
    symlink(".zed", fx.main.join(".vscode")).unwrap();
    fx.layr(&fx.main, ["snap", "-m", "swap vscode dir to symlink"]).ok().unwrap();

    fx.layr(&fx.main, ["undo", "--json"]).ok().unwrap();
    let md = fx.main.join(".vscode").symlink_metadata().unwrap();
    assert!(md.is_dir() && !md.file_type().is_symlink());
    assert_eq!(fs::read_to_string(fx.main.join(".vscode/sub/nested.json")).unwrap(), "{\"n\":1}\n");
    assert!(fx.sb.cmd("git", Some(&fx.main), ["status", "--porcelain"]).ok().unwrap().stdout.trim().is_empty());

    fs::remove_dir_all(fx.main.join(".vscode")).unwrap();
    fx.layr(&fx.main, ["snap", "-m", "delete vscode"]).ok().unwrap();
    symlink(".zed", fx.main.join(".vscode")).unwrap();
    assert!(!fx.layr(&fx.main, ["undo"]).run().unwrap().success);
}

/// Widening an encrypted layer on a feature line isolates siblings until landed, and `undo` restores routing safely.
#[test]
fn feature_line_layer_reroute_isolates_siblings_and_undo_restores_layers() {
    let fx = RepoFixture::init("reroute-isolation", "demo");
    if !require_trusted_ctime(&fx, "feature_line_layer_reroute_isolates_siblings_and_undo_restores_layers") {
        return;
    }
    fs::create_dir_all(fx.main.join("docs/diagrams")).unwrap();
    fs::write(fx.main.join("docs/diagrams/arch.mmd"), "graph TD; A-->B;\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "init docs"]).ok().unwrap();
    fx.layr(&fx.main, ["layer", "create", "secrets", "--visibility", "private", "--paths", "secrets/**"]).ok().unwrap();
    fx.layr(&fx.main, ["snap", "-m", "add secrets layer"]).ok().unwrap();

    fx.layr(&fx.main, ["fork", "other"]).ok().unwrap();
    fx.layr(&fx.main, ["fork", "rr"]).ok().unwrap();
    advance_fs_tick(&fx);
    fx.layr(&fx.line("other"), ["status", "--json"]).ok().unwrap();

    let rr = fx.line("rr");
    let widened = "[layers.secrets]\nvisibility = \"private\"\npaths = [\"secrets/**\", \"docs/diagrams/**\"]\n";
    fs::write(rr.join("layr.toml"), widened).unwrap();
    assert!(!fx.layr(&rr, ["snap", "--layer", "secrets", "-m", "partial"]).run().unwrap().success);
    fx.layr(&rr, ["snap", "--allow-mixed", "-m", "reroute"]).ok().unwrap();
    let (other_st, other_cost) = fx.layr(&fx.line("other"), ["status", "--json"]).measure().unwrap();
    assert!(other_st.json_value().unwrap()["changes_by_layer"].as_object().unwrap().is_empty());
    assert_eq!(other_cost.get(Cost::FilesHashed), 0);

    fx.layr(&rr, ["land", "--json"]).ok().unwrap();
    let leak_file = fx.line("other").join("docs/diagrams/uncommitted-secret.mmd");
    fs::write(&leak_file, "SECRET\n").unwrap();
    let log = fx.layr(&fx.main, ["undo", "--log", "-n", "1", "--json"]).ok().unwrap().json_value().unwrap();
    let land_op = log[0]["op_id"].as_str().unwrap();
    assert!(fx.layr(&fx.main, ["undo", "--op", land_op]).fails().unwrap().stderr.contains("uncommitted-secret.mmd"));
    fs::remove_file(&leak_file).unwrap();
    fx.layr(&fx.main, ["undo", "--op", land_op, "--json"]).ok().unwrap();
}

/// Multi-level Cargo workspace globs promote warm caches across `land` -> `fork` with 0 rebuilt units.
#[test]
fn nested_cargo_workspace_glob_cache_promotion_rebuilds_zero_units() {
    let fx = RepoFixture::init("cargo-nested-glob", "demo");
    if !require_trusted_ctime(&fx, "nested_cargo_workspace_glob_cache_promotion_rebuilds_zero_units")
        || !std::process::Command::new("cargo").arg("--version").output().is_ok_and(|o| o.status.success())
    {
        return;
    }
    let write = |rel: &str, body: &str| {
        let p = fx.main.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    };
    write("layr.toml", "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n");
    write("Cargo.toml", "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*/*\"]\n");
    write("crates/domain/core_a/Cargo.toml", "[package]\nname = \"core_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    write("crates/domain/core_a/src/lib.rs", "pub fn v() -> u32 { 1 }\n");
    write(
        "crates/app/bin_b/Cargo.toml",
        "[package]\nname = \"bin_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ncore_a = { path = \"../../domain/core_a\" }\n",
    );
    write("crates/app/bin_b/src/main.rs", "fn main() { println!(\"{}\", core_a::v()); }\n");
    fx.sb.cmd("cargo", Some(&fx.main), ["generate-lockfile", "--offline"]).ok().unwrap();
    fx.layr(&fx.main, ["snap", "-m", "init nested cargo workspace"]).ok().unwrap();
    fx.sb.cmd("cargo", Some(&fx.main), ["check", "--offline", "--workspace"]).ok().unwrap();
    fx.layr(&fx.main, ["cache", "save", "cargo", "--json"]).ok().unwrap();

    assert_eq!(fx.layr(&fx.main, ["fork", "f1", "--json"]).ok().unwrap().json_value().unwrap()["caches"]["cargo"], "exact");
    let f1 = fx.line("f1");
    fs::write(f1.join("crates/domain/core_a/src/.lib.rs.tmp"), "pub fn v() -> u32 { 2 }\n").unwrap();
    fs::rename(f1.join("crates/domain/core_a/src/.lib.rs.tmp"), f1.join("crates/domain/core_a/src/lib.rs")).unwrap();
    fx.sb.cmd("cargo", Some(&f1), ["check", "--offline", "--workspace"]).ok().unwrap();
    fx.layr(&f1, ["snap", "-m", "bump core_a"]).ok().unwrap();
    fx.layr(&f1, ["cache", "save", "cargo", "--json"]).ok().unwrap();
    fx.layr(&f1, ["land", "--close", "--json"]).ok().unwrap();

    assert_eq!(fx.layr(&fx.main, ["fork", "post", "--json"]).ok().unwrap().json_value().unwrap()["caches"]["cargo"], "exact");
    let check = fx.sb.cmd("cargo", Some(&fx.line("post")), ["check", "-v", "--offline", "--workspace"]).ok().unwrap();
    let rebuilt: Vec<_> = check
        .stderr
        .lines()
        .filter(|l| l.trim_start().starts_with("Compiling ") || l.trim_start().starts_with("Checking "))
        .collect();
    assert!(rebuilt.is_empty(), "post-land fork must rebuild 0 units, got: {rebuilt:?}");
}
