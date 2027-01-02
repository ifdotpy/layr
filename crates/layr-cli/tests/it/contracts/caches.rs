//! Caches pillar contract rows: build caches, volumes, `layr-cc` (direct + cc_daemon),
//! protocol + real-mount Linux node rows (15 leaves).

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;

use layr_testkit::{Want, Witness::*};

use super::World;
use crate::contract_rows;
use crate::support::{MockHttp, start_mock_s3};

pub struct PublishedErofs {
    pub tree: String,
    pub sock: String,
    pub s3_url: String,
    pub _mock_s3: MockHttp,
}

/// Publish an EROFS cache image locally and push its tree/chunks to an unprivileged loopback
/// mock S3 so the separately provisioned privileged `NodeDaemon` can fetch and mount it cleanly.
pub fn publish_demo_erofs(w: &World, dir_name: &str, data: &[u8]) -> anyhow::Result<PublishedErofs> {
    let mock_s3 = start_mock_s3();
    let s3_url = format!("s3://testbkt?endpoint=http://{}", mock_s3.socket_addr());
    w.setup_layr(Some(&w.main), ["trust", "remote", "add", "s3node", &s3_url])?;
    let src = w.sb.dir().join(dir_name);
    fs::create_dir_all(&src)?;
    fs::write(src.join("a.bin"), data)?;
    let out = w.setup_layr(
        Some(&w.main),
        ["cache", "publish", "deps", "--from", src.to_str().unwrap(), "--format", "erofs", "--json"],
    )?;
    w.setup_layr(Some(&w.main), ["push", "s3node", "--caches"])?;
    Ok(PublishedErofs {
        tree: out.json_value()?["tree"].as_str().unwrap().to_owned(),
        sock: std::env::var("LAYR_NODE_SOCKET")?,
        s3_url,
        _mock_s3: mock_s3,
    })
}

fn seed_exec_cache(w: &World, data: &[u8]) -> anyhow::Result<()> {
    fs::write(w.main.join("layr.toml"), "[caches.build]\npath = \"out\"\nadapter = \"exec\"\n")?;
    w.setup_layr(Some(&w.main), ["snap", "-m", "decl cache"])?;
    fs::create_dir_all(w.main.join("out"))?;
    fs::write(w.main.join("out/a.bin"), data)?;
    Ok(())
}

/// RAII wrapper around the mock node-daemon UDS socket so `/tmp/layr-mn-*` never leaks.
pub struct MockNodeUds {
    pub path: PathBuf,
}

