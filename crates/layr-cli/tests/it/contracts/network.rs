//! Network pillar contract rows: peer sync, Git Smart-HTTP, S3 HTTP/SigV4/`aws_cli`,
//! trust/pairing, peer admin, and `transfer.rs` 64/65-object + 1 MiB boundaries (17 leaves + all NetOps).

use std::fs;
use std::io::BufRead;
use std::net::SocketAddr;

use layr_testkit::{CountingRelay, Want, Witness::*};

use super::{World, read_first_line, wait_host_control};
use crate::contract_rows;
use crate::support::{start_mock_git_http, start_mock_s3};

fn seed_http_git_remote(w: &mut World) -> anyhow::Result<String> {
    let bare = w.sb.dir().join("origin.git");
    w.sb.cmd("git", None, ["init", "--bare", bare.to_str().unwrap()]).ok()?;
    let base = w.attach_mock(start_mock_git_http(bare))?;
    let url = format!("{base}/repo.git");
    w.setup_layr(Some(&w.main), ["trust", "remote", "add", "origin", &url])?;
    Ok(url)
}

contract_rows! {
    // =========================================================================
    // Peer push / pull / clone + transfer.rs boundaries (64 vs 65 objects, 1 MiB)
    // =========================================================================
    row push_peer_delta(leaf: Push, check_peer_served: true) {
        scene: |w| {
            let remote = w.start_peer()?;
            w.setup_layr(Some(&w.main), ["push", &remote])?;
            for i in 0..w.n {
                fs::write(w.main.join(format!("delta_{i:02}.txt")), format!("delta-{i}\n"))?;
            }
            w.setup_layr(Some(&w.main), ["snap", "-m", "delta"])?;
            w.layr(Some(&w.main), ["push", &remote, "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 39, ObjectReads: 34 => 58, ObjectBytesHashed: 7980 => 13656, ObjectBytesTranscoded: 12911 => 21194 },
        peer: { DbOpens: 5, SqlStatements: 101 => 125, SqlWriteTxns: 1, ObjectReads: 4, ObjectsWritten: 6 => 10, ExecTools: 1, Served: 3, ObjectBytesWritten: 607 => 814, ObjectBytesHashed: 3171 => 4095, ObjectBytesTranscoded: 6844 => 10235 },
        ops: { PeerBatchPut: 1, PeerMeta: 1, PeerPush: 1 },
        wire: { Sent: 2941 => 3515, Received: 1194 => 1344 },
        witness: [Json("/synced_commits", Want::Int(1))],
    }

    row pull_peer_idle_304(leaf: Pull, check_peer_served: true) {
        scene: |w| {
            let remote = w.start_peer()?;
            w.setup_layr(Some(&w.main), ["push", &remote])?;
            w.setup_layr(Some(&w.main), ["pull", &remote, "--fetch-only"])?;
            w.layr(Some(&w.main), ["pull", &remote, "--fetch-only", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 28 },
        peer: { DbOpens: 2, SqlStatements: 19, Served: 1 },
        ops: { PeerMeta: 1 },
        wire: { Sent: 601 => 775, Received: 153 },
        witness: [Json("/synced_commits", Want::Int(0))],
    }

    row clone_peer_relayed(leaf: Clone, init_repo: false, check_peer_served: true) {
        scene: |w| {
            let _remote = w.start_peer()?;
            let peer_home = w.peer.as_ref().unwrap().home.clone();
            let repo = layr_core::Repo::init(&peer_home, "demo")?;
            let pm = peer_home.join("projects/demo/lines/main");
            for i in 0..w.n {
                fs::write(pm.join(format!("c_{i:02}.txt")), format!("v{i}\n"))?;
            }
            repo.commit("main", layr_core::CommitOptions { message: "seed".into(), ..Default::default() })?;
            let url = w.peer_url();
            w.layr(None, ["clone", &url, "demo", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 170, SqlWriteTxns: 8, ObjectReads: 12 => 16, ObjectsWritten: 6 => 10, ExecTools: 7, Fsyncs: 1, ObjectBytesWritten: 405 => 590, ObjectBytesHashed: 2043 => 3310, ObjectBytesTranscoded: 2691 => 4325 },
        peer: { DbOpens: 3, SqlStatements: 28, ObjectReads: 6 => 10, Served: 4, ObjectBytesHashed: 48 => 88, ObjectBytesTranscoded: 1037 => 1470 },
        ops: { PeerBatchGet: 1, PeerGitGet: 2, PeerMeta: 1 },
        wire: { Sent: 1345 => 1431, Received: 1952 => 2155 },
        witness: [Json("/synced_commits", Want::Int(1))],
    }

    // Explicit transfer.rs 64-vs-65 object boundary (exercises PeerHas + PeerBatchPut).
    row push_peer_64_vs_65_boundary(leaf: Push, sizes: (64, 65), check_peer_served: true) {
        scene: |w| {
            let remote = w.start_peer()?;
            w.setup_layr(Some(&w.main), ["push", &remote])?;
            for i in 0..w.n {
                fs::write(w.main.join(format!("b_{i:03}.txt")), format!("obj-{i:04}\n"))?;
            }
            w.setup_layr(Some(&w.main), ["snap", "-m", "boundary"])?;
            w.layr(Some(&w.main), ["push", &remote, "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 39, ObjectReads: 394 => 400, ObjectBytesHashed: 92720 => 94132, ObjectBytesTranscoded: 136744 => 138809 },
        peer: { DbOpens: 5, SqlStatements: 463 => 469, SqlWriteTxns: 1, ObjectReads: 4, ObjectsWritten: 66 => 67, ExecTools: 1, Served: 4, ObjectBytesWritten: 3752 => 3805, ObjectBytesHashed: 16234 => 16453, ObjectBytesTranscoded: 56882 => 57722 },
        ops: { PeerBatchPut: 1, PeerHas: 1, PeerMeta: 1, PeerPush: 1 },
        wire: { Sent: 12616 => 12752, Received: 3387 },
        witness: [Json("/synced_commits", Want::Int(1))],
    }

    // Explicit transfer.rs >1 MiB adaptive boundary (incompressible payload exceeds 1 MiB threshold, triggering PeerHas).
    row push_peer_over_1mib_boundary(leaf: Push, sizes: (1, 2), check_peer_served: true) {
        scene: |w| {
            let remote = w.start_peer()?;
            w.setup_layr(Some(&w.main), ["push", &remote])?;
            // Incompressible xorshift64 stream so zstd stays >1 MiB on disk and trips the skip_small threshold.
            let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
            let mut big = Vec::with_capacity(1_150_000 * w.n);
            for _ in 0..(1_150_000 * w.n) {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                big.push(s as u8);
            }
            fs::write(w.main.join("big.bin"), &big)?;
            w.setup_layr(Some(&w.main), ["snap", "-m", "big"])?;
            w.layr(Some(&w.main), ["push", &remote, "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 39, ObjectReads: 16 => 21, ObjectBytesHashed: 1189489 => 2376854, ObjectBytesTranscoded: 2378334 => 4752236 },
        peer: { DbOpens: 5, SqlStatements: 85 => 91, SqlWriteTxns: 1, ObjectReads: 4, ObjectsWritten: 3, ExecTools: 1, Served: 4, ObjectBytesWritten: 1251179 => 2501938, ObjectBytesHashed: 3559971 => 7118044, ObjectBytesTranscoded: 1189372 => 2376113 },
        ops: { PeerBatchPut: 1, PeerHas: 1, PeerMeta: 1, PeerPush: 1 },
        wire: { Sent: 1224853 => 2446858, Received: 1213 => 1260 },
        witness: [Json("/synced_commits", Want::Int(1))],
    }

    // Single Git object push (`batch_git.len() == 1 < 2` routes through `PeerGitPut`).
    row push_peer_single_git_put(leaf: Push, check_peer_served: true) {
        scene: |w| {
            let remote = w.start_peer()?;
            w.setup_layr(Some(&w.main), ["push", &remote])?;
            let repo = layr_core::Repo::open(w.home(), "demo")?;
            let head = repo.get_ref("main", "refs/heads/main")?.unwrap().target_oid;
            let body = format!("object {head}\ntype commit\ntag single-tag\ntagger T <t@e> 1 +0000\n\nhi\n");
            let oid = repo.pool.put_git_object(layr_objects::GitObjKind::Tag, body.as_bytes())?;
            repo.set_ref("main", "refs/tags/single-tag", &oid.to_hex(), false)?;
            w.layr(Some(&w.main), ["push", &remote, "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 39, ObjectReads: 31 => 51, ObjectBytesHashed: 7401 => 12520, ObjectBytesTranscoded: 10770 => 18133 },
        peer: { DbOpens: 5, SqlStatements: 89 => 113, SqlWriteTxns: 1, ObjectsWritten: 1, ExecTools: 3, Served: 3, ObjectBytesWritten: 123, ObjectBytesHashed: 118, ObjectBytesTranscoded: 3806 => 6277 },
        ops: { PeerGitPut: 1, PeerMeta: 1, PeerPush: 1 },
        wire: { Sent: 1873 => 2170, Received: 1218 => 1356 },
        witness: [Json("/transferred_git", Want::Int(1))],
    }

    // Single-object attachment blob push/pull (`PeerBlobPut`, `PeerBlobGet`, `PeerGitGet`).
    row peer_single_blob_and_git_get(leaf: Pull, check_peer_served: true) {
        scene: |w| {
            let remote = w.start_peer()?;
            w.setup_layr(Some(&w.main), ["push", &remote])?;
            // Attach a blob + tag on peer so pull fetches both via PeerBlobGet / PeerGitGet / PeerBatchGet.
            let peer_home = w.peer.as_ref().unwrap().home.clone();
            let prepo = layr_core::Repo::open(&peer_home, "demo")?;
            let head = prepo.get_ref("main", "refs/heads/main")?.unwrap().target_oid;
            let blob = prepo.pool.put_blob(&vec![0xAB; 1_100_000])?;
            let tag_body = format!("object {head}\ntype commit\ntag bigtag\ntagger T <t@e> 1 +0000\n\n{}\n", "x".repeat(1024));
            let tag = prepo.pool.put_git_object(layr_objects::GitObjKind::Tag, tag_body.as_bytes())?;
            prepo.set_ref("main", "refs/tags/bigtag", &tag.to_hex(), false)?;
            prepo.db.write(|tx| {
                tx.execute(
                    "INSERT INTO attachments(id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at)
                     VALUES ('att-big', 'commit', ?1, 'note', 'srv', 'sig', '{}', ?2, 1)",
                    rusqlite::params![head, format!("[\"{}\"]", blob.to_hex())],
                )?;
                Ok(())
            })?;
            w.layr(Some(&w.main), ["pull", &remote, "--fetch-only", "--json"])
        },
        cli: { DbOpens: 5, SqlStatements: 117 => 149, SqlWriteTxns: 3, ObjectReads: 12 => 20, ObjectsWritten: 4, ExecTools: 3, ObjectBytesWritten: 374, ObjectBytesHashed: 1140527 => 1143530, ObjectBytesTranscoded: 1144801 => 1150783 },
        peer: { DbOpens: 2, SqlStatements: 25, ObjectReads: 4, Served: 4, ObjectBytesTranscoded: 5726 => 9884 },
        ops: { PeerBatchGet: 1, PeerBlobGet: 1, PeerGitGet: 1, PeerMeta: 1 },
        wire: { Sent: 1354, Received: 3054 => 3918 },
        witness: [Json("/transferred_blobs", Want::Int(3)), Json("/transferred_git", Want::Int(1))],
    }

    row push_peer_single_blob_put(leaf: Push, check_peer_served: true) {
        scene: |w| {
            let remote = w.start_peer()?;
            w.setup_layr(Some(&w.main), ["push", &remote])?;
            let out = w.setup_layr(Some(&w.main), ["review", "open", "--title", "small", "--json"])?;
            let id = out.json_value()?["id"].as_str().unwrap().to_owned();
            // Single unchunked blob (`batch_blobs.len() == 1 < 2`) routes through `PeerBlobPut`.
            let small = w.sb.dir().join("one.dat");
            fs::write(&small, b"single-blob-payload-bytes")?;
            w.setup_layr(Some(&w.main), ["review", "attach", &id, "--file", small.to_str().unwrap()])?;
            w.layr(Some(&w.main), ["push", &remote, "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 39, ObjectReads: 27 => 47, ObjectBytesHashed: 6603 => 11722, ObjectBytesTranscoded: 10718 => 18081 },
        peer: { DbOpens: 5, SqlStatements: 86 => 110, SqlWriteTxns: 1, ObjectsWritten: 1, Served: 4, ObjectBytesWritten: 54, ObjectBytesHashed: 33, ObjectBytesTranscoded: 4434 => 6905 },
        ops: { PeerBlobPut: 1, PeerHas: 1, PeerMeta: 1, PeerPush: 1 },
        wire: { Sent: 2593 => 2912, Received: 1378 => 1529 },
        witness: [Json("/transferred_blobs", Want::Int(1))],
    }

    // Remote `PeerActionPut` + `PeerActionGet` via real `layr cache cc` against paired peer.
    row peer_action_put_and_get(leaf: CacheCc, check_peer_served: true) {
        scene: |w| {
            let remote = w.start_peer()?;
            w.setup_layr(Some(&w.main), ["push", &remote])?;
            w.shims.install_logged_script(
                "clang",
                "mode=''; out=''; mf=''; prev=''; \
                 for a in \"$@\"; do \
                   if [ \"$a\" = --version ]; then echo 'clang version 18.0.0 (layr-test)'; exit 0; fi; \
                   if [ \"$prev\" = -o ]; then out=\"$a\"; prev=''; continue; fi; \
                   if [ \"$prev\" = -MF ]; then mf=\"$a\"; prev=''; continue; fi; \
                   if [ \"$prev\" = -MQ ] || [ \"$prev\" = -MT ]; then prev=''; continue; fi; \
                   case \"$a\" in -E) mode=E ;; -c) mode=C ;; -o|-MF|-MQ|-MT) prev=\"$a\" ;; esac; \
                 done; \
                 if [ \"$mode\" = E ]; then \
                   [ -n \"$mf\" ] && printf 'a.o: a.c\\n' > \"$mf\"; \
                   printf '#include \"...\" search starts here:\\n#include <...> search starts here:\\nEnd of search list.\\n' >&2; \
                   printf '# 1 \"a.c\"\\nint f(void){return 1;}\\n'; \
                   exit 0; \
                 fi; \
                 [ -n \"$mf\" ] && printf 'a.o: a.c\\n' > \"$mf\"; \
                 [ -n \"$out\" ] && printf 'OBJ-BYTES' > \"$out\"; exit 0",
            )?;
            fs::write(w.main.join("a.c"), "int f(void){return 1;}\n")?;
            w.layr(Some(&w.main), ["cache", "cc", "--", "clang", "-c", "a.c", "-o", "a.o"])
        },
        cli: { DbOpens: 3, SqlStatements: 31, SqlWriteTxns: 2, ObjectsWritten: 2, ExecTools: 3, ObjectBytesWritten: 311, ObjectBytesHashed: 337, ObjectBytesTranscoded: 358 },
        peer: { DbOpens: 4, SqlStatements: 34, SqlWriteTxns: 1, ObjectsWritten: 1, Served: 2, ObjectBytesWritten: 50, ObjectBytesHashed: 50, ObjectBytesTranscoded: 50 },
        ops: { PeerActionGet: 1, PeerActionPut: 1 },
        wire: { Sent: 987, Received: 596 },
        witness: [FileContains("a.o", "OBJ-BYTES")],
    }

    // =========================================================================
    // Git Smart-HTTP behind CountingRelay (`GitPush`, `GitLsRemote`, `GitFetch`)
    // =========================================================================
    row git_http_push_relayed(leaf: Push) {
        scene: |w| {
            let _url = seed_http_git_remote(w)?;
            w.layr(Some(&w.main), ["push", "origin", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 48, SqlWriteTxns: 1, ObjectReads: 2, ExecTools: 10 => 14, ObjectBytesHashed: 440, ObjectBytesTranscoded: 419 },
        ops: { GitPush: 6 => 10 },
        wire: { Sent: 5773 => 9776, Received: 5231 => 9898 },
        witness: [Json("/remote", Want::Exact("origin"))],
    }

    row git_http_push_branch_relayed(leaf: Push) {
        scene: |w| {
            let _url = seed_http_git_remote(w)?;
            w.layr(Some(&w.main), ["push", "origin", "--branch", "feat", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 34, SqlWriteTxns: 1, ObjectReads: 1, ExecTools: 7, ObjectBytesHashed: 285, ObjectBytesTranscoded: 274 },
        ops: { GitLsRemote: 1, GitPush: 1 },
        wire: { Sent: 2570 => 3839, Received: 1340 },
        witness: [Json("/ref", Want::Exact("refs/heads/feat"))],
    }

    row git_http_pull_relayed(leaf: Pull) {
        scene: |w| {
            let _url = seed_http_git_remote(w)?;
            w.setup_layr(Some(&w.main), ["push", "origin"])?;
            w.layr(Some(&w.main), ["pull", "origin", "--fetch-only", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 41 => 45, SqlWriteTxns: 2, ObjectReads: 5 => 9, ExecTools: 5, ObjectBytesHashed: 1378 => 2521, ObjectBytesTranscoded: 1322 => 2419 },
        ops: { GitFetch: 1 },
        wire: { Sent: 233, Received: 879 => 1126 },
        witness: [Json("/remote", Want::Exact("origin"))],
    }

    // =========================================================================
    // S3 HTTP (`S3Head`, `S3Get`, `S3Put`) + `S3AwsCli` behind CountingRelay
    // =========================================================================
    row s3_http_push_and_pull_relayed(leaf: Push) {
        scene: |w| {
            let base = w.attach_mock(start_mock_s3())?;
            let url = format!("s3://testbkt?endpoint={base}");
            w.setup_layr(Some(&w.main), ["trust", "remote", "add", "s3hub", &url])?;
            w.layr(Some(&w.main), ["push", "s3hub", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 37, ObjectReads: 47 => 83, ObjectBytesHashed: 5250 => 9660, ObjectBytesTranscoded: 4980 => 9200 },
        ops: { S3Get: 1, S3Head: 21 => 37, S3Put: 22 => 38 },
        wire: { Sent: 15878 => 28097, Received: 2974 => 5125 },
        witness: [Json("/synced_commits", Want::WorldNPlus(1))],
    }

    row s3_aws_cli_fallback_relayed(leaf: Push) {
        scene: |w| {
            let base = w.attach_mock(start_mock_s3())?;
            let py_bin = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|d| d.join("python3"))
                .find(|p| p.is_file())
                .unwrap_or_else(|| std::path::PathBuf::from("/usr/bin/python3"));
            // Logged `aws` wrapper speaking real HTTP through CountingRelay -> MockHttp S3!
            let py = format!(
                r#"'{}' -c '
import sys, urllib.request, urllib.error, json
args = sys.argv[1:]
if args[:2] == ["configure", "export-credentials"]: sys.exit(1)
if args[:2] == ["configure", "get"]: sys.exit(1)
op = args[1] if len(args) > 1 else ""
def flag(name):
    return args[args.index(name)+1] if name in args else ""
key = flag("--key")
url = "{base}/" + key
if op == "head-object":
    req = urllib.request.Request(url, method="HEAD")
    try:
        with urllib.request.urlopen(req) as r: print(json.dumps({{"ETag": r.headers.get("ETag", "\"1\"")}}))
    except urllib.error.HTTPError as e:
        sys.stderr.write(f"Not Found ({{e.code}})\n"); sys.exit(254)
elif op == "get-object":
    out = args[-1]
    try:
        with urllib.request.urlopen(url) as r:
            open(out, "wb").write(r.read())
            print(json.dumps({{"ETag": r.headers.get("ETag", "\"1\"")}}))
    except urllib.error.HTTPError as e:
        sys.stderr.write(f"NoSuchKey ({{e.code}})\n"); sys.exit(254)
elif op == "put-object":
    body = open(flag("--body"), "rb").read()
    req = urllib.request.Request(url, data=body, method="PUT")
    with urllib.request.urlopen(req) as r: print(json.dumps({{"ETag": r.headers.get("ETag", "\"1\"")}}))
' "$@""#,
                py_bin.display()
            );
            w.shims.install_logged_script("aws", &py)?;
            w.setup_layr(Some(&w.main), ["trust", "remote", "add", "awsrem", "s3://test-bucket/pfx"])?;
            w.layr(Some(&w.main), ["push", "awsrem", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 37, ObjectReads: 47 => 83, ExecTools: 46 => 78, ObjectBytesHashed: 5250 => 9660, ObjectBytesTranscoded: 4980 => 9200 },
        ops: { S3AwsCli: 44 => 76 },
        wire: { Sent: 18921 => 33366, Received: 2974 => 5125 },
        witness: [Json("/synced_commits", Want::WorldNPlus(1))],
    }

    // =========================================================================
    // Trust, Pairing (`PeerPair`, `PeerHealth`) & Peer Admin (`Admin*`)
    // =========================================================================
    row trust_id(leaf: TrustId) {
        scene: |w| w.layr(None, ["trust", "id", "--json"]),
        cli: { DbOpens: 2, SqlStatements: 13 },
        witness: [Json("/id", Want::NonEmpty)],
    }

    row trust_invite_lifecycle(leaf: TrustInvite, primary_bank: Host) {
        scene: |w| w.long_lived_layr(None, ["--json", "trust", "invite", "--role", "contributor", "--listen", "127.0.0.1:0"], read_first_line),
        host: { DbOpens: 2, SqlStatements: 13 },
        witness: [Json("/pair_code", Want::NonEmpty)],
    }

    row trust_pair_lifecycle(leaf: TrustPair, primary_bank: Host) {
        scene: |w| w.long_lived_layr(None, ["--json", "trust", "pair", "--listen", "127.0.0.1:0"], read_first_line),
        host: { DbOpens: 2, SqlStatements: 13 },
        witness: [Json("/pair_code", Want::NonEmpty)],
    }

    row trust_join_relayed(leaf: TrustJoin) {
        scene: |w| {
            // Spawn a real `trust pair` child on a second home and relay `trust join` through CountingRelay.
            let srv_home = w.sb.dir().join("pair-srv");
            fs::create_dir_all(&srv_home)?;
            let mut srv = std::process::Command::new(crate::support::layr_bin())
                .env("HOME", &srv_home)
                .env("LAYR_HOME", &srv_home)
                .args(["--home"])
                .arg(&srv_home)
                .args(["--json", "trust", "pair", "--listen", "127.0.0.1:0"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()?;
            let mut line = String::new();
            std::io::BufReader::new(srv.stdout.take().unwrap()).read_line(&mut line)?;
            let v: serde_json::Value = serde_json::from_str(&line)?;
            let addr: SocketAddr = v["listen_addr"].as_str().unwrap().parse()?;
            let code = v["pair_code"].as_str().unwrap().to_owned();
            let relay = CountingRelay::start(addr)?;
            let shot = w.layr(Some(&w.main), ["trust", "join", &relay.url(""), &code, "--json"]);
            let _ = srv.kill();
            let _ = srv.wait();
            let mut shot = shot?;
            shot.wire = relay.snapshot();
            Ok(shot)
        },
        cli: { DbOpens: 3, SqlStatements: 59, SqlWriteTxns: 3 },
        ops: { PeerPair: 1 },
        wire: { Sent: 388, Received: 402 },
        witness: [Json("/peer_id", Want::NonEmpty)],
    }

    row trust_peers(leaf: TrustPeers) {
        scene: |w| {
            let _ = w.start_peer()?;
            w.layr(Some(&w.main), ["trust", "peers", "--json"])
        },
        cli: { DbOpens: 2, SqlStatements: 11 },
        witness: [Json("", Want::LenEq(1))],
    }

    row trust_grant(leaf: TrustGrant) {
        scene: |w| {
            let _ = w.start_peer()?;
            let pid = w.peer.as_ref().unwrap().peer_id.clone();
            w.layr(Some(&w.main), ["trust", "grant", &pid, "read,write", "--json"])
        },
        cli: { DbOpens: 4, SqlStatements: 25, SqlWriteTxns: 1 },
        witness: [Json("/peer_id", Want::NonEmpty)],
    }

    row trust_revoke(leaf: TrustRevoke) {
        scene: |w| {
            let _ = w.start_peer()?;
            let pid = w.peer.as_ref().unwrap().peer_id.clone();
            w.layr(Some(&w.main), ["trust", "revoke", &pid, "--all", "--json"])
        },
        cli: { DbOpens: 7, SqlStatements: 45, SqlWriteTxns: 2 },
        witness: [Json("/revoked", Want::Bool(true))],
    }

    row trust_gate(leaf: TrustGate) {
        scene: |w| w.layr(Some(&w.main), ["trust", "gate", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 18 },
        witness: [Json("", Want::LenEq(0))],
    }

    row trust_remote_add(leaf: TrustRemoteAdd) {
        scene: |w| w.layr(Some(&w.main), ["trust", "remote", "add", "r1", "peer://127.0.0.1:19999", "--json"]),
        cli: { DbOpens: 1, SqlStatements: 7 },
        witness: [Json("/name", Want::Exact("r1"))],
    }

    row trust_remote_list(leaf: TrustRemoteList) {
        scene: |w| w.layr(Some(&w.main), ["trust", "remote", "list", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 17 },
        witness: [Json("", Want::LenEq(0))],
    }

    row trust_remote_remove(leaf: TrustRemoteRemove) {
        scene: |w| {
            w.setup_layr(Some(&w.main), ["trust", "remote", "add", "r1", "peer://127.0.0.1:19999"])?;
            w.layr(Some(&w.main), ["trust", "remote", "remove", "r1", "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7 },
        witness: [Json("/removed", Want::Exact("r1"))],
    }

    row peer_admin_status_relayed(leaf: PeerStatus, check_peer_served: true) {
        scene: |w| {
            let _ = w.start_peer()?;
            let url = w.peer_url();
            w.layr(Some(&w.main), ["peer", "status", "--peer", &url, "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7 },
        peer: { DbOpens: 1, SqlStatements: 5, Served: 1 },
        ops: { PeerAdminStatus: 1 },
        wire: { Sent: 263, Received: 416 },
        witness: [Json("/projects", Want::LenEq(0))],
    }

    row peer_admin_gc_relayed(leaf: PeerGc, check_peer_served: true) {
        scene: |w| {
            let _ = w.start_peer()?;
            let url = w.peer_url();
            w.layr(Some(&w.main), ["peer", "gc", "--peer", &url, "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7 },
        peer: { DbOpens: 1, SqlStatements: 5, Served: 1 },
        ops: { PeerAdminGc: 1 },
        wire: { Sent: 341, Received: 268 },
        witness: [Json("/scanned_objects", Want::Int(0))],
    }

    row peer_admin_prune_relayed(leaf: PeerPrune, check_peer_served: true) {
        scene: |w| {
            let remote = w.start_peer()?;
            w.setup_layr(Some(&w.main), ["push", &remote])?;
            let url = w.peer_url();
            w.layr(Some(&w.main), ["peer", "prune", "demo", "--peer", &url, "--json"])
        },
        cli: { DbOpens: 2, SqlStatements: 13 },
        peer: { DbOpens: 2, SqlStatements: 17, SqlWriteTxns: 1, Served: 1 },
        ops: { PeerAdminPrune: 1 },
        wire: { Sent: 421, Received: 226 },
        witness: [Json("/project", Want::Exact("demo"))],
    }

    // Deterministic background `sync_loop` cycle triggered via `POST /_host/sync` against a real peer.
    row host_sync_loop_cycle_relayed(leaf: DaemonStart, primary_bank: Host, check_peer_served: true) {
        scene: |w| {
            let remote = w.start_peer()?;
            w.setup_layr(Some(&w.main), ["push", &remote])?;
            let repo = layr_core::Repo::open(w.home(), "demo")?;
            let mut rcfg = repo.load_repo_config()?;
            if let Some(r) = rcfg.remotes.get_mut(&remote) {
                r.sync = layr_core::SyncMode::Continuous;
            }
            repo.save_repo_config(&rcfg)?;
            w.long_lived_layr(None, ["daemon", "start", "--role", "local", "--listen", "127.0.0.1:0"], |home, _| {
                let ctl = wait_host_control(home, None)?;
                #[expect(clippy::disallowed_methods)]
                let mut stream = std::os::unix::net::UnixStream::connect(&ctl)?;
                stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
                stream.set_write_timeout(Some(std::time::Duration::from_secs(10)))?;
                let (code, body) = layr_objects::fsutil::http1_exchange(&mut stream, "POST", "/_host/sync", None, &[], false)?;
                anyhow::ensure!(code == 200, "POST /_host/sync failed ({code}): {}", String::from_utf8_lossy(&body));
                Ok(String::from_utf8_lossy(&body).into_owned())
            })
        },
        host: { DbOpens: 10, SqlStatements: 177 => 221, SqlWriteTxns: 3, ObjectReads: 51 => 91, ExecTools: 1, Fsyncs: 1, Served: 1, ObjectBytesHashed: 13769 => 24923, ObjectBytesTranscoded: 20748 => 36988 },
        peer: { DbOpens: 7, SqlStatements: 96 => 120, SqlWriteTxns: 1, Served: 3, ObjectBytesTranscoded: 8866 => 15495 },
        ops: { PeerMeta: 2, PeerPush: 1 },
        wire: { Sent: 1645 => 1952, Received: 2883 => 3876 },
        witness: [Json("/cycles", Want::Int(1)), Json("/synced_projects/0", Want::Exact("demo"))],
    }
}
