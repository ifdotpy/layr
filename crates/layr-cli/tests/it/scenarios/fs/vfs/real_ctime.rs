//! LayrFS keeps a real `ctime` and directory times, yet no command trusts the stat keys of a FUSE
//! mount, LayrFS or foreign: each one reads the bytes again.
// # ci: macos overlayfs
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::support::{Host, layr_bin, sandbox_for};
use layr_testkit::{Backend, Sandbox};

/// Rewrite `path` in place with same-size bytes and put its old `mtime` back.
fn backdated_rewrite(path: &Path, bytes: &str) {
    let mtime = fs::metadata(path).unwrap().modified().unwrap();
    fs::write(path, bytes).unwrap();
    fs::File::options().write(true).open(path).unwrap().set_modified(mtime).unwrap();
    assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), mtime);
}

/// Keys are trusted only outside the one-second racy window, so each check waits it out.
fn settle() {
    std::thread::sleep(Duration::from_millis(2100));
}

/// A demo project whose `main` line tracks `files`, forked to a LayrFS line `live`.
fn project(sb: &Sandbox, files: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    for (name, bytes) in files {
        fs::write(main.join(name), bytes).unwrap();
    }
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();
    sb.layr(layr_bin(), Some(&main), ["fork", "live"]).ok().unwrap();
    (main.clone(), main.with_file_name("live"))
}

/// A foreign `fuse-overlayfs` mount over `dir`, unmounted on drop even when an assertion fails.
struct Foreign(PathBuf);

impl Foreign {
    fn mount(sb: &Sandbox, dir: &Path) -> Option<Self> {
        if !Command::new("fuse-overlayfs").arg("--version").output().is_ok_and(|o| o.status.success()) {
            eprintln!("skipping: fuse-overlayfs unavailable");
            return None;
        }
        let (upper, work) = (sb.home().join("foreign/upper"), sb.home().join("foreign/work"));
        for d in [&upper, &work] {
            fs::create_dir_all(d).unwrap();
        }
        let opts = format!("lowerdir={},upperdir={},workdir={}", dir.display(), upper.display(), work.display());
        let mounted = sb.cmd("fuse-overlayfs", None, ["-o", &opts, &dir.to_string_lossy()]).run().unwrap();
        assert!(mounted.success, "{}", mounted.stderr);
        Some(Self(dir.to_path_buf()))
    }
}

impl Drop for Foreign {
    fn drop(&mut self) {
        let _ = Command::new("fusermount3").arg("-uz").arg(&self.0).status();
    }
}

/// `status` in `dir` sees every same-size rewrite that puts the old `mtime` back, and keeps no
/// stat key for `line`.
fn status_sees_backdated_rewrites(sb: &Sandbox, line: &str, dir: &Path) {
    let repo = layr_core::Repo::open(sb.home(), "demo").unwrap();
    let rows = || -> i64 {
        repo.db.read(|c| Ok(c.query_row("SELECT count(*) FROM stat_cache WHERE line_name = ?1", [line], |r| r.get(0))?)).unwrap()
    };
    let status = || {
        let out = sb.layr(layr_bin(), Some(dir), ["--json", "status"]).run().unwrap();
        assert!(out.success, "{}\n{}", out.stdout, out.stderr);
        out.stdout.contains("tracked")
    };
    assert!(!layr_objects::fsutil::path_has_trusted_ctime(dir));
    fs::write(dir.join("tracked"), "BBBB").unwrap();
    settle();
    assert!(status());
    assert_eq!(rows(), 0, "a FUSE mount gets no stat keys");
    backdated_rewrite(&dir.join("tracked"), "AAAA");
    settle();
    assert!(!status(), "the rewrite back to HEAD is seen");
    backdated_rewrite(&dir.join("tracked"), "BBBB");
    settle();
    assert!(status(), "the second rewrite is seen too");
    assert_eq!(rows(), 0, "a FUSE mount gets no stat keys");
}

