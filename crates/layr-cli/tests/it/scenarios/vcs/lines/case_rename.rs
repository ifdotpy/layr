//! A case-only rename (`Foo.txt` to `foo.txt`) on a case-insensitive volume is a rename, not a
//! gap in the directory listing: `status` reports it and `snap` commits it.
#![cfg(unix)]

use std::fs;
use std::process::Command;

use crate::support::RepoFixture;

#[test]
fn case_only_rename_is_reported_and_committed() {
    let fx = RepoFixture::init("case-rename", "demo");
    let main = &fx.main;
    fs::write(main.join("Foo.txt"), "foo\n").unwrap();
    fx.layr(main, ["snap", "-m", "foo"]).ok().unwrap();
    if !main.join("foo.txt").exists() {
        eprintln!("skipped (case-sensitive volume: a case-only rename is two names)");
        return;
    }
    fs::rename(main.join("Foo.txt"), main.join("foo.txt")).unwrap();
    let out = fx.layr(main, ["--json", "status"]).ok().unwrap();
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let changes: Vec<(String, String)> = v["changes_by_layer"]["main"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["path"].as_str().unwrap().to_owned(), c["kind"].as_str().unwrap().to_owned()))
        .collect();
    assert!(
        changes.contains(&("foo.txt".into(), "Added".into())) && changes.contains(&("Foo.txt".into(), "Deleted".into())),
        "{changes:?}"
    );
    fx.layr(main, ["snap", "-m", "rename"]).ok().unwrap();
    let tracked = Command::new("git").current_dir(main).args(["ls-files"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&tracked.stdout), "foo.txt\n");
}
