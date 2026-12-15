//! Canonical `--json` CLI contract snapshots via `insta` with pre-redaction type validation.
// # ci: macos overlayfs

use std::fs;

use crate::support::{layr_bin, sandbox};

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

/// Canonical `layr status --json` and `layr log --json` shapes remain backward-compatible.
#[test]
fn canonical_status_and_log_json_match_insta_contracts() {
    let sb = sandbox("insta-json-contracts");
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    fs::write(main.join("hello.txt"), "hello\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "initial commit"])
        .ok()
        .unwrap();

    let status_out = sb
        .layr(layr_bin(), Some(&main), ["status", "--json"])
        .ok()
        .unwrap();
    let status_val: serde_json::Value = serde_json::from_str(&status_out.stdout).unwrap();
    let status_head = assert_hex_oid(&status_val["layer_heads"]["main"], "status.layer_heads.main");

    insta::assert_json_snapshot!("cli_status_clean", status_val, {
        ".path" => "[path]",
        ".layer_heads.main" => "[oid]",
        ".head_oid" => "[oid]",
    });

    let log_out = sb
        .layr(layr_bin(), Some(&main), ["log", "--json"])
        .ok()
        .unwrap();
    let log_val: serde_json::Value = serde_json::from_str(&log_out.stdout).unwrap();
    let commits = log_val.as_array().expect("log --json must be an array");
    assert_eq!(commits.len(), 1, "expected 1 commit in log: {log_val}");
    let log_oid = assert_hex_oid(&commits[0]["oid"], "log[0].oid");
    assert_eq!(log_oid, status_head, "log[0].oid must match status.layer_heads.main");
    assert_hex_oid(&commits[0]["tree_id"], "log[0].tree_id");
    assert!(
        commits[0]["change_id"].as_str().is_some_and(|s| !s.is_empty()),
        "log[0].change_id must be a non-empty string: {}",
        commits[0]
    );
    assert!(
        commits[0]["timestamp"].as_i64().is_some_and(|t| t > 1_000_000_000),
        "log[0].timestamp must be a positive unix timestamp: {}",
        commits[0]
    );

    insta::assert_json_snapshot!("cli_log_single_commit", log_val, {
        "[].oid" => "[oid]",
        "[].tree_id" => "[tree_id]",
        "[].change_id" => "[change_id]",
        "[].created_at" => "[ts]",
        "[].timestamp" => "[ts]",
        "[].author" => "[author]",
        "[].parents[]" => "[oid]",
    });
}
