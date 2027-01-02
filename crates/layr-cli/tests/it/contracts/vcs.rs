//! VCS pillar contract rows: lines, snapshots, history, layers, merge/land, and Git bridge (34 leaves).

use std::fs;
use std::path::PathBuf;

use layr_testkit::{Want, Witness::*};

use super::World;
use crate::contract_rows;

fn seed_topic_line(w: &World, file: &str) -> anyhow::Result<PathBuf> {
    w.setup_layr(Some(&w.main), ["fork", "topic"])?;
    let topic = w.line("topic");
    fs::write(topic.join(file), "t\n")?;
    w.setup_layr(Some(&topic), ["snap", "-m", "topic"])?;
    w.advance_tick()?;
    w.setup_layr(Some(&w.main), ["status", "--json"])?;
    w.setup_layr(Some(&topic), ["status", "--json"])?;
    Ok(topic)
}

fn dirty_one_and_tick(w: &World, content: &str) -> anyhow::Result<()> {
    w.warm_stat_cache()?;
    fs::write(w.main.join("pkg/f_00.rs"), content)?;
    w.advance_tick()
}

contract_rows! {
    row new_project(leaf: New, init_repo: false) {
        scene: |w| w.layr(None, ["new", "fresh", "--json"]),
        cli: { DbOpens: 1, SqlStatements: 58, SqlWriteTxns: 3, ExecTools: 2 },
        witness: [Json("/project", Want::Exact("fresh"))],
    }

    row new_from_git_import(leaf: New, init_repo: false, sizes: (100, 200)) {
        scene: |w| {
            let src = w.sb.dir().join("src-git");
            fs::create_dir_all(&src)?;
            w.sb.cmd("git", Some(&src), ["init", "-b", "main"]).ok()?;
            w.sb.cmd("git", Some(&src), ["config", "user.name", "T"]).ok()?;
            w.sb.cmd("git", Some(&src), ["config", "user.email", "t@e"]).ok()?;
            for i in 0..w.n {
                fs::write(src.join(format!("g_{i:03}.txt")), format!("git-{i}\n"))?;
            }
            w.sb.cmd("git", Some(&src), ["add", "."]).ok()?;
            w.sb.cmd("git", Some(&src), ["commit", "-m", "init"]).ok()?;
            w.layr(None, ["new", "imported", "--from-git", src.to_str().unwrap(), "--json"])
        },
        cli: { DbOpens: 1, SqlStatements: 106, SqlWriteTxns: 8, ObjectReads: 103 => 203, GitPacksWritten: 1, GitObjectsPacked: 102 => 202, ExecTools: 10, Fsyncs: 7, ObjectBytesWritten: 4450 => 8900, ObjectBytesHashed: 13100 => 26200 },
        witness: [Json("/project", Want::Exact("imported"))],
    }

    row fork_clean(leaf: Fork, requires: TrustedCtime) {
        scene: |w| { w.warm_stat_cache()?; w.layr(Some(&w.main), ["fork", "feat", "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 51, SqlWriteTxns: 1, ObjectReads: 2, ExecTools: 2, Fsyncs: 1, ObjectBytesHashed: 308 => 452, ObjectBytesTranscoded: 289 => 434 },
        witness: [Json("/name", Want::Exact("feat")), FileExists("../feat/root.txt")],
    }

    row fork_list(leaf: Fork) {
        scene: |w| w.layr(Some(&w.main), ["fork", "--list", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 25 => 29 },
        witness: [Json("", Want::LenAtLeastN)],
    }

    row close_clean(leaf: Close, requires: TrustedCtime) {
        scene: |w| {
            w.setup_layr(Some(&w.main), ["fork", "gone"])?;
            w.advance_tick()?;
            // Keep WAL pinned across `close` so the detached trash-sweep child never races WAL
            // teardown with the exiting parent CLI (eliminating spurious SQLite retry opens).
            let _wal_pin = layr_core::Repo::open(w.home(), "demo")?;
            w.layr(Some(&w.main), ["close", "gone", "--json"])
        },
        cli: { DbOpens: 6, SqlStatements: 83 => 99, SqlWriteTxns: 1, FilesStat: 7 => 11, ObjectReads: 5, LayrProcs: 2, ExecTools: 2, ObjectBytesHashed: 903 => 1047, ObjectBytesTranscoded: 854 => 999 },
        witness: [Json("/closed", Want::Exact("gone")), FileAbsent("../gone")],
    }

    row snap_single_dirty(leaf: Snap, requires: TrustedCtime) {
        scene: |w| { dirty_one_and_tick(w, "pub const V_0: usize = 999;\n")?; w.layr(Some(&w.main), ["snap", "-m", "one edit", "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 67, SqlWriteTxns: 2, FilesStat: 7 => 11, FilesHashed: 1, ObjectReads: 9, ObjectsWritten: 4, ExecTools: 1, Fsyncs: 1, BytesHashed: 36, ObjectBytesWritten: 577 => 685, ObjectBytesHashed: 2789 => 3367, ObjectBytesTranscoded: 2055 => 2488 },
        witness: [Json("/0/oid", Want::NonEmpty)],
    }

    row snap_amend_single(leaf: Snap, requires: TrustedCtime) {
        scene: |w| {
            w.warm_stat_cache()?;
            fs::write(w.main.join("pkg/f_00.rs"), "pub const V_0: usize = 111;\n")?;
            w.setup_layr(Some(&w.main), ["snap", "-m", "amend-base"])?;
            fs::write(w.main.join("pkg/f_00.rs"), "pub const V_0: usize = 222;\n")?;
            w.advance_tick()?;
            w.layr(Some(&w.main), ["snap", "--amend", "-m", "amended", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 86 => 98, SqlWriteTxns: 2, FilesStat: 7 => 11, FilesHashed: 1, ObjectReads: 9, ObjectsWritten: 4, ExecTools: 1, Fsyncs: 1, BytesHashed: 28, ObjectBytesWritten: 565 => 669, ObjectBytesHashed: 2695 => 3255, ObjectBytesTranscoded: 1996 => 2416 },
        witness: [Json("/0/oid", Want::NonEmpty)],
    }

    row status_clean_warm(leaf: Status, requires: TrustedCtime) {
        scene: |w| { w.warm_stat_cache()?; w.layr(Some(&w.main), ["status", "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 35, FilesStat: 7 => 11, ObjectReads: 5, ObjectBytesHashed: 903 => 1047, ObjectBytesTranscoded: 854 => 999 },
        witness: [Json("/line", Want::Exact("main")), Json("/changes_by_layer", Want::LenEq(0))],
    }

    row status_dirty_one(leaf: Status, requires: TrustedCtime) {
        scene: |w| { dirty_one_and_tick(w, "pub const V_0: usize = 777;\n")?; w.layr(Some(&w.main), ["status", "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 49 => 53, SqlWriteTxns: 1, FilesStat: 7 => 11, FilesHashed: 1, ObjectReads: 7, BytesHashed: 36, ObjectBytesHashed: 1103 => 1247, ObjectBytesTranscoded: 1037 => 1181 },
        witness: [Json("/changes_by_layer/main", Want::LenEq(1))],
    }

    row diff_working_one(leaf: Diff, requires: TrustedCtime) {
        scene: |w| { dirty_one_and_tick(w, "pub const V_0: usize = 42;\n")?; w.layr(Some(&w.main), ["diff", "--stat"]) },
        cli: { DbOpens: 3, SqlStatements: 33, SqlWriteTxns: 1, FilesStat: 7 => 11, FilesHashed: 1, ObjectReads: 5, BytesHashed: 35, ObjectBytesHashed: 680 => 825, ObjectBytesTranscoded: 607 => 751 },
        witness: [Stdout(Want::Contains("pkg/f_00.rs"))],
    }

    row log_bounded(leaf: Log) {
        scene: |w| w.layr(Some(&w.main), ["log", "-n", "3", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 25 },
        witness: [Json("", Want::LenEq(3))],
    }

    row undo_last_commit(leaf: Undo, requires: TrustedCtime) {
        scene: |w| {
            w.warm_stat_cache()?;
            fs::write(w.main.join("undo_me.txt"), "temp\n")?;
            w.setup_layr(Some(&w.main), ["snap", "-m", "temp"])?;
            w.advance_tick()?;
            w.layr(Some(&w.main), ["undo", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 70 => 78, SqlWriteTxns: 2, ObjectReads: 7, ExecTools: 2, Fsyncs: 1, ObjectBytesHashed: 1510, ObjectBytesTranscoded: 1441 },
        witness: [Json("/kind", Want::Exact("commit")), FileAbsent("undo_me.txt")],
    }

    row undo_log_bounded(leaf: Undo) {
        scene: |w| w.layr(Some(&w.main), ["undo", "--log", "-n", "3", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 18 },
        witness: [Json("", Want::LenEq(3))],
    }

    row why_file(leaf: Why) {
        scene: |w| w.layr(Some(&w.main), ["why", "pkg/f_00.rs", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 44 => 48, ObjectReads: 8 => 12, ObjectBytesHashed: 861 => 1624, ObjectBytesTranscoded: 789 => 1515 },
        witness: [Json("/path", Want::Exact("pkg/f_00.rs"))],
    }

    row land_topic(leaf: Land, requires: TrustedCtime) {
        scene: |w| { let topic = seed_topic_line(w, "topic.txt")?; w.layr(Some(&topic), ["land", "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 114, SqlWriteTxns: 2, FilesStat: 15 => 23, ObjectReads: 28, ExecTools: 1, Fsyncs: 1, ObjectBytesHashed: 4824 => 5112, ObjectBytesTranscoded: 4560 => 4848 },
        witness: [Json("/has_conflicts", Want::Bool(false)), FileExists("../main/topic.txt")],
    }

    row merge_legacy(leaf: Merge, requires: TrustedCtime) {
        scene: |w| { seed_topic_line(w, "m.txt")?; w.layr(Some(&w.main), ["merge", "topic", "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 112, SqlWriteTxns: 2, FilesStat: 15 => 23, ObjectReads: 28, ExecTools: 1, Fsyncs: 1, ObjectBytesHashed: 4795 => 5084, ObjectBytesTranscoded: 4531 => 4820 },
        witness: [Json("/has_conflicts", Want::Bool(false)), FileExists("m.txt")],
    }

    row line_fork_legacy(leaf: LineFork, requires: TrustedCtime) {
        scene: |w| { w.warm_stat_cache()?; w.layr(Some(&w.main), ["line", "fork", "legacy-child", "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 70, SqlWriteTxns: 1, FilesHashed: 7 => 11, ObjectReads: 14, ExecTools: 2, Fsyncs: 1, BytesHashed: 128 => 232, ObjectBytesHashed: 2161 => 2739, ObjectBytesTranscoded: 2031 => 2609 },
        witness: [Json("/name", Want::Exact("legacy-child")), FileExists("../legacy-child/root.txt")],
    }

    row checkpoint_rollback_legacy(leaf: CheckpointRollback, requires: TrustedCtime) {
        scene: |w| {
            w.warm_stat_cache()?;
            // Save checkpoint 1 on the clean line (`write_activity = None`), then dirty one file so
            // `dirty_write_activity != line.write_activity` deterministically independent of wall-clock rollover.
            w.setup_layr(Some(&w.main), ["snap", "--checkpoint"])?;
            fs::write(w.main.join("pkg/f_00.rs"), "pub const CP: usize = 2;\n")?;
            w.advance_tick()?;
            w.layr(Some(&w.main), ["checkpoint", "rollback", "1", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 41, SqlWriteTxns: 2, FilesStat: 7 => 11, FilesHashed: 1, ObjectReads: 7, BytesHashed: 33, ObjectBytesHashed: 961 => 1249, ObjectBytesTranscoded: 897 => 1185 },
        witness: [Json("/epoch", Want::Int(1)), FileContains("pkg/f_00.rs", "V_0: usize = 0")],
    }

    row layer_list(leaf: LayerList) {
        scene: |w| w.layr(Some(&w.main), ["layer", "list", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 18 },
        witness: [Json("/0/name", Want::Exact("main"))],
    }

    row layer_create(leaf: LayerCreate) {
        scene: |w| w.layr(Some(&w.main), ["layer", "create", "sec", "--visibility", "private", "--paths", "sec/**", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 44 => 52, SqlWriteTxns: 1, FilesStat: 11 => 19, ObjectReads: 7 => 11, ObjectBytesHashed: 644 => 970, ObjectBytesTranscoded: 583 => 876 },
        witness: [Json("/name", Want::Exact("sec"))],
    }

    row layer_grant(leaf: LayerGrant) {
        scene: |w| {
            w.setup_layr(Some(&w.main), ["layer", "create", "sec", "--visibility", "private", "--paths", "sec/**"])?;
            let _ = w.start_peer()?;
            let pid = w.peer.as_ref().unwrap().peer_id.clone();
            w.layr(Some(&w.main), ["layer", "grant", "sec", &pid, "--json"])
        },
        cli: { DbOpens: 7, SqlStatements: 45, SqlWriteTxns: 2 },
        witness: [Json("/layer", Want::Exact("sec"))],
    }

    row layer_rotate(leaf: LayerRotate) {
        scene: |w| {
            w.setup_layr(Some(&w.main), ["layer", "create", "sec", "--visibility", "private", "--paths", "sec/**"])?;
            w.layr(Some(&w.main), ["layer", "rotate", "sec", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 24, SqlWriteTxns: 1 },
        witness: [Json("/layer", Want::Exact("sec"))],
    }

    row git_fsmonitor(leaf: GitFsmonitor) {
        scene: |w| w.layr(Some(&w.main), ["git", "fsmonitor", "2", "0"]),
        cli: { DbOpens: 3, SqlStatements: 17 },
        witness: [Stdout(Want::NonEmpty)],
    }

    row git_rev_parse(leaf: GitRevParse) {
        scene: |w| w.layr(Some(&w.main), ["git", "rev-parse", "@"]),
        cli: { DbOpens: 3, SqlStatements: 18 },
        witness: [Stdout(Want::NonEmpty)],
    }

    row git_show(leaf: GitShow) {
        scene: |w| w.layr(Some(&w.main), ["git", "show", "@", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 21, ObjectReads: 2, ObjectBytesHashed: 309, ObjectBytesTranscoded: 290 },
        witness: [Json("/commit/oid", Want::NonEmpty)],
    }

    row git_blame(leaf: GitBlame) {
        scene: |w| w.layr(Some(&w.main), ["git", "blame", "pkg/f_00.rs", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 24, ObjectReads: 7 => 11, ObjectBytesHashed: 815 => 1578, ObjectBytesTranscoded: 752 => 1478 },
        witness: [Json("", Want::LenEq(1))],
    }

    row git_ref_set(leaf: GitRefSet) {
        scene: |w| w.layr(Some(&w.main), ["git", "ref", "set", "refs/heads/custom", "@", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 40, SqlWriteTxns: 1, ExecTools: 3 },
        witness: [Json("/name", Want::Exact("refs/heads/custom"))],
    }

    row git_ref_list(leaf: GitRefList) {
        scene: |w| w.layr(Some(&w.main), ["git", "ref", "list", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 18 },
        witness: [Json("", Want::LenAtLeastN)],
    }

    row git_ref_delete(leaf: GitRefDelete) {
        scene: |w| { w.setup_layr(Some(&w.main), ["git", "ref", "set", "refs/heads/delme", "@"])?; w.layr(Some(&w.main), ["git", "ref", "delete", "refs/heads/delme", "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 36, SqlWriteTxns: 1, ExecTools: 3 },
        witness: [Json("/deleted", Want::Bool(true))],
    }

    row git_ref_native(leaf: GitRefNative) {
        scene: |w| w.layr(Some(&w.main), ["git", "ref", "native", "--json"]),
        cli: { DbOpens: 2, SqlStatements: 48 => 72, ExecTools: 5 => 9 },
        witness: [Json("", Want::LenEq(0))],
    }

    row git_ref_import(leaf: GitRefImport) {
        scene: |w| { w.sb.cmd("git", Some(&w.main), ["branch", "native-only"]).ok()?; w.layr(Some(&w.main), ["git", "ref", "import", "refs/heads/native-only", "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 72 => 92, SqlWriteTxns: 1, ExecTools: 5 },
        witness: [Json("/imported_refs/0/name", Want::Exact("refs/heads/native-only"))],
    }

    row git_tag(leaf: GitTag) {
        scene: |w| w.layr(Some(&w.main), ["git", "tag", "rel-new", "@", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 34, SqlWriteTxns: 1, ExecTools: 3 },
        witness: [Json("/tag", Want::Exact("refs/tags/rel-new"))],
    }

    row git_stash_push(leaf: GitStashPush, requires: TrustedCtime) {
        scene: |w| { dirty_one_and_tick(w, "pub const STASH: usize = 1;\n")?; w.layr(Some(&w.main), ["git", "stash", "push", "-m", "wip", "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 95, SqlWriteTxns: 4, FilesStat: 7 => 11, FilesHashed: 1, ObjectReads: 16, ObjectsWritten: 4, ExecTools: 2, Fsyncs: 2, BytesHashed: 36, ObjectBytesWritten: 571 => 679, ObjectBytesHashed: 3773 => 4639, ObjectBytesTranscoded: 2979 => 3701 },
        witness: [Json("/stash", Want::Contains("refs/stash/"))],
    }

    row git_stash_pop(leaf: GitStashPop, requires: TrustedCtime) {
        scene: |w| {
            w.warm_stat_cache()?;
            fs::write(w.main.join("pkg/f_00.rs"), "pub const STASH: usize = 1;\n")?;
            w.setup_layr(Some(&w.main), ["git", "stash", "push", "-m", "wip"])?;
            w.advance_tick()?;
            w.layr(Some(&w.main), ["git", "stash", "pop", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 44, SqlWriteTxns: 2, ObjectReads: 7, ObjectBytesHashed: 962 => 1395, ObjectBytesTranscoded: 898 => 1331 },
        witness: [Json("/has_conflicts", Want::Bool(false)), FileContains("pkg/f_00.rs", "STASH: usize = 1")],
    }

    row git_stash_list(leaf: GitStashList) {
        scene: |w| w.layr(Some(&w.main), ["git", "stash", "list", "--json"]),
        cli: { DbOpens: 3, SqlStatements: 18 },
        witness: [Json("", Want::LenEq(0))],
    }

    row git_rebase(leaf: GitRebase, requires: TrustedCtime) {
        scene: |w| {
            w.setup_layr(Some(&w.main), ["fork", "rb"])?;
            let rb = w.line("rb");
            fs::write(rb.join("rb.txt"), "rb\n")?;
            w.setup_layr(Some(&rb), ["snap", "-m", "rb"])?;
            fs::write(w.main.join("main_ahead.txt"), "ahead\n")?;
            w.setup_layr(Some(&w.main), ["snap", "-m", "ahead"])?;
            w.advance_tick()?;
            w.layr(Some(&rb), ["git", "rebase", "main", "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 86, SqlWriteTxns: 3, FilesStat: 8 => 12, ObjectReads: 25, ObjectsWritten: 2, ExecTools: 1, Fsyncs: 1, ObjectBytesWritten: 452, ObjectBytesHashed: 5620 => 6197, ObjectBytesTranscoded: 4869 => 5447 },
        witness: [Json("/has_conflicts", Want::Bool(false)), FileExists("main_ahead.txt")],
    }

    row git_cherry_pick(leaf: GitCherryPick, requires: TrustedCtime) {
        scene: |w| {
            w.setup_layr(Some(&w.main), ["fork", "src"])?;
            let src = w.line("src");
            fs::write(src.join("pick.txt"), "picked\n")?;
            let out = w.setup_layr(Some(&src), ["snap", "-m", "pick", "--json"])?;
            let oid = out.json_value()?[0]["oid"].as_str().unwrap().to_string();
            w.advance_tick()?;
            w.layr(Some(&w.main), ["git", "cherry-pick", &oid, "--json"])
        },
        cli: { DbOpens: 3, SqlStatements: 88, SqlWriteTxns: 3, FilesStat: 7 => 11, ObjectReads: 26, ObjectsWritten: 1, ObjectsDeduped: 1, ExecTools: 1, Fsyncs: 1, ObjectBytesWritten: 237, ObjectBytesHashed: 4811 => 5389, ObjectBytesTranscoded: 4093 => 4670 },
        witness: [Json("/commit_oid", Want::NonEmpty), FileExists("pick.txt")],
    }

    row git_revert(leaf: GitRevert, requires: TrustedCtime) {
        scene: |w| { w.warm_stat_cache()?; w.layr(Some(&w.main), ["git", "revert", "@", "--json"]) },
        cli: { DbOpens: 3, SqlStatements: 81, SqlWriteTxns: 3, FilesStat: 7 => 11, ObjectReads: 26, ObjectsWritten: 1, ObjectsDeduped: 1, ExecTools: 1, Fsyncs: 1, ObjectBytesWritten: 244, ObjectBytesHashed: 4603 => 5181, ObjectBytesTranscoded: 3914 => 4492 },
        witness: [Json("/commit_oid", Want::NonEmpty)],
    }
}
