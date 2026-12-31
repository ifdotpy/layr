//! A save publishes a graph only with evidence that it was built at HEAD from every changed input.
// # ci: macos overlayfs
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use crate::support::{Host, layr_bin, sandbox_for};
use layr_testkit::{Backend, Sandbox};

struct Project {
    sb: Sandbox,
    repo: layr_core::Repo,
    main: PathBuf,
    _host: Option<Host>,
}

impl Project {
    /// A project on `backend` whose Ninja graph `graph` in `out` copies `input` to `out/result`.
    fn ninja(label: &str, backend: Backend) -> Option<Self> {
        if !Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success()) {
            eprintln!("skipping: ninja unavailable");
            return None;
        }
        let p = Self::new(label, backend, "[caches.graph]\npath = \"out\"\nadapter = \"gn\"\n");
        fs::write(p.main.join("input"), "A").unwrap();
        Some(p)
    }

    fn new(label: &str, backend: Backend, config: &str) -> Self {
        let sb = sandbox_for(label, backend);
        sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
        let _host = Host::for_backend(&sb, backend);
        let repo = layr_core::Repo::open(sb.home(), "demo").unwrap();
        let main = sb.home().join("projects/demo/lines/main");
        fs::write(main.join("layr.toml"), config).unwrap();
        Self { sb, repo, main, _host }
    }

    /// A Ninja project whose `build` check copies `input` (relative to the line) to `out/result`.
    fn checked(label: &str, backend: Backend, input: &str) -> Option<Self> {
        let p = Self::ninja(label, backend)?;
        fs::write(
            p.main.join("layr.toml"),
            format!(
                "[caches.graph]\npath = \"out\"\nadapter = \"gn\"\n[checks.build]\n\
            command = '''{}'''\n",
                ninja_build(input)
            ),
        )
        .unwrap();
        Some(p)
    }

    fn line(&self, name: &str) -> PathBuf {
        self.main.with_file_name(name)
    }

    fn head(&self) -> String {
        self.repo.get_line("main").unwrap().unwrap().layer_heads["main"].clone()
    }

    /// `run --json` with `args`, and the reasons of its skipped saves.
    fn run(&self, args: &[&str]) -> (serde_json::Value, Vec<String>) {
        let run: serde_json::Value = serde_json::from_str(&self.ok(&[&["--json", "run"][..], args].concat())).unwrap();
        let reasons =
            run["skipped_caches"].as_array().into_iter().flatten().map(|s| s["reason"].as_str().unwrap().to_owned()).collect();
        (run, reasons)
    }

    fn layr(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.sb.layr(layr_bin(), Some(cwd), args).run().unwrap();
        assert!(out.success, "{args:?}: {}\n{}", out.stdout, out.stderr);
        out.stdout
    }

    fn ok(&self, args: &[&str]) -> String {
        self.layr(&self.main, args)
    }

    /// Build `out` in `line` from an empty directory Layr recorded at HEAD.
    fn build(&self, line: &Path) {
        let out = line.join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("build.ninja"), "rule copy\n  command = cp $in $out\nbuild result: copy ../input\n").unwrap();
        let ninja = Command::new("ninja").arg("-C").arg(&out).output().unwrap();
        assert!(ninja.status.success(), "{ninja:?}");
    }

    /// The fork's report for the graph and its `result`.
    fn fork(&self, name: &str, extra: &[&str]) -> (String, Option<String>) {
        let report = self.ok(&[&["fork", name, "--mount", "graph", "--json"][..], extra].concat());
        let json: serde_json::Value = serde_json::from_str(&report).unwrap();
        (json["caches"]["graph"].as_str().unwrap().to_owned(), fs::read_to_string(self.line(name).join("out/result")).ok())
    }

    /// `result` after Ninja brought the graph of `name` up to date.
    fn rebuilt(&self, name: &str) -> String {
        let ninja = Command::new("ninja").arg("-C").arg(self.line(name).join("out")).output().unwrap();
        assert!(ninja.status.success(), "{ninja:?}");
        fs::read_to_string(self.line(name).join("out/result")).unwrap()
    }

    fn rows(&self) -> i64 {
        self.repo.db.read(|c| Ok(c.query_row("SELECT count(*) FROM cache_entries", [], |r| r.get(0))?)).unwrap()
    }
}

/// A shell command that builds `out/result` with Ninja from `input`, relative to the line.
fn ninja_build(input: &str) -> String {
    format!(
        r"mkdir -p out && printf 'rule copy\n  command = cp $in $out\nbuild result: copy ../{input}\n' >out/build.ninja && ninja -C out"
    )
}

/// Legacy 2.15.x rows (unprefixed toolchain, `version == 0`) remain warm by default for
/// zero-breaking upgrades, and are rejected when `LAYR_CACHE_LEGACY_ROWS=0` is set.
fn legacy_rows_are_warm_by_default_and_rejected_when_strict(backend: Backend) {
    let Some(p) = Project::ninja("legacy-evidence", backend) else { return };
    p.ok(&["snap", "-m", "A"]);
    let a = p.repo.get_line("main").unwrap().unwrap().layer_heads["main"].clone();
    p.build(&p.main);
    let out = p.main.join("out");
    let legacy = serde_json::json!({ "origin_root": null, "adapter": "gn", "baseline_mtime": 1, "source_commit": a });
    fs::write(out.join(layr_cache::CACHE_META_FILE), legacy.to_string()).unwrap();
    let (tree, bytes) = p.repo.pool.ingest_dir_as_cache_tree(&out).unwrap();
    let platform = layr_cache::PlatformKey::for_workspace("gn", &p.main);
    let now = layr_core::now_unix();
    layr_cache::CacheManager::record_entry(
        &p.repo,
        &layr_cache::CacheEntryRecord {
            commit_oid: a.clone(),
            cache_name: "graph".into(),
            os: platform.os,
            arch: platform.arch,
            toolchain: platform.toolchain,
            format: layr_core::db::CACHE_FORMAT_TREE.into(),
            tree_id: tree,
            baseline_mtime: 1,
            bytes,
            created_at: now,
            last_used_at: now,
        },
    )
    .unwrap();
    fs::write(p.main.join("input"), "B").unwrap();
    p.ok(&["snap", "-m", "B"]);

    // Default mode: legacy 2.15.x row restores warm as ancestor and rebuilds B cleanly.
    let (outcome, result) = p.fork("warm", &[]);
    assert!(outcome.starts_with("ancestor"), "{outcome}");
    assert_eq!(result.as_deref(), Some("A"));
    assert_eq!(p.rebuilt("warm"), "B");

    // Strict opt-out (`LAYR_CACHE_LEGACY_ROWS=0`): legacy row is rejected.
    let strict =
        p.sb.layr(layr_bin(), Some(&p.main), ["fork", "strict", "--mount", "graph", "--json"])
            .env("LAYR_CACHE_LEGACY_ROWS", "0")
            .run()
            .unwrap();
    assert!(strict.success, "{}\n{}", strict.stdout, strict.stderr);
    let json: serde_json::Value = serde_json::from_str(&strict.stdout).unwrap();
    assert!(json["caches"]["graph"].as_str().unwrap().contains("row_mismatch"), "{json}");
}
layr_testkit::backends!(legacy_evidence, [plain, btrfs, fuse], legacy_rows_are_warm_by_default_and_rejected_when_strict);

/// A live copy relocated into another line was not rebuilt there. It keeps the revision it was
/// built for and carries the inputs changed since on every filesystem (including FUSE/overlayfs),
/// so the recipient publishes it for its own HEAD with obligations and a fork rebuilds B.
fn a_live_copy_keeps_its_donor_revision(backend: Backend) {
    let Some(p) = Project::checked("live-donor", backend, "input") else { return };
    p.ok(&["snap", "-m", "A"]);
    let a = p.repo.get_line("main").unwrap().unwrap().layer_heads["main"].clone();
    p.ok(&["run", "--check", "build", "--save-caches"]);
    assert_eq!(p.rows(), 1);
    p.ok(&["cache", "warm", "graph"]);
    fs::write(p.main.join("input"), "B").unwrap();
    p.ok(&["snap", "-m", "B"]);
    p.fork("old", &["--from-line", "main"]);
    let live = p.line("old").join("out");
    assert_eq!(fs::read_to_string(live.join("result")).unwrap(), "A");
    let meta = layr_cache::CacheOriginMeta::load(&live).unwrap().unwrap();
    assert_eq!(meta.source_commit.as_deref(), Some(a.as_str()));
    let save: serde_json::Value = serde_json::from_str(&p.layr(&p.line("old"), &["--json", "cache", "save", "graph"])).unwrap();
    assert!(save["skipped"].as_array().unwrap().is_empty(), "{save}");
    assert_eq!(save["saved"].as_array().unwrap().len(), 1, "{save}");
    assert_eq!(p.rows(), 2);
    let (outcome, result) = p.fork("next", &[]);
    assert!(outcome.starts_with("exact"), "{outcome}");
    assert_eq!(result.as_deref(), Some("A"));
    assert_eq!(p.rebuilt("next"), "B");
}
layr_testkit::backends!(live_donor, [plain, btrfs, overlayfs, fuse, apfs], a_live_copy_keeps_its_donor_revision);

