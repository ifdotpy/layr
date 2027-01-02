//! FS, daemon, sys maintenance, tmpfs cold-path, and FUSE live-status contract rows (16 leaves).

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use layr_testkit::{Want, Witness::*};

use super::read_first_line;
use crate::contract_rows;
use crate::support::{make_fake_layr_tar_gz, start_mock_release_server};

contract_rows! {
    row daemon_start_peer_lifecycle(leaf: DaemonStart, primary_bank: Host) {
        scene: |w| w.long_lived_layr(
            None,
            ["--json", "daemon", "start", "--role", "peer", "--listen", "127.0.0.1:0", "--gc-interval-secs", "0"],
            |_home, stdout| read_first_line(stdout),
        ),
        host: { DbOpens: 2, SqlStatements: 13, Fsyncs: 1 },
        witness: [Json("/listen_addr", Want::Contains("127.0.0.1:"))],
    }

    row daemon_restart_handoff(leaf: DaemonRestart) {
        scene: |w| {
            struct StopReplacement<'a>(&'a super::World);
            impl Drop for StopReplacement<'_> {
                fn drop(&mut self) {
                    let _ = self.0.setup_layr(None, ["daemon", "stop"]);
                }
            }
            let _ctl = w.start_local_daemon()?;
            let _stop = StopReplacement(w);
            w.layr(Some(&w.main), ["daemon", "restart", "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7 },
        host: { DbOpens: 5, SqlStatements: 30, LayrProcs: 1, Fsyncs: 2 },
        witness: [Json("/running", Want::Bool(true))],
    }

    row daemon_stop_live(leaf: DaemonStop) {
        scene: |w| {
            let _ctl = w.start_local_daemon()?;
            w.layr(Some(&w.main), ["daemon", "stop", "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 7 },
        witness: [Json("/stopped", Want::Bool(true))],
    }

    row daemon_status_offline(leaf: DaemonStatus) {
        scene: |w| w.layr(Some(&w.main), ["daemon", "status", "--role", "local", "--json"]),
        witness: [Json("/running", Want::Bool(false))],
    }

    row sys_gc(leaf: SysGc) {
        scene: |w| w.layr(Some(&w.main), ["sys", "gc", "--json"]),
        cli: { DbOpens: 6, SqlStatements: 52, ObjectReads: 6 => 10, ObjectBytesHashed: 780 => 1543, ObjectBytesTranscoded: 726 => 1452 },
        witness: [Json("/deleted_objects", Want::Int(0)), Json("/git_packs_removed", Want::Int(0))],
    }

    row sys_sweep_dry_run(leaf: SysSweep) {
        scene: |w| w.layr(Some(&w.main), ["sys", "sweep", "--dry-run", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 19 },
        witness: [Json("/run_state/dry_run", Want::Bool(true))],
    }

    row sys_archive(leaf: SysArchive) {
        scene: |w| w.layr(Some(&w.main), ["sys", "archive", "sib_00", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 37, SqlWriteTxns: 1, FilesStat: 1, ObjectReads: 3, ObjectBytesHashed: 246, ObjectBytesTranscoded: 221 },
        witness: [Json("/archived/0/name", Want::Exact("sib_00"))],
    }

    row sys_restore(leaf: SysRestore) {
        scene: |w| {
            w.setup_layr(Some(&w.main), ["sys", "archive", "sib_00"])?;
            w.layr(Some(&w.main), ["sys", "restore", "sib_00", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 28, SqlWriteTxns: 1 },
        witness: [Json("/restored/0/name", Want::Exact("sib_00"))],
    }

    row sys_stats(leaf: SysStats) {
        scene: |w| w.layr(Some(&w.main), ["sys", "stats", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 20 },
        witness: [Json("/action_cache/hits", Want::Int(0))],
    }

    row sys_doctor(leaf: SysDoctor) {
        scene: |w| w.layr(Some(&w.main), ["sys", "doctor", "--json"]),
        cli: { DbOpens: 2, SqlStatements: 7, ExecTools: 1 },
        witness: [Json("/projects/0", Want::Exact("demo"))],
    }

    row sys_config_get(leaf: SysConfigGet) {
        scene: |w| {
            w.setup_layr(Some(&w.main), ["sys", "config", "set", "check.fast", "true"])?;
            w.layr(Some(&w.main), ["sys", "config", "get", "check.fast", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 18 },
        witness: [Json("/value", Want::Exact("true"))],
    }

    row sys_config_set(leaf: SysConfigSet) {
        scene: |w| w.layr(Some(&w.main), ["sys", "config", "set", "check.fast", "true", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 17 },
        witness: [Json("/key", Want::Exact("check.fast"))],
    }

    row sys_config_list(leaf: SysConfigList) {
        scene: |w| w.layr(Some(&w.main), ["sys", "config", "list", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 18 },
        witness: [Json("/caches", Want::LenEq(0))],
    }

    row sys_update_relayed(leaf: SysUpdate) {
        scene: |w| {
            let source = format!("{}/p/layr", w.attach_mock(start_mock_release_server(make_fake_layr_tar_gz()))?);
            let install = w.sb.dir().join("bin/layr-updated");
            w.layr(None, ["sys", "update", "--source", &source, "--version", "v9.9.9", "--target", install.to_str().unwrap(), "--force", "--json"])
        },
        cli: { DbOpens: 2, SqlStatements: 13, ExecTools: 1 },
        ops: { ReleaseDownload: 1, ReleaseList: 1 },
        wire: { Sent: 249, Received: 475 },
        witness: [Json("/updated", Want::Bool(true))],
    }

    row sys_version(leaf: SysVersion) {
        scene: |w| w.layr(None, ["sys", "version", "--json"]),
        cli: { LayrProcs: 1 },
        witness: [Json("/version", Want::NonEmpty)],
    }

    row sys_watch_once(leaf: SysWatch, requires: TrustedCtime) {
        scene: |w| {
            w.warm_stat_cache()?;
            w.layr(Some(&w.main), ["sys", "watch", "--once", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 78 => 126, FilesStat: 11 => 19, ObjectReads: 16 => 28, ObjectBytesHashed: 1599 => 2725, ObjectBytesTranscoded: 1459 => 2482 },
        witness: [Json("", Want::LenEq(0))],
    }

    // Dedicated tmpfs cold-path contract: verifies hashing scales linearly O(N) on untrusted ctime
    // and never writes stale stat_cache rows.
    row status_tmpfs_cold_path(leaf: Status, requires: UntrustedCtime) {
        scene: |w| {
            w.setup_layr(Some(&w.main), ["status", "--json"])?;
            w.layr(Some(&w.main), ["status", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 35, FilesStat: 7 => 11, FilesHashed: 7 => 11, ObjectReads: 5, BytesHashed: 128 => 232, ObjectBytesHashed: 903 => 1047, ObjectBytesTranscoded: 854 => 999 },
        witness: [Json("/line", Want::Exact("main")), Json("/changes_by_layer", Want::LenEq(0))],
    }

    // Dedicated tmpfs `run --work` fail-closed contract: verifies work slots are never saved or
    // reused when `dir_tracks_mapped_writes` is false (tmpfs).
    row run_work_tmpfs_stays_cold(leaf: Run, requires: UntrustedCtime) {
        scene: |w| {
            fs::write(w.main.join("layr.toml"), "[caches.build]\npath = \"build\"\nadapter = \"ninja\"\n")?;
            w.setup_layr(Some(&w.main), ["snap", "-m", "decl work cache"])?;
            w.setup_layr(
                Some(&w.main),
                ["run", "--work", "--", "sh", "-c", "mkdir -p build && echo stale > build/marker.txt"],
            )?;
            w.layr(Some(&w.main), ["run", "--work", "--json", "--", "test", "!", "-f", "build/marker.txt"])
        },
        cli: { DbOpens: 3, SqlStatements: 75, SqlWriteTxns: 1, FilesStat: 24 => 36, FilesHashed: 24 => 36, ObjectReads: 37 => 41, ExecTools: 7, Fsyncs: 1, BytesHashed: 504 => 816, ObjectBytesHashed: 4673 => 5929, ObjectBytesTranscoded: 4355 => 5579 },
        witness: [Json("/state", Want::Exact("passed")), FileAbsent("../../caches/.work-slots")],
    }

    // Dedicated FUSE3 live-status contract: clean live line stats & hashes 0 files.
    row status_fuse_live(leaf: Status, requires: Fuse) {
        scene: |w| {
            let _ctl = w.start_local_daemon()?;
            w.setup_layr(Some(&w.main), ["fork", "live"])?;
            let live = w.line("live");
            // Wait briefly for mount readiness.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !Path::new(&live).join("root.txt").exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            w.layr(Some(&live), ["status", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 36, ObjectReads: 5, ObjectBytesHashed: 903 => 1047, ObjectBytesTranscoded: 854 => 999 },
        host: { Served: 1 },
        witness: [Json("/line", Want::Exact("live")), Json("/changes_by_layer", Want::LenEq(0))],
    }

    // Dedicated deterministic trash-reaper cycle (`sys sweep --trash-only`).
    row sys_sweep_trash_reaper_cycle(leaf: SysSweep) {
        scene: |w| {
            let trash = w.home().join("projects/demo/.layr-trash/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-line");
            fs::create_dir_all(&trash)?;
            fs::write(trash.join("old.bin"), b"trash")?;
            w.layr(None, ["sys", "sweep", "--trash-only"])
        },
        cli: { DbOpens: 3, SqlStatements: 19 },
        witness: [FileAbsent("../../.layr-trash/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-line")],
    }
}
