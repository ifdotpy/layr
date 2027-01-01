use super::NinjaAdapter;
use crate::adapters::{CacheAdapter, MtimeUnavailable, RelocateContext};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn at(path: &Path, time: SystemTime) {
    fs::File::open(path).unwrap().set_modified(time).unwrap();
}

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
    for f in ["build.ninja", "result"] {
        at(&out.join(f), UNIX_EPOCH + Duration::from_secs(t));
    }
    let ctx = RelocateContext {
        old_root: None,
        new_root: root.0.clone(),
        cache_dir: out.clone(),
        cache_rel_path: "out".into(),
        baseline_mtime: layr_core::now_unix(),
        origin: None,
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
    assert_eq!(
        relocate(&format!("# ninja log v5\n1\t2\t{}\tresult\t8e34135c\n", t - 7)).unwrap().baseline_mtime,
        Some(t as i64 - 7)
    );
    // Ninja 1.9-1.11 write v5 logs with nanosecond timestamps (>= 1e12).
    assert_eq!(
        relocate(&format!("# ninja log v5\n1\t2\t{}\tresult\t8e34135c\n", (t - 9) * 1_000_000_000 + 5)).unwrap().baseline_mtime,
        Some(t as i64 - 9)
    );
    let tomorrow = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 86_400;
    let rejected = [
        record(tomorrow),
        format!("# ninja log v5\n1\t2\t{}\tresult\t8e34135c\n", tomorrow * 1_000_000_000),
        "# ninja log v4\n".into(),
        "# ninja log v7\n0\t1\tsoon\tresult\t0\n".into(),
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
/// - `tmp-sibling`, `tmp-bare`: ordinary `.tmp-*` source trees beside the cache (`rev5af5/tmp-inputs.sh`).
/// - `displaced`: an existing old cache displaced by `replace_dir` must not bump workspace dirs.
#[test]
fn git_install_marks_changed_inputs_and_their_directories_newer_than_outputs() {
    use crate::{CacheOriginMeta, PlatformKey, store::install_git_cache};
    use std::process::Command;
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return eprintln!("skipping: ninja unavailable");
    }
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
        ("tmp-sibling", "echo B >.tmp-inputs/sub/B", "A\nB\n"),
        ("tmp-bare", "echo B >.tmp-inputs/sub/B", "B\n"),
        ("displaced", "mkdir -p a/b/out && echo old >a/b/out/stale", "b\n"),
    ] {
        let root = Cleanup(std::env::temp_dir().join(format!("layr-ninja-git-{case}-{}", rand::random::<u64>())));
        let cache_rel = if case == "displaced" { "a/b/out" } else { "out" };
        let cache_dir = root.0.join(cache_rel);
        let staged_dir = if case == "displaced" { root.0.join("a/b/saved") } else { root.0.join("saved") };
        fs::create_dir_all(&cache_dir).unwrap();
        let rule = match case {
            "control" | "zero" => "cp ../input result\nbuild result: gen ../input",
            "bare-nested" => "ls ../watched/sub >result\nbuild result: gen ../watched/sub",
            "tmp-sibling" | "tmp-bare" => "ls ../.tmp-inputs/sub >result\nbuild result: gen ../.tmp-inputs/sub",
            "displaced" => "ls ../../../a >result\nbuild result: gen ../../../a",
            _ => "ls ../watched >result\nbuild result: gen ../watched",
        };
        fs::write(cache_dir.join("build.ninja"), format!("rule gen\n  command = {rule}\n")).unwrap();
        let add = match case {
            "bare" | "bare-nested" => "mkdir -p watched/sub && git add input",
            "tmp-sibling" => "mkdir -p .tmp-inputs/sub && echo A >.tmp-inputs/sub/A && git add input .tmp-inputs",
            "tmp-bare" => "mkdir -p .tmp-inputs/sub && git add input",
            "displaced" => "echo A >a/b/keep && git add input a/b/keep",
            _ => "mkdir watched && echo A >watched/A && git add input watched",
        };
        let saved_rel = if case == "displaced" { "a/b/saved" } else { "saved" };
        let warm = run(
            &root.0,
            &format!(
                "git init -q && echo A >input && {add} && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm warm --no-verify && git write-tree && ninja -C {cache_rel} >&2 && mv {cache_rel} {saved_rel}"
            ),
        );
        run(&root.0, edit);
        if case == "zero" {
            fs::write(staged_dir.join("other"), "").unwrap();
            at(&staged_dir.join("other"), UNIX_EPOCH + Duration::from_nanos(5));
        }
        let is_untracked = matches!(case, "untracked" | "bare" | "bare-nested" | "tmp-sibling" | "tmp-bare");
        let untracked: Vec<_> = ["watched/B", "watched/sub/B", ".tmp-inputs/sub/B"]
            .map(|p| root.0.join(p))
            .into_iter()
            .filter(|p| p.exists())
            .collect();
        for p in [
            "input",
            "watched",
            "watched/sub",
            "watched/B",
            "watched/sub/B",
            ".tmp-inputs",
            ".tmp-inputs/sub",
            ".tmp-inputs/sub/B",
            "a",
        ]
        .iter()
        .filter(|p| root.0.join(p).exists())
        {
            at(&root.0.join(p), old);
        }
        let head = run(
            &root.0,
            if is_untracked || case == "displaced" { "git write-tree" } else { "git add -A -- input watched && git write-tree" },
        );
        let mut meta = CacheOriginMeta::verified(warm.trim(), "ninja", &platform, Path::new(cache_rel));
        meta.baseline_mtime = 1_700_000_000;
        meta.save(&staged_dir).unwrap();
        let decl = layr_core::CacheDecl { path: cache_rel.into(), adapter: "ninja".into(), history: None, limit_gb: None };
        install_git_cache(&staged_dir, &root.0, &decl, &platform, meta.baseline_mtime, warm.trim(), head.trim()).unwrap();
        if case == "displaced" {
            assert_eq!(fs::metadata(root.0.join("a")).unwrap().modified().unwrap(), old, "displaced cache bumped ancestor dir");
            let out = run(&root.0, &format!("ninja -C {cache_rel}"));
            assert!(out.contains("no work to do"), "displaced cache triggered rebuild: {out}");
            assert!(!cache_dir.join("stale").exists());
        } else {
            run(&root.0, &format!("ninja -C {cache_rel} >&2"));
        }
        assert_eq!(fs::read_to_string(cache_dir.join("result")).unwrap(), expected, "{case}");
        if is_untracked {
            for p in untracked {
                assert_eq!(fs::metadata(p).unwrap().modified().unwrap(), old, "{case}");
            }
        }
    }
}