/// A live copy carries what its donor wrote after its restore on every filesystem. A graph rebuilt
/// from an edit that was reverted, then relocated into a line at the same revision, carries that
/// obligation so both the recipient and any downstream fork rebuild cleanly.
fn a_live_copy_carries_its_donors_edits(backend: Backend) {
    let Some(p) = Project::checked("dirty-donor", backend, "input") else { return };
    p.ok(&["snap", "-m", "A"]);
    let (run, skipped) = p.run(&["--check", "build", "--save-caches"]);
    assert!(skipped.is_empty() && p.rows() == 1, "{run}");
    p.ok(&["cache", "warm", "graph"]);
    fs::write(p.main.join("input"), "Z").unwrap();
    let ninja = Command::new("ninja").arg("-C").arg(p.main.join("out")).output().unwrap();
    assert!(ninja.status.success(), "{ninja:?}");
    std::thread::sleep(Duration::from_millis(20));
    fs::write(p.main.join("input"), "A").unwrap();
    p.fork("copy", &["--from-line", "main"]);
    let copy = p.line("copy");
    assert_eq!(fs::read_to_string(copy.join("input")).unwrap(), "A");
    assert_eq!(fs::read_to_string(copy.join("out/result")).unwrap(), "Z");
    let obligations = layr_cache::CacheOriginMeta::load(&copy.join("out")).unwrap().unwrap().obligations;
    assert_eq!(obligations.as_ref().map(|o| o.contains_key("input")), Some(true));
    let save: serde_json::Value = serde_json::from_str(&p.layr(&copy, &["--json", "cache", "save", "graph"])).unwrap();
    assert!(save["skipped"].as_array().unwrap().is_empty(), "{save}");
    assert_eq!(p.rows(), 1);
    let (_, result) = p.fork("next", &[]);
    assert_eq!(result.as_deref(), Some("Z"));
    assert_eq!(p.rebuilt("next"), "A");
    assert_eq!(p.rebuilt("copy"), "A");
}
layr_testkit::backends!(dirty_donor, [plain, btrfs, overlayfs, fuse, apfs], a_live_copy_carries_its_donors_edits);

/// A mounted FUSE3 line saves and forks manual builds cleanly without requiring durable ctime.
fn live_fuse_manual_save_and_fork_work_without_durable_ctime(backend: Backend) {
    let Some(p) = Project::ninja("fuse-donor", backend) else { return };
    p.ok(&["snap", "-m", "A"]);
    let (outcome, result) = p.fork("live", &[]);
    assert!(outcome.starts_with("cold"), "{outcome}");
    assert_eq!(result, None);
    let live = p.line("live");
    p.build(&live);
    assert_eq!(fs::read_to_string(live.join("out/result")).unwrap(), "A");
    let save: serde_json::Value = serde_json::from_str(&p.layr(&live, &["--json", "cache", "save", "graph"])).unwrap();
    assert!(save["skipped"].as_array().unwrap().is_empty(), "{save}");
    assert_eq!(save["saved"].as_array().unwrap().len(), 1, "{save}");
    let (child_outcome, child_result) = p.fork("child", &["--from-line", "live"]);
    assert!(child_outcome.starts_with("preserved") || child_outcome.starts_with("exact"), "{child_outcome}");
    assert_eq!(child_result.as_deref(), Some("A"));
}
layr_testkit::backends!(fuse_donor, [fuse], live_fuse_manual_save_and_fork_work_without_durable_ctime);

/// A link that cannot be followed while a restore relocates the graph cannot let an older
/// graph pass as built at HEAD.
fn an_unreadable_link_does_not_make_a_restored_graph_exact(backend: Backend) {
    let Some(p) = Project::ninja("loop-link", backend) else { return };
    fs::write(
        p.main.join("layr.toml"),
        "[caches.graph]\npath = \"out\"\nadapter = \"gn\"\n[checks.unrelated]\ncommand = \"test -f input\"\n",
    )
    .unwrap();
    p.ok(&["snap", "-m", "A"]);
    let (run, skipped) = p.run(&["--save-caches", "--", "sh", "-c", &format!("{} && ln -s loop out/loop", ninja_build("input"))]);
    assert!(skipped.is_empty() && p.rows() == 1, "{run}");
    fs::write(p.main.join("input"), "B").unwrap();
    p.ok(&["snap", "-m", "B"]);
    let (run, skipped) = p.run(&["--check", "unrelated", "--save-caches"]);
    assert!(run.to_string().contains("relocation_failed"), "{run}");
    // The restore degraded to an empty graph, which would publish the outputs it replaced as missing.
    assert_eq!(skipped, ["unknown"], "{run}");
    assert_eq!(p.rows(), 1);
    let (outcome, result) = p.fork("next", &[]);
    assert!(outcome.starts_with("cold"), "{outcome}");
    assert_eq!(result, None, "{outcome}");
}
layr_testkit::backends!(loop_link, [plain, btrfs, overlayfs, fuse], an_unreadable_link_does_not_make_a_restored_graph_exact);

/// A restore treats an existing empty graph directory on a read-only mount like a missing one.
/// It records nothing there and reports the path as not writable.
#[test]
fn an_existing_empty_graph_on_a_read_only_mount_is_read_only() {
    let Some(p) = Project::ninja("read-only-empty", Backend::Plain) else { return };
    let ns = ["-U", "-m", "--map-current-user", "--keep-caps"];
    if !Command::new("unshare")
        .args(ns)
        .args(["mount", "--bind"])
        .args([&p.main, &p.main])
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("skipping: no unprivileged mount namespace");
        return;
    }
    p.ok(&["snap", "-m", "A"]);
    fs::create_dir(p.main.join("out")).unwrap();
    let main = p.main.display();
    let script = format!(
        "mount --bind {main} {main} && mount -o remount,ro,bind {main} && cd {main} && exec \"$0\" --home \"$1\" cache warm graph"
    );
    let args = ns.iter().map(Into::into).chain(["sh".into(), "-c".into(), script.into(), layr_bin().into(), p.sb.home().into()]);
    let out =
        p.sb.cmd("unshare", None, args.collect::<Vec<std::ffi::OsString>>()).env("LAYR_ROOT", p.sb.layr_root()).run().unwrap();
    assert!(out.success && out.stdout.contains("read_only: cache path is not writable"), "{}\n{}", out.stdout, out.stderr);
    assert_eq!(fs::read_dir(p.main.join("out")).unwrap().count(), 0);
}

/// A cold manual build publishes cleanly on every filesystem (including overlayfs) without
/// needing a prior empty seed.
fn an_empty_save_seeds_a_manual_build(backend: Backend) {
    let Some(p) = Project::ninja("empty-seed", backend) else { return };
    p.ok(&["snap", "-m", "A"]);
    p.build(&p.main);
    assert_eq!(p.save(&p.main, "graph"), None);
    let (outcome, result) = p.fork("next", &[]);
    assert!(outcome.starts_with("exact"), "{outcome}");
    assert_eq!(result.as_deref(), Some("A"));
}
layr_testkit::backends!(empty_seed, [plain, btrfs, overlayfs], an_empty_save_seeds_a_manual_build);

/// A source rewritten for a build and put back with its old bytes and time (`touch -r`) is still
/// captured via `ctime`, so a fork rebuilds from it cleanly.
fn a_put_back_input_is_written(backend: Backend) {
    let Some(p) = Project::ninja("put-back", backend) else { return };
    p.ok(&["snap", "-m", "A"]);
    p.ok(&["cache", "warm", "graph"]);
    p.build(&p.main);
    let put_back = Command::new("sh")
        .current_dir(&p.main)
        .args(["-c", "cp -p input ref && echo Z >input && ninja -C out && cat ref >input && touch -r ref input && rm ref"])
        .output()
        .unwrap();
    assert!(put_back.status.success(), "{put_back:?}");
    assert_eq!(fs::read_to_string(p.main.join("out/result")).unwrap(), "Z\n");
    let save: serde_json::Value = serde_json::from_str(&p.ok(&["--json", "cache", "save", "graph"])).unwrap();
    assert!(save["skipped"].as_array().unwrap().is_empty(), "{save}");
    assert_eq!(p.rows(), 1);
    let (outcome, result) = p.fork("next", &[]);
    assert!(outcome.starts_with("exact") && result.as_deref() == Some("Z\n"), "{outcome}");
    assert_eq!(p.rebuilt("next"), "A");
}
layr_testkit::backends!(put_back, [plain, btrfs, overlayfs], a_put_back_input_is_written);

