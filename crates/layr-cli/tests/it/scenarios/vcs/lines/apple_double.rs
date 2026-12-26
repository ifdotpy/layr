//! `snap` leaves out only real macOS AppleDouble sidecars (`._name` files with the AppleDouble
//! magic number). A user file or link that merely has a `._` name is committed like any other.
#![cfg(unix)]

use std::fs;
use std::process::Command;

use crate::support::RepoFixture;

#[test]
fn snap_skips_apple_double_sidecars_but_commits_files_named_like_them() {
    let fx = RepoFixture::init("apple-double", "demo");
    let main = &fx.main;
    fs::write(main.join("photo.jpg"), "jpg").unwrap();
    fs::write(main.join("._photo.jpg"), [0x00, 0x05, 0x16, 0x07, 0x00, 0x02, 0x00, 0x00, 0, 0]).unwrap();
    fs::write(main.join("._config.json"), "{}\n").unwrap();
    std::os::unix::fs::symlink("photo.jpg", main.join("._link")).unwrap();
    fx.layr(main, ["snap", "-m", "files"]).ok().unwrap();
    let out = Command::new("git").current_dir(main).args(["ls-files"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "._config.json\n._link\nphoto.jpg\n");
    let status = fx.layr(main, ["--json", "status"]).ok().unwrap();
    let v: serde_json::Value = serde_json::from_str(&status.stdout).unwrap();
    assert!(v["changes_by_layer"].as_object().unwrap().values().all(|c| c.as_array().unwrap().is_empty()), "{v}");

    // A sibling probing this path must agree with the full scan.
    fx.layr(main, ["fork", "sibling"]).ok().unwrap();
    let probe = || {
        let out = fx.layr(&fx.line("sibling"), ["--json", "status", "._photo.jpg"]).ok().unwrap();
        serde_json::from_str::<layr_api::WhoElseReport>(&out.stdout).unwrap().matches
    };
    assert!(probe().is_empty());
    fs::write(main.join("._photo.jpg"), "user data").unwrap();
    let matches = probe();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].line, "main");
}
