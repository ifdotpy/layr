//! End-to-end `layr review` CLI subcommand lifecycle (`open`, `list`, `show`, `comment`,
// # ci: macos overlayfs
//! `attach`, `request-changes`, `close`) with persisted state verification.

use std::fs;

use crate::support::{layr_bin, sandbox};

/// Full `layr review` subcommand lifecycle: open, list, show, comment, attach, request-changes, close.
#[test]
fn review_subcommand_lifecycle_covers_all_verbs() {
    let sb = sandbox("review-lifecycle");
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    fs::write(main.join("a.txt"), "v1\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();

    sb.layr(layr_bin(), Some(&main), ["fork", "topic"]).ok().unwrap();
    let topic = sb.home().join("projects/demo/lines/topic");
    fs::write(topic.join("a.txt"), "v2\n").unwrap();
    sb.layr(layr_bin(), Some(&topic), ["snap", "-m", "update a"]).ok().unwrap();

    let opened = sb
        .layr(
            layr_bin(),
            Some(&topic),
            ["review", "open", "--title", "Update a", "--json"],
        )
        .ok()
        .unwrap();
    let open_json: serde_json::Value = serde_json::from_str(&opened.stdout).unwrap();
    let id = open_json["id"]
        .as_str()
        .or_else(|| open_json["change"]["id"].as_str())
        .expect("change id")
        .to_string();

    let listed = sb
        .layr(layr_bin(), Some(&topic), ["review", "list", "--json"])
        .ok()
        .unwrap();
    assert!(listed.stdout.contains(&id), "review list missing {id}: {}", listed.stdout);

    let shown = sb
        .layr(layr_bin(), Some(&topic), ["review", "show", &id, "--json"])
        .ok()
        .unwrap();
    assert!(shown.stdout.contains("Update a"), "review show missing title: {}", shown.stdout);

    sb.layr(
        layr_bin(),
        Some(&topic),
        ["review", "comment", "--body", "looks promising", &id],
    )
    .ok()
    .unwrap();

    let note_file = sb.dir().join("proof.txt");
    fs::write(&note_file, "benchmark log\n").unwrap();
    sb.layr(
        layr_bin(),
        Some(&topic),
        [
            "review",
            "attach",
            "--file",
            note_file.to_str().unwrap(),
            "--caption",
            "bench",
            &id,
        ],
    )
    .ok()
    .unwrap();

    sb.layr(
        layr_bin(),
        Some(&topic),
        ["review", "request-changes", "--body", "please add a test", &id],
    )
    .ok()
    .unwrap();

    sb.layr(layr_bin(), Some(&topic), ["review", "close", &id])
        .ok()
        .unwrap();

    // Verify all mutations persisted in `layr review show --json`.
    let final_show = sb
        .layr(layr_bin(), Some(&topic), ["review", "show", &id, "--json"])
        .ok()
        .unwrap();
    let detail: serde_json::Value = serde_json::from_str(&final_show.stdout).unwrap();
    let attachments = detail["attachments"]
        .as_array()
        .expect("attachments array");
    assert!(
        attachments
            .iter()
            .any(|a| a["payload"]["body"] == "looks promising"),
        "comment not persisted: {detail}"
    );
    assert!(
        attachments
            .iter()
            .any(|a| a["payload"]["caption"] == "bench"),
        "attachment caption not persisted: {detail}"
    );
    assert!(
        attachments.iter().any(|a| {
            a["payload"]["action"] == "request-changes"
                && a["payload"]["body"] == "please add a test"
        }),
        "request-changes verdict action not persisted: {detail}"
    );
    let status = detail["change"]["status"]
        .as_str()
        .or_else(|| detail["status"].as_str())
        .unwrap_or("");
    assert_eq!(status, "closed", "change was not persisted as closed: {detail}");
}