/// LayrFS advances `ctime` on a rewrite that puts the old `mtime` back, and a directory's `mtime`
/// on every entry it gains, loses or renames. `status` still reads every file again.
fn a_backdated_same_size_rewrite_on_layrfs_is_never_missed(backend: Backend) {
    let sb = sandbox_for("real-ctime", backend);
    let _host = Host::for_backend(&sb, backend);
    let (_, live) = project(&sb, &[("tracked", "AAAA")]);
    let repo = layr_core::Repo::open(sb.home(), "demo").unwrap();
    assert_eq!(repo.get_line("live").unwrap().unwrap().mount_kind, "fuse");
    status_sees_backdated_rewrites(&sb, "live", &live);

    let ctime = |p: &Path| {
        let m = fs::metadata(p).unwrap();
        (m.ctime(), m.ctime_nsec())
    };
    let before = ctime(&live.join("tracked"));
    backdated_rewrite(&live.join("tracked"), "CCCC");
    assert!(ctime(&live.join("tracked")) > before, "the rewrite advances ctime");
    let dir = live.join("dir");
    fs::create_dir(&dir).unwrap();
    let ops: [(&str, &dyn Fn()); 4] = [
        ("create", &|| fs::write(dir.join("a"), "a").unwrap()),
        ("rename", &|| fs::rename(dir.join("a"), dir.join("b")).unwrap()),
        ("unlink", &|| fs::remove_file(dir.join("b")).unwrap()),
        ("mkdir", &|| fs::create_dir(dir.join("sub")).unwrap()),
    ];
    for (what, op) in ops {
        let mtime = fs::metadata(&dir).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        op();
        assert!(fs::metadata(&dir).unwrap().modified().unwrap() > mtime, "{what} advances the directory's mtime");
    }
}
layr_testkit::backends!(backdated_rewrite_on_layrfs, [fuse], a_backdated_same_size_rewrite_on_layrfs_is_never_missed);

/// `layr-cc`, through the host's daemon and in its own process, never reuses a digest on a FUSE
/// mount, LayrFS or foreign: a same-size header rewrite that puts the old `mtime` back is a miss.
fn a_backdated_header_rewrite_on_fuse_misses_the_action_cache(backend: Backend) {
    if !Command::new("cc").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: cc unavailable");
        return;
    }
    let sb = sandbox_for("real-ctime-cc", backend);
    let _host = Host::for_backend(&sb, backend);
    let (main, live) = project(&sb, &[("a.c", "#include \"h.h\"\nint v = V;\n"), ("h.h", "#define V 1\n")]);
    let wrapper = sb.home().join("layr-cc");
    std::os::unix::fs::symlink(layr_bin(), &wrapper).unwrap();
    let rounds = |dir: &Path, first_round: u32| {
        let hits = || -> u64 {
            let out = sb.layr(layr_bin(), Some(dir), ["cache", "stats", "--json"]).ok().unwrap();
            serde_json::from_str::<serde_json::Value>(&out.stdout).unwrap()["action_cache"]["hits"].as_u64().unwrap()
        };
        for (round, daemon) in [(first_round, true), (first_round + 1, false)] {
            let compile = || {
                let mut cmd = sb.cmd(&wrapper, Some(dir), ["cc", "-c", "a.c", "-o", "a.o"]).env("LAYR_ROOT", sb.layr_root());
                if !daemon {
                    cmd = cmd.env("LAYR_CC_NO_DAEMON", "1");
                }
                let out = cmd.run().unwrap();
                assert!(out.success, "{}\n{}", out.stdout, out.stderr);
                fs::read(dir.join("a.o")).unwrap()
            };
            backdated_rewrite(&dir.join("h.h"), &format!("#define V {round}\n"));
            settle();
            let first = compile();
            let before = hits();
            assert_eq!(compile(), first);
            assert_eq!(hits(), before + 1, "daemon={daemon}: an unchanged header is a hit");
            backdated_rewrite(&dir.join("h.h"), &format!("#define V {}\n", round + 5));
            settle();
            assert_ne!(compile(), first, "daemon={daemon}: the rewritten header is compiled");
            assert_eq!(hits(), before + 1, "daemon={daemon}: the rewritten header is a miss");
        }
    };
    rounds(&live, 1);
    let Some(_foreign) = Foreign::mount(&sb, &main) else { return };
    rounds(&main, 3);
}
layr_testkit::backends!(backdated_header_on_fuse, [fuse], a_backdated_header_rewrite_on_fuse_misses_the_action_cache);

/// A foreign FUSE mount over a line gets no stat keys either, and `status` there sees every
/// backdated rewrite.
fn a_foreign_fuse_mount_is_never_trusted(backend: Backend) {
    let sb = sandbox_for("foreign-fuse", backend);
    let _host = Host::for_backend(&sb, backend);
    let (main, _) = project(&sb, &[("tracked", "AAAA")]);
    let Some(_foreign) = Foreign::mount(&sb, &main) else { return };
    status_sees_backdated_rewrites(&sb, "main", &main);
}
layr_testkit::backends!(foreign_fuse_is_untrusted, [fuse], a_foreign_fuse_mount_is_never_trusted);
