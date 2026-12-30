//! A `run --work` slot belongs to one line instance and holds only builds whose changed inputs it records.
// # ci: macos overlayfs
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::support::{Host, layr_bin, sandbox_for};
use layr_testkit::{Backend, Sandbox};

struct Line {
    sb: Sandbox,
    main: PathBuf,
    _host: Option<Host>,
}

impl Line {
    /// A project with one Cargo cache, on `backend`, with a host when the backend needs one.
    fn new(label: &str, backend: Backend) -> Self {
        let sb = sandbox_for(label, backend);
        sb.layr(layr_bin(), None, ["init", "app"]).ok().unwrap();
        let main = sb.home().join("projects/app/lines/main");
        let _host = Host::for_backend(&sb, backend);
        fs::write(main.join("layr.toml"), "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n").unwrap();
        Self { sb, main, _host }
    }

    fn line(&self, name: &str) -> PathBuf {
        self.main.with_file_name(name)
    }

    fn layr(&self, cwd: &Path, args: &[&str]) -> layr_testkit::Outcome {
        self.sb.layr(layr_bin(), Some(cwd), args).run().unwrap()
    }

    fn ok(&self, cwd: &Path, args: &[&str]) -> layr_testkit::Outcome {
        let out = self.layr(cwd, args);
        assert!(out.success, "{args:?}: {}\n{}", out.stdout, out.stderr);
        out
    }

    fn work(&self, cwd: &Path, script: &str) -> layr_testkit::Outcome {
        self.layr(cwd, &["run", "--work", "--", "sh", "-c", script])
    }

    fn repo(&self) -> layr_core::Repo {
        layr_core::Repo::open(self.sb.home(), "app").unwrap()
    }

    fn slots(&self, line: &str) -> PathBuf {
        let key = self.repo().get_line(line).unwrap().unwrap().storage_key().to_owned();
        self.sb.home().join("projects/app/caches").join(layr_core::WORK_SLOTS_DIR).join(key)
    }
}

fn cargo_available() -> bool {
    Command::new("cargo").arg("--version").output().is_ok_and(|o| o.status.success())
}

/// A slot saved by an earlier format is labeled with the commit it ran at, not the commit its
/// outputs were built for. The current reader never opens one. An older client may, so `sys gc`
/// keeps it while its line lives.
fn legacy_slots_are_never_read(backend: Backend) {
    let fx = Line::new("legacy-slot", backend);
    fs::write(fx.main.join("input"), "A").unwrap();
    fx.ok(&fx.main, &["snap", "-m", "A"]);
    let line = fx.repo().get_line("main").unwrap().unwrap();
    let head = &line.layer_heads["main"];
    let scope = blake3::hash(b"0\0cargo").to_hex()[..16].to_owned();
    let legacy = fx
        .sb
        .home()
        .join("projects/app/caches/.work-slots")
        .join(line.storage_key())
        .join(format!("{scope}-{}", &blake3::hash(head.as_bytes()).to_hex()[..16]));
    fs::create_dir_all(legacy.join("debug")).unwrap();
    fs::write(legacy.join("debug/legacy"), "built at another commit").unwrap();
    let platform = layr_cache::PlatformKey::for_workspace("cargo", &fx.main);
    fs::write(
        legacy.join(".layr-work-slot.json"),
        serde_json::json!({
            "commit_oid": head, "platform": platform, "dirty_paths": [], "baseline_mtime": 1,
        })
        .to_string(),
    )
    .unwrap();
    fs::File::create(legacy.with_extension("lock")).unwrap();

    let out = fx.work(&fx.main, "test ! -e target/debug/legacy && mkdir -p target/debug && echo new >target/debug/new");
    assert!(out.success && out.stderr.contains("work_slots_saved=1"), "{}", out.stderr);
    assert!(fx.work(&fx.main, "test -f target/debug/new && test ! -e target/debug/legacy").success);
    fx.ok(&fx.main, &["sys", "gc", "--grace-secs", "0"]);
    assert!(legacy.join("debug/legacy").is_file());
    assert!(fx.slots("main").is_dir());
}

layr_testkit::backends!(legacy_slots, [plain, btrfs, overlayfs, fuse, apfs], legacy_slots_are_never_read);

