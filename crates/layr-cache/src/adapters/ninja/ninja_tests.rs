use super::NinjaAdapter;
use crate::adapters::{CacheAdapter, MtimeUnavailable, RelocateContext};
use std::{fs, path::{Path, PathBuf}, time::{Duration, SystemTime, UNIX_EPOCH}};

struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

fn at(path: &Path, time: SystemTime) { fs::File::open(path).unwrap().set_modified(time).unwrap(); }

/// `.ninja_log` holds the restat time Ninja compares for each output. Its oldest record bounds the
/// sources. A record after the log's own last write comes from another clock (`touch` from another
/// host, a skewed build machine), and a format this reader does not know can hold anything: both
/// fail closed rather than restore outputs that Ninja would wrongly call fresh.
#[test]
fn ninja_log_records_bound_the_baseline_or_fail_closed() {
    let root = Cleanup(std::env::temp_dir().join(format!("layr-ninja-log-{}", rand::random::<u64>())));
    let out = root.0.join("out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("build.ninja"), "rule copy\n  command = cp $in $out\nbuild result: copy ../input\n").unwrap();
    fs::write(out.join("result"), "A").unwrap();
    let t = 1_700_000_000;
    for f in ["build.ninja", "result"] { at(&out.join(f), UNIX_EPOCH + Duration::from_secs(t)); }
    let ctx = RelocateContext {
        old_root: None, new_root: root.0.clone(), cache_dir: out.clone(), cache_rel_path: "out".into(),
        baseline_mtime: layr_core::now_unix(), origin: None,
    };
    let relocate = |log: &str| {
        fs::write(out.join(".ninja_log"), log).unwrap();
        NinjaAdapter.relocate(&ctx)
    };
    let record = |secs: u64| format!("# ninja log v7\n0\t1\t{}\tresult\t8e34135c908fe275\n", secs * 1_000_000_000 + 5);
    assert_eq!(relocate(&record(t - 100)).unwrap().baseline_mtime, Some(t as i64 - 100));
    let tomorrow = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 86_400;
    for log in [record(tomorrow), "# ninja log v4\n".into(), "# ninja log v7\n0\t1\tsoon\tresult\t0\n".into()] {
        let err = relocate(&log).unwrap_err();
        assert!(err.is::<MtimeUnavailable>(), "{log}: {err:#}");
    }
}
