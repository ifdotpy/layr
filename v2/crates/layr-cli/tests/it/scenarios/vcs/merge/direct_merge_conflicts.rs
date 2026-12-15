//! Direct `layr merge` conflict materialization, resolution, and layered-merge isolation.

use std::collections::BTreeSet;
use std::fs;

use crate::support::RepoFixture;

/// Direct `layr merge <line>` on divergent edits materializes diff3 conflict markers with both
/// parents recorded, resolves cleanly via edit + `snap --amend` (preserving both parents), and
/// keeps private layers completely isolated in both public commit trees and working tree.
#[test]
fn direct_merge_materializes_conflicts_resolves_and_preserves_layer_isolation() {
    let fx = RepoFixture::init("direct-merge-conflicts", "app");
    fx.layr(&fx.main, ["layer", "create", "private", "--paths", ".secret/*"])
        .ok()
        .unwrap();

    fs::write(fx.main.join("shared.txt"), "line1\nbase\nline3\n").unwrap();
    fs::create_dir_all(fx.main.join(".secret")).unwrap();
    fs::write(fx.main.join(".secret/token.env"), "MAIN_SECRET=1\n").unwrap();
    fx.layr(&fx.main, ["snap", "--layer", "main", "-m", "base main"])
        .ok()
        .unwrap();
    fx.layr(&fx.main, ["snap", "--layer", "private", "-m", "base priv"])
        .ok()
        .unwrap();

    // Diverge `topic` and `main` on the same line of `shared.txt`, plus distinct private edits.
    fx.layr(&fx.main, ["fork", "topic"]).ok().unwrap();
    let topic = fx.line("topic");
    fs::write(topic.join("shared.txt"), "line1\ntopic-change\nline3\n").unwrap();
    fs::write(topic.join(".secret/token.env"), "TOPIC_SECRET=2\n").unwrap();
    fx.layr(&topic, ["snap", "--layer", "main", "-m", "topic main"])
        .ok()
        .unwrap();
    fx.layr(&topic, ["snap", "--layer", "private", "-m", "topic priv"])
        .ok()
        .unwrap();

    fs::write(fx.main.join("shared.txt"), "line1\nmain-change\nline3\n").unwrap();
    fx.layr(&fx.main, ["snap", "--layer", "main", "-m", "main edit"])
        .ok()
        .unwrap();

    let st_before = fx.layr(&fx.main, ["status", "--json"]).ok().unwrap().json_value().unwrap();
    let main_before = st_before["layer_heads"]["main"].as_str().unwrap().to_string();
    let priv_before = st_before["layer_heads"]["private"].as_str().unwrap().to_string();
    let topic_head = fx.layr(&topic, ["rev-parse", "@"]).ok().unwrap().stdout.trim().to_string();
    let expected_parents: BTreeSet<&str> = [main_before.as_str(), topic_head.as_str()].into_iter().collect();

    // Direct `layr merge topic --json` materializes first-class diff3 conflict markers (ADR-0004).
    let merge_out = fx.layr(&fx.main, ["merge", "topic", "--json"]).run().unwrap();
    let merge_val: serde_json::Value = serde_json::from_str(&merge_out.stdout)
        .unwrap_or_else(|e| panic!("expected JSON from `layr merge`: {e}\nstdout={}\nstderr={}", merge_out.stdout, merge_out.stderr));
    assert_eq!(merge_val["has_conflicts"], true, "expected conflict report: {merge_val}");

    let conflicted = fs::read_to_string(fx.main.join("shared.txt")).unwrap();
    let expected_block = "main-change\n||||||| base\nbase\n=======\ntopic-change\n";
    assert!(
        conflicted.contains("<<<<<<<")
            && conflicted.contains(expected_block)
            && conflicted.contains(">>>>>>>"),
        "expected ordered diff3 conflict block in shared.txt, got:\n{conflicted}"
    );

    // Verify conflicted merge commit recorded exact 2 parents and flagged `head_has_conflicts`.
    let log_conflicted = fx.layr(&fx.main, ["log", "-n", "1", "--json"]).ok().unwrap().json_value().unwrap();
    let merge_commit = &log_conflicted.as_array().unwrap()[0];
    let merge_oid = merge_commit["oid"].as_str().unwrap().to_string();
    assert_eq!(merge_commit["has_conflicts"], true, "merge commit must mark has_conflicts=true: {merge_commit}");
    let merge_parents_arr = merge_commit["parents"].as_array().unwrap();
    assert_eq!(merge_parents_arr.len(), 2, "conflicted merge commit must have exact 2 parents: {merge_commit}");
    let merge_parents: BTreeSet<&str> = merge_parents_arr
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert_eq!(merge_parents, expected_parents, "conflicted merge commit must have exact 2 parents: {merge_commit}");

    let st_conflicted = fx.layr(&fx.main, ["status", "--json"]).ok().unwrap().json_value().unwrap();
    assert_eq!(
        st_conflicted["head_has_conflicts"], true,
        "status must report head_has_conflicts=true before resolution: {st_conflicted}"
    );

    // Inspect the FULL public merge commit tree (not just changed paths) for private-layer leakage.
    let repo = layr_core::Repo::open(fx.sb.home(), "app").unwrap();
    let merge_rec = repo.get_commit(&merge_oid).unwrap().expect("conflicted merge commit record");
    let merge_files = repo.read_commit_files(&merge_rec).unwrap();
    assert!(
        merge_files.keys().all(|k| !k.starts_with(".secret/")),
        "private file leaked into conflicted merge commit tree: {:?}",
        merge_files.keys().collect::<Vec<_>>()
    );

    // Resolve by writing clean content and running `snap --amend` (preserves both merge parents).
    fs::write(fx.main.join("shared.txt"), "line1\nresolved\nline3\n").unwrap();
    fx.layr(&fx.main, ["snap", "--amend", "--layer", "main", "-m", "resolve shared.txt"])
        .ok()
        .unwrap();

    // Verify final resolved commit retains exact 2 parents, clears conflict flag, and cleans status.
    let log_resolved = fx.layr(&fx.main, ["log", "-n", "1", "--json"]).ok().unwrap().json_value().unwrap();
    let resolved_commit = &log_resolved.as_array().unwrap()[0];
    let resolved_oid = resolved_commit["oid"].as_str().unwrap().to_string();
    assert_eq!(resolved_commit["has_conflicts"], false, "resolved commit must clear has_conflicts: {resolved_commit}");
    let resolved_parents_arr = resolved_commit["parents"].as_array().unwrap();
    assert_eq!(
        resolved_parents_arr.len(),
        2,
        "resolved merge commit must preserve exact 2 parents: {resolved_commit}"
    );
    let resolved_parents: BTreeSet<&str> = resolved_parents_arr
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert_eq!(
        resolved_parents, expected_parents,
        "resolved merge commit must preserve exact 2 parents: {resolved_commit}"
    );

    let st_after = fx.layr(&fx.main, ["status", "--json"]).ok().unwrap().json_value().unwrap();
    assert!(
        st_after["changes_by_layer"].as_object().unwrap().is_empty(),
        "status must be clean after resolution: {st_after}"
    );
    assert_ne!(
        st_after["head_has_conflicts"], true,
        "head_has_conflicts must be cleared after resolution: {st_after}"
    );
    assert_eq!(
        st_after["layer_heads"]["private"].as_str(),
        Some(priv_before.as_str()),
        "private layer head must be untouched by public merge: {st_after}"
    );

    // Inspect FULL resolved public commit tree and working-tree private payload.
    let resolved_rec = repo.get_commit(&resolved_oid).unwrap().expect("resolved commit record");
    let resolved_files = repo.read_commit_files(&resolved_rec).unwrap();
    assert!(
        resolved_files.keys().all(|k| !k.starts_with(".secret/")),
        "private file leaked into resolved commit tree: {:?}",
        resolved_files.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        resolved_files.get("shared.txt").map(|f| f.bytes.as_slice()),
        Some(&b"line1\nresolved\nline3\n"[..]),
        "resolved content must be committed in main tree"
    );
    assert_eq!(fs::read_to_string(fx.main.join("shared.txt")).unwrap(), "line1\nresolved\nline3\n");
    assert_eq!(
        fs::read_to_string(fx.main.join(".secret/token.env")).unwrap(),
        "MAIN_SECRET=1\n",
        "main's private working file must remain untouched"
    );
}

