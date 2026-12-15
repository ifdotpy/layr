//! Canonical `--json` CLI contract snapshots via `insta` with pre-redaction type validation
//! covering all 5 core VCS operations: `status`, `log`, `fork`/`line list`/`close`, `snap`,
//! `diff`, and `merge`/`land`.
// # ci: macos overlayfs

use std::fs;
use std::path::Path;

use crate::support::RepoFixture;

fn assert_hex_oid(val: &serde_json::Value, field: &str) -> String {
    let s = val
        .as_str()
        .unwrap_or_else(|| panic!("expected string for {field}, got {val:?}"));
    assert!(
        s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "expected 40-char lowercase hex SHA-1 for {field}, got '{s}'"
    );
    s.to_string()
}

fn assert_unix_ts(val: &serde_json::Value, field: &str) {
    assert!(
        val.as_i64().is_some_and(|t| t > 1_000_000_000),
        "expected positive unix timestamp for {field}, got {val:?}"
    );
}

fn assert_commit_fields(commit: &serde_json::Value, label: &str) -> String {
    let oid = assert_hex_oid(&commit["oid"], &format!("{label}.oid"));
    assert_hex_oid(&commit["tree_id"], &format!("{label}.tree_id"));
    assert!(
        commit["change_id"].as_str().is_some_and(|s| !s.is_empty()),
        "{label}.change_id must be a non-empty string: {commit}"
    );
    assert_unix_ts(&commit["timestamp"], &format!("{label}.timestamp"));
    assert!(
        commit["author"].as_str().is_some_and(|s| !s.is_empty()),
        "{label}.author must be a non-empty string: {commit}"
    );
    let parents = commit["parents"]
        .as_array()
        .unwrap_or_else(|| panic!("{label}.parents must be an array: {commit}"));
    for (i, p) in parents.iter().enumerate() {
        assert_hex_oid(p, &format!("{label}.parents[{i}]"));
    }
    oid
}

fn assert_line_fields(entry: &serde_json::Value, expected_path: &Path, expected_head: &str, label: &str) {
    let head = assert_hex_oid(&entry["layer_heads"]["main"], &format!("{label}.layer_heads.main"));
    assert_eq!(head, expected_head, "{label}.layer_heads.main mismatch");
    let got_path = entry["path"]
        .as_str()
        .unwrap_or_else(|| panic!("{label}.path must be a string: {entry}"));
    assert_eq!(
        Path::new(got_path),
        expected_path,
        "{label}.path must match line directory"
    );
    assert!(
        entry["storage_id"].as_str().is_some_and(|s| !s.is_empty()),
        "{label}.storage_id must be a non-empty string: {entry}"
    );
    assert!(
        entry["change_id"].as_str().is_some_and(|s| s.starts_with("chg-")),
        "{label}.change_id must start with chg-: {entry}"
    );
    assert_unix_ts(&entry["created_at"], &format!("{label}.created_at"));
}

