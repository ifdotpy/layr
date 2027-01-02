//! Workflows pillar contract rows: `run`, `bisect`, `memo`, `review`, `queue`, `release`,
//! `debug`, `image`, `node`, `snapshotter` (18 leaves).

use std::fs;
use std::time::{Duration, Instant};

use layr_testkit::{Want, Witness::*};

use super::World;
use super::caches::{publish_demo_erofs, start_mock_node_uds};
use crate::contract_rows;
use crate::support::{make_fake_layr_tar_gz, start_mock_oci, start_mock_release_server};

fn open_demo_change(w: &World) -> anyhow::Result<String> {
    let out = w.setup_layr(Some(&w.main), ["review", "open", "--title", "demo", "--json"])?;
    Ok(out.json_value()?["id"].as_str().unwrap().to_owned())
}

contract_rows! {
    row run_local_ephemeral(leaf: Run) {
        scene: |w| w.layr(Some(&w.main), ["run", "--json", "--", "echo", "ok"]),
        cli: { DbOpens: 3, SqlStatements: 50, SqlWriteTxns: 1, FilesStat: 7 => 11, ObjectReads: 11, ObjectsWritten: 1, ExecTools: 3, Fsyncs: 1, ObjectBytesWritten: 32, ObjectBytesHashed: 1831 => 2409, ObjectBytesTranscoded: 1727 => 2304 },
        witness: [Json("/state", Want::Exact("passed"))],
    }

    row run_on_peer_relayed(leaf: Run, check_peer_served: true) {
        scene: |w| {
            let remote = w.start_peer()?;
            w.setup_layr(Some(&w.main), ["push", &remote])?;
            w.layr(Some(&w.main), ["run", "--on", &remote, "--json", "--", "echo", "remote-ok"])
        },
        cli: { DbOpens: 3, SqlStatements: 43, SqlWriteTxns: 1, ObjectReads: 11 => 19, ObjectsWritten: 1, ObjectBytesWritten: 39, ObjectBytesHashed: 2905 => 4992, ObjectBytesTranscoded: 4674 => 7995 },
        peer: { DbOpens: 7, SqlStatements: 67, SqlWriteTxns: 1, ObjectReads: 11 => 15, ExecTools: 3, Fsyncs: 1, Served: 3, ObjectBytesHashed: 795 => 1224, ObjectBytesTranscoded: 2597 => 4317 },
        ops: { PeerMeta: 1, PeerPush: 1, PeerRun: 1 },
        wire: { Sent: 1673 => 1847, Received: 1309 => 1457 },
        witness: [Json("/state", Want::Exact("passed"))],
    }

    row bisect_linear(leaf: Bisect) {
        scene: |w| w.layr(Some(&w.main), ["bisect", "v0", "@", "--json", "--", "test", "!", "-f", "bad.flag"]),
        cli: { DbOpens: 3, SqlStatements: 87 => 111, ObjectReads: 11 => 16, ExecTools: 6 => 9, Fsyncs: 2 => 3, ObjectBytesHashed: 1486 => 2971, ObjectBytesTranscoded: 1413 => 2826 },
        witness: [Json("/first_bad_oid", Want::NonEmpty)],
    }

    row memo_run_local(leaf: MemoRun) {
        scene: |w| w.layr(Some(&w.main), ["memo", "run", "--name", "m1", "--json", "--", "echo", "memo-ok"]),
        cli: { DbOpens: 1, SqlStatements: 7, ExecTools: 1, ObjectBytesHashed: 671 },
        witness: [Json("/attestation_id", Want::NonEmpty)],
    }

    row review_open(leaf: ReviewOpen) {
        scene: |w| w.layr(Some(&w.main), ["review", "open", "--title", "demo", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 25, SqlWriteTxns: 1 },
        witness: [Json("/id", Want::NonEmpty)],
    }

    row review_list(leaf: ReviewList) {
        scene: |w| {
            let _ = open_demo_change(w)?;
            w.layr(Some(&w.main), ["review", "list", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 18 },
        witness: [Json("", Want::LenEq(1))],
    }

    row review_show(leaf: ReviewShow) {
        scene: |w| {
            let id = open_demo_change(w)?;
            w.layr(Some(&w.main), ["review", "show", &id, "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 19 },
        witness: [Json("/change/title", Want::Exact("demo"))],
    }

    row review_close(leaf: ReviewClose) {
        scene: |w| {
            let id = open_demo_change(w)?;
            w.layr(Some(&w.main), ["review", "close", &id, "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1 },
        witness: [Json("/status", Want::Exact("closed"))],
    }

    row review_approve(leaf: ReviewApprove) {
        scene: |w| {
            let id = open_demo_change(w)?;
            w.layr(Some(&w.main), ["review", "approve", &id, "--body", "lgtm", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1 },
        witness: [Json("/verdict", Want::Exact("approve"))],
    }

    row review_request_changes(leaf: ReviewRequestChanges) {
        scene: |w| {
            let id = open_demo_change(w)?;
            w.layr(Some(&w.main), ["review", "request-changes", &id, "--body", "fix", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1 },
        witness: [Json("/verdict", Want::Exact("request-changes"))],
    }

    row review_comment(leaf: ReviewComment) {
        scene: |w| {
            let id = open_demo_change(w)?;
            w.layr(Some(&w.main), ["review", "comment", &id, "--body", "note", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1 },
        witness: [Json("/attachment_id", Want::NonEmpty)],
    }

    row review_attach(leaf: ReviewAttach) {
        scene: |w| {
            let id = open_demo_change(w)?;
            let img = w.sb.dir().join("shot.png");
            fs::write(&img, b"\x89PNG\r\n\x1a\n")?;
            w.layr(Some(&w.main), ["review", "attach", &id, "--file", img.to_str().unwrap(), "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1, ObjectsWritten: 1, ObjectBytesWritten: 37, ObjectBytesHashed: 16, ObjectBytesTranscoded: 16 },
        witness: [Json("/attachment_id", Want::NonEmpty)],
    }

    row review_self_legacy(leaf: ReviewSelf) {
        scene: |w| {
            let id = open_demo_change(w)?;
            w.layr(Some(&w.main), ["review", &id, "--verdict", "approve", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1 },
        witness: [Json("/verdict", Want::Exact("approve"))],
    }

    row queue_add_legacy(leaf: QueueAdd) {
        scene: |w| {
            let id = open_demo_change(w)?;
            w.layr(Some(&w.main), ["queue", "add", &id, "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 26, SqlWriteTxns: 1 },
        witness: [Json("/change_id", Want::NonEmpty)],
    }

    row release_upload_relayed(leaf: Release) {
        scene: |w| {
            let art = w.sb.dir().join("dist.bin");
            fs::write(&art, b"release-payload-bytes")?;
            let tok = w.sb.dir().join("tok.txt");
            fs::write(&tok, "test-token")?;
            let base = w.attach_mock(start_mock_release_server(make_fake_layr_tar_gz()))?;
            let pub_url = format!("{base}/p/layr");
            w.layr(
                Some(&w.main),
                [
                    "release",
                    "v0.1.0",
                    "--public-url",
                    &pub_url,
                    "--token-file",
                    tok.to_str().unwrap(),
                    art.to_str().unwrap(),
                    "--json",
                ],
            )
        },
        cli: { DbOpens: 3, SqlStatements: 21, SqlWriteTxns: 1, ObjectsWritten: 1, ObjectBytesWritten: 50, ObjectBytesHashed: 29, ObjectBytesTranscoded: 29 },
        ops: { ReleaseUpload: 2 },
        wire: { Sent: 919, Received: 141 },
        witness: [Stdout(Want::Contains("\"tag_ref\":\"refs/tags/v0.1.0\"")), Stdout(Want::Contains("\"files\":1"))],
    }

    row debug_freeze_local(leaf: DebugFreeze) {
        scene: |w| {
            let dir = w.sb.dir().join("state-src");
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("dump.txt"), "crash-state\n")?;
            w.layr(Some(&w.main), ["debug", "freeze", "--dir", dir.to_str().unwrap(), "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7, ObjectsWritten: 6, ObjectBytesWritten: 1221, ObjectBytesHashed: 73257, ObjectBytesTranscoded: 73257 },
        witness: [Json("/state_id", Want::NonEmpty)],
    }

    row debug_restore_local(leaf: DebugRestore) {
        scene: |w| {
            let dir = w.sb.dir().join("state-src");
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("dump.txt"), "crash-state\n")?;
            let fz = w.setup_layr(Some(&w.main), ["debug", "freeze", "--dir", dir.to_str().unwrap(), "--json"])?;
            let sid = fz.json_value()?["state_id"].as_str().unwrap().to_owned();
            let out = w.sb.dir().join("restored-state");
            w.layr(Some(&w.main), ["debug", "restore", &sid, "--out", out.to_str().unwrap(), "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7, ObjectReads: 5, ObjectBytesHashed: 72656, ObjectBytesTranscoded: 72656 },
        witness: [Json("/state_id", Want::NonEmpty)],
    }

    row image_compose_relayed(leaf: ImageCompose) {
        scene: |w| {
            let layer = w.sb.dir().join("layer-a");
            fs::create_dir_all(&layer)?;
            fs::write(layer.join("hello.txt"), "oci-layer-bytes\n")?;
            let base = w.attach_mock(start_mock_oci())?;
            let oci_url = format!("{}/repo/app:v1", base.trim_start_matches("http://"));
            w.layr(
                Some(&w.main),
                ["image", "compose", "--layer", layer.to_str().unwrap(), "--push-oci", &oci_url, "--json"],
            )
        },
        cli: { DbOpens: 1, SqlStatements: 7, ObjectsWritten: 5, ObjectBytesWritten: 804, ObjectBytesHashed: 72656, ObjectBytesTranscoded: 72656 },
        ops: { OciBlobHead: 2, OciBlobUpload: 4, OciManifestPut: 1 },
        wire: { Sent: 2332, Received: 527 },
        witness: [Json("/oci_manifest_digest", Want::Contains("sha256:"))],
    }

    row node_freeze_protocol(leaf: NodeFreeze) {
        scene: |w| {
            let sock = start_mock_node_uds(w.sb.dir(), w.sb.dir());
            w.layr(Some(&w.main), ["node", "freeze", "--pod-id", "p1", "--socket", sock.to_str().unwrap(), "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7 },
        witness: [Json("/state_id", Want::Exact("st-mock-1"))],
    }

    row node_freeze_real_node(leaf: NodeFreeze, requires: LinuxNodeRoot) {
        scene: |w| {
            let (tree, sock) = publish_demo_erofs(w, "vol-freeze-src", b"real-erofs-freeze")?;
            let pod = format!("pod-freeze-{}", w.n);
            w.setup_layr(Some(&w.main), ["cache", "mount", "deps", "--pod-id", &pod, "--tree-id", &tree, "--socket", &sock, "--skip-git-mtime-sync"])?;
            let shot = w.layr(Some(&w.main), ["node", "freeze", "--pod-id", &pod, "--socket", &sock, "--json"])?;
            let _ = w.setup_layr(Some(&w.main), ["cache", "unmount", "--pod-id", &pod, "--socket", &sock]);
            Ok(shot)
        },
        cli: { DbOpens: 1, SqlStatements: 7 },
        witness: [Json("/state_id", Want::NonEmpty)],
    }

    row snapshotter_serve_lifecycle(leaf: SnapshotterServe, primary_bank: Node) {
        scene: |w| {
            let sock = layr_objects::fsutil::short_uds_path(w.sb.dir(), "snap.sock", "layr-sn");
            let root = w.sb.dir().join("snap-root");
            let node_sock = start_mock_node_uds(w.sb.dir(), w.sb.dir());
            let sock_c = sock.clone();
            w.long_lived_layr(
                None,
                [
                    "snapshotter",
                    "serve",
                    "--socket",
                    sock.to_str().unwrap(),
                    "--root",
                    root.to_str().unwrap(),
                    "--node-socket",
                    node_sock.to_str().unwrap(),
                ],
                move |_home, _stdout| {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !sock_c.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    anyhow::ensure!(sock_c.exists(), "snapshotter socket never appeared");
                    Ok("ready\n".into())
                },
            )
        },
        node: { DbOpens: 2, SqlStatements: 13 },
        witness: [Stdout(Want::Exact("ready"))],
    }
}