#[test]
fn git_install_protects_sibling_caches_from_lowering() {
    use crate::{CacheOriginMeta, PlatformKey, store::install_git_cache};
    use std::process::Command;
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return eprintln!("skipping: ninja unavailable");
    }
    let run = |dir: &Path, cmd: &str| {
        let out = Command::new("sh").args(["-c", cmd]).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "{cmd}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let platform = PlatformKey::current("ninja-1.13.2");
    // Either install order keeps both graphs correct; unknown/conflicting/unreadable/spaced sibling
    // caches remain protected; unreadable or unwritable sibling lists fail without lowering sources.
    for case in [
        "ancestor-first",
        "exact-first",
        "unknown-adapter",
        "conflicting-adapter",
        "unreadable-parent",
        "trailing-space",
        "brackets",
        "embedded-newline",
        "unmarked-registry",
        "unreadable-list",
        "unwritable-list",
    ] {
        let one_rel = match case {
            "unreadable-parent" => "obj/one",
            "trailing-space" => "out/one ",
            "brackets" => "[]",
            "embedded-newline" => "out/on\ne",
            _ => "out/one",
        };
        let depth = if one_rel.contains('/') { "../../input" } else { "../input" };
        let root = Cleanup(std::env::temp_dir().join(format!("layr-ninja-git-sib-{}", rand::random::<u64>())));
        fs::create_dir_all(root.0.join(one_rel)).unwrap();
        fs::create_dir_all(root.0.join("out/two")).unwrap();
        fs::write(
            root.0.join(one_rel).join("build.ninja"),
            format!("rule cp\n  command = cp $in $out\nbuild result: cp {depth}\n"),
        )
        .unwrap();
        fs::write(root.0.join("out/two/build.ninja"), "rule cp\n  command = cp $in $out\nbuild result: cp ../../input\n")
            .unwrap();
        // Commit A: build sibling `one` (older outputs) and save it aside.
        let warm_a = run(
            &root.0,
            &format!(
                "git init -q && echo A >input && git add input && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm A --no-verify && git write-tree && ninja -C '{one_rel}' >&2 && mv '{one_rel}' saved_one"
            ),
        );
        // Commit B: edit `input` to B, build `two`, age `two` older than `one` so lowering `two` would break `one`.
        let head_b = run(
            &root.0,
            "echo B >input && git add input && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm B --no-verify && git write-tree && ninja -C out/two >&2 && mv out/two saved_two",
        );
        let t_one = 1_700_000_200i64;
        let t_two = 1_700_000_100i64;
        for (dir, ts) in [("saved_one", t_one), ("saved_two", t_two)] {
            let when = UNIX_EPOCH + Duration::from_secs(ts as u64);
            let ns = when.duration_since(UNIX_EPOCH).unwrap().as_nanos().to_string();
            for e in fs::read_dir(root.0.join(dir)).unwrap() {
                let p = e.unwrap().path();
                if p.ends_with(".ninja_log") {
                    let log: String = fs::read_to_string(&p)
                        .unwrap()
                        .lines()
                        .enumerate()
                        .map(|(i, l)| {
                            let mut f: Vec<&str> = l.split('\t').collect();
                            if i > 0 && f.len() > 2 {
                                f[2] = &ns;
                            }
                            f.join("\t") + "\n"
                        })
                        .collect();
                    fs::write(&p, log).unwrap();
                }
                at(&p, when);
            }
        }
        let mut m1 = CacheOriginMeta::verified(warm_a.trim(), "ninja", &platform, Path::new(one_rel));
        m1.baseline_mtime = t_one;
        m1.save(&root.0.join("saved_one")).unwrap();
        let mut m2 = CacheOriginMeta::verified(head_b.trim(), "ninja", &platform, Path::new("out/two"));
        m2.baseline_mtime = t_two;
        m2.save(&root.0.join("saved_two")).unwrap();
        let d1 = layr_core::CacheDecl { path: one_rel.into(), adapter: "ninja".into(), history: None, limit_gb: None };
        let d2 = layr_core::CacheDecl { path: "out/two".into(), adapter: "ninja".into(), history: None, limit_gb: None };
        let one = || install_git_cache(&root.0.join("saved_one"), &root.0, &d1, &platform, t_one, warm_a.trim(), head_b.trim());
        let two = || install_git_cache(&root.0.join("saved_two"), &root.0, &d2, &platform, t_two, head_b.trim(), head_b.trim());
        match case {
            "ancestor-first" | "trailing-space" | "brackets" | "embedded-newline" => {
                one().unwrap();
                two().unwrap();
            }
            "exact-first" => {
                two().unwrap();
                one().unwrap();
            }
            "unknown-adapter" => {
                one().unwrap();
                let mut m = CacheOriginMeta::load(&root.0.join(one_rel)).unwrap().unwrap();
                m.adapter = "retired".into();
                m.save(&root.0.join(one_rel)).unwrap();
                two().unwrap();
            }
            "conflicting-adapter" => {
                one().unwrap();
                fs::write(root.0.join("layr.toml"), "[caches.one]\npath = \"out/one\"\nadapter = \"npm\"\n").unwrap();
                two().unwrap();
            }
            "unreadable-parent" => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    one().unwrap();
                    let obj = root.0.join("obj");
                    fs::set_permissions(&obj, fs::Permissions::from_mode(0o000)).unwrap();
                    let res = two();
                    fs::set_permissions(&obj, fs::Permissions::from_mode(0o755)).unwrap();
                    res.unwrap();
                }
                #[cfg(not(unix))]
                {
                    continue;
                }
            }
            _ => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // Place old graph A at `out/two`, then fail exact B install on unwritable `.git`.
                    fs::rename(root.0.join("saved_one"), root.0.join("out/two")).unwrap();
                    let git_dir = root.0.join(".git");
                    fs::set_permissions(&git_dir, fs::Permissions::from_mode(0o555)).unwrap();
                    let err = two();
                    fs::set_permissions(&git_dir, fs::Permissions::from_mode(0o755)).unwrap();
                    assert!(err.is_err(), "an unwritable git lock dir must fail the install");
                    run(&root.0, "ninja -C out/two >&2");
                    assert_eq!(
                        fs::read_to_string(root.0.join("out/two/result")).unwrap(),
                        "B\n",
                        "rolled-back graph must still rebuild B"
                    );
                }
                continue;
            }
        }
        run(&root.0, &format!("ninja -C '{one_rel}' >&2"));
        assert_eq!(
            fs::read_to_string(root.0.join(one_rel).join("result")).unwrap(),
            "B\n",
            "{case}: sibling `one` must not be made stale by `two`"
        );
        // `two`'s outputs are older than `one`'s: no time of `input` keeps both warm, so it rebuilds.
        run(&root.0, "ninja -C out/two >&2");
        assert_eq!(fs::read_to_string(root.0.join("out/two/result")).unwrap(), "B\n", "{case}");
    }
}

