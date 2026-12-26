use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use layr_testkit::{CostSnapshot, Scaling, assert_cost, assert_cost_golden, assert_scaling, fixtures};

use crate::support::RepoFixture;

fn unix_now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// Wait strictly until the kernel `ctime` second of freshly created files is older than
/// `repo_merge.rs`'s 1-second racy-ctime guard (`ctime_sec + 1 < now_sec`).
fn wait_past_racy_ctime_window(created_sec: u64) {
    let target = created_sec + 2;
    while unix_now_secs() <= target {
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn has_trusted_ctime(fx: &RepoFixture) -> bool {
    layr_objects::fsutil::path_has_trusted_ctime(&fx.main)
}

fn setup_seeded_repo(label: &str, n_files: usize) -> (RepoFixture, u64) {
    let fx = RepoFixture::init(label, "demo");
    fixtures::seed_synthetic_rs_tree(&fx.main, n_files).unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    let settled_sec = unix_now_secs();
    (fx, settled_sec)
}

fn golden_path(name: &str) -> PathBuf {
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    manifest_dir.join("tests/it/scenarios/vcs/lines").join(name)
}

/// Clean `status` on a warmed workspace reads zero file contents and writes zero objects or txns.
#[test]
fn clean_status_reads_zero_file_contents_after_stat_cache_warm() {
    let (fx, created_sec) = setup_seeded_repo("cost-clean-status", 200);
    if !has_trusted_ctime(&fx) {
        return;
    }
    wait_past_racy_ctime_window(created_sec);

    // First status populates stat_cache.
    fx.layr(&fx.main, ["status", "--json"]).ok().unwrap();

    // Second status must hit stat_cache for every file with 0 content hashes, 0 writes, and 1 tree walk.
    let (_out, cost) = fx.layr(&fx.main, ["status", "--json"]).measure().unwrap();
    assert_cost!(cost, {
        FilesStat == 200,
        StatCacheHits == 200,
        FilesHashed == 0,
        BytesHashed == 0,
        ObjectReads <= 25,
        ObjectsWritten == 0,
        SqlWriteTxns == 0,
        DbOpens <= 6,
        SqlStatements <= 36,
    });
}

/// Dirty `status` with 1 modified file hashes O(1) files as tree size doubles (100 -> 200).
#[test]
fn dirty_status_scales_as_o_dirty_not_o_tree() {
    let (fx100, s100) = setup_seeded_repo("cost-dirty-status-100", 100);
    let (fx200, s200) = setup_seeded_repo("cost-dirty-status-200", 200);
    if !has_trusted_ctime(&fx100) {
        return;
    }
    wait_past_racy_ctime_window(s100.max(s200));

    fx100.layr(&fx100.main, ["status", "--json"]).ok().unwrap();
    fx200.layr(&fx200.main, ["status", "--json"]).ok().unwrap();
    fs::write(fx100.main.join("pkg_02/f_000.rs"), "pub const V_2_0: usize = 777;\n").unwrap();
    fs::write(fx200.main.join("pkg_02/f_000.rs"), "pub const V_2_0: usize = 777;\n").unwrap();
    // Wait past the racy-ctime window after the edit so stat-cache insertion is deterministic.
    wait_past_racy_ctime_window(unix_now_secs());

    let c100 = fx100.layr(&fx100.main, ["status", "--json"]).measure().unwrap().1;
    let c200 = fx200.layr(&fx200.main, ["status", "--json"]).measure().unwrap().1;

    assert_cost!(c100, { FilesHashed == 1, StatCacheHits == 99, ObjectsWritten == 0, SqlWriteTxns == 1 });
    assert_cost!(c200, { FilesHashed == 1, StatCacheHits == 199, ObjectsWritten == 0, SqlWriteTxns == 1 });
    assert_scaling!(c100, c200, {
        FilesHashed: Scaling::Const,
        BytesHashed: Scaling::Const,
        ObjectsWritten: Scaling::Const,
        SqlWriteTxns: Scaling::Const,
    });
}

/// `--cost-out` is injected before subcommands and `--` so child arguments never swallow it,
/// and non-layr commands are rejected by `Cmd::measure()`.
#[test]
fn measure_places_cost_out_before_double_dash_and_rejects_non_layr_cmd() {
    let fx = RepoFixture::init("cost-double-dash", "demo");
    fs::write(fx.main.join("a.txt"), "hello\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "init"]).ok().unwrap();

    let (out, cost) = fx.layr(&fx.main, ["run", "--", "echo", "hi"]).measure().unwrap();
    assert_eq!(out.stdout.trim(), "hi", "child command must not see --cost-out");
    assert_cost!(cost, { DbOpens >= 1, SqlStatements >= 1 });

    // Arbitrary non-layr command, relative binary paths, and sandbox-local `layr` shims must fail loudly before execution.
    assert!(fx.sb.cmd("echo", None, ["hi"]).measure().is_err());
    let rel_err = fx.sb.layr("layr", Some(&fx.main), ["status"]).measure().err().expect("relative binary path must fail");
    assert!(rel_err.to_string().contains("absolute path"), "unexpected relative-path error: {rel_err:#}");
    let marker = fx.sb.dir().join("shim-ran");
    let fake_shim = fx
        .sb
        .shim_script("layr", &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()))
        .unwrap();
    let shim_err = fx.sb.layr(&fake_shim, None, ["status"]).measure().err().expect("sandbox shim must fail");
    assert!(shim_err.to_string().contains("refuses sandbox-local shim"), "unexpected shim error: {shim_err:#}");
    assert!(!marker.exists(), "fake `layr` shim must be rejected before executing");

    // Hidden global flags like `-C <dir>` / `--cwd <dir>` must credit the clap-resolved command,
    // never the directory argument name (e.g. `-C trust status` credits `status`, not `trust`).
    fs::create_dir_all(fx.main.join("trust")).unwrap();
    layr_testkit::cost::begin_cost_audit();
    let (_, c_cwd) = fx.layr(&fx.main, ["-C", "trust", "status", "--json"]).measure().unwrap();
    assert_cost!(c_cwd, { DbOpens <= 6 });
    let audited = layr_testkit::cost::finish_cost_audit();
    assert!(audited.contains("status"), "expected clap-resolved `status` in {audited:?}");
    assert!(!audited.contains("trust"), "`-C trust` directory argument must never credit `trust`: {audited:?}");
}

/// Single-file `snap` hashes O(1) files and runs O(1) write transactions as tree size doubles (100 -> 200).
#[test]
fn single_file_snap_scales_as_o_dirty_not_o_tree() {
    let (fx100, sec100) = setup_seeded_repo("cost-snap-100", 100);
    let (fx200, sec200) = setup_seeded_repo("cost-snap-200", 200);
    if !has_trusted_ctime(&fx100) {
        return;
    }
    wait_past_racy_ctime_window(sec100.max(sec200));

    fx100.layr(&fx100.main, ["status", "--json"]).ok().unwrap();
    fx200.layr(&fx200.main, ["status", "--json"]).ok().unwrap();
    fs::write(fx100.main.join("pkg_03/f_001.rs"), "pub const V_3_1: usize = 999;\n").unwrap();
    fs::write(fx200.main.join("pkg_03/f_001.rs"), "pub const V_3_1: usize = 999;\n").unwrap();
    wait_past_racy_ctime_window(unix_now_secs());

    let cost_100 = fx100.layr(&fx100.main, ["snap", "-m", "edit one"]).measure().unwrap().1;
    let cost_200 = fx200.layr(&fx200.main, ["snap", "-m", "edit one"]).measure().unwrap().1;

    assert_cost!(cost_100, { FilesHashed == 1, ObjectsWritten >= 1, ObjectsWritten <= 4, ObjectsDeduped == 0, SqlWriteTxns == 2, ObjectReads <= 24 });
    assert_cost!(cost_200, { FilesHashed == 1, ObjectsWritten >= 1, ObjectsWritten <= 4, ObjectsDeduped == 0, SqlWriteTxns == 2, ObjectReads <= 34 });
    assert_scaling!(cost_100, cost_200, {
        FilesHashed: Scaling::Const,
        SqlWriteTxns: Scaling::Const,
        ObjectsWritten: Scaling::Const,
        ObjectsDeduped: Scaling::Const,
    });
}

/// Clean no-op `snap` writes zero objects/txns, and `snap --amend` after 1 edit hashes O(1) files.
#[test]
fn noop_snap_and_amend_obey_cost_contracts_and_golden() {
    let (fx, created_sec) = setup_seeded_repo("cost-snap-amend", 100);
    if !has_trusted_ctime(&fx) {
        return;
    }
    wait_past_racy_ctime_window(created_sec);
    fx.layr(&fx.main, ["status", "--json"]).ok().unwrap();

    // Clean no-op snap must fail with "nothing to commit" and do zero hashing / zero writes.
    let (noop_out, noop_cost) = fx.layr(&fx.main, ["snap", "-m", "noop"]).measure_any().unwrap();
    assert!(!noop_out.success, "no-op snap on clean workspace should not create empty commit");
    let noop_msg = format!("{}{}", noop_out.stdout, noop_out.stderr);
    assert!(
        noop_msg.contains("nothing to commit"),
        "expected 'nothing to commit' diagnostic for no-op snap, got: {noop_msg}"
    );
    assert_cost!(noop_cost, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0 });

    // Single-file edit + wait past racy-ctime window + amend hashes 1 file and matches golden deterministically.
    fs::write(fx.main.join("pkg_01/f_000.rs"), "pub const V_1_0: usize = 555;\n").unwrap();
    wait_past_racy_ctime_window(unix_now_secs());
    let (_out, amend_cost) = fx
        .layr(&fx.main, ["snap", "--amend", "-m", "amended"])
        .measure()
        .unwrap();
    assert_cost!(amend_cost, { FilesHashed == 1, ObjectsWritten >= 1, ObjectsWritten <= 4, ObjectsDeduped == 0, SqlWriteTxns == 2 });
    // Compare stable structural counters via golden `.cost.json` (strip SQL statement/open counts
    // that depend on minor SQLite/PRAGMA differences).
    let mut stable = CostSnapshot::default();
    for c in [
        layr_testkit::Cost::FilesStat,
        layr_testkit::Cost::StatCacheHits,
        layr_testkit::Cost::FilesHashed,
        layr_testkit::Cost::ObjectsWritten,
        layr_testkit::Cost::SqlWriteTxns,
    ] {
        stable.0.insert(c, amend_cost.get(c));
    }
    assert_cost_golden(&golden_path("snap_amend.cost.json"), &stable).unwrap();
}

/// `fork` and `close` do zero content hashing on a warmed workspace, O(1) SQL write transactions,
/// and bounded linear object reads / stat calls as tree size doubles (100 -> 200, 10 -> 20 dirs).
#[test]
fn fork_and_close_scale_as_o_1_db_work_with_zero_hashing() {
    let (fx100, s100) = setup_seeded_repo("cost-fork-100", 100);
    let (fx200, s200) = setup_seeded_repo("cost-fork-200", 200);
    if !has_trusted_ctime(&fx100) {
        return;
    }
    wait_past_racy_ctime_window(s100.max(s200));
    fx100.layr(&fx100.main, ["status", "--json"]).ok().unwrap();
    fx200.layr(&fx200.main, ["status", "--json"]).ok().unwrap();

    let (_, fork100) = fx100.layr(&fx100.main, ["fork", "feat", "--json"]).measure().unwrap();
    let (_, fork200) = fx200.layr(&fx200.main, ["fork", "feat", "--json"]).measure().unwrap();
    let forked_sec = unix_now_secs();
    let probe_cow = |dir: &std::path::Path| -> bool {
        let src = dir.join(".layr-cow-probe-src");
        let dst = dir.join(".layr-cow-probe-dst");
        let ok = fs::write(&src, b"probe").ok().and_then(|()| {
            let sf = fs::File::open(&src).ok()?;
            let df = fs::File::create(&dst).ok()?;
            layr_objects::reflink::try_ficlone_fd(&sf, &df).ok()
        }).unwrap_or(false);
        let _ = fs::remove_file(&src);
        let _ = fs::remove_file(&dst);
        ok
    };
    let cow100 = probe_cow(fx100.sb.home());
    let cow200 = probe_cow(fx200.sb.home());
    if cow100 { assert!(fork100.get(layr_testkit::Cost::ReflinkFiles) >= 95, "CoW FS must reflink donor files: {fork100:?}"); }
    if cow200 { assert!(fork200.get(layr_testkit::Cost::ReflinkFiles) >= 195, "CoW FS must reflink donor files: {fork200:?}"); }
    let lim100 = if cow100 { 15 } else { 120 };
    let lim200 = if cow200 { 25 } else { 230 };
    assert_cost!(fork100, { FilesHashed == 0, ObjectsWritten == 0, ObjectReads <= lim100, DbOpens <= 6, SqlWriteTxns <= 1, SqlStatements <= 52 });
    assert_cost!(fork200, { FilesHashed == 0, ObjectsWritten == 0, ObjectReads <= lim200, DbOpens <= 6, SqlWriteTxns <= 1, SqlStatements <= 52 });
    assert_scaling!(fork100, fork200, {
        FilesHashed: Scaling::Const,
        ObjectsWritten: Scaling::Const,
        ObjectReads: Scaling::Linear { slack: 30 },
        SqlWriteTxns: Scaling::Const,
        SqlStatements: Scaling::Const,
    });

    // Because `fork` seeds `stat_cache`, `close` right after `fork` (without an intervening
    // warm-up `status`) must do zero hashing, 1 write txn, and 1 tree walk.
    wait_past_racy_ctime_window(forked_sec);

    let (_, close100) = fx100.layr(&fx100.main, ["close", "feat", "--json"]).measure().unwrap();
    let (_, close200) = fx200.layr(&fx200.main, ["close", "feat", "--json"]).measure().unwrap();
    assert_cost!(close100, { FilesHashed == 0, ObjectsWritten == 0, FilesStat <= 105, ObjectReads <= 15, DbOpens <= 6, SqlWriteTxns <= 1, SqlStatements <= 46 });
    assert_cost!(close200, { FilesHashed == 0, ObjectsWritten == 0, FilesStat <= 205, ObjectReads <= 25, DbOpens <= 6, SqlWriteTxns <= 1, SqlStatements <= 46 });
    assert_scaling!(close100, close200, {
        FilesHashed: Scaling::Const,
        ObjectsWritten: Scaling::Const,
        FilesStat: Scaling::Linear { slack: 10 },
        SqlWriteTxns: Scaling::Const,
        SqlStatements: Scaling::Const,
    });
}

/// `status`, the overlap radar, `fork` and `snap` open SQLite a fixed number of times: one
/// shared connection per command plus the project checks, whatever the number of lines, other
/// projects in the home, or files in the tree.
#[test]
fn status_radar_fork_and_snap_db_opens_are_constant() {
    let measure = |label: &str, files: usize, lines: usize, projects: usize| -> [layr_testkit::MeasuredCost; 4] {
        let (fx, _) = setup_seeded_repo(label, files);
        for p in 0..projects {
            fx.sb.layr(crate::support::layr_bin(), None, ["init", &format!("other{p}")]).ok().unwrap();
        }
        for i in 0..lines {
            let name = format!("sib{i}");
            fx.layr(&fx.main, ["fork", &name]).ok().unwrap();
            fs::write(fx.line(&name).join("pkg_00/f_000.rs"), format!("// sibling {i}\n")).unwrap();
            fx.layr(&fx.line(&name), ["status"]).ok().unwrap();
        }
        let status = fx.layr(&fx.main, ["status"]).measure().unwrap().1;
        let (out, radar) = fx.layr(&fx.main, ["--json", "status", "pkg_00/f_000.rs"]).measure().unwrap();
        let who: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(who["matches"].as_array().map(Vec::len), Some(lines), "radar must list every edited sibling: {who}");
        let fork = fx.layr(&fx.main, ["fork", "probe"]).measure().unwrap().1;
        fs::write(fx.main.join("pkg_01/f_000.rs"), "// one edit\n").unwrap();
        let snap = fx.layr(&fx.main, ["snap", "-m", "one edit"]).measure().unwrap().1;
        [status, radar, fork, snap]
    };
    let small = measure("cost-db-opens-small", 20, 1, 0);
    let big = measure("cost-db-opens-big", 80, 6, 5);
    // 1 to find the line from the cwd, 2 to check and open the project, 1 for the line query.
    for (limit, s, b) in [(4, &small[0], &big[0]), (4, &small[1], &big[1]), (3, &small[2], &big[2]), (3, &small[3], &big[3])] {
        assert_cost!(s, { DbOpens <= limit });
        assert_cost!(b, { DbOpens <= limit });
        assert_scaling!(s, b, { DbOpens: Scaling::Const });
    }
}

/// Clean `diff`, 1-file dirty `diff`, and revision `diff @^..@` scale as O(dirty/changed), not O(tree).
#[test]
fn diff_working_and_rev_scale_as_o_changed_not_o_tree() {
    let (fx100, s100) = setup_seeded_repo("cost-diff-100", 100);
    let (fx200, s200) = setup_seeded_repo("cost-diff-200", 200);
    if !has_trusted_ctime(&fx100) {
        return;
    }
    wait_past_racy_ctime_window(s100.max(s200));

    // Warm stat_cache and verify clean `diff` hashes 0 files.
    fx100.layr(&fx100.main, ["status", "--json"]).ok().unwrap();
    fx200.layr(&fx200.main, ["status", "--json"]).ok().unwrap();
    let (_, clean_diff) = fx200.layr(&fx200.main, ["diff", "--stat"]).measure().unwrap();
    assert_cost!(clean_diff, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0 });

    // Edit 1 file -> working diff hashes O(1) files regardless of tree size.
    fs::write(fx100.main.join("pkg_04/f_000.rs"), "pub const V_4_0: usize = 42;\n").unwrap();
    fs::write(fx200.main.join("pkg_04/f_000.rs"), "pub const V_4_0: usize = 42;\n").unwrap();
    let (_, dirty100) = fx100.layr(&fx100.main, ["diff", "--stat"]).measure().unwrap();
    let (_, dirty200) = fx200.layr(&fx200.main, ["diff", "--stat"]).measure().unwrap();
    assert_cost!(dirty100, { FilesHashed == 1, ObjectsWritten == 0 });
    assert_cost!(dirty200, { FilesHashed == 1, ObjectsWritten == 0 });
    assert_scaling!(dirty100, dirty200, {
        FilesHashed: Scaling::Const,
        BytesHashed: Scaling::Const,
        ObjectsWritten: Scaling::Const,
    });

    // Commit and verify revision diff `@^..@` reads O(1) objects (capped + sublinear) and hashes 0 working files.
    fx100.layr(&fx100.main, ["snap", "-m", "edit"]).ok().unwrap();
    fx200.layr(&fx200.main, ["snap", "-m", "edit"]).ok().unwrap();
    let (_, rev100) = fx100.layr(&fx100.main, ["diff", "@^..@", "--stat"]).measure().unwrap();
    let (_, rev200) = fx200.layr(&fx200.main, ["diff", "@^..@", "--stat"]).measure().unwrap();
    assert_cost!(rev100, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, ObjectReads >= 1, ObjectReads <= 16 });
    assert_cost!(rev200, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, ObjectReads >= 1, ObjectReads <= 16 });
    assert_scaling!(rev100, rev200, {
        FilesHashed: Scaling::Const,
        ObjectReads: Scaling::Sublinear { max_delta: 4 },
        ObjectsWritten: Scaling::Const,
    });
}