/// `layr land` and `layr land --preview` refuse to land a branch whose `base..head` range contains
/// an intermediate commit marked `has_conflicts = true`, even if the tip commit is clean.
#[test]
fn land_refuses_intermediate_conflicted_commit_in_range() {
    let fx = RepoFixture::init("land-range-conflict", "app");
    fs::write(fx.main.join("f.txt"), "base\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "base"]).ok().unwrap();

    fx.layr(&fx.main, ["fork", "topic"]).ok().unwrap();
    let topic = fx.line("topic");
    fs::write(topic.join("f.txt"), "topic\n").unwrap();
    fx.layr(&topic, ["snap", "-m", "topic edit"]).ok().unwrap();

    fs::write(fx.main.join("f.txt"), "main\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "main edit"]).ok().unwrap();

    // Create a conflicted merge commit on `topic`, then add a clean follow-up commit WITHOUT amending.
    let merge = fx.layr(&topic, ["merge", "main", "--json"]).run().unwrap();
    let merge_v: serde_json::Value = serde_json::from_str(&merge.stdout).unwrap();
    assert_eq!(merge_v["has_conflicts"], true, "{merge_v}");
    fs::write(topic.join("f.txt"), "resolved\n").unwrap();
    fx.layr(&topic, ["snap", "-m", "resolve as follow-up"]).ok().unwrap();

    let preview = fx.layr(&topic, ["land", "--target", "main", "--preview", "--json"]).run().unwrap();
    let pv: serde_json::Value = serde_json::from_str(&preview.stdout).unwrap();
    assert_eq!(pv["status"], "conflict", "{pv}");
    assert!(pv["conflicted_commit"].as_str().is_some(), "{pv}");
    assert!(pv["apply"].is_null(), "{pv}");

    let land_err = fx.layr(&topic, ["land", "--target", "main"]).run().unwrap();
    assert!(!land_err.success, "land must fail when range contains conflicted commit");
    assert!(
        land_err.stderr.contains("unresolved conflicts"),
        "unexpected stderr: {}",
        land_err.stderr
    );

    // `land --queue` must also reject the conflicted range (Opus B3 / Astra #9).
    let queue_err = fx.layr(&topic, ["land", "--queue", "--target", "main"]).run().unwrap();
    assert!(!queue_err.success, "land --queue must fail when range contains conflicted commit");
    assert!(
        queue_err.stderr.contains("unresolved conflicts"),
        "unexpected queue stderr: {}",
        queue_err.stderr
    );

    // Direct `layr land` from unprotected `main` must refuse newly generated conflicts (Astra #10).
    fx.layr(&fx.main, ["fork", "div"]).ok().unwrap();
    let div = fx.line("div");
    fs::write(div.join("f.txt"), "div\n").unwrap();
    fx.layr(&div, ["snap", "-m", "div edit"]).ok().unwrap();
    fs::write(fx.main.join("f.txt"), "main2\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "main2 edit"]).ok().unwrap();
    let direct_land = fx.layr(&fx.main, ["land", "div"]).run().unwrap();
    assert!(!direct_land.success, "layr land from unprotected main must refuse conflicts");
}

/// `layr log` displays UTC `YYYY-MM-DD` dates in human output and `-S` / `--pickaxe` filters to
/// commits that change the occurrence count of a substring across files, directories, and ranges.
#[test]
fn log_pickaxe_and_utc_date_output() {
    let fx = RepoFixture::init("log-pickaxe-date", "app");
    fs::create_dir_all(fx.main.join("sub")).unwrap();
    fs::write(fx.main.join("sub/a.rs"), "const V: u32 = 1;\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "init"]).ok().unwrap();
    let c0 = fx.layr(&fx.main, ["rev-parse", "@"]).ok().unwrap().stdout.trim().to_string();

    fs::write(fx.main.join("sub/a.rs"), "const PROTO_VER: u32 = 20;\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "add proto"]).ok().unwrap();
    let c1 = fx.layr(&fx.main, ["rev-parse", "@"]).ok().unwrap().stdout.trim().to_string();

    fs::write(fx.main.join("sub/a.rs"), "const PROTO_VER: u32 = 21;\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "bump proto value"]).ok().unwrap();

    fs::write(fx.main.join("other.txt"), "noise\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "unrelated"]).ok().unwrap();
    let c3 = fx.layr(&fx.main, ["rev-parse", "@"]).ok().unwrap().stdout.trim().to_string();

    let human = fx.layr(&fx.main, ["log", "-n", "1"]).ok().unwrap().stdout;
    assert!(
        human.split_whitespace().nth(1).is_some_and(|d| d.len() == 10 && d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-'),
        "expected YYYY-MM-DD date in human log: {human}"
    );

    let hits = fx.layr(&fx.main, ["log", "-S", "PROTO_VER", "--json"]).ok().unwrap().json_value().unwrap();
    let oids: Vec<&str> = hits.as_array().unwrap().iter().map(|c| c["oid"].as_str().unwrap()).collect();
    assert_eq!(oids, vec![c1.as_str()], "pickaxe must match exact occurrence-count changes: {hits}");

    let dir_hits = fx.layr(&fx.main, ["log", "-S", "PROTO_VER", "--path", "sub", "--json"]).ok().unwrap().json_value().unwrap();
    assert_eq!(dir_hits.as_array().unwrap().len(), 1);
    let range_hits = fx.layr(&fx.main, ["log", &format!("{c0}..{c3}"), "-S", "PROTO_VER", "--json"]).ok().unwrap().json_value().unwrap();
    assert_eq!(range_hits.as_array().unwrap()[0]["oid"], c1);
}