/// A graph saved after an entry left a directory it lists, without a rebuild, owes that directory:
/// a restore onto a checkout whose directory looks old still rebuilds. Both a committed deletion and
/// an untracked file that came and went count.
#[test]
fn a_listing_change_saved_without_a_rebuild_rebuilds_on_restore() {
    use crate::{CacheManager, InstallChecks, PlatformKey, SaveOutcome, store::install_git_cache};
    use std::process::Command;
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return eprintln!("skipping: ninja unavailable");
    }
    for case in ["deleted", "transient"] {
        let dir = Cleanup(std::env::temp_dir().join(format!("layr-ninja-listing-{case}-{}", rand::random::<u64>())));
        let repo = layr_core::Repo::init(dir.0.join("home"), "demo").unwrap();
        let (root, out) = (dir.0.join("git"), dir.0.join("git/out"));
        fs::create_dir_all(&out).unwrap();
        let run = |cmd: &str| {
            let o = Command::new("sh").args(["-ec", cmd]).current_dir(&root).output().unwrap();
            assert!(o.status.success(), "{cmd}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8(o.stdout).unwrap().trim().to_owned()
        };
        let stage = "git add -A src; git update-ref HEAD $(echo t | git -c user.name=t -c user.email=t@t commit-tree $(git write-tree)); git rev-parse HEAD";
        let seed = if case == "deleted" { "echo b >src/gone;" } else { "" };
        let a = run(&format!("git init -q; mkdir src; echo a >src/keep; {seed} {stage}"));
        let decl = layr_core::CacheDecl { path: "out".into(), adapter: "ninja".into(), history: None, limit_gb: None };
        let p = PlatformKey::for_workspace("ninja", &root);
        let save = |head: &str| match CacheManager::save_declared(
            &repo,
            &root,
            &out,
            false,
            head,
            "out",
            &decl,
            &p,
            &mut InstallChecks::default(),
        )
        .unwrap()
        {
            SaveOutcome::Published(e) => e,
            other => panic!("{case}: {other:?}"),
        };
        save(&a);
        fs::write(out.join("build.ninja"), "rule list\n  command = ls $in > $out\nbuild result: list ../src\n").unwrap();
        if case == "transient" {
            run("echo b >src/gone");
        }
        run("ninja -C out");
        let b = if case == "deleted" {
            run(&format!("rm src/gone; {stage}"))
        } else {
            run("rm src/gone");
            a.clone()
        };
        let e = save(&b);
        let staged = root.join("staged");
        repo.pool.checkout_cache_tree(&e.tree_id, &staged).unwrap();
        at(&root.join("src"), UNIX_EPOCH + Duration::from_secs(1_600_000_000));
        install_git_cache(&staged, &root, &decl, &p, e.baseline_mtime, &b, &b).unwrap();
        run("ninja -C out");
        assert_eq!(run("cat out/result"), "keep", "{case}");
    }
}