/// A command that moves a source directory away, builds from a replacement, and moves it back
/// leaves every original file's mtime unchanged, but `src`'s `ctime` advances so every tracked
/// input beneath `src` is recorded as an obligation and rebuilt on fork — even when the cache
/// itself lives inside `src` (`src/out`). A symlink naming a file the build writes (`config ->
/// generated`) stays clean.
fn a_directory_moved_and_put_back_is_written(backend: Backend) {
    let Some(p) = Project::checked("moved-dir", backend, "src/input") else { return };
    fs::create_dir(p.main.join("src")).unwrap();
    fs::write(p.main.join("src/input"), "A").unwrap();
    std::os::unix::fs::symlink("generated", p.main.join("config")).unwrap();
    p.ok(&["snap", "-m", "A"]);
    let (run, skipped) =
        p.run(&["--save-caches", "--", "sh", "-c", &format!("{} && echo new >generated", ninja_build("src/input"))]);
    assert!(skipped.is_empty() && p.rows() == 1, "{run}");
    let dance = "mv src ref && mkdir src && echo Z >src/input && ninja -C out && rm -r src && mv ref src";
    let (run, skipped) = p.run(&["--save-caches", "--", "sh", "-c", dance]);
    assert!(skipped.is_empty(), "{run}");
    let (outcome, result) = p.fork("next", &[]);
    assert_eq!(result.as_deref(), Some("Z\n"), "{outcome}");
    assert_eq!(p.rebuilt("next"), "A");

    // Nested layout: cache `src/out` inside swapped `src` also taints `src/input`.
    let p2 = Project::new("moved-nested", backend, "[caches.graph]\npath = \"src/out\"\nadapter = \"ninja\"\n");
    fs::create_dir(p2.main.join("src")).unwrap();
    fs::write(p2.main.join("src/input"), "A").unwrap();
    p2.ok(&["snap", "-m", "A"]);
    let nested = "mv src ref && mkdir -p src/out && echo Z >src/input && printf 'rule copy\\n  command = cp $in $out\\nbuild result: copy ../input\\n' >src/out/build.ninja && ninja -C src/out && sleep .04 && mv src tmp && mv ref src && rm -rf src/out && mv tmp/out src/ && rm -r tmp";
    let (run2, skipped2) = p2.run(&["--save-caches", "--", "sh", "-c", nested]);
    assert!(skipped2.is_empty(), "{run2}");
    p2.ok(&["fork", "next2", "--mount", "graph"]);
    assert_eq!(fs::read_to_string(p2.line("next2").join("src/out/result")).unwrap(), "Z\n");
    let built = Command::new("ninja").arg("-C").arg(p2.line("next2").join("src/out")).output().unwrap();
    assert!(built.status.success(), "{built:?}");
    assert_eq!(fs::read_to_string(p2.line("next2").join("src/out/result")).unwrap(), "A");
}
layr_testkit::backends!(moved_dir, [plain, btrfs, fuse], a_directory_moved_and_put_back_is_written);

/// Saving an unchanged restored tree twice preserves `settled_at` so lowered sources stay clean
/// and the next warm restore needs zero Ninja rebuilds; conversely, warming a sibling graph never
/// advances another graph's `settled_at` to hide a prior timestamp-preserving (`cp -p`/`touch -r`) edit.
fn repeated_save_of_unchanged_restored_tree_stays_warm(backend: Backend) {
    let Some(p) = Project::ninja("resave-warm", backend) else { return };
    p.ok(&["snap", "-m", "A"]);
    p.ok(&["cache", "warm", "graph"]);
    p.build(&p.main);
    p.ok(&["cache", "save", "graph"]);
    p.ok(&["fork", "f1", "--mount", "graph"]);
    // Save twice without changing anything in f1: both must publish cleanly.
    for _ in 0..2 {
        let j: serde_json::Value = serde_json::from_str(&p.layr(&p.line("f1"), &["--json", "cache", "save", "graph"])).unwrap();
        assert!(j["skipped"].as_array().unwrap().is_empty() && j["saved"].as_array().unwrap().len() == 1, "{j}");
    }
    p.ok(&["fork", "f2", "--mount", "graph"]);
    let dry = Command::new("ninja").args(["-C"]).arg(p.line("f2").join("out")).arg("-n").output().unwrap();
    assert!(
        dry.status.success() && String::from_utf8_lossy(&dry.stdout).contains("no work to do"),
        "expected warm no-op after repeated save: stdout={} stderr={}",
        String::from_utf8_lossy(&dry.stdout),
        String::from_utf8_lossy(&dry.stderr)
    );

    // Two-graph sibling warm must never erase put-back ctime evidence for the other graph.
    let cfg = "[caches.one]\npath = \"one\"\nadapter = \"gn\"\n[caches.two]\npath = \"two\"\nadapter = \"gn\"\n";
    let p2 = Project::new("sibling-putback", backend, cfg);
    fs::write(p2.main.join("input"), "A\n").unwrap();
    p2.ok(&["snap", "-m", "A"]);
    p2.ok(&["cache", "warm", "one"]);
    p2.ok(&["cache", "warm", "two"]);
    let mk = |d: &Path| {
        fs::create_dir_all(d).unwrap();
        fs::write(d.join("build.ninja"), "rule cp\n  command = cp $in $out\nbuild result: cp ../input\n").unwrap();
        assert!(Command::new("ninja").arg("-C").arg(d).output().unwrap().status.success());
    };
    mk(&p2.main.join("one"));
    mk(&p2.main.join("two"));
    p2.ok(&["cache", "save", "one"]);
    p2.ok(&["cache", "save", "two"]);
    let put = Command::new("sh")
        .current_dir(&p2.main)
        .args([
            "-c",
            "cp -p input ref && echo Z >input && ninja -C one && sleep .04 && cat ref >input && touch -r ref input && rm ref",
        ])
        .output()
        .unwrap();
    assert!(put.status.success(), "{put:?}");
    p2.ok(&["cache", "warm", "two"]);
    p2.ok(&["cache", "save", "one"]);
    p2.ok(&["fork", "next", "--mount", "one"]);
    assert_eq!(fs::read_to_string(p2.line("next").join("one/result")).unwrap(), "Z\n");
    assert!(Command::new("ninja").arg("-C").arg(p2.line("next").join("one")).output().unwrap().status.success());
    assert_eq!(
        fs::read_to_string(p2.line("next").join("one/result")).unwrap(),
        "A\n",
        "warming sibling `two` must not hide put-back edit on `one`"
    );
}
layr_testkit::backends!(resave_warm, [plain, btrfs, fuse], repeated_save_of_unchanged_restored_tree_stays_warm);

/// Outputs are published under the toolchain they were selected for. A compiler replaced while
/// the command runs makes them answer for neither.
fn a_toolchain_swapped_during_a_run_is_not_published(backend: Backend) {
    let Some(p) = Project::checked("swapped-tool", backend, "input") else { return };
    let clang = p.sb.shim_version_tool("clang++", "clang version 18.1.0 (A)").unwrap();
    p.ok(&["snap", "-m", "A"]);
    let swap = format!("printf '#!/bin/sh\\necho clang version 18.1.0 B\\n' >{}", clang.display());
    let (run, skipped) = p.run(&["--save-caches", "--", "sh", "-c", &format!("{} && {swap}", ninja_build("input"))]);
    assert_eq!(skipped, ["changed"], "{run}");
    assert_eq!(p.rows(), 0);
    // A run under one toolchain publishes.
    let (run, skipped) = p.run(&["--check", "build", "--save-caches"]);
    assert!(skipped.is_empty() && p.rows() == 1, "{run}");
}
layr_testkit::backends!(swapped_tool, [plain, btrfs, fuse], a_toolchain_swapped_during_a_run_is_not_published);

/// A row whose tree holds another revision's build is not restored as that row's build.
fn a_row_naming_another_build_is_not_restored(backend: Backend) {
    let Some(p) = Project::checked("row-mismatch", backend, "input") else { return };
    p.ok(&["snap", "-m", "A"]);
    let (run, _) = p.run(&["--check", "build", "--save-caches"]);
    assert_eq!(p.rows(), 1, "{run}");
    fs::write(p.main.join("input"), "B").unwrap();
    p.ok(&["snap", "-m", "B"]);
    let b = p.head();
    p.repo
        .db
        .write(|tx| {
            Ok(tx.execute(
                "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id,
        baseline_mtime, bytes, created_at, last_used_at) SELECT ?1, cache_name, os, arch, toolchain, tree_id, baseline_mtime,
        bytes, created_at, last_used_at FROM cache_entries",
                [&b],
            )?)
        })
        .unwrap();
    let (outcome, result) = p.fork("next", &[]);
    assert!(outcome.contains("row_mismatch"), "{outcome}");
    assert_eq!(result, None);
}
layr_testkit::backends!(row_mismatch, [plain, btrfs, fuse], a_row_naming_another_build_is_not_restored);