/// Clean 3-way `merge` scales in O(changed) objects and transactions, independent of tree size
/// (including doubling directory/tree count from 10 to 20).
#[test]
fn clean_merge_scales_as_o_changed_not_o_tree() {
    let setup_diverged = |label: &str, n: usize| -> (RepoFixture, String, u64) {
        let (fx, _) = setup_seeded_repo(label, n);
        fx.layr(&fx.main, ["fork", "topic"]).ok().unwrap();
        let topic = fx.line("topic");
        fs::write(topic.join("pkg_00/f_000.rs"), "pub const V_0_0: usize = 111;\n").unwrap();
        fx.layr(&topic, ["snap", "-m", "topic edit"]).ok().unwrap();
        fs::write(fx.main.join("pkg_05/f_000.rs"), "pub const V_5_0: usize = 222;\n").unwrap();
        fx.layr(&fx.main, ["snap", "-m", "main edit"]).ok().unwrap();
        let pre_head = fx.layr(&fx.main, ["rev-parse", "@"]).ok().unwrap().stdout.trim().to_string();
        // Anchor racy-ctime wait strictly AFTER the final edit/snap.
        let settled_sec = unix_now_secs();
        (fx, pre_head, settled_sec)
    };
    let (fx100, pre100, s100) = setup_diverged("cost-merge-100", 100);
    let (fx200, pre200, s200) = setup_diverged("cost-merge-200", 200);
    if !has_trusted_ctime(&fx100) {
        return;
    }
    wait_past_racy_ctime_window(s100.max(s200));

    fx100.layr(&fx100.main, ["status", "--json"]).ok().unwrap();
    fx100.layr(&fx100.line("topic"), ["status", "--json"]).ok().unwrap();
    fx200.layr(&fx200.main, ["status", "--json"]).ok().unwrap();
    fx200.layr(&fx200.line("topic"), ["status", "--json"]).ok().unwrap();
    let (out100, m100) = fx100.layr(&fx100.main, ["merge", "topic", "--json"]).measure().unwrap();
    let (out200, m200) = fx200.layr(&fx200.main, ["merge", "topic", "--json"]).measure().unwrap();

    for (out, pre, tag) in [(&out100, &pre100, "100"), (&out200, &pre200, "200")] {
        let v = out.json_value().unwrap();
        assert_eq!(v["has_conflicts"], false, "merge({tag}) must be conflict-free: {v}");
        let oid = v["commit_oid"].as_str().expect("merge commit_oid");
        assert_eq!(oid.len(), 40, "merge({tag}) commit_oid must be 40-char hex: {v}");
        assert_ne!(oid, pre, "merge({tag}) must advance HEAD past {pre}");
    }

    assert_cost!(m100, { FilesHashed == 0, ObjectsWritten == 2, ObjectsDeduped <= 2, ObjectReads <= 65, DbOpens <= 6, SqlWriteTxns <= 3, SqlStatements <= 122 });
    assert_cost!(m200, { FilesHashed == 0, ObjectsWritten == 2, ObjectsDeduped <= 2, ObjectReads <= 95, DbOpens <= 6, SqlWriteTxns <= 3, SqlStatements <= 122 });
    assert_scaling!(m100, m200, {
        FilesHashed: Scaling::Const,
        ObjectsWritten: Scaling::Const,
        ObjectsDeduped: Scaling::Const,
        ObjectReads: Scaling::Linear { slack: 15 },
        SqlWriteTxns: Scaling::Const,
        SqlStatements: Scaling::Const,
    });
}