/// A live copy adopted from a donor whose source was edited, built and put back carries the
/// donor's writes as obligations: the copy rebuilds once against the restored source.
#[test]
fn an_adopted_live_copy_carries_the_donors_writes() {
    use crate::{CacheManager, InstallChecks, PlatformKey, SaveOutcome, store::RestoreBatch};
    use std::process::Command;
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return eprintln!("skipping: ninja unavailable");
    }
    let run = |dir: &Path, cmd: &str| {
        let o = Command::new("sh").args(["-ec", cmd]).current_dir(dir).output().unwrap();
        assert!(o.status.success(), "{cmd}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().to_owned()
    };
    let dir = Cleanup(std::env::temp_dir().join(format!("layr-ninja-live-{}", rand::random::<u64>())));
    let repo = layr_core::Repo::init(dir.0.join("home"), "demo").unwrap();
    let root = dir.0.join("git");
    fs::create_dir_all(&root).unwrap();
    run(
        &root,
        "git init -q; echo A >input; printf '[caches.graph]\\npath = \"out\"\\nadapter = \"ninja\"\\n' >layr.toml; git add input layr.toml; git update-ref HEAD $(echo t | git -c user.name=t -c user.email=t@t commit-tree $(git write-tree))",
    );
    let a = repo.import_from_git_dir(&root.join(".git"), "HEAD").unwrap().to_hex();
    let line = repo.get_line("main").unwrap().unwrap();
    let (from, to) = (PathBuf::from(&line.path), dir.0.join("fork"));
    let decl = layr_core::CacheDecl { path: "out".into(), adapter: "ninja".into(), history: None, limit_gb: None };
    let (p, out) = (PlatformKey::for_workspace("ninja", &from), from.join("out"));
    fs::create_dir_all(&out).unwrap();
    let saved =
        CacheManager::save_declared(&repo, &from, &out, true, &a, "graph", &decl, &p, &mut InstallChecks::default()).unwrap();
    assert!(matches!(saved, SaveOutcome::Published(_)));
    fs::write(out.join("build.ninja"), "rule cp\n  command = cp $in $out\nbuild result: cp ../input\n").unwrap();
    // Pin donor output and v5 second-resolution log to `eq_t` and reverted input to `eq_t + 1ns`
    // (same whole second, strictly newer than `floor`): adopt_live captures it and settle_outputs
    // upgrades the equal-second v5 obligation to fresh so Ninja rebuilds A.
    let eq_t = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    run(&from, "echo B > input; ninja -C out; echo A > input");
    let sec = eq_t.duration_since(UNIX_EPOCH).unwrap().as_secs().to_string();
    let log_path = out.join(".ninja_log");
    let log: String = fs::read_to_string(&log_path)
        .unwrap()
        .lines()
        .enumerate()
        .map(|(i, l)| {
            if i == 0 {
                return "# ninja log v5\n".to_owned();
            }
            let mut f: Vec<&str> = l.split('\t').collect();
            if f.len() > 2 {
                f[2] = &sec;
            }
            f.join("\t") + "\n"
        })
        .collect();
    fs::write(&log_path, log).unwrap();
    for p in [out.join("result"), out.join("build.ninja"), log_path] {
        at(&p, eq_t);
    }
    at(&from.join("input"), eq_t + Duration::from_nanos(1));
    assert!(repo.workspace_changes_unlocked(&line).unwrap().values().all(|v| v.is_empty()));
    run(&from, &format!("cp -a . {}", to.display()));
    let mut batch = RestoreBatch::for_workspace(&line);
    let none = None::<fn(&mut RestoreBatch) -> anyhow::Result<crate::MaterializeReport>>;
    let mut r =
        CacheManager::adopt_or_restore(&repo, "fork", "graph", &decl, Some((&to.join("out"), &from)), &to, &mut batch, none)
            .unwrap()
            .unwrap();
    batch.include(&decl, &mut r).unwrap();
    batch.finish(&to, std::slice::from_mut(&mut r)).unwrap();
    assert!(r.preserved, "{:?}", r.diagnostic);
    run(&to, "ninja -C out");
    assert_eq!(run(&to, "cat out/result"), "A");
}