/// A run queued behind the machine lease saves into the line instance it captured its input
/// from. When that line is closed and forked again meanwhile, the new line never sees its output,
/// and a run queued on the new line proceeds with the first one when the lease is released.
fn a_queued_run_keeps_its_line_instance(backend: Backend) {
    let fx = Line::new("queued-slot", backend);
    fx.ok(&fx.main, &["snap", "-m", "base"]);
    fx.ok(&fx.main, &["fork", "feat"]);
    let lease = layr_run::MachineLease::acquire(fx.sb.home(), layr_run::LeaseMode::Exclusive).unwrap();
    let queued = || {
        fs::read_dir(fx.sb.home().join("leases"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("wait-"))
            .count()
    };
    let queue = |script: &str| {
        let waiting = queued() + 1;
        let child = Command::new(layr_bin())
            .current_dir(fx.line("feat"))
            .env("LAYR_HOME", fx.sb.home())
            .env("LAYR_ROOT", fx.sb.layr_root())
            .args(["run", "--work", "--", "sh", "-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        for _ in 0..500 {
            if queued() == waiting {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(queued(), waiting, "the run must wait for the lease");
        child
    };
    let first = queue("mkdir -p target/debug && echo from-first >target/debug/first");
    fx.ok(&fx.main, &["close", "feat"]);
    fx.ok(&fx.main, &["fork", "feat"]);
    let second = queue("test ! -e target/debug/first && mkdir -p target/debug && echo from-second >target/debug/second");
    drop(lease);
    let [first, second] = [first, second].map(|c| c.wait_with_output().unwrap());
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(first.status.success() && !stderr.contains("work_slots_saved"), "{stderr}");
    assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
    let next = fx.work(&fx.line("feat"), "test ! -e target/debug/first");
    assert!(next.success, "the replacement line read the closed line's slot: {}", next.stderr);
}

layr_testkit::backends!(queued_slot, [plain, btrfs, fuse], a_queued_run_keeps_its_line_instance);

/// A save never replaces a slot that a restore is still reading. It skips, and the next run saves.
fn a_slot_in_use_is_kept(backend: Backend) {
    let fx = Line::new("held-slot", backend);
    fs::write(fx.main.join("input"), "A").unwrap();
    fx.ok(&fx.main, &["snap", "-m", "A"]);
    let out = fx.work(&fx.main, "mkdir -p target/debug && echo A >target/debug/out");
    assert!(out.stderr.contains("work_slots_saved=1"), "{}", out.stderr);
    let slots = fx.slots("main");
    let lock =
        fs::read_dir(&slots).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "lock")).unwrap();
    let meta = || fs::read_to_string(lock.with_extension("").join(".layr-cache-meta.json")).unwrap();
    let saved = meta();

    let reader = fs::File::open(&lock).unwrap();
    reader.lock_shared().unwrap();
    fs::write(fx.main.join("input"), "B").unwrap();
    fx.ok(&fx.main, &["snap", "-m", "B"]);
    let out = fx.work(&fx.main, "mkdir -p target/debug && echo B >target/debug/out");
    assert!(out.success && !out.stderr.contains("work_slots_saved"), "{}", out.stderr);
    assert_eq!(meta(), saved, "a held slot was replaced");
    assert_eq!(fs::read_to_string(lock.with_extension("").join("debug/out")).unwrap(), "A\n");
    drop(reader);
    let out = fx.work(&fx.main, "mkdir -p target/debug && echo B >target/debug/out");
    assert!(out.stderr.contains("work_slots_saved=1"), "{}", out.stderr);
    assert_ne!(meta(), saved);
}

layr_testkit::backends!(held_slot, [plain, btrfs, fuse], a_slot_in_use_is_kept);

/// `sys gc` removes the slots of a closed line, in either format, only when no reader holds one.
fn gc_keeps_a_slot_in_use(backend: Backend) {
    let fx = Line::new("gc-slot", backend);
    fx.ok(&fx.main, &["snap", "-m", "A"]);
    fx.ok(&fx.main, &["fork", "feat"]);
    let out = fx.work(&fx.line("feat"), "mkdir -p target/debug && echo A >target/debug/out");
    assert!(out.stderr.contains("work_slots_saved=1"), "{}", out.stderr);
    let slots = fx.slots("feat");
    let slot = fs::read_dir(&slots).unwrap().flatten().map(|e| e.path()).find(|p| p.join("debug/out").is_file()).unwrap();
    let legacy = slots.join("0000000000000000-0000000000000000");
    fs::create_dir_all(&legacy).unwrap();
    let readers = [&slot, &legacy].map(|slot| {
        let reader =
            fs::File::options().read(true).write(true).create(true).truncate(false).open(slot.with_extension("lock")).unwrap();
        reader.lock_shared().unwrap();
        reader
    });
    fx.ok(&fx.main, &["close", "feat"]);
    let gc = || fx.ok(&fx.main, &["sys", "gc", "--grace-secs", "0"]);
    gc();
    assert!(slot.join("debug/out").is_file() && legacy.is_dir(), "gc removed a slot in use");
    let [current, old] = readers;
    drop(current);
    gc();
    assert!(slots.is_dir() && legacy.is_dir(), "gc must keep store while legacy slot lock is held");
    drop(old);
    gc();
    assert!(!slots.exists(), "gc must remove store once all slot locks are released");
}

layr_testkit::backends!(gc_slot, [plain, btrfs, fuse], gc_keeps_a_slot_in_use);

/// Write a binary crate whose `src/main.rs` prints `A1`.
fn hello(fx: &Line) {
    fs::write(fx.main.join("Cargo.toml"), "[package]\nname = \"hello\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::create_dir_all(fx.main.join("src")).unwrap();
    fs::write(fx.main.join("src/a.rs"), "fn main() { println!(\"A1\"); }\n").unwrap();
    fs::write(fx.main.join("src/z.rs"), "fn main() { println!(\"Z1\"); }\n").unwrap();
}

const BUILD: &str = "cargo build --offline -q && ./target/debug/hello";

/// A command that retargets a tracked source link and builds through it leaves outputs of the
/// other target in the slot. The next run must rebuild them from the committed link.
fn a_retargeted_source_link_is_rebuilt(backend: Backend) {
    if !cargo_available() {
        return eprintln!("skipping: cargo unavailable");
    }
    let fx = Line::new("slot-link", backend);
    hello(&fx);
    std::os::unix::fs::symlink("a.rs", fx.main.join("src/main.rs")).unwrap();
    fx.ok(&fx.main, &["snap", "-m", "link"]);
    let out = fx.work(&fx.main, &format!("rm src/main.rs && ln -s z.rs src/main.rs && {BUILD} && touch target/kept"));
    assert!(
        out.success && out.stdout.contains("Z1") && out.stderr.contains("work_slots_saved=1"),
        "{}\n{}",
        out.stdout,
        out.stderr
    );
    // The slot is restored, so the rebuild is not a cold one.
    let out = fx.work(&fx.main, &format!("test -f target/kept && {BUILD}"));
    assert!(out.success && out.stdout.contains("A1"), "ran the retargeted build: {}\n{}", out.stdout, out.stderr);
}

layr_testkit::backends!(slot_link, [plain, btrfs, fuse], a_retargeted_source_link_is_rebuilt);

/// A command that builds from a temporary rewrite of a source and reverts it (updating mtime)
/// leaves outputs of the rewrite in the slot. The next run must rebuild them.
fn a_temporary_overwrite_is_rebuilt(backend: Backend) {
    if !cargo_available() {
        return eprintln!("skipping: cargo unavailable");
    }
    let fx = Line::new("slot-overwrite", backend);
    hello(&fx);
    fs::copy(fx.main.join("src/a.rs"), fx.main.join("src/main.rs")).unwrap();
    fx.ok(&fx.main, &["snap", "-m", "A"]);
    let out = fx.work(&fx.main, &format!(
        "cp -p src/main.rs ref && sed s/A/Z/ ref >src/main.rs && {BUILD} && sleep 0.02 && cat ref >src/main.rs && rm ref && touch target/kept"));
    assert!(
        out.success && out.stdout.contains("Z1") && out.stderr.contains("work_slots_saved=1"),
        "{}\n{}",
        out.stdout,
        out.stderr
    );
    let out = fx.work(&fx.main, &format!("test -f target/kept && {BUILD}"));
    assert!(out.success && out.stdout.contains("A1"), "ran the temporary build: {}\n{}", out.stdout, out.stderr);
}

layr_testkit::backends!(slot_overwrite, [plain, btrfs, fuse], a_temporary_overwrite_is_rebuilt);

/// A command that leaves a modified tracked file in the ephemeral workspace after building
/// records it as an obligation so the next run rebuilds from HEAD.
fn a_modified_source_in_run_is_rebuilt(backend: Backend) {
    if !cargo_available() {
        return eprintln!("skipping: cargo unavailable");
    }
    let fx = Line::new("slot-moved-dir", backend);
    hello(&fx);
    fs::copy(fx.main.join("src/a.rs"), fx.main.join("src/main.rs")).unwrap();
    fx.ok(&fx.main, &["snap", "-m", "A"]);
    let out = fx.work(&fx.main, &format!("sed s/A/Z/ src/a.rs >src/main.rs && {BUILD} && touch target/kept"));
    assert!(
        out.success && out.stdout.contains("Z1") && out.stderr.contains("work_slots_saved=1"),
        "{}\n{}",
        out.stdout,
        out.stderr
    );
    let out = fx.work(&fx.main, &format!("test -f target/kept && {BUILD}"));
    assert!(out.success && out.stdout.contains("A1"), "ran the replacement build: {}\n{}", out.stdout, out.stderr);
}

layr_testkit::backends!(slot_moved_dir, [plain, btrfs, fuse], a_modified_source_in_run_is_rebuilt);

/// A slot holds outputs of the toolchain they were selected for. A compiler replaced while the
/// command runs keeps the run from saving one.
fn a_toolchain_swapped_during_a_run_keeps_no_slot(backend: Backend) {
    let fx = Line::new("slot-swapped-tool", backend);
    let rustc = fx.sb.shim_version_tool("rustc", "rustc 1.90.0 (A)").unwrap();
    fx.ok(&fx.main, &["snap", "-m", "A"]);
    let out = fx.work(
        &fx.main,
        &format!(
            "mkdir -p target/debug && echo A >target/debug/out && printf '#!/bin/sh\\necho rustc 1.90.0 B\\n' >{}",
            rustc.display()
        ),
    );
    assert!(out.success && !out.stderr.contains("work_slots_saved"), "{}", out.stderr);
    let out = fx.work(&fx.main, "test ! -e target/debug/out && mkdir -p target/debug && echo B >target/debug/out");
    assert!(out.success && out.stderr.contains("work_slots_saved=1"), "{}", out.stderr);
}

layr_testkit::backends!(slot_swapped_tool, [plain, btrfs, fuse], a_toolchain_swapped_during_a_run_keeps_no_slot);