/// Canonical `layr status --json` and `layr log --json` shapes remain backward-compatible.
#[test]
fn canonical_status_and_log_json_match_insta_contracts() {
    let fx = RepoFixture::init("insta-status-log", "demo");
    fs::write(fx.main.join("hello.txt"), "hello\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "initial commit"]).ok().unwrap();

    let status_val = fx.layr(&fx.main, ["status", "--json"]).ok().unwrap().json_value().unwrap();
    let status_head = assert_hex_oid(&status_val["layer_heads"]["main"], "status.layer_heads.main");

    insta::assert_json_snapshot!("cli_status_clean", status_val, {
        ".layer_heads.main" => "[oid]",
    });

    let log_val = fx.layr(&fx.main, ["log", "--json"]).ok().unwrap().json_value().unwrap();
    let commits = log_val.as_array().expect("log --json must be an array");
    assert_eq!(commits.len(), 1, "expected 1 commit in log: {log_val}");
    let log_oid = assert_commit_fields(&commits[0], "log[0]");
    assert_eq!(log_oid, status_head, "log[0].oid must match status.layer_heads.main");

    insta::assert_json_snapshot!("cli_log_single_commit", log_val, {
        "[].oid" => "[oid]",
        "[].tree_id" => "[tree_id]",
        "[].change_id" => "[change_id]",
        "[].timestamp" => "[ts]",
        "[].author" => "[author]",
        "[].parents[]" => "[oid]",
    });
}

/// Dirty `status --json` (added, modified, deleted, ignored, private layer) and `status <path> --json`
/// (`WhoElseReport`) match canonical `insta` contracts.
#[test]
fn canonical_dirty_private_and_overlap_status_json_match_insta_contracts() {
    let fx = RepoFixture::init("insta-dirty-status", "demo");
    fx.layr(&fx.main, ["layer", "create", "private", "--paths", ".secret/*"])
        .ok()
        .unwrap();
    fs::write(fx.main.join(".gitignore"), "*.tmp\n").unwrap();
    fs::write(fx.main.join("keep.txt"), "v1\n").unwrap();
    fs::write(fx.main.join("drop.txt"), "bye\n").unwrap();
    fx.layr(&fx.main, ["snap", "--layer", "main", "-m", "base"]).ok().unwrap();

    // Fork a sibling editing `keep.txt` so `status keep.txt --json` surfaces an active sibling overlap.
    fx.layr(&fx.main, ["fork", "peer"]).ok().unwrap();
    let peer = fx.line("peer");
    fs::write(peer.join("keep.txt"), "peer edit\n").unwrap();

    // Create added, modified, deleted, ignored, and private files in `main`.
    fs::write(fx.main.join("keep.txt"), "v2\n").unwrap();
    fs::write(fx.main.join("added.txt"), "new\n").unwrap();
    fs::remove_file(fx.main.join("drop.txt")).unwrap();
    fs::write(fx.main.join("scratch.tmp"), "ignored\n").unwrap();
    fs::create_dir_all(fx.main.join(".secret")).unwrap();
    fs::write(fx.main.join(".secret/api.env"), "TOKEN=xyz\n").unwrap();

    let dirty_val = fx.layr(&fx.main, ["status", "--json"]).ok().unwrap().json_value().unwrap();
    assert_hex_oid(&dirty_val["layer_heads"]["main"], "dirty.layer_heads.main");
    insta::assert_json_snapshot!("cli_status_dirty_private", dirty_val, {
        ".layer_heads.main" => "[oid]",
    });

    let who_val = fx
        .layr(&fx.main, ["status", "keep.txt", "--json"])
        .ok()
        .unwrap()
        .json_value()
        .unwrap();
    insta::assert_json_snapshot!("cli_status_who_else", who_val);
}

/// `fork --json`, `line list --json`, `snap --json`, `diff --json`, `merge --json`, and `close --json`
/// match canonical `insta` contracts with full pre-redaction type & relationship validation.
#[test]
fn canonical_fork_snap_diff_merge_and_close_json_match_insta_contracts() {
    let fx = RepoFixture::init("insta-core-ops", "demo");
    fs::write(fx.main.join("a.txt"), "line1\nline2\n").unwrap();
    fs::write(fx.main.join("b.txt"), "orig\n").unwrap();

    // 1. `snap --json`
    let snap_val = fx
        .layr(&fx.main, ["snap", "-m", "base", "--json"])
        .ok()
        .unwrap()
        .json_value()
        .unwrap();
    let snap_arr = snap_val.as_array().expect("snap --json must return commit array");
    assert_eq!(snap_arr.len(), 1);
    let base_oid = assert_commit_fields(&snap_arr[0], "snap[0]");
    insta::assert_json_snapshot!("cli_snap_commit", snap_val, {
        "[].oid" => "[oid]",
        "[].tree_id" => "[tree_id]",
        "[].change_id" => "[change_id]",
        "[].timestamp" => "[ts]",
        "[].author" => "[author]",
        "[].parents[]" => "[oid]",
    });

    // 2. `fork --json` and `line list --json`
    let fork_val = fx
        .layr(&fx.main, ["fork", "topic", "--json"])
        .ok()
        .unwrap()
        .json_value()
        .unwrap();
    let topic = fx.line("topic");
    assert_line_fields(&fork_val, &topic, &base_oid, "fork");
    insta::assert_json_snapshot!("cli_fork_line", fork_val, {
        ".path" => "[path]",
        ".storage_id" => "[storage_id]",
        ".change_id" => "[change_id]",
        ".created_at" => "[ts]",
        ".layer_heads.main" => "[oid]",
    });

    let list_val = fx
        .layr(&fx.main, ["line", "list", "--json"])
        .ok()
        .unwrap()
        .json_value()
        .unwrap();
    let list_arr = list_val.as_array().unwrap();
    assert_eq!(list_arr.len(), 2);
    for entry in list_arr {
        let name = entry["name"].as_str().expect("line list entry name");
        let expected_path = if name == "main" { &fx.main } else { &topic };
        assert_line_fields(entry, expected_path, &base_oid, &format!("line_list[{name}]"));
    }
    insta::assert_json_snapshot!("cli_line_list", list_val, {
        "[].path" => "[path]",
        "[].storage_id" => "[storage_id]",
        "[].change_id" => "[change_id]",
        "[].created_at" => "[ts]",
        "[].layer_heads.main" => "[oid]",
    });

    // 3. `diff --json` (working + rev-range)
    fs::write(topic.join("a.txt"), "line1\nline2-topic\n").unwrap();
    let diff_work = fx
        .layr(&topic, ["diff", "--full", "--json"])
        .ok()
        .unwrap()
        .json_value()
        .unwrap();
    insta::assert_json_snapshot!("cli_diff_working", diff_work);

    fx.layr(&topic, ["snap", "-m", "topic edit"]).ok().unwrap();
    let diff_rev = fx
        .layr(&topic, ["diff", "@^..@", "--full", "--json"])
        .ok()
        .unwrap()
        .json_value()
        .unwrap();
    insta::assert_json_snapshot!("cli_diff_rev_range", diff_rev);

    // 4. Clean 3-way `merge --json`
    fs::write(fx.main.join("b.txt"), "main-edit\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "main edit"]).ok().unwrap();
    let main_before_merge = fx.layr(&fx.main, ["rev-parse", "@"]).ok().unwrap().stdout.trim().to_string();
    assert_ne!(main_before_merge, base_oid);
    let merge_val = fx
        .layr(&fx.main, ["merge", "topic", "--json"])
        .ok()
        .unwrap()
        .json_value()
        .unwrap();
    assert_eq!(merge_val["has_conflicts"], false);
    assert_eq!(
        assert_hex_oid(&merge_val["base_oid"], "merge.base_oid"),
        main_before_merge,
        "merge.base_oid must equal pre-merge main head"
    );
    let merged_oid = assert_hex_oid(&merge_val["commit_oid"], "merge.commit_oid");
    assert_ne!(merged_oid, main_before_merge);
    insta::assert_json_snapshot!("cli_merge_clean", merge_val, {
        ".base_oid" => "[oid]",
        ".commit_oid" => "[oid]",
    });

    // 5. `close --json`
    let close_val = fx
        .layr(&fx.main, ["close", "topic", "--json"])
        .ok()
        .unwrap()
        .json_value()
        .unwrap();
    insta::assert_json_snapshot!("cli_close_line", close_val);
}