impl Drop for MockNodeUds {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Minimal mock node-daemon UDS server for unprivileged CLI protocol rows (`cache mount`,
/// `cache unmount`, `node freeze`). Real-mount rows (`Requires::LinuxNodeRoot`) run in `ci-node`.
pub fn start_mock_node_uds(dir: &std::path::Path, merged_path: &std::path::Path) -> MockNodeUds {
    let sock = layr_objects::fsutil::short_uds_path(dir, "mock-node.sock", "layr-mn");
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    let merged = merged_path.display().to_string();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let (mut req, mut buf) = (Vec::new(), [0u8; 4096]);
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match conn.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let line = String::from_utf8_lossy(&req).lines().next().unwrap_or("").to_owned();
            let body = if line.contains("/v1/health") {
                r#"{"status":"ok","version":"2.25.0","active_ro_trees":0,"active_pod_mounts":0,"mem_hits":0,"nvme_hits":0,"remote_fetches":0,"remote_rpcs":0,"bytes_fetched":0,"nvme_pool_bytes":0}"#.into()
            } else if line.contains("/v1/mount") {
                format!(
                    r#"{{"ok":true,"pod_id":"p1","tree_id":"{}","commit_oid":null,"merged_path":"{merged}","upper_path":null,"baseline_mtime":1,"total_bytes":64,"shared_ro_hit":true,"metadata_chunks_fetched":0,"mount_ms":1}}"#,
                    "a".repeat(64)
                )
            } else if line.contains("/v1/freeze") {
                r#"{"ok":true,"state_id":"st-mock-1","files":1,"bytes":64,"chunks_pushed":0,"freeze_ms":1}"#.into()
            } else {
                r#"{"ok":true}"#.into()
            };
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    MockNodeUds { path: sock }
}

pub fn node_mount_args<'a>(pod: &'a str, p: &'a PublishedErofs, json: bool) -> Vec<&'a str> {
    let mut a = vec![
        "cache",
        "mount",
        "deps",
        "--pod-id",
        pod,
        "--tree-id",
        &p.tree,
        "--s3",
        &p.s3_url,
        "--socket",
        &p.sock,
        "--skip-git-mtime-sync",
    ];
    if json {
        a.push("--json");
    }
    a
}

contract_rows! {
    row cache_mount_protocol(leaf: CacheMount) {
        scene: |w| {
            let _ = w.start_peer()?;
            let url = w.peer_url();
            let mnt = w.sb.dir().join("mounted-vol");
            fs::create_dir_all(&mnt)?;
            let sock = start_mock_node_uds(w.sb.dir(), &mnt);
            let tree = "a".repeat(64);
            w.layr(Some(&w.main), ["cache", "mount", "deps", "--pod-id", "p1", "--peer", &url, "--peer-wait-secs", "1", "--tree-id", &tree, "--socket", sock.path.to_str().unwrap(), "--skip-git-mtime-sync", "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7 },
        peer: { Served: 1 },
        ops: { PeerHealth: 1 },
        wire: { Sent: 82, Received: 380 },
        witness: [Json("/hit", Want::Bool(true))],
    }

    row cache_mount_real_node(leaf: CacheMount, requires: LinuxNodeRoot) {
        scene: |w| {
            let p = publish_demo_erofs(w, "vol-src", format!("real-erofs-data-{}", w.n).as_bytes())?;
            let pod = format!("pod-mount-{}", w.n);
            let shot = w.layr(Some(&w.main), node_mount_args(&pod, &p, true))?;
            let _ = w.setup_layr(Some(&w.main), ["cache", "unmount", "--pod-id", &pod, "--socket", &p.sock]);
            Ok(shot)
        },
        cli: { DbOpens: 1, SqlStatements: 7 },
        witness: [Json("/hit", Want::Bool(true))],
    }

    row cache_unmount_real_node(leaf: CacheUnmount, requires: LinuxNodeRoot) {
        scene: |w| {
            let p = publish_demo_erofs(w, "vol-unmount-src", format!("real-erofs-unmount-{}", w.n).as_bytes())?;
            let pod = format!("pod-unmount-{}", w.n);
            w.setup_layr(Some(&w.main), node_mount_args(&pod, &p, false))?;
            w.layr(Some(&w.main), ["cache", "unmount", "--pod-id", &pod, "--socket", &p.sock, "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7 },
        witness: [Json("/ok", Want::Bool(true))],
    }

    row cache_publish_local_erofs(leaf: CachePublish) {
        scene: |w| {
            let src = w.sb.dir().join("pub-src");
            fs::create_dir_all(&src)?;
            fs::write(src.join("artifact.bin"), b"hello-erofs")?;
            w.layr(Some(&w.main), ["cache", "publish", "deps", "--from", src.to_str().unwrap(), "--format", "erofs", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1, ObjectsWritten: 5, ObjectBytesWritten: 821, ObjectBytesHashed: 275412, ObjectBytesTranscoded: 275412 },
        witness: [Json("/published", Want::Bool(true))],
    }

    row cache_unmount_protocol(leaf: CacheUnmount) {
        scene: |w| { let s = start_mock_node_uds(w.sb.dir(), w.sb.dir()); w.layr(Some(&w.main), ["cache", "unmount", "--pod-id", "p1", "--socket", s.path.to_str().unwrap(), "--json"]) },
        cli: { DbOpens: 1, SqlStatements: 7 },
        witness: [Json("/ok", Want::Bool(true)), Json("/pod_id", Want::Exact("p1"))],
    }

    row cache_status(leaf: CacheStatus) {
        scene: |w| w.layr(Some(&w.main), ["cache", "status", "--json"]),
        cli: { DbOpens: 2, SqlStatements: 14 },
        witness: [Json("/local_entries", Want::Int(0))],
    }

    row cache_save_exec(leaf: CacheSave) {
        scene: |w| { seed_exec_cache(w, b"cached-output")?; w.layr(Some(&w.main), ["cache", "save", "build", "--json"]) },
        // Path-bearing metadata payloads carry `TMPDIR`, so give `Tight` cells centered headroom inside `9/8 + 64`.
        cli: { DbOpens: 3, SqlStatements: 29, SqlWriteTxns: 1, ObjectReads: 1, ObjectsWritten: 4, ObjectBytesWritten: 860, ObjectBytesHashed: 1380, ObjectBytesTranscoded: 1380 },
        witness: [Json("/saved/0/cache", Want::Exact("build"))],
    }

    row cache_save_ext4(leaf: CacheSaveExt4) {
        scene: |w| {
            let img = w.sb.dir().join("pg.ext4");
            fs::write(&img, vec![0u8; 4096])?;
            w.layr(Some(&w.main), ["cache", "save-ext4", "pg", img.to_str().unwrap(), "--workspace", w.main.to_str().unwrap(), "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 22, SqlWriteTxns: 1, ObjectsWritten: 4, ExecTools: 1, ObjectBytesWritten: 640, ObjectBytesHashed: 5100, ObjectBytesTranscoded: 5100 },
        witness: [Json("/cache", Want::Exact("pg"))],
    }

    row cache_warm_exact(leaf: CacheWarm) {
        scene: |w| {
            seed_exec_cache(w, b"warm-bytes")?;
            w.setup_layr(Some(&w.main), ["cache", "save", "build"])?;
            let repo = layr_core::Repo::open(w.home(), "demo")?;
            repo.db.write(|tx| { tx.execute("UPDATE cache_entries SET last_used_at = 1", [])?; Ok(()) })?;
            fs::remove_dir_all(w.main.join("out"))?;
            w.layr(Some(&w.main), ["cache", "warm", "build", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 24, SqlWriteTxns: 1, ObjectReads: 3, ExecTools: 1, ObjectBytesHashed: 890, ObjectBytesTranscoded: 890 },
        witness: [Json("/build", Want::Exact("exact")), FileContains("out/a.bin", "warm-bytes")],
    }

    row cache_fetch_warm_relayed(leaf: CacheFetchWarm) {
        scene: |w| {
            seed_exec_cache(w, b"remote-warm")?;
            w.setup_layr(Some(&w.main), ["cache", "save", "build"])?;
            let remote = w.start_peer()?;
            w.setup_layr(Some(&w.main), ["push", &remote, "--caches"])?;
            w.setup_layr(Some(&w.main), ["cache", "clean"])?;
            fs::remove_dir_all(w.main.join("out"))?;
            let url = w.peer_url();
            w.layr(Some(&w.main), ["cache", "fetch-warm", "build", "--remote", &url, "--cache-path", "out", "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7, ObjectReads: 3, ExecTools: 1, ObjectBytesHashed: 900, ObjectBytesTranscoded: 7500 => 11700 },
        peer: { DbOpens: 2, SqlStatements: 19, Served: 1, ObjectBytesTranscoded: 6650 => 10850 },
        ops: { PeerMeta: 1 },
        wire: { Sent: 330, Received: 2520 => 3380 },
        witness: [FileContains("out/a.bin", "remote-warm")],
    }

    row cache_stats(leaf: CacheStats) {
        scene: |w| w.layr(Some(&w.main), ["cache", "stats", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 20 },
        witness: [Json("/action_cache/hits", Want::Int(0))],
    }

    row cache_sweep_dry_run(leaf: CacheSweep) {
        scene: |w| w.layr(Some(&w.main), ["cache", "sweep", "--dry-run", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 18 },
        witness: [Json("/run_state/dry_run", Want::Bool(true))],
    }

    row cache_clean(leaf: CacheClean) {
        scene: |w| w.layr(Some(&w.main), ["cache", "clean", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 18 },
        witness: [Json("/removed_dirs", Want::Int(0)), Json("/freed_bytes", Want::Int(0))],
    }

    row cache_gc_dry_run(leaf: CacheGc) {
        scene: |w| w.layr(Some(&w.main), ["cache", "gc", "--dry-run", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 23 },
        witness: [Json("/dry_run", Want::Bool(true))],
    }

    row cache_cc_passthrough(leaf: CacheCc) {
        scene: |w| { w.shims.install_logged_script("fakecc", "echo 'fakecc 1.0'; exit 0")?; w.layr(Some(&w.main), ["cache", "cc", "--", "fakecc", "--version"]) },
        cli: { DbOpens: 3, SqlStatements: 17, ExecTools: 1 },
        witness: [Stdout(Want::Contains("fakecc 1.0"))],
    }

    row cache_seed_cc(leaf: CacheSeedCc) {
        scene: |w| { let db = w.sb.dir().join("compile_commands.json"); fs::write(&db, "[]")?; w.layr(Some(&w.main), ["cache", "seed-cc", "--compdb", db.to_str().unwrap(), "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 17 },
        witness: [Json("/seeded", Want::Int(0))],
    }

    // Real `argv[0] = "layr-cc"` direct + cc_daemon coverage (previously zero contracts!).
    row layr_cc_version_fast_path(leaf: LayrCc, primary_bank: Cc) {
        scene: |w| w.layr_cc(&w.main, ["--version"]),
        cc: { LayrProcs: 1 },
        witness: [Stdout(Want::Contains("layr-cc"))],
    }

    row layr_cc_via_daemon_passthrough(leaf: LayrCc, primary_bank: Cc) {
        scene: |w| {
            let _ctl = w.start_local_daemon()?;
            w.shims.install_logged_script("fakecc", "echo 'compiled'; exit 0")?;
            w.env("LAYR_PROJECT", "demo");
            w.layr_cc(&w.main, ["fakecc", "--version"])
        },
        cc: { DbOpens: 2, SqlStatements: 10, ExecTools: 1, Served: 1 },
        witness: [Stdout(Want::Contains("compiled"))],
    }
}
