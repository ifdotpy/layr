use crate::support::{layr_ok, run_layr, tmp_dir};
use std::fs;

#[test]
fn status_rechecks_live_paths_and_tracks_the_current_merge_base() {
    let home = tmp_dir("overlap");
    let dir = |name: &str| home.join("projects/app/lines").join(name);
    let run = |line: &str, args: &[&str]| layr_ok(&home, Some(&dir(line)), args);
    let json = |line: &str, args: &[&str]| serde_json::from_str::<serde_json::Value>(&run(line, args)).unwrap();
    layr_ok(&home, None, &["new", "app"]);
    fs::write(dir("main/x"), "base").unwrap();
    run("main", &["snap", "-m", "base"]);
    for line in ["viewer", "a"] {
        run("main", &["fork", line]);
    }
    fs::write(dir("viewer/x"), "viewer").unwrap();
    fs::write(dir("a/x"), "live").unwrap();
    assert!(run("viewer", &["status"]).contains("also dirty in: a"));
    run("a", &["status"]);
    fs::write(dir("a/x"), "base").unwrap();
    assert_eq!(json("viewer", &["--json", "status"])["overlaps"], serde_json::json!({}));
    fs::write(dir("a/x"), "saved").unwrap();
    run("a", &["snap", "-m", "edit"]);
    run("a", &["fork", "stack", "--from", "a"]);
    fs::write(dir("stack/y"), "independent").unwrap();
    run("stack", &["snap", "-m", "more"]);
    let status = run("viewer", &["status"]);
    assert!(status.contains("unlanded in: a, stack") && !status.contains("also dirty in"));
    run("a", &["land"]);
    assert_eq!(json("stack", &["--json", "status"])["unlanded_paths"], serde_json::json!(["y"]));
    assert_eq!(json("viewer", &["--json", "status"])["overlaps"], serde_json::json!({}));
    assert_eq!(json("viewer", &["--json", "status", "x"])["matches"], serde_json::json!([]));
    let lines = json("viewer", &["--json", "line", "list"]);
    let stack = lines.as_array().unwrap().iter().find(|row| row["name"] == "stack").unwrap();
    assert_eq!(stack["unlanded_paths"], serde_json::json!(["y"]));

    fs::write(dir("stack/.gitignore"), "extra\n").unwrap();
    for line in ["viewer", "stack"] {
        fs::write(dir(line).join("extra"), "untracked").unwrap();
    }
    assert_eq!(json("viewer", &["--json", "status", "extra"])["matches"], serde_json::json!([]));
    assert_eq!(json("viewer", &["--json", "status"])["overlaps"], serde_json::json!({}));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir("main/x"), dir("main/link")).unwrap();
        run("main", &["snap", "-m", "tracked absolute link"]);
        run("main", &["fork", "copy", "--from-line", "main"]);
        assert_eq!(fs::read_link(dir("copy/link")).unwrap(), dir("main/x"));
    }
    fs::write(dir("main/layr.toml"), "[caches.bad]\npath='../invalid'\nadapter='none'\n").unwrap();
    run("main", &["snap", "-m", "invalid cache"]);
    assert!(!run_layr(&home, Some(&dir("main")), &["--json", "fork", "retry"]).status.success());
    assert!(!dir("retry").exists());
    fs::remove_file(dir("main/layr.toml")).unwrap();
    run("main", &["snap", "-m", "remove invalid cache"]);
    run("main", &["fork", "retry"]);
    fs::remove_dir_all(home).unwrap();
}

/// Inactive (>7d) siblings fold in `status` unless `--all-overlaps` is passed; fresh edits, dir deletes, or outside-path edits a line's own scan recorded expand them.
#[test]
fn stale_overlaps_fold_by_default_and_expand_with_all_overlaps() {
    let home = tmp_dir("stale-overlap");
    let dir = |name: &str| home.join("projects/app/lines").join(name);
    let run = |line: &str, args: &[&str]| layr_ok(&home, Some(&dir(line)), args);
    let json = |line: &str, args: &[&str]| serde_json::from_str::<serde_json::Value>(&run(line, args)).unwrap();
    layr_ok(&home, None, &["new", "app"]);
    fs::write(dir("main/x"), "base\n").unwrap();
    fs::write(dir("main/y"), "other\n").unwrap();
    fs::create_dir_all(dir("main/d")).unwrap();
    fs::write(dir("main/d/f"), "dirfile\n").unwrap();
    run("main", &["snap", "-m", "base"]);
    for line in ["viewer", "fresh", "stale", "stale-del"] {
        run("main", &["fork", line]);
    }
    fs::write(dir("viewer/x"), "viewer\n").unwrap();
    fs::write(dir("viewer/d/f"), "viewer-d\n").unwrap();
    fs::write(dir("fresh/x"), "fresh\n").unwrap();
    fs::write(dir("stale/x"), "stale\n").unwrap();
    run("stale", &["snap", "-m", "old commit"]);
    fs::write(dir("stale-del/d/f"), "old-d\n").unwrap();
    run("stale-del", &["snap", "-m", "old del commit"]);

    let old_ts = layr_core::now_unix() - 14 * 86_400;
    let conn = rusqlite::Connection::open(home.join("projects/app/meta.sqlite")).unwrap();
    conn.execute("UPDATE lines SET created_at = ?1 WHERE name IN ('stale', 'stale-del')", [old_ts]).unwrap();
    conn.execute(
        "UPDATE commits SET timestamp = ?1 WHERE message_blob IN (X'6f6c6420636f6d6d6974', X'6f6c642064656c20636f6d6d6974')",
        [old_ts],
    )
    .unwrap();
    drop(conn);

    let human = run("viewer", &["status"]);
    assert!(human.contains("also dirty in: fresh") && !human.contains("unlanded in: stale"), "{human}");
    assert!(human.contains("2 inactive >7d:") && human.contains("--all-overlaps"), "{human}");
    let default_json = json("viewer", &["--json", "status"]);
    assert_eq!(default_json["overlaps"]["x"], serde_json::json!(["fresh"]));
    assert_eq!(default_json["stale_overlap_lines"], serde_json::json!(["stale", "stale-del"]));

    let all_json = json("viewer", &["--json", "status", "--all-overlaps"]);
    assert_eq!(all_json["overlaps"]["x"], serde_json::json!(["fresh", "stale"]));
    assert_eq!(all_json["overlaps"]["d/f"], serde_json::json!(["stale-del"]));
    assert!(all_json.get("stale_overlap_lines").is_none());

    // Whole-directory deletion (`rm -rf d`) on the overlapping path and a fresh edit outside it (`y`) both
    // expand their siblings. Status does not scan sibling workspaces: the edit outside counts once a scan
    // of that line (its own `status`, `snap`, `diff`) records its write activity.
    fs::remove_dir_all(dir("stale-del/d")).unwrap();
    fs::write(dir("stale/y"), "fresh outside overlap\n").unwrap();
    run("stale", &["status"]);
    let reactivated = json("viewer", &["--json", "status"]);
    assert_eq!(reactivated["overlaps"]["x"], serde_json::json!(["fresh", "stale"]));
    assert_eq!(reactivated["overlaps"]["d/f"], serde_json::json!(["stale-del"]));
    assert!(reactivated.get("stale_overlap_lines").is_none());
    let _ = fs::remove_dir_all(home);
}