#[test]
fn ninja_v5_nanosecond_log_and_epoch_zero_round_trip() {
    let dir = Cleanup(std::env::temp_dir().join(format!("layr-ninja-v5-ns-{}", rand::random::<u64>())));
    let out = dir.0.join("out");
    fs::create_dir_all(&out).unwrap();
    // Ninja 1.9-1.11 writes v5 logs with nanosecond timestamps; Ninja 1.8 wrote v5 seconds.
    fs::write(out.join(".ninja_log"), "# ninja log v5\n0\t5\t1700000000123456789\tns.o\taaaa\n").unwrap();
    let mut base = Some((i64::MAX, u32::MAX));
    super::bound_by_ninja_log(&out.join(".ninja_log"), &mut base, false, false, &mut std::collections::HashMap::new()).unwrap();
    assert_eq!(base, Some((1_700_000_000, 123_456_789)));
    fs::write(out.join(".ninja_log"), "# ninja log v5\n0\t5\t1700000005\tsec.o\tbbbb\n").unwrap();
    let mut base_sec = Some((i64::MAX, u32::MAX));
    super::bound_by_ninja_log(&out.join(".ninja_log"), &mut base_sec, false, false, &mut std::collections::HashMap::new())
        .unwrap();
    assert_eq!(base_sec, Some((1_700_000_005, 0)));

    // Exact Unix epoch zero (1970-01-01T00:00:00Z) round-trips through ObjectPool cache trees.
    let pool = layr_objects::ObjectPool::open(dir.0.join("objects")).unwrap();
    let src = dir.0.join("epoch-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("zero.o"), b"epoch-zero").unwrap();
    at(&src.join("zero.o"), UNIX_EPOCH);
    let (tree_id, _) = pool.ingest_dir_as_cache_tree(&src).unwrap();
    let dst = dir.0.join("epoch-dst");
    pool.checkout_cache_tree(&tree_id, &dst).unwrap();
    assert_eq!(fs::metadata(dst.join("zero.o")).unwrap().modified().unwrap(), UNIX_EPOCH);
}

#[test]
fn git_install_rejects_empty_registry_bad_toml_and_preserves_dir_mtime() {
    use crate::{CacheOriginMeta, PlatformKey, store::install_git_cache};
    use std::process::Command;
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return eprintln!("skipping: ninja unavailable");
    }
    let run = |dir: &Path, cmd: &str| {
        let out = Command::new("sh").args(["-ec", cmd]).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "{cmd}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let root = Cleanup(std::env::temp_dir().join(format!("layr-ninja-git-hard-{}", rand::random::<u64>())));
    fs::create_dir_all(root.0.join("out/sub")).unwrap();
    fs::write(root.0.join("out/build.ninja"), "rule cp\n  command = cp $in $out\nbuild sub/result: cp ../input\n").unwrap();
    let head = run(
        &root.0,
        "git init -q && echo A >input && git add input && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm A --no-verify && ninja -C out >&2 && mv out saved && git rev-parse HEAD",
    );
    let platform = PlatformKey::current("ninja-1.13.2");
    let old = UNIX_EPOCH + Duration::from_secs(1_700_000_100);
    let ns = old.duration_since(UNIX_EPOCH).unwrap().as_nanos().to_string();
    let log_path = root.0.join("saved/.ninja_log");
    let log: String = fs::read_to_string(&log_path)
        .unwrap()
        .lines()
        .enumerate()
        .map(|(i, l)| {
            let mut f: Vec<&str> = l.split('\t').collect();
            if i > 0 && f.len() > 2 {
                f[2] = &ns;
            }
            f.join("\t") + "\n"
        })
        .collect();
    fs::write(&log_path, log).unwrap();
    for p in ["saved/build.ninja", "saved/.ninja_log", "saved/sub/result", "saved/sub", "saved"] {
        at(&root.0.join(p), old);
    }
    let mut m = CacheOriginMeta::verified(&head, "ninja", &platform, Path::new("out"));
    m.baseline_mtime = 1_700_000_100;
    m.save(&root.0.join("saved")).unwrap();
    let decl = layr_core::CacheDecl { path: "out".into(), adapter: "ninja".into(), history: None, limit_gb: None };

    // 1. Malformed layr.toml fails closed rather than dropping sibling protection.
    fs::write(root.0.join("layr.toml"), "[caches.bad\nnot valid toml").unwrap();
    assert!(install_git_cache(&root.0.join("saved"), &root.0, &decl, &platform, 1_700_000_100, &head, &head).is_err());
    fs::remove_file(root.0.join("layr.toml")).unwrap();

    // 2. Valid install succeeds and preserves restored directory mtimes even after meta.save.
    assert_eq!(install_git_cache(&root.0.join("saved"), &root.0, &decl, &platform, 1_700_000_100, &head, &head).unwrap(), None);
    assert_eq!(fs::metadata(root.0.join("out")).unwrap().modified().unwrap(), old);
    assert_eq!(fs::metadata(root.0.join("out/sub")).unwrap().modified().unwrap(), old);
}

#[test]
fn git_depth3_sibling_assume_unchanged_legacy_log_and_stamp_overflow() {
    use crate::{CacheOriginMeta, PlatformKey, store::install_git_cache};
    use std::process::Command;
    if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return;
    }
    let run = |cwd: &Path, script: &str| {
        let out = Command::new("sh").current_dir(cwd).args(["-c", script]).output().unwrap();
        assert!(out.status.success(), "{script}\n{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    // 1. Legacy whole-second `.ninja_log`: unambiguous single-output log is accepted and upgrades
    //    its own mtime so a subsequent strict save succeeds; two outputs sharing a whole second
    //    with distinct sub-second times (collapsed ordering) are rejected.
    let dir = Cleanup(std::env::temp_dir().join(format!("layr-ninja-r1-{}", rand::random::<u64>())));
    fs::create_dir_all(&dir.0).unwrap();
    let log = dir.0.join(".ninja_log");
    fs::write(&log, "# ninja log v7\n0\t5\t1700000100123456789\tapp\taaaa\n").unwrap();
    at(&log, UNIX_EPOCH + Duration::from_secs(1_700_000_100));
    let mut b_strict = None;
    assert!(super::bound_by_ninja_log(&log, &mut b_strict, false, false, &mut std::collections::HashMap::new()).is_err());
    let mut b_legacy = None;
    super::bound_by_ninja_log(&log, &mut b_legacy, true, true, &mut std::collections::HashMap::new()).unwrap();
    assert_eq!(b_legacy, Some((1_700_000_100, 0)));
    let mut b_after_upgrade = None;
    super::bound_by_ninja_log(&log, &mut b_after_upgrade, false, false, &mut std::collections::HashMap::new()).unwrap();
    assert_eq!(b_after_upgrade, Some((1_700_000_100, 123_456_789)));

    let ambig = dir.0.join(".ninja_log_ambig");
    fs::write(&ambig, "# ninja log v7\n0\t5\t1700000100055000000\tapp\taaaa\n0\t5\t1700000100077000000\tgen\tbbbb\n").unwrap();
    at(&ambig, UNIX_EPOCH + Duration::from_secs(1_700_000_100));
    assert!(
        super::bound_by_ninja_log(&ambig, &mut None, true, true, &mut std::collections::HashMap::new()).is_err(),
        "two outputs sharing a truncated second with distinct ns must be rejected"
    );

    // Cross-log ambiguity: parent and nested `.ninja_log` each have one output, sharing a
    // truncated second with distinct nanoseconds -> rejected across the tree.
    let split = dir.0.join("split-graph");
    fs::create_dir_all(split.join("sub")).unwrap();
    fs::write(split.join("build.ninja"), "rule cp\n  command = cp $in $out\nbuild app: cp sub/gen\n").unwrap();
    fs::write(split.join("sub/build.ninja"), "rule cp\n  command = cp $in $out\nbuild gen: cp ../../input\n").unwrap();
    fs::write(split.join(".ninja_log"), "# ninja log v7\n0\t5\t1700000100055000000\tapp\taaaa\n").unwrap();
    fs::write(split.join("sub/.ninja_log"), "# ninja log v7\n0\t5\t1700000100077000000\tgen\tbbbb\n").unwrap();
    at(&split.join(".ninja_log"), UNIX_EPOCH + Duration::from_secs(1_700_000_100));
    at(&split.join("sub/.ninja_log"), UNIX_EPOCH + Duration::from_secs(1_700_000_100));
    let split_ctx = RelocateContext {
        cache_dir: split.clone(),
        cache_rel_path: "out".into(),
        old_root: None,
        new_root: dir.0.clone(),
        baseline_mtime: 1_700_000_100,
        origin: Some(CacheOriginMeta { version: 0, ..Default::default() }),
    };
    assert!(NinjaAdapter.relocate(&split_ctx).is_err(), "cross-log same-second distinct-ns legacy graph must be rejected");

    // 2. Invalid obligation timestamp `[9223372036854775807, 1000000000]` rejected cleanly without panic.
    let bad_dir = dir.0.join("bad-stamp");
    fs::create_dir_all(&bad_dir).unwrap();
    fs::write(
        bad_dir.join(crate::CACHE_META_FILE),
        r#"{"adapter":"ninja","baseline_mtime":1700000100,"version":3,"obligations":{"a":[9223372036854775807,1000000000]}}"#,
    )
    .unwrap();
    assert!(CacheOriginMeta::load(&bad_dir).is_err());

    // 3. Depth-3 untracked Git sibling (`out/linux/one`) protects `input` from being lowered by `out/two`,
    //    and `--assume-unchanged` hidden edits are never lowered.
    let root = dir.0.join("repo");
    fs::create_dir_all(root.join("out/linux/one")).unwrap();
    fs::create_dir_all(root.join("out/two")).unwrap();
    fs::write(root.join("out/linux/one/build.ninja"), "rule cp\n  command = cp $in $out\nbuild app: cp ../../../input\n")
        .unwrap();
    fs::write(root.join("out/two/build.ninja"), "rule cp\n  command = cp $in $out\nbuild app: cp ../../input\n").unwrap();
    let c_a = run(
        &root,
        "git init -q && echo A >input && git add input && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm A --no-verify && ninja -C out/linux/one >&2 && mv out/linux/one saved1 && git rev-parse HEAD",
    );
    let c_b = run(
        &root,
        "echo B >input && git add input && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm B --no-verify && ninja -C out/two >&2 && mv out/two saved2 && git rev-parse HEAD",
    );
    let platform = PlatformKey::current("ninja-1.13.2");
    let stamp_dir = |d: &Path, commit: &str, path: &str, secs: u64| {
        let t = UNIX_EPOCH + Duration::from_secs(secs);
        let ns = t.duration_since(UNIX_EPOCH).unwrap().as_nanos().to_string();
        let lp = d.join(".ninja_log");
        let txt: String = fs::read_to_string(&lp)
            .unwrap()
            .lines()
            .enumerate()
            .map(|(i, l)| {
                let mut f: Vec<&str> = l.split('\t').collect();
                if i > 0 && f.len() > 2 {
                    f[2] = &ns;
                }
                f.join("\t") + "\n"
            })
            .collect();
        fs::write(&lp, txt).unwrap();
        for p in ["build.ninja", ".ninja_log", "app"] {
            at(&d.join(p), t);
        }
        at(d, t);
        let mut m = CacheOriginMeta::verified(commit, "ninja", &platform, Path::new(path));
        m.baseline_mtime = secs as i64;
        m.save(d).unwrap();
    };
    stamp_dir(&root.join("saved1"), &c_a, "out/linux/one", 1_700_000_200);
    stamp_dir(&root.join("saved2"), &c_b, "out/two", 1_700_000_100);
    let d1 = layr_core::CacheDecl { path: "out/linux/one".into(), adapter: "ninja".into(), history: None, limit_gb: None };
    let d2 = layr_core::CacheDecl { path: "out/two".into(), adapter: "ninja".into(), history: None, limit_gb: None };
    assert_eq!(install_git_cache(&root.join("saved1"), &root, &d1, &platform, 1_700_000_200, &c_a, &c_b).unwrap(), None);
    let raised = fs::metadata(root.join("input")).unwrap().modified().unwrap();
    assert!(raised > UNIX_EPOCH + Duration::from_secs(1_700_000_200));
    assert_eq!(install_git_cache(&root.join("saved2"), &root, &d2, &platform, 1_700_000_100, &c_b, &c_b).unwrap(), None);
    assert!(
        fs::metadata(root.join("input")).unwrap().modified().unwrap() > UNIX_EPOCH + Duration::from_secs(1_700_000_200),
        "depth-3 untracked sibling must block lowering input below its outputs"
    );

    // 4. Partly tracked sibling directory (`out/linux/one/.gitkeep` tracked in Git) still discovers
    //    the direct sidecar file emitted by `git ls-files --others --directory` and blocks lowering.
    fs::write(root.join("out/linux/one/.gitkeep"), "").unwrap();
    let c_c = run(
        &root,
        "git add -f out/linux/one/.gitkeep && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm C --no-verify && git rev-parse HEAD",
    );
    fs::create_dir_all(root.join("out/two")).unwrap();
    fs::write(root.join("out/two/build.ninja"), "rule cp\n  command = cp $in $out\nbuild app: cp ../../input\n").unwrap();
    run(&root, "ninja -C out/two >&2 && mv out/two saved2b");
    stamp_dir(&root.join("saved2b"), &c_c, "out/two", 1_700_000_100);
    assert_eq!(install_git_cache(&root.join("saved2b"), &root, &d2, &platform, 1_700_000_100, &c_c, &c_c).unwrap(), None);
    assert!(
        fs::metadata(root.join("input")).unwrap().modified().unwrap() > UNIX_EPOCH + Duration::from_secs(1_700_000_200),
        "direct sidecar in partly-tracked sibling dir must block lowering"
    );

    // 5. `--assume-unchanged` local file edit and retargeted symlink are never lowered below outputs.
    fs::remove_dir_all(root.join("out")).unwrap();
    fs::create_dir_all(root.join("out/two")).unwrap();
    fs::write(
        root.join("out/two/build.ninja"),
        "rule cat2\n  command = cat $in > $out\nbuild app: cat2 ../../input ../../selected\n",
    )
    .unwrap();
    fs::write(root.join("other"), "OTHER\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("input", root.join("selected")).unwrap();
    let c_d = run(
        &root,
        "git add other selected && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm D --no-verify && ninja -C out/two >&2 && mv out/two saved3 && git rev-parse HEAD",
    );
    stamp_dir(&root.join("saved3"), &c_d, "out/two", 1_700_000_100);
    run(&root, "git update-index --assume-unchanged input selected && echo HIDDEN >input");
    #[cfg(unix)]
    {
        fs::remove_file(root.join("selected")).unwrap();
        std::os::unix::fs::symlink("other", root.join("selected")).unwrap();
    }
    let hidden_mtime = fs::metadata(root.join("input")).unwrap().modified().unwrap();
    assert_eq!(install_git_cache(&root.join("saved3"), &root, &d2, &platform, 1_700_000_100, &c_d, &c_d).unwrap(), None);
    let after = fs::metadata(root.join("input")).unwrap().modified().unwrap();
    assert!(
        after >= hidden_mtime && after > UNIX_EPOCH + Duration::from_secs(1_700_000_100),
        "hidden --assume-unchanged edit must not be lowered: {after:?} vs {hidden_mtime:?}"
    );
    #[cfg(unix)]
    assert!(
        fs::metadata(root.join("other")).unwrap().modified().unwrap() > UNIX_EPOCH + Duration::from_secs(1_700_000_100),
        "target of hidden --assume-unchanged retargeted symlink must stay newer than cached outputs"
    );

    // 6. Manual Git save with an `--assume-unchanged` edit records an obligation (never publishes
    //    clean under unprefixed toolchain for HEAD).
    let home = dir.0.join("layr-home");
    let repo = layr_core::Repo::init(&home, "git-assume").unwrap();
    let out_dir = root.join("out/two");
    let save_out = crate::CacheManager::save_declared(
        &repo,
        &root,
        &out_dir,
        false,
        &c_d,
        "two",
        &d2,
        &platform,
        &mut crate::InstallChecks::default(),
    )
    .unwrap();
    let crate::SaveOutcome::Published(rec) = save_out else {
        panic!("expected published v3 entry, got {save_out:?}");
    };
    assert!(
        rec.toolchain.starts_with("v3/"),
        "hidden --assume-unchanged edit must publish with obligations under v3/: {}",
        rec.toolchain
    );
    let saved_meta = CacheOriginMeta::load(&out_dir).unwrap().unwrap();
    let owed = saved_meta.obligations.unwrap();
    assert_eq!(owed.get("input"), Some(&(0, 0)), "hidden edit must be recorded as obligation: {owed:?}");
    #[cfg(unix)]
    assert_eq!(owed.get("selected"), Some(&(0, 0)), "hidden retargeted symlink must be recorded as obligation: {owed:?}");
}

#[test]
fn is_foreign_abs_path_handles_windows_paths_and_sibling_prefixes() {
    use super::log::is_foreign_abs_path;
    assert!(is_foreign_abs_path(r"C:\Users\other\proj\a.h", None, r"C:\work\repo"));
    assert!(is_foreign_abs_path(r"\\server\share\a.h", None, r"C:\work\repo"));
    assert!(!is_foreign_abs_path(r"C:\Windows\System32\kernel32.h", None, r"C:\work\repo"));
    assert!(!is_foreign_abs_path(r"C:\work\repo\src\a.h", None, r"C:\work\repo"));
    assert!(is_foreign_abs_path(r"C:\work\repo-other\src\a.h", None, r"C:\work\repo"));
    assert!(is_foreign_abs_path("/repo/lines/main-other/a.h", None, "/repo/lines/main"));
    assert!(!is_foreign_abs_path("/repo/lines/main/a.h", None, "/repo/lines/main"));
}
