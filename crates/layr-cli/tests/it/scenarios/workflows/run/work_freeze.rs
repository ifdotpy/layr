use crate::support::{assert_ok, layr_bin, layr_ok, run_layr, tmp_dir};
use std::fs;
use std::process::{Command, Output};

#[test]
fn failed_run_freezes_the_executed_workspace_and_keeps_its_log_after_gc() {
    let base = tmp_dir("failed-run");
    let home = base.join("alias");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&base, &home).unwrap();
    layr_ok(&home, None, &["new", "app"]);
    let main = home.join("projects/app/lines/main");
    let cli = |args: &[&str]| run_layr(&home, Some(&main), args);
    fs::write(main.join("layr.toml"), "[caches.target]\npath = \"target\"\nadapter = \"none\"\n").unwrap();
    fs::write(main.join("input"), "original").unwrap();
    let foreign_target = home.join("outside-secret.txt");
    fs::write(&foreign_target, "do-not-capture").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&foreign_target, main.join("foreign_link")).unwrap();
    assert_ok(&cli(&["snap", "-m", "initial"]), "snap");
    fs::write(main.join("caller.txt"), "unsaved").unwrap();
    let out = cli(&[
        "--json",
        "run",
        "--freeze-on-fail",
        "--",
        "sh",
        "-c",
        "echo failed; echo crash > crash.txt; echo cache-crash > target/crash.txt; exit 42",
    ]);
    assert_eq!(out.status.code(), Some(42), "{out:?}");
    let digest: layr_api::RunDigest = serde_json::from_slice(&out.stdout).unwrap();
    let state_id = digest.state_id.unwrap();
    assert_ok(&cli(&["sys", "gc", "--grace-secs", "0"]), "gc");
    let restore = home.join("restore");
    assert_ok(&cli(&["debug", "restore", &state_id, "--out", restore.to_str().unwrap()]), "restore after gc");
    assert_eq!(fs::read_to_string(restore.join("state/crash.txt")).unwrap(), "crash\n");
    assert!(!fs::symlink_metadata(restore.join("state/target")).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_to_string(restore.join("state/target/crash.txt")).unwrap(), "cache-crash\n");
    assert!(!restore.join("state/caller.txt").exists());
    #[cfg(unix)]
    {
        let link = restore.join("state/foreign_link");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), foreign_target);
    }
    let repo = layr_core::Repo::open(&home, "app").unwrap();
    let oid = layr_objects::ObjectId::from_hex(&digest.log_ref.unwrap()).unwrap();
    assert_eq!(repo.pool.get_blob(&oid).unwrap(), b"failed\n");
    repo.db
        .write(|tx| {
            Ok(tx.execute_batch("CREATE TRIGGER reject_log BEFORE INSERT ON run_logs BEGIN SELECT RAISE(FAIL, 'test'); END;")?)
        })
        .unwrap();
    let failed_log = cli(&["--json", "run", "--", "sh", "-c", "echo failure; exit 43"]);
    assert_eq!(failed_log.status.code(), Some(43), "{failed_log:?}");
    let digest: layr_api::RunDigest = serde_json::from_slice(&failed_log.stdout).unwrap();
    assert!(digest.log_ref.is_none() && digest.exit_code == 43);
    let _ = fs::remove_dir_all(base);
}