/// `sys gc` opens the SQLite DB a bounded constant number of times independent of commit history
/// depth (no per-commit `DbOpens` N+1).
#[test]
fn sys_gc_db_opens_stay_constant_across_history_depth() {
    let setup_depth = |label: &str, commits: usize| -> RepoFixture {
        let fx = RepoFixture::init(label, "app");
        for i in 0..commits {
            fs::write(fx.main.join("counter.txt"), format!("{i}\n")).unwrap();
            fx.layr(&fx.main, ["snap", "-m", &format!("c{i}")]).ok().unwrap();
        }
        fx
    };
    let fx20 = setup_depth("cost-gc-20", 20);
    let fx40 = setup_depth("cost-gc-40", 40);
    let (_, m20) = fx20.layr(&fx20.main, ["sys", "gc", "--json"]).measure().unwrap();
    let (_, m40) = fx40.layr(&fx40.main, ["sys", "gc", "--json"]).measure().unwrap();
    assert_cost!(m20, { DbOpens <= 10, SqlStatements <= 70 });
    assert_cost!(m40, { DbOpens <= 10, SqlStatements <= 70 });
    assert_scaling!(m20, m40, { DbOpens: Scaling::Const, SqlStatements: Scaling::Const });
}

/// `fork --from-line` reuses the source line's warm `stat_cache` for pre/post source checks and
/// hashes only the newly copied destination tree once to verify copy integrity.
#[test]
fn fork_from_line_reuses_warm_stat_cache() {
    let (fx, settled_sec) = setup_seeded_repo("cost-fork-from-line", 100);
    if !has_trusted_ctime(&fx) {
        return;
    }
    wait_past_racy_ctime_window(settled_sec);
    fx.layr(&fx.main, ["status", "--json"]).ok().unwrap();
    let (_, m) = fx.layr(&fx.main, ["fork", "child", "--from-line", "main", "--json"]).measure().unwrap();
    assert_cost!(m, { FilesHashed == 100, StatCacheHits >= 200 });
}

fn setup_commit_depth(label: &str, commits: usize) -> RepoFixture {
    let fx = RepoFixture::init(label, "app");
    for i in 0..commits {
        let marker = if i == commits / 2 { "needle_marker\n" } else { "" };
        fs::write(fx.main.join("counter.txt"), format!("v{i}\n{marker}")).unwrap();
        fx.layr(&fx.main, ["snap", "-m", &format!("c{i}")]).ok().unwrap();
    }
    fx
}

/// `new`, checkpoint `snap` (no `-m`), and `status <path>` obey bounded zero-leak cost contracts.
#[test]
fn new_checkpoint_snap_and_status_path_obey_cost_contracts() {
    let sb = crate::support::sandbox("cost-new-init");
    let (_, c_new) = sb.layr(crate::support::layr_bin(), None, ["new", "proj", "--json"]).measure().unwrap();
    assert_cost!(c_new, { FilesHashed == 0, ObjectsWritten == 0, DbOpens <= 4 });

    let main = sb.home().join("projects/proj/lines/main");
    fs::write(main.join("a.txt"), "hello\n").unwrap();
    let (_, c_cp) = sb.layr(crate::support::layr_bin(), Some(&main), ["snap", "--checkpoint", "--json"]).measure().unwrap();
    assert_cost!(c_cp, { FilesHashed == 1, ObjectsWritten == 0, DbOpens <= 5, SqlWriteTxns <= 2 });

    let (_, c_path) = sb.layr(crate::support::layr_bin(), Some(&main), ["status", "a.txt", "--json"]).measure().unwrap();
    assert_cost!(c_path, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 6 });
}