/// A manual save in a mounted FUSE3 line works cleanly without requiring durable ctime.
fn a_manual_save_in_a_mounted_line_publishes(backend: Backend) {
    let Some(p) = Project::ninja("mounted-save", backend) else { return };
    p.ok(&["snap", "-m", "A"]);
    p.ok(&["fork", "feat", "--mount", "graph"]);
    assert_eq!(p.repo.get_line("feat").unwrap().unwrap().mount_kind, "fuse");
    p.build(&p.line("feat"));
    let save: serde_json::Value = serde_json::from_str(&p.layr(&p.line("feat"), &["--json", "cache", "save", "graph"])).unwrap();
    assert!(save["skipped"].as_array().unwrap().is_empty(), "{save}");
    assert_eq!(save["saved"].as_array().unwrap().len(), 1, "{save}");
    assert_eq!(p.rows(), 1);
}
layr_testkit::backends!(mounted_save, [fuse], a_manual_save_in_a_mounted_line_publishes);

/// A clean zero-obligation graph publishes as an EROFS image; a partial graph carrying pending
/// obligations skips image publication with `reason: "image"` while still saving its tree.
#[test]
fn a_graph_is_not_published_as_an_image() {
    let Some(p) = Project::ninja("image-only", Backend::Plain) else { return };
    p.ok(&["snap", "-m", "A"]);
    p.ok(&["cache", "warm", "graph"]);
    p.build(&p.main);
    // Clean build: EROFS image is permitted.
    let clean: serde_json::Value = serde_json::from_str(&p.ok(&["--json", "cache", "save", "graph", "--erofs-only"])).unwrap();
    assert!(clean["skipped"].as_array().unwrap().is_empty(), "{clean}");
    assert_eq!(clean["saved"].as_array().unwrap().len(), 1, "{clean}");
    // Partial build (input edited & committed after outputs): image is refused, tree still publishes.
    std::thread::sleep(Duration::from_millis(20));
    fs::write(p.main.join("input"), "B").unwrap();
    p.ok(&["snap", "-m", "B"]);
    let only_out = p.sb.layr(layr_bin(), Some(&p.main), ["--json", "cache", "save", "graph", "--erofs-only"]).run().unwrap();
    assert_eq!(only_out.status_code, Some(1), "skipped-only cache save must exit 1: {}\n{}", only_out.stdout, only_out.stderr);
    let only: serde_json::Value = serde_json::from_str(&only_out.stdout).unwrap();
    assert_eq!(only["skipped"][0]["reason"], "image", "{only}");
    assert!(only["skipped"][0]["detail"].is_string(), "skip detail must be populated: {only}");
    assert!(only["saved"].as_array().unwrap().is_empty(), "{only}");
    let both: serde_json::Value = serde_json::from_str(&p.ok(&["--json", "cache", "save", "graph", "--erofs"])).unwrap();
    assert_eq!(
        (&both["saved"][0]["image"], &both["saved"][0]["image_skipped"]),
        (&serde_json::Value::Null, &"image".into()),
        "{both}"
    );
}

/// The client mounts an image by name only from a daemon that advertises `raw_images_by_name`.
#[test]
fn a_mount_by_name_needs_a_daemon_that_attaches_only_raw_images() {
    use std::io::{Read, Write};
    let p = Project::new("legacy-daemon", Backend::Plain, "");
    let socket = std::path::PathBuf::from(format!(
        "/tmp/layr-node-{}-{}.sock",
        std::process::id(),
        p.sb.home().display().to_string().len()
    ));
    let _ = fs::remove_file(&socket);
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let daemon = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for stream in listener.incoming().take(2) {
            let mut stream = stream.unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            requests.push(String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or_default().to_owned());
            let body = r#"{"status":"ok","version":"2.14.5","active_ro_trees":0,"active_pod_mounts":0,"mem_hits":0,"nvme_hits":0,"remote_fetches":0,"bytes_fetched":0,"nvme_pool_bytes":0}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        }
        requests
    });
    fs::create_dir_all(p.main.join("target")).unwrap();
    fs::write(p.main.join("target/own"), "own").unwrap();
    let socket_arg = socket.to_string_lossy().into_owned();
    let workspace = p.main.to_string_lossy().into_owned();
    let out =
        p.sb.layr(
            layr_bin(),
            Some(&p.main),
            ["-p", "demo", "node", "mount", "--socket", &socket_arg, "--workspace", &workspace, "--pod-id", "pod"],
        )
        .run()
        .unwrap();
    assert!(!out.success && out.stderr.contains("--tree-id"), "{}\n{}", out.stdout, out.stderr);
    let state_id = "a".repeat(64);
    let out2 =
        p.sb.layr(
            layr_bin(),
            Some(&p.main),
            [
                "-p",
                "demo",
                "node",
                "mount",
                "--socket",
                &socket_arg,
                "--workspace",
                &workspace,
                "--pod-id",
                "pod",
                "--from-state",
                &state_id,
            ],
        )
        .run()
        .unwrap();
    assert!(!out2.success && out2.stderr.contains("--tree-id"), "{}\n{}", out2.stdout, out2.stderr);
    assert_eq!(daemon.join().unwrap(), ["GET /v1/health HTTP/1.1", "GET /v1/health HTTP/1.1"]);
    assert_eq!(fs::read_to_string(p.main.join("target/own")).unwrap(), "own");
    fs::remove_file(socket).unwrap();
}

/// `layr-cc` keeps raw argument bytes, and `layr cache sweep <name> --json` still accepts a name.
#[test]
fn layr_cc_keeps_raw_arguments_and_cache_sweep_accepts_a_name() {
    let p = Project::new("cc-raw-args", Backend::Plain, "");
    p.ok(&["snap", "-m", "A"]);
    // `layr-cc` passes non-UTF-8 Unix arguments to the compiler byte for byte, without lossy
    // replacement. The compiler prints its argument, so the test needs no file with such a name:
    // APFS refuses names that are not valid UTF-8 (EILSEQ).
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let cc_link = p.sb.home().join("layr-cc");
        std::os::unix::fs::symlink(layr_bin(), &cc_link).unwrap();
        let raw_arg = OsStr::from_bytes(b"src-\xff.c");
        let out = Command::new(&cc_link).current_dir(&p.main).arg("printf").arg("%s").arg(raw_arg).output().unwrap();
        assert!(out.status.success() && out.stdout == raw_arg.as_bytes(), "{out:?}");
    }
    // `layr cache sweep <name> --json` accepts positional name and emits `caches: []`.
    let sw: serde_json::Value = serde_json::from_str(&p.ok(&["--json", "cache", "sweep", "cargo"])).unwrap();
    assert_eq!(sw["caches"], serde_json::json!([]));
}

/// The install each manager makes from its lockfile.
fn install_argv(manager: &str) -> &'static [&'static str] {
    match manager {
        "npm" => &["npm", "ci"],
        "yarn" => &["yarn", "install", "--frozen-lockfile", "--offline"],
        _ => &["pnpm", "install", "--frozen-lockfile"],
    }
}

/// A Node project whose dependency `dep` is a vendored tarball of `version`, locked by `manager`
/// offline. Its `build` check installs from the lockfile and prints `dep`'s version. `None` when
/// the manager is unavailable.
fn node_project(label: &str, backend: Backend, manager: &str) -> Option<Project> {
    if !Command::new(manager).arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: {manager} unavailable");
        return None;
    }
    let p = Project::new(
        label,
        backend,
        &format!(
            "[caches.deps]\npath = \"node_modules\"\nadapter = \"{manager}\"\n[checks.build]\ncommand = \"{} && cat node_modules/dep/version\"\n",
            install_argv(manager).join(" ")
        ),
    );
    let store = p.sb.home().join("node-store");
    fs::write(
        p.main.join(".npmrc"),
        format!("offline=true\naudit=false\nfund=false\nupdate-notifier=false\nstore-dir={}\n", store.display()),
    )
    .unwrap();
    p.lock(manager, "A");
    Some(p)
}

impl Project {
    /// Vendor `dep` at `version` as `vendor/dep-<semver>.tgz` and lock it without installing. Each
    /// version has its own tarball: managers cache a tarball by its path.
    fn lock(&self, manager: &str, version: &str) {
        self.lock_pinned(manager, version, "")
    }