#[test]
fn work_run_pins_input_before_waiting_and_never_certifies_head() {
    use std::{process::Stdio, thread::sleep, time::Duration};
    let home = tmp_dir("work-run");
    let line = home.join("projects/example/lines/main");
    layr_ok(&home, None, &["new", "example"]);
    let run = |args: &[&str]| run_layr(&home, Some(&line), args);
    let digest = |out: Output| {
        serde_json::from_slice::<serde_json::Value>(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
    };
    fs::write(
        line.join("layr.toml"),
        r#"
[checks.smoke]
command = "cat value && grep -q '^1$' value"
inputs = ["value"]
tools = []

[checks.cached]
command = "true"
save_caches = true
"#,
    )
    .unwrap();
    let file = line.join("value");
    fs::write(&file, "1\n").unwrap();
    assert_ok(&run(&["snap", "-m", "baseline"]), "commit");
    let check = ["--json", "run", "--check", "smoke"];
    let baseline = digest(run(&check));
    assert_eq!(baseline["run"]["freshness"], "current");
    let head_oid = baseline["commit_oid"].as_str().unwrap();
    let head_short = &head_oid[..10];
    let tree_short = &baseline["run"]["tree"].as_str().unwrap()[..10];
    assert_ne!(head_short, tree_short);

    // Human output must report a single summary line with the real commit OID (never the tree SHA)
    // across executed commit runs, SKIPPED_UNCHANGED runs, and `--work` (`work_base=`) runs.
    let human_exec = run(&["run", "--", "true"]);
    assert!(human_exec.status.success(), "{human_exec:?}");
    let exec_err = String::from_utf8_lossy(&human_exec.stderr);
    assert_eq!(exec_err.matches(&format!("commit={head_short}")).count(), 1, "{exec_err}");
    assert_eq!(exec_err.matches("workspace=").count(), 1, "{exec_err}");
    assert!(!exec_err.contains("[run-") && !exec_err.contains(tree_short), "{exec_err}");
    assert!(exec_err.contains("workspace=current id=run-"), "{exec_err}");

    let human_skipped = run(&["run", "--check", "smoke"]);
    assert!(human_skipped.status.success(), "{human_skipped:?}");
    let skipped_err = String::from_utf8_lossy(&human_skipped.stderr);
    assert!(skipped_err.contains("SKIPPED_UNCHANGED"), "{skipped_err}");
    assert_eq!(skipped_err.matches(&format!("commit={head_short}")).count(), 1, "{skipped_err}");
    assert_eq!(skipped_err.matches("workspace=").count(), 1, "{skipped_err}");
    assert!(!skipped_err.contains("[run-") && !skipped_err.contains(tree_short), "{skipped_err}");
    assert!(skipped_err.contains("workspace=current id=run-"), "{skipped_err}");

    fs::write(&file, "2\n").unwrap();
    let human_stale = run(&["run", "--check", "smoke"]);
    assert!(human_stale.status.success(), "{human_stale:?}");
    let stale_err = String::from_utf8_lossy(&human_stale.stderr);
    assert!(stale_err.contains("SKIPPED_UNCHANGED") && stale_err.contains("workspace=stale id=run-"), "{stale_err}");

    let human_work = run(&["run", "--work", "--check", "smoke"]);
    assert_eq!(human_work.status.code(), Some(1), "{human_work:?}");
    let work_err = String::from_utf8_lossy(&human_work.stderr);
    assert!(work_err.contains(&format!("work_base={head_short}")), "{work_err}");
    assert_eq!(work_err.matches("workspace=").count(), 1, "{work_err}");
    assert!(!work_err.contains("commit=") && !work_err.contains("[run-"), "{work_err}");
    assert!(work_err.contains("workspace=current id=run-"), "{work_err}");

    let human_work_cached = run(&["run", "--work", "--check", "cached"]);
    assert!(human_work_cached.status.success(), "{human_work_cached:?}");
    let work_cached_err = String::from_utf8_lossy(&human_work_cached.stderr);
    assert!(
        work_cached_err.contains("work_base=") && work_cached_err.contains("workspace=current cache_publication=skipped id=run-"),
        "{work_cached_err}"
    );

    let head = digest(run(&check));
    assert_eq!(head["skipped"], true);
    assert_eq!(head["run"]["freshness"], "stale");
    // Explicit commit run does not compare against the dirty active line and prints the commit OID
    // (not the tree OID) on the `[run-...]` receipt line without `workspace=`.
    let commit_oid = head["commit_oid"].as_str().unwrap();
    let tree_oid = head["run"]["tree"].as_str().unwrap();
    assert_ne!(&commit_oid[..10], &tree_oid[..10]);
    let explicit = run(&["run", commit_oid, "--", "true"]);
    assert_ok(&explicit, "explicit commit run");
    let explicit_stderr = String::from_utf8_lossy(&explicit.stderr);
    let receipt = explicit_stderr.lines().find(|l| l.starts_with("[run-")).expect("receipt line");
    assert!(receipt.contains(&format!("commit={}", &commit_oid[..10])), "{receipt}");
    assert!(!receipt.contains("workspace="), "{receipt}");
    // Dirty active line run prints commit OID + workspace=stale; `--work` prints work=<tree> + current.
    let dirty_head = run(&["run", "--check", "smoke"]);
    assert_ok(&dirty_head, "dirty head check");
    let dirty_receipt =
        String::from_utf8_lossy(&dirty_head.stderr).lines().find(|l| l.starts_with("[run-")).expect("dirty receipt").to_owned();
    assert!(dirty_receipt.contains(&format!("commit={} workspace=stale", &commit_oid[..10])), "{dirty_receipt}");
    let work = digest(run(&["--json", "run", "--work", "--check", "smoke"]));
    assert_eq!(work["exit_code"], 1);
    assert_eq!(work["tail"][0], "2");
    assert_eq!(work["run"]["freshness"], "current");
    assert_eq!(work["commit_oid"], head["commit_oid"]);
    assert_ne!(work["run"]["tree"], head["run"]["tree"]);
    assert_eq!(digest(run(&check))["skipped"], true);
    for opt in ["--save-caches", "--memo=x", "--bisect=a..b", "--on=peer", "@"] {
        assert!(!run(&["run", "--work", opt, "--", "true"]).status.success(), "{opt}");
    }

    let lease = layr_run::MachineLease::acquire(&home, layr_run::LeaseMode::Exclusive).unwrap();
    let child = Command::new(layr_bin())
        .current_dir(&line)
        .arg("--home")
        .arg(&home)
        .args(["--json", "run", "--work", "--", "sh", "-c", "git status --short && cat value && git fsck --no-dangling"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let queued =
        || fs::read_dir(home.join("leases")).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("wait-"));
    for _ in 0..500 {
        if queued() {
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(queued());
    fs::write(&file, "3\n").unwrap();
    assert_ok(&run(&["sys", "gc", "--grace-secs", "0"]), "gc");
    drop(lease);
    let finished = digest(child.wait_with_output().unwrap());
    assert_eq!(finished["run"]["snapshot"], work["run"]["snapshot"]);
    assert_ne!(finished["run"]["id"], work["run"]["id"]);
    assert_eq!(finished["exit_code"], 0);
    assert_eq!(finished["run"]["freshness"], "stale");
    assert!(finished["tail"].as_array().unwrap().iter().any(|s| s == "2"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "3\n");
    let noise = digest(run(&[
        "--json",
        "run",
        "--",
        "sh",
        "-c",
        "yes warning: | head -30; echo 'error: E0308'; yes data | head -50; exit 7",
    ]));
    assert_eq!(noise["exit_code"], 7);
    assert_eq!(noise["signal_lines"][0], "error: E0308");
    assert_eq!(noise["signal_lines"][1], "warning: (×30)");
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn work_run_validates_build_against_the_frozen_inputs() {
    let home = tmp_dir("run-adapter");
    let root = home.join("projects/example/lines/main");
    layr_ok(&home, None, &["new", "example"]);
    let run = |args: &[&str]| run_layr(&home, Some(&root), args);
    let config = root.join("layr.toml");
    fs::write(
        &config,
        "[caches.deps]\npath='node_modules'\nadapter='pnpm'\n[caches.other]\npath='out[1]'\n[checks.ok]\ncommand='true'\n",
    )
    .unwrap();
    let lock = root.join("pnpm-lock.yaml");
    fs::write(&lock, "lockfileVersion: '9.0'\n").unwrap();
    assert_ok(&run(&["snap", "-m", "baseline"]), "commit");
    // A pnpm install: pnpm's record of the lockfile it installed from.
    let seed = run(&[
        "run",
        "--save-caches",
        "--",
        "sh",
        "-c",
        "mkdir -p node_modules/.pnpm && cp pnpm-lock.yaml node_modules/.pnpm/lock.yaml && echo old >node_modules/marker",
    ]);
    assert_ok(&seed, "seed");
    assert!(!String::from_utf8_lossy(&seed.stderr).contains("not saved"), "{seed:?}");
    let check = ["run", "--work", "--", "test", "-f", "node_modules/marker"];
    assert_ok(&run(&check), "same lockfile");
    let status = run(&["run", "--work", "--", "sh", "-c", "touch out1; git status --porcelain"]);
    assert_eq!(assert_ok(&status, "clean cache links"), "?? out1\n");
    assert!(!layr_core::resolve_line_git_dir(&root).unwrap().join("info/exclude").exists());
    fs::write(lock, "lockfileVersion: '9.1'\n").unwrap();
    assert_eq!(run(&check).status.code(), Some(1));
    fs::write(config, "[checks.ok]\ncommand='false'\n").unwrap();
    let changed = run(&["run", "--work", "--check", "ok"]);
    assert!(!changed.status.success() && String::from_utf8_lossy(&changed.stderr).contains("layr.toml"));
    fs::remove_dir_all(home).unwrap();
}