/// `log` (default, `--path`, `-S`), `why`, and `git` (`show`, `blame`, `stash`, `revert`, `cherry-pick`) scale in O(1) DB opens.
#[test]
fn log_why_and_git_commands_scale_as_o_1_db_opens() {
    let fx20 = setup_commit_depth("cost-read-20", 20);
    let fx40 = setup_commit_depth("cost-read-40", 40);

    let (_, log20) = fx20.layr(&fx20.main, ["log", "-n", "10", "--json"]).measure().unwrap();
    let (_, log40) = fx40.layr(&fx40.main, ["log", "-n", "10", "--json"]).measure().unwrap();
    assert_cost!(log20, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 5 });
    assert_scaling!(log20, log40, { DbOpens: Scaling::Const, FilesHashed: Scaling::Const });

    let (_, p20) = fx20.layr(&fx20.main, ["log", "--path", "counter.txt", "-n", "10", "--json"]).measure().unwrap();
    let (_, p40) = fx40.layr(&fx40.main, ["log", "--path", "counter.txt", "-n", "10", "--json"]).measure().unwrap();
    assert_cost!(p20, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 5 });
    assert_scaling!(p20, p40, { DbOpens: Scaling::Const, FilesHashed: Scaling::Const });

    let (_, s20) = fx20.layr(&fx20.main, ["log", "-S", "needle_marker", "-n", "10", "--json"]).measure().unwrap();
    let (_, s40) = fx40.layr(&fx40.main, ["log", "-S", "needle_marker", "-n", "10", "--json"]).measure().unwrap();
    assert_cost!(s20, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 5 });
    assert_scaling!(s20, s40, { DbOpens: Scaling::Const, FilesHashed: Scaling::Const });

    let (_, w20) = fx20.layr(&fx20.main, ["why", "counter.txt", "--json"]).measure().unwrap();
    let (_, w40) = fx40.layr(&fx40.main, ["why", "counter.txt", "--json"]).measure().unwrap();
    assert_cost!(w20, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 7 });
    assert_scaling!(w20, w40, { DbOpens: Scaling::Const, FilesHashed: Scaling::Const, SqlStatements: Scaling::Const });

    let (_, sh20) = fx20.layr(&fx20.main, ["git", "show", "@", "--json"]).measure().unwrap();
    let (_, sh40) = fx40.layr(&fx40.main, ["git", "show", "@", "--json"]).measure().unwrap();
    assert_cost!(sh20, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 5 });
    assert_scaling!(sh20, sh40, { DbOpens: Scaling::Const, FilesHashed: Scaling::Const });

    let (_, bl20) = fx20.layr(&fx20.main, ["git", "blame", "counter.txt", "--json"]).measure().unwrap();
    let (_, bl40) = fx40.layr(&fx40.main, ["git", "blame", "counter.txt", "--json"]).measure().unwrap();
    assert_cost!(bl20, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 6 });
    assert_scaling!(bl20, bl40, { DbOpens: Scaling::Const, FilesHashed: Scaling::Const, SqlStatements: Scaling::Const });

    // Diverged feature line `status --json` (after merging main) scales in O(1) DB opens and SQL statements
    // as commit history depth doubles (20 -> 40).
    for (fx, tag) in [(&fx20, "20"), (&fx40, "40")] {
        fx.layr(&fx.main, ["fork", "feat"]).ok().unwrap();
        let feat = fx.line("feat");
        fs::write(feat.join("feat.txt"), format!("f-{tag}\n")).unwrap();
        fx.layr(&feat, ["snap", "-m", "feat edit"]).ok().unwrap();
        fs::write(fx.main.join("main_extra.txt"), format!("m-{tag}\n")).unwrap();
        fx.layr(&fx.main, ["snap", "-m", "main edit"]).ok().unwrap();
        fx.layr(&feat, ["land", "main"]).ok().unwrap();
    }
    // Settle both lines past the racy-ctime window and warm their stat caches, so the measured
    // status writes nothing.
    wait_past_racy_ctime_window(unix_now_secs());
    for fx in [&fx20, &fx40] { fx.layr(&fx.line("feat"), ["status", "--json"]).ok().unwrap(); }
    let (st_out20, st20) = fx20.layr(&fx20.line("feat"), ["status", "--json"]).measure().unwrap();
    let (st_out40, st40) = fx40.layr(&fx40.line("feat"), ["status", "--json"]).measure().unwrap();
    assert_eq!(st_out20.json_value().unwrap()["base_ahead"], 2);
    assert_eq!(st_out40.json_value().unwrap()["base_ahead"], 2);
    assert_cost!(st20, { ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 6 });
    assert_cost!(st40, { ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 6 });
    assert_scaling!(st20, st40, {
        DbOpens: Scaling::Const,
        SqlStatements: Scaling::Const,
        FilesHashed: Scaling::Const,
        SqlWriteTxns: Scaling::Const,
    });

    // Mutating git bridge operations keep bounded DB opens and O(1) object writes.
    fs::write(fx20.main.join("counter.txt"), "stashed\n").unwrap();
    let (_, st_push) = fx20.layr(&fx20.main, ["git", "stash", "push", "--json"]).measure().unwrap();
    assert_cost!(st_push, { DbOpens <= 6, ObjectsWritten <= 6 });
    let (_, st_pop) = fx20.layr(&fx20.main, ["git", "stash", "pop", "--json"]).measure().unwrap();
    assert_cost!(st_pop, { DbOpens <= 6 });
    fs::write(fx20.main.join("counter.txt"), "v19\n").unwrap();
    let (_, rev_c) = fx20.layr(&fx20.main, ["git", "revert", "@", "--json"]).measure().unwrap();
    assert_cost!(rev_c, { DbOpens <= 6, ObjectsWritten <= 6 });
    let (_, cp_c) = fx20.layr(&fx20.main, ["git", "cherry-pick", "@^", "--json"]).measure().unwrap();
    assert_cost!(cp_c, { DbOpens <= 6, ObjectsWritten <= 6 });
}

/// `undo`, `land` (`--preview` and `--rebase --close`), and warm `run --work` obey bounded cost contracts.
#[test]
fn undo_land_and_warm_run_work_obey_cost_contracts() {
    let fx = setup_commit_depth("cost-undo-land-run", 5);

    let (_, u_log) = fx.layr(&fx.main, ["undo", "--log", "--json"]).measure().unwrap();
    assert_cost!(u_log, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 5 });
    let (_, u_do) = fx.layr(&fx.main, ["undo", "--json"]).measure().unwrap();
    assert_cost!(u_do, { ObjectsWritten == 0, ObjectReads <= 12, DbOpens <= 6 });

    // Same-head checkpoint rollback restores only dirty tracked paths (O(dirty) object reads, not O(tree)).
    let (cp100, s100) = setup_seeded_repo("cost-cp-100", 100);
    let (cp200, s200) = setup_seeded_repo("cost-cp-200", 200);
    if has_trusted_ctime(&cp100) {
        wait_past_racy_ctime_window(s100.max(s200));
        for fx in [&cp100, &cp200] {
            fx.layr(&fx.main, ["status", "--json"]).ok().unwrap();
            fs::write(fx.main.join("pkg_00/f_000.rs"), "pub const CP: usize = 1;\n").unwrap();
            fx.layr(&fx.main, ["snap", "--checkpoint"]).ok().unwrap();
            fs::write(fx.main.join("pkg_00/f_000.rs"), "pub const CP: usize = 2;\n").unwrap();
        }
        let (_, rb100) = cp100.layr(&cp100.main, ["undo", "--checkpoint", "1", "--json"]).measure().unwrap();
        let (_, rb200) = cp200.layr(&cp200.main, ["undo", "--checkpoint", "1", "--json"]).measure().unwrap();
        assert_eq!(fs::read_to_string(cp100.main.join("pkg_00/f_000.rs")).unwrap(), "pub const CP: usize = 1;\n");
        assert_eq!(fs::read_to_string(cp200.main.join("pkg_00/f_000.rs")).unwrap(), "pub const CP: usize = 1;\n");
        // Only the 1 dirty file's blob + tree walk (11 / 21 trees), never all 100 / 200 blobs!
        assert_cost!(rb100, { ObjectsWritten == 0, ObjectReads <= 20, FilesHashed <= 1, SqlWriteTxns <= 2 });
        assert_cost!(rb200, { ObjectsWritten == 0, ObjectReads <= 30, FilesHashed <= 1, SqlWriteTxns <= 2 });
        assert_scaling!(rb100, rb200, { FilesHashed: Scaling::Const, ObjectsWritten: Scaling::Const, SqlWriteTxns: Scaling::Const });
    }

    fx.layr(&fx.main, ["fork", "topic"]).ok().unwrap();
    let topic = fx.line("topic");
    fs::write(topic.join("topic.txt"), "from topic\n").unwrap();
    fx.layr(&topic, ["snap", "-m", "topic change"]).ok().unwrap();
    fs::write(fx.main.join("main_only.txt"), "from main\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "main change"]).ok().unwrap();
    wait_past_racy_ctime_window(unix_now_secs());
    for line in [&topic, &fx.main] { fx.layr(line, ["status", "--json"]).ok().unwrap(); }

    let (_, l_prev) = fx.layr(&topic, ["land", "--preview", "--json"]).measure().unwrap();
    assert_cost!(l_prev, { ObjectsWritten <= 4, SqlWriteTxns <= 2, DbOpens <= 6 });
    let (_, l_do) = fx.layr(&topic, ["land", "--rebase", "--close", "--json"]).measure().unwrap();
    assert_cost!(l_do, { ObjectsWritten <= 10, SqlWriteTxns <= 9, DbOpens <= 8 });

    // Declare a real Cargo cache adapter so `run --work` exercises cold populate + warm slot reuse.
    fs::write(fx.main.join("layr.toml"), "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "declare cargo cache"]).ok().unwrap();

    let (_, run_cold) = fx
        .layr(
            &fx.main,
            ["run", "--work", "--", "sh", "-c", "mkdir -p target/debug && printf 'dep%4096s' '' > target/debug/dep.rlib"],
        )
        .measure()
        .unwrap();
    assert_cost!(run_cold, { ObjectsWritten <= 1, ObjectBytesWritten <= 128, BytesHashed <= 1024, DbOpens <= 16 });
    // A native work slot is reused only where the run's writes can be watched (not on tmpfs).
    if !layr_objects::fsutil::path_has_trusted_ctime(&fx.main) {
        let (cold_out, run_second) = fx
            .layr(&fx.main, ["run", "--work", "--", "sh", "-c", "test ! -e target/debug/dep.rlib && echo cold"])
            .measure()
            .unwrap();
        assert_eq!(cold_out.stdout.trim(), "cold", "without ctime scope, work slot must stay cold");
        assert_cost!(run_second, { ObjectsWritten <= 1, ObjectBytesWritten <= 128, BytesHashed <= 1024, DbOpens <= 16 });
        return;
    }
    let (warm_out, run_warm) = fx
        .layr(&fx.main, ["run", "--work", "--", "sh", "-c", "wc -c < target/debug/dep.rlib"])
        .measure()
        .unwrap();
    assert_eq!(warm_out.stdout.trim(), "4099", "warm run --work must reuse 4099-byte target/debug/dep.rlib from work slot");
    assert_cost!(run_warm, { ObjectsWritten <= 1, ObjectBytesWritten <= 128, BytesHashed <= 1024, CopyFallbackFiles <= 4, CacheMiss == 0, DbOpens <= 16 });
}

/// `layer`, `review`, `release`, `trust`, `daemon`, and `sys` commands obey zero-write read and bounded write budgets.
#[test]
fn layer_review_release_trust_daemon_and_sys_obey_cost_contracts() {
    let fx = setup_commit_depth("cost-collab-sys", 3);

    let (_, l_list) = fx.layr(&fx.main, ["layer", "list", "--json"]).measure().unwrap();
    assert_cost!(l_list, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 5 });
    let (_, l_create) = fx.layr(&fx.main, ["layer", "create", "secret", "--visibility", "private", "--json"]).measure().unwrap();
    assert_cost!(l_create, { FilesHashed <= 2, ObjectsWritten == 0, DbOpens <= 8 });

    let (open_out, r_open) = fx.layr(&fx.main, ["review", "open", "--title", "demo", "--json"]).measure().unwrap();
    assert_cost!(r_open, { FilesHashed == 0, DbOpens <= 8 });
    let ch_id = open_out.json_value().unwrap()["id"].as_str().expect("change id").to_string();
    let (_, r_cmt) = fx.layr(&fx.main, ["review", "comment", &ch_id, "--body", "lgtm", "--json"]).measure().unwrap();
    assert_cost!(r_cmt, { FilesHashed == 0, DbOpens <= 8 });
    let (_, r_list) = fx.layr(&fx.main, ["review", "list", "--json"]).measure().unwrap();
    assert_cost!(r_list, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 5 });

    let art = fx.sb.dir().join("dist.bin");
    fs::write(&art, b"release-bytes").unwrap();
    let (_, rel_c) = fx.layr(&fx.main, ["release", "v0.1.0", art.to_str().unwrap(), "--json"]).measure().unwrap();
    assert_cost!(rel_c, { FilesHashed == 0, DbOpens <= 10 });

    let (_, t_id) = fx.layr(&fx.main, ["trust", "id", "--json"]).measure().unwrap();
    assert_cost!(t_id, { DbOpens <= 2, FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0 });
    let (_, t_rem) = fx.layr(&fx.main, ["trust", "remote", "list", "--json"]).measure().unwrap();
    assert_cost!(t_rem, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 5 });
    let (_, t_gate) = fx.layr(&fx.main, ["trust", "gate", "--json"]).measure().unwrap();
    assert_cost!(t_gate, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 5 });

    let (_, d_st) = fx.layr(&fx.main, ["daemon", "status", "--json"]).measure_any().unwrap();
    assert_cost!(d_st, { DbOpens <= 3, FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0 });

    let (_, s_ver) = fx.layr(&fx.main, ["sys", "version", "--json"]).measure().unwrap();
    assert_cost!(s_ver, { DbOpens <= 3, FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0 });
    let (_, s_stats) = fx.layr(&fx.main, ["sys", "stats", "--json"]).measure().unwrap();
    assert_cost!(s_stats, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 6 });
    let (_, s_sweep) = fx.layr(&fx.main, ["sys", "sweep", "--dry-run", "--json"]).measure().unwrap();
    assert_cost!(s_sweep, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 6 });
    let (_, s_gc_st) = fx.layr(&fx.main, ["sys", "gc", "--stats", "--json"]).measure().unwrap();
    assert_cost!(s_gc_st, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 4 });
    let (_, s_doc) = fx.layr(&fx.main, ["sys", "doctor", "--json"]).measure().unwrap();
    assert_cost!(s_doc, { ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 8 });
}

