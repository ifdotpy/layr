//! Workflows pillar contract rows: `run`, `bisect`, `memo`, `review`, `queue`, `release`,
//! `debug`, `image`, `node`, `snapshotter` (18 leaves).

use std::fs;
use std::time::{Duration, Instant};

use layr_testkit::{Want, Witness::*};

use super::World;
use super::caches::{node_mount_args, publish_demo_erofs, start_mock_node_uds};
use crate::contract_rows;
use crate::support::{make_fake_layr_tar_gz, start_mock_oci, start_mock_release_server};

fn open_demo_change(w: &World) -> anyhow::Result<String> {
    Ok(w.setup_main(["review", "open", "--title", "demo", "--json"])?.json_value()?["id"].as_str().unwrap().to_owned())
}

fn review_on_change(w: &World, prefix: &[&str], suffix: &[&str]) -> anyhow::Result<super::Shot> {
    let id = open_demo_change(w)?;
    let mut args = prefix.to_vec();
    args.push(&id);
    args.extend_from_slice(suffix);
    args.push("--json");
    w.main_layr(args)
}

contract_rows! {
    #[cfg(not(target_os = "macos"))]
    row run_local_ephemeral(leaf: Run, requires: CowFs) {
        scene: |w| { w.advance_tick()?; w.main_layr(["run", "--json", "--", "echo", "ok"]) },
        cli: { DbOpens: 3, SqlStatements: 50, SqlWriteTxns: 1, FilesStat: 7 => 11, ObjectReads: 11, ObjectsWritten: 1, ExecTools: 3, Fsyncs: 1, ObjectBytesWritten: 32, ObjectBytesHashed: 1831 => 2409, ObjectBytesTranscoded: 1727 => 2304 },
        witness: [Json("/state", Want::Exact("passed"))],
    }

    #[cfg(target_os = "macos")]
    row run_local_ephemeral(leaf: Run, requires: TrustedCtime) {
        scene: |w| { w.advance_tick()?; w.main_layr(["run", "--json", "--", "echo", "ok"]) },
        cli: { DbOpens: 3, SqlStatements: 48, SqlWriteTxns: 1, FilesStat: 7 => 11, ObjectReads: 18 => 22, ObjectsWritten: 1, ExecTools: 3, Fsyncs: 1, ObjectBytesWritten: 32, ObjectBytesHashed: 1970 => 2670, ObjectBytesTranscoded: 1815 => 2485 },
        witness: [Json("/state", Want::Exact("passed"))],
    }

    row run_on_peer_relayed(leaf: Run) {
        scene: |w| {
            let remote = w.start_peer()?;
            w.setup_main(["push", &remote])?;
            w.main_layr(["run", "--on", &remote, "--json", "--", "echo", "remote-ok"])
        },
        cli: { DbOpens: 3, SqlStatements: 43, SqlWriteTxns: 1, ObjectReads: 11 => 19, ObjectsWritten: 1, ObjectBytesWritten: 39, ObjectBytesHashed: 2905 => 4992, ObjectBytesTranscoded: 4674 => 7995 },
        peer: { DbOpens: 7, SqlStatements: os(67, 65), SqlWriteTxns: 1, ObjectReads: 11 => 15, ExecTools: 3, Fsyncs: 1, Served: 3, ObjectBytesHashed: 795 => 1224, ObjectBytesTranscoded: 2597 => 4317 },
        ops: { PeerMeta: 1, PeerPush: 1, PeerRun: 1 },
        wire: { Sent: 1673 => 1847, Received: 1309 => 1457 },
        witness: [Json("/state", Want::Exact("passed"))],
    }

    #[cfg(not(target_os = "macos"))]
    row bisect_linear(leaf: Bisect, requires: CowFs) {
        scene: |w| { w.advance_tick()?; w.main_layr(["bisect", "v0", "@", "--json", "--", "test", "!", "-f", "bad.flag"]) },
        cli: { DbOpens: 3, SqlStatements: 87 => 111, ObjectReads: 11 => 16, ExecTools: 6 => 9, Fsyncs: 2 => 3, ObjectBytesHashed: 1486 => 2971, ObjectBytesTranscoded: 1413 => 2826 },
        witness: [Json("/first_bad_oid", Want::NonEmpty)],
    }

    #[cfg(target_os = "macos")]
    row bisect_linear(leaf: Bisect, requires: TrustedCtime) {
        scene: |w| { w.advance_tick()?; w.main_layr(["bisect", "v0", "@", "--json", "--", "test", "!", "-f", "bad.flag"]) },
        cli: { DbOpens: 3, SqlStatements: 83 => 105, ObjectReads: debt(22 => 45, "macos-donor-clone"), ExecTools: 6 => 9, Fsyncs: 2 => 3, ObjectBytesHashed: debt(1750 => 3800, "macos-donor-clone"), ObjectBytesTranscoded: debt(1570 => 3420, "macos-donor-clone") },
        witness: [Json("/first_bad_oid", Want::NonEmpty)],
    }

    row memo_run_local(leaf: MemoRun, requires: LinuxOnly) {
        scene: |w| w.main_layr(["memo", "run", "--name", "m1", "--json", "--", "echo", "memo-ok"]),
        cli: { DbOpens: 1, SqlStatements: 7, ExecTools: 1, ObjectBytesHashed: 671 },
        witness: [Json("/attestation_id", Want::NonEmpty)],
    }

    row memo_run_manifest_fallback(leaf: MemoRun) {
        scene: |w| { w.env("LAYR_MEMO_DISABLE_SECCOMP", "1"); w.main_layr(["memo", "run", "--name", "m-cross", "--json", "--", "echo", "memo-cross"]) },
        cli: { DbOpens: 1, SqlStatements: 7, ExecTools: 1, ObjectBytesHashed: 1350 => 1680 },
        witness: [Json("/attestation_id", Want::NonEmpty)],
    }

    row review_open(leaf: ReviewOpen) {
        scene: |w| w.main_layr(["review", "open", "--title", "demo", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 25, SqlWriteTxns: 1 },
        witness: [Json("/id", Want::NonEmpty)],
    }

    row review_list(leaf: ReviewList) {
        scene: |w| { let _ = open_demo_change(w)?; w.main_layr(["review", "list", "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 18 },
        witness: [Json("", Want::LenEq(1))],
    }

    row review_show(leaf: ReviewShow) {
        scene: |w| review_on_change(w, &["review", "show"], &[]),
        cli: { DbOpens: 3, SqlStatements: 19 },
        witness: [Json("/change/title", Want::Exact("demo"))],
    }

    row review_close(leaf: ReviewClose) {
        scene: |w| review_on_change(w, &["review", "close"], &[]),
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1 },
        witness: [Json("/status", Want::Exact("closed"))],
    }

    row review_approve(leaf: ReviewApprove) {
        scene: |w| review_on_change(w, &["review", "approve"], &["--body", "lgtm"]),
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1 },
        witness: [Json("/verdict", Want::Exact("approve"))],
    }

    row review_request_changes(leaf: ReviewRequestChanges) {
        scene: |w| review_on_change(w, &["review", "request-changes"], &["--body", "fix"]),
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1 },
        witness: [Json("/verdict", Want::Exact("request-changes"))],
    }

    row review_comment(leaf: ReviewComment) {
        scene: |w| review_on_change(w, &["review", "comment"], &["--body", "note"]),
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1 },
        witness: [Json("/attachment_id", Want::NonEmpty)],
    }

    row review_attach(leaf: ReviewAttach) {
        scene: |w| {
            let img = w.write_sb("shot.png", b"\x89PNG\r\n\x1a\n")?;
            review_on_change(w, &["review", "attach"], &["--file", img.to_str().unwrap()])
        },
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1, ObjectsWritten: 1, ObjectBytesWritten: 37, ObjectBytesHashed: 16, ObjectBytesTranscoded: 16 },
        witness: [Json("/attachment_id", Want::NonEmpty)],
    }

    row review_self_legacy(leaf: ReviewSelf) {
        scene: |w| review_on_change(w, &["review"], &["--verdict", "approve"]),
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1 },
        witness: [Json("/verdict", Want::Exact("approve"))],
    }

    row queue_add_legacy(leaf: QueueAdd) {
        scene: |w| review_on_change(w, &["queue", "add"], &[]),
        cli: { DbOpens: 3, SqlStatements: 26, SqlWriteTxns: 1 },
        witness: [Json("/change_id", Want::NonEmpty)],
    }

    row release_upload_relayed(leaf: Release) {
        scene: |w| {
            let (art, tok) = (w.write_sb("dist.bin", b"release-payload-bytes")?, w.write_sb("tok.txt", "test-token")?);
            let pub_url = format!("{}/p/layr", w.attach_mock(start_mock_release_server(make_fake_layr_tar_gz()))?);
            w.main_layr(["release", "v0.1.0", "--public-url", &pub_url, "--token-file", tok.to_str().unwrap(), art.to_str().unwrap(), "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 21, SqlWriteTxns: 1, ObjectsWritten: 1, ObjectBytesWritten: 50, ObjectBytesHashed: 29, ObjectBytesTranscoded: 29 },
        ops: { ReleaseUpload: 2 },
        wire: { Sent: 919, Received: 141 },
        witness: [Stdout(Want::Contains("\"tag_ref\":\"refs/tags/v0.1.0\"")), Stdout(Want::Contains("\"files\":1"))],
    }

    row debug_freeze_local(leaf: DebugFreeze) {
        scene: |w| {
            let dir = w.write_sb("state-src/dump.txt", "crash-state\n")?.parent().unwrap().to_path_buf();
            w.main_layr(["debug", "freeze", "--dir", dir.to_str().unwrap(), "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7, ObjectsWritten: 6, ObjectBytesWritten: 1221, ObjectBytesHashed: 73257, ObjectBytesTranscoded: 73257 },
        witness: [Json("/state_id", Want::NonEmpty)],
    }

    row debug_restore_local(leaf: DebugRestore) {
        scene: |w| {
            let dir = w.write_sb("state-src/dump.txt", "crash-state\n")?.parent().unwrap().to_path_buf();
            let sid = w.setup_main(["debug", "freeze", "--dir", dir.to_str().unwrap(), "--json"])?.json_value()?["state_id"].as_str().unwrap().to_owned();
            w.main_layr(["debug", "restore", &sid, "--out", w.main.join("../restored-state").to_str().unwrap(), "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7, ObjectReads: 5, ObjectBytesHashed: 72656, ObjectBytesTranscoded: 72656 },
        witness: [Json("/state_id", Want::NonEmpty), FileContains("../restored-state/state/dump.txt", "crash-state")],
    }

    row image_compose_relayed(leaf: ImageCompose) {
        scene: |w| {
            let layer = w.write_sb("layer-a/hello.txt", "oci-layer-bytes\n")?.parent().unwrap().to_path_buf();
            let oci_url = format!("{}/repo/app:v1", w.attach_mock(start_mock_oci())?.trim_start_matches("http://"));
            w.main_layr(["image", "compose", "--layer", layer.to_str().unwrap(), "--push-oci", &oci_url, "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7, ObjectsWritten: 5, ObjectBytesWritten: 804, ObjectBytesHashed: 72656, ObjectBytesTranscoded: 72656 },
        ops: { OciBlobHead: 2, OciBlobUpload: 4, OciManifestPut: 1 },
        wire: { Sent: 2332, Received: 527 },
        witness: [Json("/oci_manifest_digest", Want::Contains("sha256:"))],
    }

    row node_freeze_protocol(leaf: NodeFreeze) {
        scene: |w| {
            let sock = start_mock_node_uds(w.sb.dir(), w.sb.dir());
            w.main_layr(["node", "freeze", "--pod-id", "p1", "--socket", sock.path.to_str().unwrap(), "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7 },
        witness: [Json("/state_id", Want::Exact("st-mock-1"))],
    }

    row node_freeze_real_node(leaf: NodeFreeze, requires: LinuxNodeRoot) {
        scene: |w| {
            let (p, pod) = (publish_demo_erofs(w, "vol-freeze-src", format!("real-erofs-freeze-{}", w.n).as_bytes())?, format!("pod-freeze-{}", w.n));
            w.setup_main(node_mount_args(&pod, &p, false))?;
            let shot = w.main_layr(["node", "freeze", "--pod-id", &pod, "--socket", &p.sock, "--json"])?;
            let _ = w.setup_main(["cache", "unmount", "--pod-id", &pod, "--socket", &p.sock]);
            Ok(shot)
        },
        cli: { DbOpens: 1, SqlStatements: 7 },
        witness: [Json("/state_id", Want::NonEmpty)],
    }

    row snapshotter_serve_lifecycle(leaf: SnapshotterServe, primary_bank: Node) {
        scene: |w| {
            struct UnlinkOnDrop(std::path::PathBuf);
            impl Drop for UnlinkOnDrop { fn drop(&mut self) { let _ = fs::remove_file(&self.0); } }
            let sock = layr_objects::fsutil::short_uds_path(w.sb.dir(), "snap.sock", "layr-sn");
            let (_clean, root, node_sock, sock_c) = (UnlinkOnDrop(sock.clone()), w.sb.dir().join("snap-root"), start_mock_node_uds(w.sb.dir(), w.sb.dir()), sock.clone());
            w.long_lived_layr(
                None,
                ["snapshotter", "serve", "--socket", sock.to_str().unwrap(), "--root", root.to_str().unwrap(), "--node-socket", node_sock.path.to_str().unwrap()],
                move |_home, _stdout| {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < deadline {
                        if std::os::unix::net::UnixStream::connect(&sock_c).is_ok() { return Ok("connected\n".into()); }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    anyhow::bail!("snapshotter socket {} never accepted connections", sock_c.display());
                },
            )
        },
        node: { DbOpens: 2, SqlStatements: 13 },
        witness: [Stdout(Want::Exact("connected"))],
    }
}
