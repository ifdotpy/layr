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

    // Second status must hit stat_cache for every file with 0 content hashes and 0 writes.
    let (_out, cost) = fx.layr(&fx.main, ["status", "--json"]).measure().unwrap();
    assert_cost!(cost, {
        FilesStat == 200,
        StatCacheHits == 200,
        FilesHashed == 0,
        BytesHashed == 0,
        ObjectsWritten == 0,
        SqlWriteTxns == 0,
        SqlStatements <= 120,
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

    assert_cost!(c100, { FilesHashed == 1, StatCacheHits == 99, ObjectsWritten == 0, SqlWriteTxns == 2 });
    assert_cost!(c200, { FilesHashed == 1, StatCacheHits == 199, ObjectsWritten == 0, SqlWriteTxns == 2 });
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

    // Arbitrary non-layr command must fail loudly instead of silently appending --cost-out.
    assert!(fx.sb.cmd("echo", None, ["hi"]).measure().is_err());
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

    assert_cost!(cost_100, { FilesHashed == 1, ObjectsWritten >= 1, ObjectsWritten <= 4 });
    assert_cost!(cost_200, { FilesHashed == 1, ObjectsWritten >= 1, ObjectsWritten <= 4 });
    assert_scaling!(cost_100, cost_200, {
        FilesHashed: Scaling::Const,
        SqlWriteTxns: Scaling::Const,
        ObjectsWritten: Scaling::Const,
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
    assert_cost!(amend_cost, { FilesHashed == 1, ObjectsWritten >= 1, ObjectsWritten <= 4 });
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
    assert_cost!(fork100, { FilesHashed == 0, ObjectsWritten == 0, ObjectReads <= 150 });
    assert_cost!(fork200, { FilesHashed == 0, ObjectsWritten == 0, ObjectReads <= 270 });
    assert_scaling!(fork100, fork200, {
        FilesHashed: Scaling::Const,
        ObjectsWritten: Scaling::Const,
        ObjectReads: Scaling::Linear { slack: 30 },
        SqlWriteTxns: Scaling::Const,
    });

    // Warm the freshly forked lines past the racy-ctime window so clean `close` hits stat_cache.
    wait_past_racy_ctime_window(forked_sec);
    fx100.layr(&fx100.line("feat"), ["status", "--json"]).ok().unwrap();
    fx200.layr(&fx200.line("feat"), ["status", "--json"]).ok().unwrap();

    let (_, close100) = fx100.layr(&fx100.main, ["close", "feat", "--json"]).measure().unwrap();
    let (_, close200) = fx200.layr(&fx200.main, ["close", "feat", "--json"]).measure().unwrap();
    assert_cost!(close100, { FilesHashed == 0, ObjectsWritten == 0, FilesStat <= 105 });
    assert_cost!(close200, { FilesHashed == 0, ObjectsWritten == 0, FilesStat <= 205 });
    assert_scaling!(close100, close200, {
        FilesHashed: Scaling::Const,
        ObjectsWritten: Scaling::Const,
        FilesStat: Scaling::Linear { slack: 10 },
        SqlWriteTxns: Scaling::Const,
    });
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
    fx200.layr(&fx200.main, ["status", "--json"]).ok().unwrap();
    let (out100, m100) = fx100.layr(&fx100.main, ["merge", "topic", "--json"]).measure().unwrap();
    let (out200, m200) = fx200.layr(&fx200.main, ["merge", "topic", "--json"]).measure().unwrap();

    for (out, pre, tag) in [(&out100, &pre100, "100"), (&out200, &pre200, "200")] {
        let v = out.json_value().unwrap();
        assert_eq!(v["has_conflicts"], false, "merge({tag}) must be conflict-free: {v}");
        let oid = v["commit_oid"].as_str().expect("merge commit_oid");
        assert_eq!(oid.len(), 40, "merge({tag}) commit_oid must be 40-char hex: {v}");
        assert_ne!(oid, pre, "merge({tag}) must advance HEAD past {pre}");
    }

    assert_cost!(m100, { FilesHashed == 0, ObjectsWritten == 2, ObjectReads <= 180 });
    assert_cost!(m200, { FilesHashed == 0, ObjectsWritten == 2, ObjectReads <= 340 });
    assert_scaling!(m100, m200, {
        FilesHashed: Scaling::Const,
        ObjectsWritten: Scaling::Const,
        ObjectReads: Scaling::Linear { slack: 40 },
        SqlWriteTxns: Scaling::Const,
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
    assert_cost!(m20, { DbOpens <= 25 });
    assert_cost!(m40, { DbOpens <= 25 });
    assert_scaling!(m20, m40, { DbOpens: Scaling::Const });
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