/// Incremental `push` and no-op `pull` against a local bare Git remote scale in O(1) DB opens.
#[test]
fn push_and_pull_incremental_scale_as_o_1_db_opens() {
    let setup_with_remote = |label: &str, commits: usize| -> RepoFixture {
        let fx = setup_commit_depth(label, commits);
        let bare = fx.sb.dir().join("origin.git");
        fx.sb.cmd("git", None, ["init", "--bare", bare.to_str().unwrap()]).ok().unwrap();
        let url = format!("file://{}", bare.display());
        fx.layr(&fx.main, ["trust", "remote", "add", "origin", &url]).ok().unwrap();
        fx.layr(&fx.main, ["push", "origin"]).ok().unwrap();
        fs::write(fx.main.join("counter.txt"), "inc\n").unwrap();
        fx.layr(&fx.main, ["snap", "-m", "incremental"]).ok().unwrap();
        fx
    };
    let fx20 = setup_with_remote("cost-net-20", 20);
    let fx40 = setup_with_remote("cost-net-40", 40);

    let (_, push20) = fx20.layr(&fx20.main, ["push", "origin", "--json"]).measure().unwrap();
    let (_, push40) = fx40.layr(&fx40.main, ["push", "origin", "--json"]).measure().unwrap();
    assert_cost!(push20, { FilesHashed == 0, ObjectsWritten == 0, DbOpens <= 6 });
    assert_scaling!(push20, push40, { DbOpens: Scaling::Const, FilesHashed: Scaling::Const });

    let (_, pull20) = fx20.layr(&fx20.main, ["pull", "origin", "--json"]).measure().unwrap();
    let (_, pull40) = fx40.layr(&fx40.main, ["pull", "origin", "--json"]).measure().unwrap();
    assert_cost!(pull20, { FilesHashed == 0, ObjectsWritten == 0, DbOpens <= 8 });
    assert_scaling!(pull20, pull40, { DbOpens: Scaling::Const, FilesHashed: Scaling::Const });
}

/// `mcp serve` read-only JSON-RPC session executes with zero hashing, zero object writes, and zero SQL write txns.
#[test]
fn mcp_serve_readonly_session_obeys_zero_write_cost_contract() {
    let (fx, settled_sec) = setup_seeded_repo("cost-mcp-serve", 20);
    if !has_trusted_ctime(&fx) {
        return;
    }
    wait_past_racy_ctime_window(settled_sec);
    fx.layr(&fx.main, ["status", "--json"]).ok().unwrap();

    let payload = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"cost-test","version":"1"}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"layr_status","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"layr_log","arguments":{"limit":5}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"layr_sys_stats","arguments":{}}}"#,
    ]
    .join("\n")
        + "\n";

    let (out, cost) = fx.layr(&fx.main, ["mcp", "serve"]).stdin(payload).measure().unwrap();
    let lines: Vec<serde_json::Value> = out
        .stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid JSON-RPC line"))
        .collect();
    assert_eq!(lines.len(), 5, "expected 5 JSON-RPC responses, got: {}", out.stdout);
    for resp in &lines {
        assert!(resp.get("result").is_some(), "expected JSON-RPC result, got: {resp}");
        assert!(resp.get("error").is_none(), "unexpected JSON-RPC error: {resp}");
    }
    assert_cost!(cost, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 16 });
}

/// Every visible public top-level CLI command executes a real, non-vacuous runtime cost contract.
#[test]
fn every_public_cli_command_executes_a_real_cost_contract() {
    let sb = crate::support::sandbox("cost-matrix-help");
    let help = sb.layr(crate::support::layr_bin(), None, ["--help"]).ok().unwrap().stdout;
    let expected: std::collections::BTreeSet<String> = help
        .lines()
        .skip_while(|l| l.trim() != "Commands:")
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .filter_map(|l| l.split_whitespace().next())
        .filter(|&name| name != "help")
        .map(str::to_owned)
        .collect();
    assert!(!expected.is_empty(), "layr --help returned no visible top-level commands");

    layr_testkit::cost::begin_cost_audit();
    // Run the full non-ctime-gated cost contract suite covering all 21 visible top-level commands:
    new_checkpoint_snap_and_status_path_obey_cost_contracts();
    log_why_and_git_commands_scale_as_o_1_db_opens();
    undo_land_and_warm_run_work_obey_cost_contracts();
    layer_review_release_trust_daemon_and_sys_obey_cost_contracts();
    push_and_pull_incremental_scale_as_o_1_db_opens();

    // Also run non-ctime-gated contracts for `fork`, `close`, `diff`, and `mcp` so this audit
    // never skips on filesystems without trusted ctime.
    let fx = setup_commit_depth("cost-matrix-fast", 4);
    let (_, c_fork) = fx.layr(&fx.main, ["fork", "mfeat", "--json"]).measure().unwrap();
    assert_cost!(c_fork, { ObjectsWritten == 0, DbOpens <= 6 });
    let (_, c_diff) = fx.layr(&fx.main, ["diff", "@^..@", "--stat"]).measure().unwrap();
    assert_cost!(c_diff, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 5 });
    let (_, c_close) = fx.layr(&fx.main, ["close", "mfeat", "--json"]).measure().unwrap();
    assert_cost!(c_close, { ObjectsWritten == 0, DbOpens <= 6 });
    let mcp_req = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"audit\",\"version\":\"1\"}}}\n\
                   {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"layr_log\",\"arguments\":{\"limit\":2}}}\n";
    let (mcp_out, c_mcp) = fx.layr(&fx.main, ["mcp", "serve"]).stdin(mcp_req).measure().unwrap();
    assert_eq!(mcp_out.stdout.lines().filter(|l| !l.trim().is_empty()).count(), 2);
    assert_cost!(c_mcp, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 10 });
    let (_, c_cache) = fx.layr(&fx.main, ["cache", "status", "--json"]).measure().unwrap();
    assert_cost!(c_cache, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 5 });

    let verified = layr_testkit::cost::finish_cost_audit();
    let missing: Vec<String> = expected.difference(&verified).cloned().collect();
    assert!(
        missing.is_empty(),
        "Public top-level CLI commands missing an executed non-vacuous runtime Cost Contract:\n  - {}",
        missing.join("\n  - ")
    );
}

