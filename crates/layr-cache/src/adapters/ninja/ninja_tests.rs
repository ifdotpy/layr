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
    // v6 and v7 always hold nanoseconds, also below 2^40: 1.5 s after 1970 is second 1 (`rev5af1/early.sh`).
    assert_eq!(relocate("# ninja log v7\n1\t2\t1500000000\tresult\t8e34135c908fe275\n").unwrap().baseline_mtime, Some(1));
    assert_eq!(relocate("# ninja log v6\n1\t2\t0\tresult\t8e34135c908fe275\n").unwrap().baseline_mtime, Some(t as i64));
    assert_eq!(relocate(&format!("# ninja log v5\n1\t2\t{}\tresult\t8e34135c\n", t - 7)).unwrap().baseline_mtime, Some(t as i64 - 7));
    let tomorrow = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 86_400;
    let rejected = [
        record(tomorrow),
        "# ninja log v4\n".into(),
        "# ninja log v7\n0\t1\tsoon\tresult\t0\n".into(),
        // A v5 log from Ninja 1.9 to 1.11 holds nanoseconds: as seconds, it is after the log's write.
        format!("# ninja log v5\n1\t2\t{}\tresult\t8e34135c\n", t * 1_000_000_000),
        // Records need exactly five fields with numeric times (`rev5af1/logcase.sh`).
        "# ninja log v7\njunk\tjunk\t1500000000\n".into(),
        "# ninja log v7\n1\t2\t1500000000\tresult\n".into(),
        "# ninja log v7\n1\t2\t1500000000\tresult\t8e34135c908fe275\textra\n".into(),
        "# ninja log v7\nx\t2\t1500000000\tresult\t8e34135c908fe275\n".into(),
        "# ninja log v7\n1\t2\t1500000000\t\t8e34135c908fe275\n".into(),
        "# ninja log v7\n\n".into(),
    ];
    for log in rejected {
        let err = relocate(&log).unwrap_err();
        assert!(err.is::<MtimeUnavailable>(), "{log}: {err:#}");
    }
}

/// Real Ninja and Git, as `rev5af1/gitcase.sh`: a warm checkout installs a graph built at `warm`
/// into a checkout of `head`, whose sources Git wrote with an old time. Every case must rebuild.
/// - `zero`: an output at 1970 + 5 ns gives a baseline of 0. The changed input is still bumped.
/// - `added`, `nested`, `deleted`: a directory input gains a file, a new subdirectory, or loses
///   a file. Its time is old, so only the restore can mark it changed.
/// - `untracked`: the file it gains is one Git does not track (`rev5af3/untracked.sh`). The
///   directory gets a new time, and the file keeps its own.
/// - `bare`, `bare-nested`: the same without any tracked file in the directory, which Git status
///   folds into `watched/` (`rev5af4/untracked.sh`, `rev5af4/nested.sh`).
#[test]
fn git_install_marks_changed_inputs_and_their_directories_newer_than_outputs() {
    use crate::{store::install_git_cache, CacheOriginMeta, PlatformKey};
    use std::process::Command;
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) { return eprintln!("skipping: ninja unavailable"); }
    let run = |dir: &Path, cmd: &str| {
        let out = Command::new("sh").args(["-c", cmd]).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "{cmd}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let (platform, old) = (PlatformKey::current("ninja-1.13.2"), UNIX_EPOCH + Duration::from_secs(1_690_000_000));
    for (case, edit, expected) in [
        ("control", "echo B >input", "B\n"),
        ("zero", "echo B >input", "B\n"),
        ("added", "echo B >watched/B", "A\nB\n"),
        ("nested", "mkdir watched/sub && echo C >watched/sub/C", "A\nsub\n"),
        ("deleted", "rm watched/A", ""),
        ("untracked", "echo B >watched/B", "A\nB\n"),
        ("bare", "echo B >watched/B", "B\nsub\n"),
        ("bare-nested", "echo B >watched/sub/B", "B\n"),
    ] {
        let root = Cleanup(std::env::temp_dir().join(format!("layr-ninja-git-{case}-{}", rand::random::<u64>())));
        fs::create_dir_all(root.0.join("out")).unwrap();
        let rule = match case {
            "control" | "zero" => "cp ../input result\nbuild result: gen ../input",
            "bare-nested" => "ls ../watched/sub >result\nbuild result: gen ../watched/sub",
            _ => "ls ../watched >result\nbuild result: gen ../watched",
        };
        fs::write(root.0.join("out/build.ninja"), format!("rule gen\n  command = {rule}\n")).unwrap();
        let add = if case.starts_with("bare") { "mkdir -p watched/sub && git add input" } else { "mkdir watched && echo A >watched/A && git add input watched" };
        let warm = run(&root.0, &format!("git init -q && echo A >input && {add} && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm warm --no-verify && git write-tree && ninja -C out >&2 && mv out saved"));
        run(&root.0, edit);
        if case == "zero" {
            fs::write(root.0.join("saved/other"), "").unwrap();
            at(&root.0.join("saved/other"), UNIX_EPOCH + Duration::from_nanos(5));
        }
        let untracked = ["watched/B", "watched/sub/B"].map(|p| root.0.join(p)).into_iter().filter(|p| p.exists());
        for p in ["input", "watched", "watched/sub", "watched/B", "watched/sub/B"].iter().filter(|p| root.0.join(p).exists()) { at(&root.0.join(p), old); }
        let head = run(&root.0, if case == "untracked" || case.starts_with("bare") { "git write-tree" } else { "git add -A -- input watched && git write-tree" });
        let mut meta = CacheOriginMeta::verified(warm.trim(), "ninja", &platform, Path::new("out"));
        meta.baseline_mtime = 1_700_000_000;
        meta.save(&root.0.join("saved")).unwrap();
        let decl = layr_core::CacheDecl { path: "out".into(), adapter: "ninja".into(), history: None, limit_gb: None };
        install_git_cache(&root.0.join("saved"), &root.0, &decl, &platform, meta.baseline_mtime, warm.trim(), head.trim()).unwrap();
        run(&root.0, "ninja -C out >&2");
        assert_eq!(fs::read_to_string(root.0.join("out/result")).unwrap(), expected, "{case}");
        if case == "untracked" || case.starts_with("bare") {
            for p in untracked { assert_eq!(fs::metadata(p).unwrap().modified().unwrap(), old, "{case}"); }
        }
    }
}