    /// [`Self::lock`] with `pinned` (`"packageManager":"<manager>@<version>",` or empty) in the
    /// manifest.
    fn lock_pinned(&self, manager: &str, version: &str, pinned: &str) {
        let pkg = self.sb.home().join(format!("dep-src-{version}"));
        fs::create_dir_all(&pkg).unwrap();
        let semver = format!("{}.0.0", version.as_bytes()[0] - b'A' + 1);
        fs::write(pkg.join("package.json"), format!(r#"{{"name":"dep","version":"{semver}"}}"#)).unwrap();
        fs::write(pkg.join("version"), version).unwrap();
        fs::create_dir_all(self.main.join("vendor")).unwrap();
        let pack = Command::new("npm")
            .args(["pack", "--pack-destination"])
            .arg(self.main.join("vendor"))
            .current_dir(&pkg)
            .env("HOME", self.sb.home())
            .output()
            .unwrap();
        assert!(pack.status.success(), "{pack:?}");
        fs::write(
            self.main.join("package.json"),
            format!(r#"{{"name":"app","version":"1.0.0",{pinned}"dependencies":{{"dep":"file:vendor/dep-{semver}.tgz"}}}}"#),
        )
        .unwrap();
        for lock in ["package-lock.json", "pnpm-lock.yaml", "yarn.lock"] {
            let _ = fs::remove_file(self.main.join(lock));
        }
        // Yarn 1 locks only by installing: into a folder outside the line.
        let modules = self.sb.home().join(format!("lock-modules-{version}")).display().to_string();
        let args: &[&str] = match manager {
            "npm" => &["install", "--package-lock-only"],
            "yarn" => &["install", "--offline", "--modules-folder", &modules],
            _ => &["install", "--lockfile-only"],
        };
        let lock = Command::new(manager).args(args).current_dir(&self.main).env("HOME", self.sb.home()).output().unwrap();
        assert!(lock.status.success(), "{lock:?}");
    }

    /// Declare `deps` with `adapter`.
    fn declare(&self, adapter: &str) {
        fs::write(self.main.join("layr.toml"), format!("[caches.deps]\npath = \"node_modules\"\nadapter = \"{adapter}\"\n"))
            .unwrap();
    }

    /// The `deps` version in `line`, if installed.
    fn dep(&self, line: &str) -> Option<String> {
        fs::read_to_string(self.line(line).join("node_modules/dep/version")).ok()
    }

    /// Install `manager`'s lockfile in `line` by hand.
    fn install(&self, line: &Path, manager: &str) {
        let argv = install_argv(manager);
        let out = Command::new(argv[0]).args(&argv[1..]).current_dir(line).env("HOME", self.sb.home()).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    /// `cache save` of `cache` in `line`: its skip reason, or `None` when it published.
    fn save(&self, line: &Path, cache: &str) -> Option<String> {
        let out = self.sb.layr(layr_bin(), Some(line), ["--json", "cache", "save", cache]).run().unwrap();
        let save: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        let reason = save["skipped"][0]["reason"].as_str().map(str::to_owned);
        if reason.is_some() {
            assert_eq!(out.status_code, Some(1), "skipped save must exit 1: {}\n{}", out.stdout, out.stderr);
        } else {
            assert!(out.success, "published save must exit 0: {}\n{}", out.stdout, out.stderr);
        }
        reason
    }

    /// The `deps` row and what `build` printed.
    fn check(&self) -> (serde_json::Value, String) {
        let run: serde_json::Value =
            serde_json::from_str(&self.ok(&["--json", "run", "--check", "build", "--save-caches"])).unwrap();
        let printed = run["tail"].as_array().and_then(|t| t.last()?.as_str()).unwrap_or_default().to_owned();
        (run, printed)
    }

    /// The fork's report for `cache`.
    fn fork_cache(&self, name: &str, cache: &str) -> String {
        let json: serde_json::Value = serde_json::from_str(&self.ok(&["fork", name, "--mount", cache, "--json"])).unwrap();
        json["caches"][cache].as_str().unwrap().to_owned()
    }
}

/// An install publishes when its manager's record shows it was made from the current lockfile,
/// whether it was installed by hand or by a saving check. A changed lockfile selects a cold
/// install, editing `package.json` without changing the lockfile stays warm, another declared
/// alias does not invalidate, and a linked lockfile is refused.
fn an_install_publishes_while_its_record_matches_the_lockfile(backend: Backend) {
    for manager in ["npm", "pnpm"] {
        let Some(p) = node_project(&format!("node-{manager}"), backend, manager) else { continue };
        p.ok(&["snap", "-m", "A"]);
        p.install(&p.main, manager);
        assert_eq!(p.save(&p.main, "deps"), None);
        assert_eq!(p.rows(), 1);
        let report = p.fork_cache("a", "deps");
        assert!(report.starts_with("exact"), "unexpected fork report: {report}");
        assert_eq!(fs::read_to_string(p.line("a").join("node_modules/dep/version")).unwrap(), "A");

        // The lockfile moved on and nothing installed it: the record still names A.
        p.lock(manager, "B");
        p.ok(&["snap", "-m", "B"]);
        assert_eq!(p.save(&p.main, "deps").as_deref(), Some("unverified"));
        // `npm ci` replaces the managed link with its own directory: that install is saved.
        let (run, printed) = p.check();
        assert_eq!(printed, "B", "{run}");
        assert!(run.get("skipped_caches").is_none(), "{run}");
        assert_eq!(p.rows(), 2);
        let report = p.fork_cache("b", "deps");
        assert!(report.starts_with("exact"), "{report}");
        assert_eq!(p.dep("b").as_deref(), Some("B"));
        let record =
            p.line("b").join(if manager == "npm" { "node_modules/.package-lock.json" } else { "node_modules/.pnpm/lock.yaml" });
        assert!(fs::read_to_string(&record).unwrap().contains("dep-2.0.0.tgz"), "{}", record.display());
        assert_eq!(fs::read_to_string(p.line("a").join("node_modules/dep/version")).unwrap(), "A");

        // Editing package.json without changing the lockfile keeps the Node cache warm.
        fs::write(
            p.main.join("package.json"),
            r#"{"name":"app","version":"1.0.0","dependencies":{"dep":"file:vendor/dep-2.0.0.tgz"},"scripts":{"check":"true"}}"#,
        )
        .unwrap();
        p.ok(&["snap", "-m", "script"]);
        let report = p.fork_cache("script", "deps");
        assert!(report.starts_with("ancestor"), "{report}");

        // The lockfile names the manager, whatever Node alias is declared.
        fs::write(
            p.main.join("package.json"),
            r#"{"name":"app","version":"1.0.0","dependencies":{"dep":"file:vendor/dep-2.0.0.tgz"}}"#,
        )
        .unwrap();
        p.declare(if manager == "npm" { "pnpm" } else { "npm" });
        p.ok(&["snap", "-m", "alias"]);
        let report = p.fork_cache("alias", "deps");
        assert!(report.starts_with("ancestor"), "{report}");
        p.declare(manager);

        let lock = p.main.join(if manager == "npm" { "package-lock.json" } else { "pnpm-lock.yaml" });
        fs::rename(&lock, p.main.join("lock")).unwrap();
        std::os::unix::fs::symlink("lock", &lock).unwrap();
        p.ok(&["snap", "-m", "linked"]);
        assert_eq!(p.save(&p.main, "deps").as_deref(), Some("unverified"));
        assert_eq!(p.rows(), 2);
    }
}
layr_testkit::backends!(manual_install, [plain, btrfs, fuse], an_install_publishes_while_its_record_matches_the_lockfile);

/// The root install of a pnpm workspace restores before its packages whatever their names, so
/// a package's links resolve through it. The root's record covers the package caches.
fn a_workspace_root_restores_before_its_packages(backend: Backend) {
    let Some(p) = node_project("node-workspace", backend, "pnpm") else { return };
    fs::create_dir_all(p.main.join("packages/a")).unwrap();
    fs::write(
        p.main.join("packages/a/package.json"),
        r#"{"name":"a","version":"1.0.0","dependencies":{"dep":"file:../../vendor/dep-1.0.0.tgz"}}"#,
    )
    .unwrap();
    fs::write(p.main.join("pnpm-workspace.yaml"), "packages:\n  - packages/*\n").unwrap();
    fs::write(
        p.main.join("layr.toml"),
        "[caches.root]\npath = \"node_modules\"\nadapter = \"pnpm\"\n\
        [caches.pkg_a]\npath = \"packages/a/node_modules\"\nadapter = \"pnpm\"\n\
        [checks.build]\ncommand = \"pnpm install --frozen-lockfile && cat node_modules/dep/version\"\n",
    )
    .unwrap();
    p.lock("pnpm", "A");
    p.ok(&["snap", "-m", "A"]);
    let (run, printed) = p.check();
    assert_eq!(printed, "A", "{run}");
    assert!(run.get("skipped_caches").is_none(), "{run}");
    assert_eq!(p.rows(), 2, "{run}");
    let json: serde_json::Value =
        serde_json::from_str(&p.ok(&["fork", "next", "--mount", "pkg_a", "--mount", "root", "--json"])).unwrap();
    for cache in ["root", "pkg_a"] {
        assert!(json["caches"][cache].as_str().unwrap().starts_with("exact"), "{json}");
    }
    for cache in ["node_modules", "packages/a/node_modules"] {
        assert_eq!(fs::read_to_string(p.line("next").join(cache).join("dep/version")).unwrap(), "A", "{cache}");
    }
}
layr_testkit::backends!(pnpm_workspace, [plain, btrfs, fuse], a_workspace_root_restores_before_its_packages);

/// Without a lockfile the declared manager makes the install: another one does not share it.
fn an_install_without_a_lockfile_belongs_to_its_declared_manager(backend: Backend) {
    let Some(p) = node_project("node-nolock", backend, "npm") else { return };
    fs::remove_file(p.main.join("package-lock.json")).unwrap();
    let out = Command::new("npm")
        .args(["install", "--no-package-lock"])
        .current_dir(&p.main)
        .env("HOME", p.sb.home())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    p.ok(&["snap", "-m", "A"]);
    assert_eq!(p.save(&p.main, "deps"), None);
    let report = p.fork_cache("a", "deps");
    assert!(report.starts_with("exact"), "unexpected fork report: {report}");
    assert_eq!(p.dep("a").as_deref(), Some("A"));
    p.declare("pnpm");
    p.ok(&["snap", "-m", "pnpm"]);
    let report = p.fork_cache("pnpm", "deps");
    assert!(report.starts_with("cold"), "{report}");
    assert_eq!(p.dep("pnpm"), None);
}
layr_testkit::backends!(no_lock, [plain, btrfs, fuse], an_install_without_a_lockfile_belongs_to_its_declared_manager);

/// A declaration naming npm over a Yarn 1 lockfile saves and restores the Yarn install, without
/// asking npm for its version. A stale record is caught with either line ending, and a switch to
/// another manager's lockfile misses.
fn a_yarn_lockfile_decides_an_npm_declaration(backend: Backend) {
    let Some(p) = node_project("node-yarn", backend, "yarn") else { return };
    p.declare("npm");
    p.ok(&["snap", "-m", "A"]);
    p.install(&p.main, "yarn");
    assert_eq!(p.save(&p.main, "deps"), None);
    let npm = p.sb.shim_script("npm", "#!/bin/sh\nexit 1\n").unwrap();
    let report = p.fork_cache("a", "deps");
    assert!(report.starts_with("exact"), "unexpected fork report: {report}");
    assert_eq!(p.dep("a").as_deref(), Some("A"));
    fs::remove_file(npm).unwrap();

    for crlf in [false, true] {
        p.lock("yarn", "B");
        if crlf {
            let lock = fs::read_to_string(p.main.join("yarn.lock")).unwrap();
            fs::write(p.main.join("yarn.lock"), lock.replace('\n', "\r\n")).unwrap();
        }
        p.ok(&["snap", "-m", if crlf { "B crlf" } else { "B" }]);
        assert_eq!(p.save(&p.main, "deps").as_deref(), Some("unverified"), "crlf: {crlf}");
        assert_eq!(p.rows(), 1);
    }

    fs::remove_file(p.main.join("yarn.lock")).unwrap();
    p.lock("pnpm", "A");
    p.ok(&["snap", "-m", "pnpm"]);
    let report = p.fork_cache("pnpm", "deps");
    assert!(report.starts_with("cold"), "{report}");
}
layr_testkit::backends!(yarn_alias, [plain, btrfs, fuse], a_yarn_lockfile_decides_an_npm_declaration);

/// Yarn 1 quotes a pattern that holds `, ` or `"`, escaping the quote: it stays one pattern, as in
/// its record. Patterns resolved alike share one stanza. That install publishes.
fn quoted_and_grouped_yarn_patterns_match_the_record(backend: Backend) {
    let Some(p) = node_project("node-yarn-quoted", backend, "yarn") else { return };
    let yarn = |args: &[&str]| {
        let out = Command::new("yarn").args(args).current_dir(&p.main).env("HOME", p.sb.home()).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    fs::rename(p.main.join("vendor/dep-1.0.0.tgz"), p.main.join("vendor/A, B\"C.tgz")).unwrap();
    fs::write(
        p.main.join("package.json"),
        r#"{"name":"app","version":"1.0.0","dependencies":{"dep":"file:./vendor/A, B\"C.tgz"}}"#,
    )
    .unwrap();
    fs::remove_file(p.main.join("yarn.lock")).unwrap();
    yarn(&["install", "--offline"]);
    // Two ranges of `other` from an offline mirror: the root's and a workspace package's.
    let other = p.sb.home().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("package.json"), r#"{"name":"other","version":"1.0.0"}"#).unwrap();
    let pack = Command::new("npm")
        .args(["pack", "--pack-destination"])
        .arg(p.main.join("vendor"))
        .current_dir(&other)
        .env("HOME", p.sb.home())
        .output()
        .unwrap();
    assert!(pack.status.success(), "{pack:?}");
    fs::write(p.main.join(".yarnrc"), "yarn-offline-mirror \"./vendor\"\n").unwrap();
    fs::create_dir_all(p.main.join("packages/x")).unwrap();
    fs::write(p.main.join("packages/x/package.json"), r#"{"name":"x","version":"1.0.0","dependencies":{"other":"~1.0.0"}}"#)
        .unwrap();
    fs::write(
        p.main.join("package.json"),
        r#"{"name":"app","version":"1.0.0","private":true,"workspaces":["packages/*"],
        "dependencies":{"dep":"file:./vendor/A, B\"C.tgz","other":"^1.0.0"}}"#,
    )
    .unwrap();
    let mut lock = fs::read_to_string(p.main.join("yarn.lock")).unwrap();
    assert!(lock.contains("\n\"dep@file:./vendor/A, B\\\"C.tgz\":\n"), "{lock}");
    lock.push_str("\nother@^1.0.0, other@~1.0.0:\n  version \"1.0.0\"\n  resolved \"https://registry.yarnpkg.com/other/-/other-1.0.0.tgz\"\n");
    fs::write(p.main.join("yarn.lock"), &lock).unwrap();
    fs::remove_dir_all(p.main.join("node_modules")).unwrap();
    yarn(&["install", "--offline", "--frozen-lockfile"]);
    assert_eq!(fs::read_to_string(p.main.join("yarn.lock")).unwrap(), lock);
    p.ok(&["snap", "-m", "A"]);
    assert_eq!(p.save(&p.main, "deps"), None);
    let report = p.fork_cache("a", "deps");
    assert!(report.starts_with("exact"), "unexpected fork report: {report}");
    assert_eq!(p.dep("a").as_deref(), Some("A"));
    assert!(p.line("a").join("node_modules/other/package.json").is_file());
}
layr_testkit::backends!(yarn_quoted, [plain, btrfs, fuse], quoted_and_grouped_yarn_patterns_match_the_record);

/// `node_modules/` names the same directory as `node_modules`. A saving run whose install keeps
/// the managed link publishes it with its sibling, and a fork restores both at once. A sibling
/// the command replaced with an outside link fails only its own save.
fn a_trailing_slash_names_the_same_cache(backend: Backend) {
    let Some(p) = node_project("node-slash", backend, "yarn") else { return };
    fs::write(
        p.main.join("layr.toml"),
        "[caches.deps]\npath = \"node_modules/\"\nadapter = \"yarn\"\n\
        [caches.bin]\npath = \"./bin/\"\nadapter = \"none\"\n",
    )
    .unwrap();
    let install = "yarn install --offline --frozen-lockfile && mkdir -p bin && cp node_modules/dep/version bin/dep";
    p.ok(&["snap", "-m", "A"]);
    let (run, skipped) = p.run(&["--save-caches", "--", "sh", "-c", install]);
    assert!(skipped.is_empty() && p.rows() == 2, "{run}");
    let fork: serde_json::Value =
        serde_json::from_str(&p.ok(&["fork", "a", "--mount", "deps", "--mount", "bin", "--json"])).unwrap();
    for cache in ["deps", "bin"] {
        assert!(fork["caches"][cache].as_str().unwrap().starts_with("exact"), "{fork}");
    }
    assert_eq!(p.dep("a").as_deref(), Some("A"));
    assert_eq!(fs::read_to_string(p.line("a").join("bin/dep")).unwrap(), "A");

    fs::write(p.main.join("note"), "B").unwrap();
    p.ok(&["snap", "-m", "B"]);
    let outside = p.sb.home().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let (run, _) =
        p.run(&["--save-caches", "--", "sh", "-c", &format!("{install} && rm -rf bin && ln -s {} bin", outside.display())]);
    assert!(run.to_string().contains("unsafe cache dir"), "{run}");
    assert_eq!(p.rows(), 3, "{run}");
    assert!(p.fork_cache("b", "deps").starts_with("exact"));
    assert_eq!(p.dep("b").as_deref(), Some("A"));
}
layr_testkit::backends!(trailing_slash, [plain, btrfs, overlayfs, fuse], a_trailing_slash_names_the_same_cache);

/// `npm-shrinkwrap.json` is npm's lockfile: an install under it saves with the generic `node`
/// declaration, and every Node declaration over it restores without probing `npm` on PATH.
fn a_shrinkwrap_restores_through_npm(backend: Backend) {
    let Some(p) = node_project("node-shrinkwrap", backend, "npm") else { return };
    p.install(&p.main, "npm");
    fs::rename(p.main.join("package-lock.json"), p.main.join("npm-shrinkwrap.json")).unwrap();
    p.declare("node");
    p.ok(&["snap", "-m", "A"]);
    assert_eq!(p.save(&p.main, "deps"), None);
    let report = p.fork_cache("a", "deps");
    assert!(report.starts_with("exact"), "unexpected fork report: {report}");
    assert_eq!(p.dep("a").as_deref(), Some("A"));
    p.sb.shim_script("npm", "#!/bin/sh\nexit 1\n").unwrap();
    for alias in ["yarn", "node"] {
        p.declare(alias);
        p.ok(&["snap", "-m", alias]);
        let report = p.fork_cache(alias, "deps");
        assert!(report.starts_with("ancestor"), "{alias}: {report}");
        assert_eq!(p.dep(alias).as_deref(), Some("A"));
    }
}
layr_testkit::backends!(shrinkwrap_gate, [plain, btrfs, fuse], a_shrinkwrap_restores_through_npm);

/// `npm install --package-lock-only` can move a linked dependency in both lockfiles while the
/// installed link still names the old target, or turn it into a package of the same version while
/// the link stays. Neither install is published.
fn a_link_the_lockfile_moved_is_not_installed(backend: Backend) {
    let Some(p) = node_project("node-link", backend, "npm") else { return };
    for (name, version) in [("A", "1.0.0"), ("B", "2.0.0"), ("C", "2.0.0")] {
        fs::create_dir_all(p.main.join(name)).unwrap();
        fs::write(p.main.join(name).join("package.json"), format!(r#"{{"name":"dep","version":"{version}"}}"#)).unwrap();
        fs::write(p.main.join(name).join("version"), name).unwrap();
    }
    let npm = |target: &str, args: &[&str]| {
        fs::write(
            p.main.join("package.json"),
            format!(r#"{{"name":"app","version":"1.0.0","dependencies":{{"dep":"file:./{target}"}}}}"#),
        )
        .unwrap();
        let out = Command::new("npm").args(args).current_dir(&p.main).env("HOME", p.sb.home()).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    npm("A", &["install"]);
    p.ok(&["snap", "-m", "A"]);
    assert_eq!(p.save(&p.main, "deps"), None);
    npm("B", &["install", "--package-lock-only"]);
    p.ok(&["snap", "-m", "B"]);
    assert_eq!(fs::read_link(p.main.join("node_modules/dep")).unwrap(), Path::new("../A"));
    assert_eq!(p.save(&p.main, "deps").as_deref(), Some("unverified"));
    npm("B", &["install"]);
    assert_eq!(p.save(&p.main, "deps"), None);
    assert!(p.fork_cache("b", "deps").starts_with("exact"));
    assert_eq!(p.dep("b").as_deref(), Some("B"));

    let pack = Command::new("npm")
        .args(["pack", "--pack-destination", ".."])
        .current_dir(p.main.join("C"))
        .env("HOME", p.sb.home())
        .output()
        .unwrap();
    assert!(pack.status.success(), "{pack:?}");
    npm("dep-2.0.0.tgz", &["install", "--package-lock-only"]);
    p.ok(&["snap", "-m", "C"]);
    assert_eq!(fs::read_link(p.main.join("node_modules/dep")).unwrap(), Path::new("../B"));
    assert_eq!(p.save(&p.main, "deps").as_deref(), Some("unverified"));
    npm("dep-2.0.0.tgz", &["install"]);
    assert_eq!(p.save(&p.main, "deps"), None);
    assert!(p.fork_cache("c", "deps").starts_with("exact"));
    assert_eq!(p.dep("c").as_deref(), Some("C"));
}
layr_testkit::backends!(npm_link, [plain, btrfs, fuse], a_link_the_lockfile_moved_is_not_installed);

/// pnpm records only the last document of a lockfile that also pins pnpm itself, and a frozen
/// install accepts the lockfile with CRLF line endings. That install publishes.
fn a_pnpm_record_matches_the_main_document_of_its_lockfile(backend: Backend) {
    let Some(p) = node_project("node-pnpm-pin", backend, "pnpm") else { return };
    p.lock_pinned("pnpm", "A", r#""packageManager":"pnpm@12.29.0","#);
    let lock = fs::read_to_string(p.main.join("pnpm-lock.yaml")).unwrap();
    if !lock.contains("\n---\n") {
        eprintln!("skipping: pnpm 12.29.0 cannot pin itself offline here");
        return;
    }
    fs::write(p.main.join("pnpm-lock.yaml"), lock.replace('\n', "\r\n")).unwrap();
    p.ok(&["snap", "-m", "A"]);
    p.install(&p.main, "pnpm");
    assert_eq!(p.save(&p.main, "deps"), None);
    let report = p.fork_cache("a", "deps");
    assert!(report.starts_with("exact"), "unexpected fork report: {report}");
    assert_eq!(p.dep("a").as_deref(), Some("A"));
}
layr_testkit::backends!(pnpm_pinned, [plain, btrfs, fuse], a_pnpm_record_matches_the_main_document_of_its_lockfile);

/// An install that Layr never saved is copied into a fork from a live line when its manager's
/// record matches the lockfile, as an unverified copy. One whose record does not match is not.
fn a_live_install_never_saved_is_copied_unverified(backend: Backend) {
    let Some(p) = node_project("node-live", backend, "npm") else { return };
    p.ok(&["snap", "-m", "A"]);
    p.install(&p.main, "npm");
    let report = p.ok(&["fork", "copy", "--from-line", "main", "--mount", "deps", "--json"]);
    assert_eq!(p.dep("copy").as_deref(), Some("A"), "{report}");
    p.lock("npm", "B");
    p.ok(&["snap", "-m", "B"]);
    let report = p.ok(&["fork", "stale", "--from-line", "main", "--mount", "deps", "--json"]);
    assert_eq!(p.dep("stale"), None, "{report}");
}
layr_testkit::backends!(live_install, [plain, btrfs, fuse], a_live_install_never_saved_is_copied_unverified);

/// A skipped install names the revision it was restored from, after a run (in its own workspace)
/// or a manual save.
fn a_skipped_install_names_its_restored_revision(backend: Backend) {
    let Some(p) = node_project("node-origin", backend, "npm") else { return };
    p.ok(&["snap", "-m", "A"]);
    let a = p.head();
    p.install(&p.main, "npm");
    assert_eq!(p.save(&p.main, "deps"), None);
    p.fork_cache("first", "deps");
    let first = p.line("first");
    let run: serde_json::Value = serde_json::from_str(
        &p.layr(&first, &["--json", "run", "--save-caches", "--", "sh", "-c", "rm node_modules/.package-lock.json"]),
    )
    .unwrap();
    let skip = serde_json::json!([{
        "cache_name": "deps",
        "requested_commit": a,
        "origin_commit": a,
        "reason": "unverified",
        "detail": "install metadata does not match workspace lockfile",
    }]);
    assert_eq!(run["skipped_caches"], skip, "{run}");
    fs::remove_file(first.join("node_modules/.package-lock.json")).unwrap();
    let save_out = p.sb.layr(layr_bin(), Some(&first), ["--json", "cache", "save", "deps"]).run().unwrap();
    assert_eq!(save_out.status_code, Some(1), "{}\n{}", save_out.stdout, save_out.stderr);
    let save: serde_json::Value = serde_json::from_str(&save_out.stdout).unwrap();
    assert_eq!(save["skipped"][0], skip[0], "{save}");
    assert!(save["saved"].as_array().unwrap().is_empty(), "{save}");
}
layr_testkit::backends!(install_origin, [plain, btrfs, fuse], a_skipped_install_names_its_restored_revision);

/// A restore probes whether a graph directory takes files without touching an output that
/// happens to carry a probe-like name.
#[test]
fn a_restore_keeps_an_output_named_like_its_probe() {
    let Some(p) = Project::ninja("probe-name", Backend::Plain) else { return };
    p.ok(&["snap", "-m", "A"]);
    p.ok(&["cache", "warm", "graph"]);
    let script = "echo kept >out/.layr-write-probe.$$ && exec \"$0\" --home \"$1\" cache warm graph";
    let out =
        p.sb.cmd("sh", Some(&p.main), ["-c", script, &layr_bin().display().to_string(), &p.sb.home().display().to_string()])
            .env("LAYR_ROOT", p.sb.layr_root())
            .run()
            .unwrap();
    assert!(out.success, "{}\n{}", out.stdout, out.stderr);
    let kept: Vec<_> = fs::read_dir(p.main.join("out"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".layr-write-probe."))
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(fs::read_to_string(kept[0].path()).unwrap(), "kept\n");
}

/// overlayfs stat keys outlive a mount: another mount at the same path can show other lower files
/// under the same device, inode and times. A save there reads every file again and keeps no stat
/// row, so a remounted overlay saves what it shows.
#[test]
fn a_remounted_overlay_saves_what_it_shows() {
    let p = Project::new("remount", Backend::Plain, "[caches.bin]\npath = \"bin\"\nadapter = \"none\"\n");
    let ns = ["-U", "-m", "--map-current-user", "--keep-caps"];
    if !Command::new("unshare")
        .args(ns)
        .args(["mount", "-t", "tmpfs", "tmpfs", "/mnt"])
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("skipping: no unprivileged mount namespace");
        return;
    }
    p.ok(&["snap", "-m", "A"]);
    let base = p.sb.home().join("overlay");
    for dir in ["a", "b", "fixed", "upper", "work"] {
        fs::create_dir_all(base.join(dir)).unwrap();
    }
    fs::create_dir_all(p.main.join("bin")).unwrap();
    // Two private tmpfs lowers, bound in turn at one path, show the same file key; the upper is native.
    let script = format!(
        r#"set -e
B={base}
for x in a b; do mount -t tmpfs tmpfs $B/$x; mkdir $B/$x/lower; echo $x >$B/$x/lower/file; done
for i in $(seq 100); do
  touch -d @1234567890 $B/a/lower/file $B/b/lower/file
  [ "$(stat -c %z $B/a/lower/file)" = "$(stat -c %z $B/b/lower/file)" ] && break
done
sleep 2.2
for x in a b; do
  mount --bind $B/$x $B/fixed
  mount -t overlay overlay -o lowerdir=$B/fixed/lower,upperdir=$B/upper,workdir=$B/work,xino=on,index=off,metacopy=off,userxattr "$2"
  stat -c '%d %i %Z.%z' "$2/file"
  "$0" --home "$1" cache save bin
  umount "$2"; umount $B/fixed
done"#,
        base = base.display()
    );
    let main_bin = p.main.join("bin").display().to_string();
    let args = ns.iter().map(Into::into).chain([
        "sh".into(),
        "-c".into(),
        script.into(),
        layr_bin().into(),
        p.sb.home().into(),
        main_bin.into(),
    ]);
    let out =
        p.sb.cmd("unshare", Some(&p.main), args.collect::<Vec<std::ffi::OsString>>())
            .env("LAYR_ROOT", p.sb.layr_root())
            .run()
            .unwrap();
    assert!(out.success, "{}\n{}", out.stdout, out.stderr);
    let report = p.ok(&["fork", "next", "--mount", "bin"]);
    assert_eq!(fs::read_to_string(p.line("next").join("bin/file")).unwrap(), "b\n", "{report}");
    let rows: String = fs::read_dir(p.sb.home().join("objects/stat_index"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| fs::read_to_string(e.path()).unwrap())
        .collect();
    assert!(!rows.contains("\tfile\n"), "{rows}");
}

/// Every top-level output time under `dir`, with nanoseconds, by name.
fn output_times(dir: &Path) -> std::collections::BTreeMap<String, std::time::SystemTime> {
    fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.metadata().unwrap().modified().unwrap()))
        .filter(|(name, _)| name != layr_cache::CACHE_META_FILE)
        .collect()
}

/// A restore keeps every output time to the nanosecond: from the store, and in a live copy where
/// a restat edge rewrote `gen` within the second `result` was built in, so Ninja still sees
/// `result` older than `gen` and rebuilds it.
fn a_sub_second_restat_order_survives_a_restore(backend: Backend) {
    let Some(p) = Project::ninja("restat", backend) else { return };
    let graph = r"rule gen\n  command = cmp -s $in $out || cp $in $out\n  restat = 1\nrule consume\n  command = cp $in $out\nbuild gen: gen ../input\nbuild result: consume gen\n";
    fs::write(p.main.join("layr.toml"), format!("[caches.graph]\npath = \"out\"\nadapter = \"gn\"\n[checks.all]\ncommand = '''mkdir -p out && printf '{graph}' >out/build.ninja && ninja -C out'''\n")).unwrap();
    p.ok(&["snap", "-m", "A"]);
    p.ok(&["run", "--check", "all", "--save-caches"]);
    let tree: String = p
        .repo
        .db
        .read(|c| {
            Ok(c.query_row(
                "SELECT tree_id FROM cache_entries WHERE cache_name = 'graph' AND commit_oid = ?1",
                [p.head()],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let tree =
        layr_objects::Tree::decode(&p.repo.pool.get_blob(&layr_objects::ObjectId::from_hex(&tree).unwrap()).unwrap()).unwrap();
    let saved: std::collections::BTreeMap<_, _> = tree
        .entries
        .values()
        .filter(|e| e.name != layr_cache::CACHE_META_FILE)
        .map(|e| (e.name.clone(), e.modified().unwrap().unwrap()))
        .collect();
    assert!(tree.entries.values().any(|e| e.mtime_nsec != 0), "{saved:?}");
    let (outcome, _) = p.fork("stored", &[]);
    assert!(outcome == "exact" || outcome.starts_with("warm"), "{outcome}");
    assert_eq!(output_times(&p.line("stored").join("out")), saved, "a restore keeps every output time");

    p.ok(&["cache", "warm", "graph"]);
    fs::write(p.main.join("input"), "B").unwrap();
    p.ok(&["snap", "-m", "B"]);
    let ninja = |dir: &Path, args: &[&str]| {
        assert!(Command::new("ninja").arg("-C").arg(dir.join("out")).args(args).status().unwrap().success())
    };
    ninja(&p.main, &["gen"]);
    // `result` predates `gen` within one second, which a whole-second time would lose. The second
    // before `gen` was written is past, so neither time is ahead of the clock.
    let secs =
        fs::metadata(p.main.join("out/gen")).unwrap().modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_secs() - 1;
    for (name, nsec) in [("result", 100_000_000), ("gen", 200_000_000)] {
        fs::File::options()
            .write(true)
            .open(p.main.join("out").join(name))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::new(secs, nsec))
            .unwrap();
    }
    let live = output_times(&p.main.join("out"));
    let (result, generated) =
        (live["result"].duration_since(UNIX_EPOCH).unwrap(), live["gen"].duration_since(UNIX_EPOCH).unwrap());
    assert!(result.as_secs() == generated.as_secs() && result.subsec_nanos() < generated.subsec_nanos(), "{live:?}");
    let (outcome, result) = p.fork("next", &["--from-line", "main"]);
    assert_eq!(result.as_deref(), Some("A"), "{outcome}");
    assert_eq!(output_times(&p.line("next").join("out")), live, "a live copy keeps every output time");
    ninja(&p.line("next"), &[]);
    assert_eq!(fs::read_to_string(p.line("next").join("out/result")).unwrap(), "B");
}
layr_testkit::backends!(restat_order, [plain, btrfs, fuse], a_sub_second_restat_order_survives_a_restore);

/// Ninja compares a directory input by its own time. A restore keeps that time exactly, also when
/// it is newer than every file output and log record, so `result`, listed before `stamp` changed,
/// still rebuilds.
fn a_directory_input_keeps_its_exact_time(backend: Backend) {
    let Some(p) = Project::ninja("dir-input", backend) else { return };
    p.ok(&["snap", "-m", "A"]);
    // Files and log records at one whole second, the directory half a second later.
    let (at, ns) = ("2024-01-01T00:00:00", "1704067200000000000");
    let build = format!(
        "mkdir -p out/stamp/A && printf 'rule list\\n  command = ls stamp >$out\\nbuild result: list stamp\\n' >out/build.ninja \
        && ninja -C out && mv out/stamp/A out/stamp/B && awk 'BEGIN {{ FS = OFS = \"\\t\" }} NR > 1 {{ $3 = \"{ns}\" }} 1' out/.ninja_log >out/log \
        && mv out/log out/.ninja_log && touch -d {at}Z out/result out/build.ninja out/.ninja_log out/stamp/B && touch -d {at}.5Z out/stamp"
    );
    let (run, skipped) = p.run(&["--save-caches", "--", "sh", "-c", &build]);
    assert!(skipped.is_empty() && p.rows() == 1, "{run}");
    let (outcome, result) = p.fork("stored", &[]);
    assert!(outcome == "exact" || outcome.starts_with("warm"), "{outcome}");
    assert_eq!(result.as_deref(), Some("A\n"), "{outcome}");
    let stored = p.line("stored").join("out");
    let stamp = fs::metadata(stored.join("stamp")).unwrap().modified().unwrap();
    assert_eq!(stamp, UNIX_EPOCH + Duration::new(1_704_067_200, 500_000_000), "a restore keeps a directory's time");
    assert!(Command::new("ninja").arg("-C").arg(&stored).status().unwrap().success());
    assert_eq!(fs::read_to_string(stored.join("result")).unwrap(), "B\n");
}
layr_testkit::backends!(dir_input, [plain, btrfs, fuse], a_directory_input_keeps_its_exact_time);