/// Move the filesystem `ctime` clock past the tick of the last write (4 ms jiffies on some Linux
/// kernels), so the next scan's fence is strictly later than that write.
fn advance_fs_tick(fx: &RepoFixture) {
    let tick = fx.sb.home().join(".tick");
    fs::write(&tick, "").unwrap();
    layr_objects::fsutil::advance_clock_marker(&tick).unwrap();
}

/// Files written just now are cached by the first scan: the stat cache fences on the filesystem
/// clock, not on whole seconds, so a second `status` right away hashes only the dirty files.
#[test]
fn status_right_after_writes_hashes_only_dirty_files() {
    let (fx, _) = setup_seeded_repo("cost-fresh-status", 100);
    if !has_trusted_ctime(&fx) {
        return;
    }
    advance_fs_tick(&fx);
    fx.layr(&fx.main, ["status", "--json"]).ok().unwrap();
    let (_, clean) = fx.layr(&fx.main, ["status", "--json"]).measure().unwrap();
    assert_cost!(clean, { FilesStat == 100, StatCacheHits == 100, FilesHashed == 0, SqlWriteTxns == 0 });

    fs::write(fx.main.join("pkg_02/f_000.rs"), "pub const V_2_0: usize = 777;\n").unwrap();
    advance_fs_tick(&fx);
    let (_, dirty) = fx.layr(&fx.main, ["status", "--json"]).measure().unwrap();
    assert_cost!(dirty, { StatCacheHits == 99, FilesHashed == 1 });
    let (_, again) = fx.layr(&fx.main, ["status", "--json"]).measure().unwrap();
    assert_cost!(again, { StatCacheHits == 100, FilesHashed == 0, SqlWriteTxns == 0 });
}

/// `fork --from-line` hashes the copy to verify it and seeds the new line's stat cache with those
/// hashes, so the first `status` in the new line hashes nothing.
#[test]
fn fork_seeds_the_new_line_stat_cache() {
    let (fx, _) = setup_seeded_repo("cost-fork-seed", 100);
    if !has_trusted_ctime(&fx) {
        return;
    }
    fx.layr(&fx.main, ["fork", "child", "--from-line", "main", "--json"]).ok().unwrap();
    let child = fx.main.parent().unwrap().join("child");
    let (_, first) = fx.layr(&child, ["status", "--json"]).measure().unwrap();
    // `fork --from-line` starts with Unrecorded write activity, so the first scan records `0` in one txn.
    assert_cost!(first, { FilesStat == 100, StatCacheHits == 100, FilesHashed == 0, SqlWriteTxns == 1 });
    let (_, second) = fx.layr(&child, ["status", "--json"]).measure().unwrap();
    assert_cost!(second, { FilesStat == 100, StatCacheHits == 100, FilesHashed == 0, SqlWriteTxns == 0 });

    // Close it and fork again under the same name: the new line starts from its own seeds only.
    fs::write(child.join("pkg_00/f_000.rs"), "pub const V_0_0: usize = 999;\n").unwrap();
    advance_fs_tick(&fx);
    fx.layr(&child, ["status", "--json"]).ok().unwrap();
    fx.layr(&fx.main, ["close", "--force", "--reason", "reuse test", "child"]).ok().unwrap();
    fx.layr(&fx.main, ["fork", "child", "--from-line", "main", "--json"]).ok().unwrap();
    let (out, again) = fx.layr(&child, ["status"]).measure().unwrap();
    assert_cost!(again, { StatCacheHits == 100, FilesHashed == 0 });
    assert!(!out.stdout.contains("pkg_00/f_000.rs"), "a reused name must not inherit the closed line's edit:\n{}", out.stdout);
}

/// A cached stat never hides a change made right after the scan that cached it: an edit in the
/// same second, a size- and mtime-preserving edit, `chmod +x`, and a replaced inode.
#[test]
fn stat_cache_detects_immediate_changes_that_keep_size_and_mtime() {
    use std::os::unix::fs::PermissionsExt;
    let (fx, _) = setup_seeded_repo("stat-cache-racy-edits", 20);
    if !has_trusted_ctime(&fx) {
        return;
    }
    let warm = |fx: &RepoFixture| {
        advance_fs_tick(fx);
        fx.layr(&fx.main, ["status"]).ok().unwrap();
        let (_, c) = fx.layr(&fx.main, ["status"]).measure().unwrap();
        assert_cost!(c, { FilesHashed == 0 });
    };
    let assert_dirty = |fx: &RepoFixture, rel: &str| {
        let out = fx.layr(&fx.main, ["status"]).ok().unwrap().stdout;
        assert!(out.contains(rel), "status must report {rel}:\n{out}");
    };
    let same_size_edit = |path: &std::path::Path, from: &str, to: &str| {
        let mtime = fs::metadata(path).unwrap().modified().unwrap();
        let text = fs::read_to_string(path).unwrap().replace(from, to);
        fs::write(path, text).unwrap();
        fs::File::options().write(true).open(path).unwrap().set_modified(mtime).unwrap();
    };

    // Right after the scan that cached it, with the same size and mtime: only `ctime` differs.
    warm(&fx);
    let a = fx.main.join("pkg_00/f_001.rs");
    let before = fs::metadata(&a).unwrap();
    same_size_edit(&a, "= 1;", "= 9;");
    let after = fs::metadata(&a).unwrap();
    assert_eq!((before.len(), before.modified().unwrap()), (after.len(), after.modified().unwrap()));
    assert_dirty(&fx, "pkg_00/f_001.rs");

    warm(&fx);
    let b = fx.main.join("pkg_00/f_002.rs");
    fs::set_permissions(&b, fs::Permissions::from_mode(0o755)).unwrap();
    assert_dirty(&fx, "pkg_00/f_002.rs");

    // A new inode with the same size and mtime, renamed over the cached path.
    warm(&fx);
    let c = fx.main.join("pkg_00/f_003.rs");
    let mtime = fs::metadata(&c).unwrap().modified().unwrap();
    let tmp = fx.main.join("pkg_00/f_003.rs.tmp");
    fs::write(&tmp, fs::read_to_string(&c).unwrap().replace("= 3;", "= 8;")).unwrap();
    fs::File::options().write(true).open(&tmp).unwrap().set_modified(mtime).unwrap();
    fs::rename(&tmp, &c).unwrap();
    assert_dirty(&fx, "pkg_00/f_003.rs");

    // All three stay dirty on a later scan that reads nothing.
    advance_fs_tick(&fx);
    fx.layr(&fx.main, ["status"]).ok().unwrap();
    let (out, last) = fx.layr(&fx.main, ["status"]).measure().unwrap();
    assert_cost!(last, { FilesHashed == 0 });
    let out = out.stdout;
    for rel in ["pkg_00/f_001.rs", "pkg_00/f_002.rs", "pkg_00/f_003.rs"] {
        assert!(out.contains(rel), "status must still report {rel}:\n{out}");
    }
}

/// Same-head checkpoint rollback must survive dirty `layr.toml` re-routing, preserve private
/// `0600` file permissions, and recreate deleted gitlink directories without failing.
#[test]
fn same_heads_checkpoint_rollback_preserves_rerouted_files_and_private_perms() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let fx = RepoFixture::init("cp-rb-safety", "demo");
    fs::create_dir_all(fx.main.join("src")).unwrap();
    fs::write(fx.main.join("src/a.txt"), "main-content\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "init"]).ok().unwrap();
    fx.layr(&fx.main, ["layer", "create", "sec", "--visibility", "private", "--paths", "secrets/**"]).ok().unwrap();
    fx.layr(&fx.main, ["snap", "-m", "add sec layer"]).ok().unwrap();
    fs::create_dir_all(fx.main.join("secrets")).unwrap();
    let sec_file = fx.main.join("secrets/key.txt");
    fs::write(&sec_file, "top-secret\n").unwrap();
    #[cfg(unix)]
    fs::set_permissions(&sec_file, fs::Permissions::from_mode(0o600)).unwrap();
    fx.layr(&fx.main, ["snap", "--layer", "sec", "-m", "commit secret"]).ok().unwrap();

    // Take checkpoint 1, then mutate both `layr.toml` (rerouting `src/**` into a new private layer)
    // and the committed secret file, then roll back to checkpoint 1.
    fx.layr(&fx.main, ["snap", "--checkpoint"]).ok().unwrap();
    let mut cfg = fs::read_to_string(fx.main.join("layr.toml")).unwrap();
    cfg.push_str("\n[layers.rerouted]\nvisibility = \"private\"\npaths = [\"src/**\"]\n");
    fs::write(fx.main.join("layr.toml"), cfg).unwrap();
    fs::remove_file(&sec_file).unwrap();

    fx.layr(&fx.main, ["undo", "--checkpoint", "1"]).ok().unwrap();
    assert_eq!(fs::read_to_string(fx.main.join("src/a.txt")).unwrap(), "main-content\n", "rerouted tracked file must be restored");
    assert_eq!(fs::read_to_string(&sec_file).unwrap(), "top-secret\n", "deleted private file must be restored");
    #[cfg(unix)]
    assert_eq!(fs::metadata(&sec_file).unwrap().permissions().mode() & 0o777, 0o600, "private file mode 0600 must be preserved");
}

