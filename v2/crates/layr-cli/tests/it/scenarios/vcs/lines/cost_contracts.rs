use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use layr_testkit::{CostSnapshot, Scaling, assert_cost, assert_scaling};

use crate::support::{Sandbox, layr_bin, sandbox};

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

fn seed_n_files(dir: &Path, count: usize) -> u64 {
    for d in 0..10 {
        let sub = dir.join(format!("pkg_{d:02}"));
        fs::create_dir_all(&sub).unwrap();
        for f in 0..(count / 10) {
            let p = sub.join(format!("f_{f:03}.rs"));
            fs::write(&p, format!("pub const V_{d}_{f}: usize = {f};\n")).unwrap();
        }
    }
    unix_now_secs()
}

fn setup_seeded_repo(label: &str, n_files: usize) -> (Sandbox, std::path::PathBuf, u64) {
    let sb = sandbox(label);
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main_dir = sb.home().join("projects/demo/lines/main");
    let created_sec = seed_n_files(&main_dir, n_files);
    sb.layr(layr_bin(), Some(&main_dir), ["snap", "-m", "seed"]).ok().unwrap();
    (sb, main_dir, created_sec)
}

fn measure_single_edit_after_warm(sb: &Sandbox, main_dir: &Path) -> CostSnapshot {
    // Populate stat_cache now that all seeded files are past the racy-ctime window.
    sb.layr(layr_bin(), Some(main_dir), ["status", "--json"]).ok().unwrap();

    // Mutate exactly 1 file.
    let target = main_dir.join("pkg_03/f_001.rs");
    fs::write(&target, "pub const V_3_1: usize = 999;\n").unwrap();

    let (_out, cost) = sb
        .layr(layr_bin(), Some(main_dir), ["snap", "-m", "edit one"])
        .measure()
        .unwrap();
    cost
}

/// Clean `status` on a warmed workspace reads zero file contents and writes zero objects or txns.
#[test]
fn clean_status_reads_zero_file_contents_after_stat_cache_warm() {
    let (sb, main_dir, created_sec) = setup_seeded_repo("cost-clean-status", 200);
    wait_past_racy_ctime_window(created_sec);

    // First status populates stat_cache.
    sb.layr(layr_bin(), Some(&main_dir), ["status", "--json"]).ok().unwrap();

    // Second status must hit stat_cache for every file with 0 content hashes and 0 writes.
    let (_out, cost) = sb
        .layr(layr_bin(), Some(&main_dir), ["status", "--json"])
        .measure()
        .unwrap();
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

/// `--cost-out` is injected before subcommands and `--` so child arguments never swallow it,
/// and non-layr commands are rejected by `Cmd::measure()`.
#[test]
fn measure_places_cost_out_before_double_dash_and_rejects_non_layr_cmd() {
    let sb = sandbox("cost-double-dash");
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main_dir = sb.home().join("projects/demo/lines/main");
    fs::write(main_dir.join("a.txt"), "hello\n").unwrap();
    sb.layr(layr_bin(), Some(&main_dir), ["snap", "-m", "init"]).ok().unwrap();

    let (out, cost) = sb
        .layr(layr_bin(), Some(&main_dir), ["run", "--", "echo", "hi"])
        .measure()
        .unwrap();
    assert_eq!(out.stdout.trim(), "hi", "child command must not see --cost-out");
    assert_cost!(cost, { DbOpens >= 1, SqlStatements >= 1 });

    // Arbitrary non-layr command must fail loudly instead of silently appending --cost-out.
    assert!(sb.cmd("echo", None, ["hi"]).measure().is_err());
}

/// Single-file `snap` hashes O(1) files and runs O(1) write transactions as tree size doubles (100 -> 200).
#[test]
fn single_file_snap_scales_as_o_dirty_not_o_tree() {
    let (sb100, dir100, sec100) = setup_seeded_repo("cost-snap-100", 100);
    let (sb200, dir200, sec200) = setup_seeded_repo("cost-snap-200", 200);
    wait_past_racy_ctime_window(sec100.max(sec200));

    let cost_100 = measure_single_edit_after_warm(&sb100, &dir100);
    let cost_200 = measure_single_edit_after_warm(&sb200, &dir200);

    assert_cost!(cost_100, { FilesHashed == 1, ObjectsWritten <= 4 });
    assert_cost!(cost_200, { FilesHashed == 1, ObjectsWritten <= 4 });
    assert_scaling!(cost_100, cost_200, {
        FilesHashed: Scaling::Const,
        SqlWriteTxns: Scaling::Const,
        ObjectsWritten: Scaling::Const,
    });
}