/// Cache warmth contract: `fork` adopts a warm build cache + seeded `stat_cache` with zero
/// misses and zero source hashing, and `land` promotes the feature cache so the next `fork`
/// starts warm immediately.
#[test]
fn fork_and_land_preserve_warm_build_cache_and_seeded_stat_cache() {
    let fx = RepoFixture::init("cost-cache-warmth", "demo");
    if !has_trusted_ctime(&fx) {
        return;
    }
    fixtures::seed_synthetic_rs_tree(&fx.main, 60).unwrap();
    fs::write(fx.main.join("layr.toml"), "[caches.build]\npath = \"out\"\nadapter = \"exec\"\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed with cache"]).ok().unwrap();
    advance_fs_tick(&fx);
    fx.layr(&fx.main, ["status", "--json"]).ok().unwrap();

    fs::create_dir_all(fx.main.join("out")).unwrap();
    fs::write(fx.main.join("out/artifact.bin"), b"warm-v1").unwrap();
    fx.layr(&fx.main, ["cache", "save", "build", "--json"]).ok().unwrap();

    let (fork1_out, fork1_cost) = fx.layr(&fx.main, ["fork", "feat1", "--json"]).measure().unwrap();
    let fork1_json = fork1_out.json_value().unwrap();
    assert_eq!(fork1_json["caches"]["build"], "exact", "fork1 must adopt exact warm cache: {fork1_json}");
    assert_cost!(fork1_cost, { FilesHashed == 0, CacheMiss == 0, DbOpens <= 6, SqlWriteTxns <= 2 });
    assert_eq!(fs::read(fx.line("feat1").join("out/artifact.bin")).unwrap(), b"warm-v1");

    // Seeded `stat_cache` on `feat1` means first `status` hashes 0 files and writes 0 txns.
    advance_fs_tick(&fx);
    let (_, feat1_st) = fx.layr(&fx.line("feat1"), ["status", "--json"]).measure().unwrap();
    assert_cost!(feat1_st, { FilesHashed == 0, SqlWriteTxns == 0 });

    // Edit on `feat1`, update cache, snap, land to `main`, then verify `fork feat2` starts warm!
    fs::write(fx.line("feat1").join("pkg_00/f_000.rs"), "pub const V_0_0: usize = 777;\n").unwrap();
    fs::write(fx.line("feat1").join("out/artifact.bin"), b"warm-v2").unwrap();
    fx.layr(&fx.line("feat1"), ["snap", "-m", "feat1 edit"]).ok().unwrap();
    fx.layr(&fx.line("feat1"), ["cache", "save", "build", "--json"]).ok().unwrap();
    fx.layr(&fx.line("feat1"), ["land", "--json"]).ok().unwrap();

    let (fork2_out, fork2_cost) = fx.layr(&fx.main, ["fork", "feat2", "--json"]).measure().unwrap();
    let fork2_json = fork2_out.json_value().unwrap();
    let cache_state = fork2_json["caches"]["build"].as_str().unwrap_or("");
    assert!(cache_state == "exact" || cache_state.starts_with("ancestor "), "fork2 must start warm after land: {fork2_json}");
    assert_eq!(fs::read(fx.line("feat2").join("out/artifact.bin")).unwrap(), b"warm-v2", "fork2 must adopt promoted warm-v2 cache");
    assert_cost!(fork2_cost, { FilesHashed == 0, CacheMiss == 0, DbOpens <= 6, SqlWriteTxns <= 2 });

    // Mtime-based cache (`cargo` adapter) lowers clean source mtimes during `fork`; verify
    // `stat_cache` custody chain survives `RestoreBatch::lower()` so first `status` hashes 0 files.
    let fx_m = RepoFixture::init("cost-mtime-warm-fork", "demo");
    fixtures::seed_synthetic_rs_tree(&fx_m.main, 60).unwrap();
    fs::write(fx_m.main.join("layr.toml"), "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n").unwrap();
    fx_m.layr(&fx_m.main, ["snap", "-m", "seed cargo"]).ok().unwrap();
    advance_fs_tick(&fx_m);
    fx_m.layr(&fx_m.main, ["status", "--json"]).ok().unwrap();
    fs::create_dir_all(fx_m.main.join("target/debug")).unwrap();
    fs::write(fx_m.main.join("target/debug/dep.rlib"), b"cargo-warm-v1").unwrap();
    if std::process::Command::new("rustc").arg("--version").output().is_ok_and(|o| o.status.success()) {
        fx_m.layr(&fx_m.main, ["cache", "save", "cargo", "--json"]).ok().unwrap();
        let (fm_out, fm_cost) = fx_m.layr(&fx_m.main, ["fork", "wfeat", "--json"]).measure().unwrap();
        let fm_json = fm_out.json_value().unwrap();
        assert_eq!(fm_json["caches"]["cargo"], "exact", "mtime warm fork must adopt exact cache: {fm_json}");
        assert_cost!(fm_cost, { FilesHashed == 0, CacheMiss == 0, DbOpens <= 6, SqlWriteTxns <= 2 });
        let (_, w_st) = fx_m.layr(&fx_m.line("wfeat"), ["status", "--json"]).measure().unwrap();
        assert_cost!(w_st, { FilesHashed == 0, StatCacheHits >= 60, SqlWriteTxns == 0 });
    }
}

/// Directory-to-symlink swap followed by `undo` restores the tracked directory cleanly even when
/// the symlink target contains a same-named file, while keeping untracked symlink ancestors refused.
#[cfg(unix)]
#[test]
fn directory_to_symlink_swap_undo_obeys_cost_contract() {
    use std::os::unix::fs::symlink;
    let fx = RepoFixture::init("cost-dir-symlink-undo", "demo");
    fs::create_dir_all(fx.main.join(".vscode/sub")).unwrap();
    fs::create_dir_all(fx.main.join(".zed")).unwrap();
    fs::write(fx.main.join(".vscode/extensions.json"), "{\"rec\":[\"a\"]}\n").unwrap();
    fs::write(fx.main.join(".vscode/sub/nested.json"), "{\"n\":1}\n").unwrap();
    fs::write(fx.main.join(".zed/extensions.json"), "{\"rec\":[\"z\"]}\n").unwrap();
    fs::write(fx.main.join(".zed/sub"), "obstructing regular file in target\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "init dirs"]).ok().unwrap();

    fs::remove_dir_all(fx.main.join(".vscode")).unwrap();
    symlink(".zed", fx.main.join(".vscode")).unwrap();
    fx.layr(&fx.main, ["snap", "-m", "swap vscode dir to symlink"]).ok().unwrap();
    assert!(fx.main.join(".vscode").symlink_metadata().unwrap().file_type().is_symlink());

    let (_, u_cost) = fx.layr(&fx.main, ["undo", "--json"]).measure().unwrap();
    assert_cost!(u_cost, { ObjectsWritten == 0, DbOpens <= 6 });
    let md = fx.main.join(".vscode").symlink_metadata().unwrap();
    assert!(md.is_dir() && !md.file_type().is_symlink(), ".vscode must be restored as a real directory");
    assert_eq!(fs::read_to_string(fx.main.join(".vscode/extensions.json")).unwrap(), "{\"rec\":[\"a\"]}\n");
    assert_eq!(fs::read_to_string(fx.main.join(".vscode/sub/nested.json")).unwrap(), "{\"n\":1}\n");
    assert_eq!(fs::read_to_string(fx.main.join(".zed/extensions.json")).unwrap(), "{\"rec\":[\"z\"]}\n");
    assert_eq!(fs::read_to_string(fx.main.join(".zed/sub")).unwrap(), "obstructing regular file in target\n");
    assert!(fx.layr(&fx.main, ["status", "--json"]).ok().unwrap().json_value().unwrap()["changes_by_layer"].as_object().unwrap().is_empty());
    assert!(fx.sb.cmd("git", Some(&fx.main), ["status", "--porcelain"]).ok().unwrap().stdout.trim().is_empty());

    // Untracked symlinked ancestor must still be refused by undo.
    fs::remove_dir_all(fx.main.join(".vscode")).unwrap();
    fx.layr(&fx.main, ["snap", "-m", "delete vscode"]).ok().unwrap();
    symlink(".zed", fx.main.join(".vscode")).unwrap();
    let refused = fx.layr(&fx.main, ["undo"]).run().unwrap();
    assert!(!refused.success, "undo through untracked symlink ancestor must be refused");
}

/// Widening an encrypted layer in `layr.toml` on a feature line isolates sibling lines until
/// landed on `main`, and `undo` restores both feature and landed `layers.paths_json` cleanly.
#[test]
fn feature_line_layer_reroute_isolates_siblings_and_undo_restores_layers() {
    let fx = RepoFixture::init("cost-reroute-isolation", "demo");
    if !has_trusted_ctime(&fx) {
        return;
    }
    fs::create_dir_all(fx.main.join("docs/diagrams")).unwrap();
    fs::write(fx.main.join("docs/diagrams/arch.mmd"), "graph TD; A-->B;\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "init docs"]).ok().unwrap();
    fx.layr(&fx.main, ["layer", "create", "secrets", "--visibility", "private", "--paths", "secrets/**"]).ok().unwrap();
    fx.layr(&fx.main, ["snap", "-m", "add secrets layer"]).ok().unwrap();

    fx.layr(&fx.main, ["fork", "other"]).ok().unwrap();
    fx.layr(&fx.main, ["fork", "rr"]).ok().unwrap();
    advance_fs_tick(&fx);
    fx.layr(&fx.line("other"), ["status", "--json"]).ok().unwrap();

    // Partial encrypted snap relying on uncommitted widening on a feature line must be refused.
    let rr = fx.line("rr");
    fs::write(rr.join("layr.toml"), "[layers.secrets]\nvisibility = \"private\"\npaths = [\"secrets/**\", \"docs/diagrams/**\"]\n").unwrap();
    let partial = fx.layr(&rr, ["snap", "--layer", "secrets", "-m", "partial reroute"]).run().unwrap();
    assert!(!partial.success, "partial encrypted snap relying on uncommitted layr.toml widening must be refused");

    // Full `--allow-mixed` snap on `rr` succeeds and keeps sibling `other` and `main` 100% clean.
    fx.layr(&rr, ["snap", "--allow-mixed", "-m", "reroute diagrams on rr"]).ok().unwrap();
    let (other_st, other_cost) = fx.layr(&fx.line("other"), ["status", "--json"]).measure().unwrap();
    assert!(other_st.json_value().unwrap()["changes_by_layer"].as_object().unwrap().is_empty(), "sibling line polluted: {}", other_st.stdout);
    assert_cost!(other_cost, { FilesHashed == 0, SqlWriteTxns == 0, DbOpens <= 6 });
    assert!(fx.layr(&fx.main, ["status", "--json"]).ok().unwrap().json_value().unwrap()["changes_by_layer"].as_object().unwrap().is_empty());

    // Undo on `rr` restores `rr` cleanly; all lines stay clean.
    fx.layr(&rr, ["undo", "--json"]).ok().unwrap();
    for dir in [&rr, &fx.line("other"), &fx.main] {
        assert!(fx.layr(dir, ["status", "--json"]).ok().unwrap().json_value().unwrap()["changes_by_layer"].as_object().unwrap().is_empty(), "dirty after rr undo: {}", dir.display());
    }

    // Re-apply widening on `rr`, land onto `main` (syncs global `layers.paths_json`), then verify
    // zero-leak undo guard refuses when a sibling holds an uncommitted secret under `docs/diagrams/`.
    fs::write(rr.join("layr.toml"), "[layers.secrets]\nvisibility = \"private\"\npaths = [\"secrets/**\", \"docs/diagrams/**\"]\n").unwrap();
    fx.layr(&rr, ["snap", "--allow-mixed", "-m", "reroute for land"]).ok().unwrap();
    fx.layr(&rr, ["land", "--json"]).ok().unwrap();
    let leak_file = fx.line("other").join("docs/diagrams/uncommitted-secret.mmd");
    fs::write(&leak_file, "SECRET\n").unwrap();
    // The land changed the layer routing of every line, so its undo needs the op id.
    let log = fx.layr(&fx.main, ["undo", "--log", "-n", "1", "--json"]).ok().unwrap().json_value().unwrap();
    let land_op = log[0]["op_id"].as_str().unwrap();
    let unconfirmed = fx.layr(&fx.main, ["undo"]).fails().unwrap().stderr;
    assert!(unconfirmed.contains("shared state") && unconfirmed.contains(land_op), "{unconfirmed}");
    let refused_undo = fx.layr(&fx.main, ["undo", "--op", land_op]).fails().unwrap().stderr;
    assert!(refused_undo.contains("uncommitted-secret.mmd"), "undo narrowing encrypted layer with uncommitted sibling secret must be refused: {refused_undo}");
    fs::remove_file(&leak_file).unwrap();

    // Once the uncommitted secret is removed, undo succeeds and restores `layers.paths_json`.
    fx.layr(&fx.main, ["undo", "--op", land_op, "--json"]).ok().unwrap();
    for dir in [&fx.line("other"), &fx.main] {
        assert!(fx.layr(dir, ["status", "--json"]).ok().unwrap().json_value().unwrap()["changes_by_layer"].as_object().unwrap().is_empty(), "dirty after land undo: {}", dir.display());
    }
}

/// Multi-level Cargo workspace globs (`members = ["crates/*/*"]`) keep per-unit input floors so
/// temp+rename edits (`sed -i`), rebuild, `cache save`, `land`, and post-land `fork` compile 0 units.
#[test]
fn nested_cargo_workspace_glob_cache_promotion_rebuilds_zero_units() {
    let fx = RepoFixture::init("cost-cargo-nested-glob", "demo");
    if !has_trusted_ctime(&fx)
        || !std::process::Command::new("cargo").arg("--version").output().is_ok_and(|o| o.status.success())
    {
        return;
    }
    fs::create_dir_all(fx.main.join("crates/domain/core_a/src")).unwrap();
    fs::create_dir_all(fx.main.join("crates/app/bin_b/src")).unwrap();
    fs::write(fx.main.join("layr.toml"), "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n").unwrap();
    fs::write(fx.main.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*/*\"]\n").unwrap();
    fs::write(fx.main.join("crates/domain/core_a/Cargo.toml"), "[package]\nname = \"core_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(fx.main.join("crates/domain/core_a/src/lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
    fs::write(fx.main.join("crates/app/bin_b/Cargo.toml"), "[package]\nname = \"bin_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ncore_a = { path = \"../../domain/core_a\" }\n").unwrap();
    fs::write(fx.main.join("crates/app/bin_b/src/main.rs"), "fn main() { println!(\"{}\", core_a::v()); }\n").unwrap();
    fx.sb.cmd("cargo", Some(&fx.main), ["generate-lockfile", "--offline"]).ok().unwrap();
    fx.layr(&fx.main, ["snap", "-m", "init nested cargo workspace"]).ok().unwrap();

    fx.sb.cmd("cargo", Some(&fx.main), ["check", "--offline", "--workspace"]).ok().unwrap();
    fx.layr(&fx.main, ["cache", "save", "cargo", "--json"]).ok().unwrap();

    // Fork feature line, edit via temp+rename (`sed -i` pattern), rebuild, snap, save cache, land.
    let (f1_out, f1_cost) = fx.layr(&fx.main, ["fork", "f1", "--json"]).measure().unwrap();
    assert_eq!(f1_out.json_value().unwrap()["caches"]["cargo"], "exact");
    assert_cost!(f1_cost, { FilesHashed == 0, CacheMiss == 0, DbOpens <= 6, SqlWriteTxns <= 2 });
    let f1 = fx.line("f1");
    let lib_rs = f1.join("crates/domain/core_a/src/lib.rs");
    let tmp = f1.join("crates/domain/core_a/src/.lib.rs.tmp");
    fs::write(&tmp, "pub fn v() -> u32 { 2 }\n").unwrap();
    fs::rename(&tmp, &lib_rs).unwrap();
    fx.sb.cmd("cargo", Some(&f1), ["check", "--offline", "--workspace"]).ok().unwrap();
    fx.layr(&f1, ["snap", "-m", "bump core_a"]).ok().unwrap();
    fx.layr(&f1, ["cache", "save", "cargo", "--json"]).ok().unwrap();
    fx.layr(&f1, ["land", "--close", "--json"]).ok().unwrap();

    // Post-land fork must adopt the exact promoted cache and rebuild 0 Cargo units!
    let (post_out, post_cost) = fx.layr(&fx.main, ["fork", "post", "--json"]).measure().unwrap();
    assert_eq!(post_out.json_value().unwrap()["caches"]["cargo"], "exact");
    assert_cost!(post_cost, { FilesHashed == 0, CacheMiss == 0, DbOpens <= 6, SqlWriteTxns <= 2 });
    let post = fx.line("post");
    let check = fx.sb.cmd("cargo", Some(&post), ["check", "-v", "--offline", "--workspace"]).ok().unwrap();
    let rebuilt: Vec<&str> = check.stderr.lines().filter(|l| {
        let t = l.trim_start();
        t.starts_with("Compiling ") || t.starts_with("Checking ")
    }).collect();
    assert!(rebuilt.is_empty(), "post-land fork must rebuild 0 units, got: {rebuilt:?}\nstderr:\n{}", check.stderr);
    let (_, st_cost) = fx.layr(&post, ["status", "--json"]).measure().unwrap();
    assert_cost!(st_cost, { FilesHashed == 0, SqlWriteTxns == 0, DbOpens <= 6 });
}
