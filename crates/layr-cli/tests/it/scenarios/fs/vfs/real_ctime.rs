//! LayrFS keeps a real `ctime`, and only a command whose host vouches for the mount trusts it.
// # ci: macos overlayfs
use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::support::{layr_bin, sandbox_for, Host};
use layr_testkit::Backend;

/// Rewrite `path` in place with same-size bytes and put its old `mtime` back.
fn backdated_rewrite(path: &Path, bytes: &str) {
    let mtime = fs::metadata(path).unwrap().modified().unwrap();
    fs::write(path, bytes).unwrap();
    fs::File::options().write(true).open(path).unwrap().set_modified(mtime).unwrap();
    assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), mtime);
}

/// `status` on a LayrFS line reuses stat keys its host vouches for, yet a same-size rewrite that
/// puts the old `mtime` back still shows as changed.
fn a_backdated_same_size_rewrite_on_layrfs_is_never_missed(backend: Backend) {
    let sb = sandbox_for("real-ctime", backend);
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    let host = Host::for_backend(&sb, backend);
    let layr = |args: &[&str]| {
        let out = sb.layr(layr_bin(), Some(&main.with_file_name("live")), args).run().unwrap();
        assert!(out.success, "{args:?}: {}\n{}", out.stdout, out.stderr);
        out.stdout
    };
    fs::write(main.join("tracked"), "AAAA").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();
    sb.layr(layr_bin(), Some(&main), ["fork", "live"]).ok().unwrap();
    let live = main.with_file_name("live");
    let repo = layr_core::Repo::open(sb.home(), "demo").unwrap();
    assert_eq!(repo.get_line("live").unwrap().unwrap().mount_kind, "fuse");
    // No host vouches for the mount in this process, so it never trusts the mount's `ctime`.
    assert!(!layr_objects::fsutil::path_has_trusted_ctime(&live));
    let rows = || -> i64 {
        repo.db.read(|c| Ok(c.query_row("SELECT count(*) FROM stat_cache WHERE line_name = 'live' AND path = 'tracked'", [], |r| r.get(0))?)).unwrap()
    };

    fs::write(live.join("tracked"), "BBBB").unwrap();
    // Keys are trusted only outside the one-second racy window.
    std::thread::sleep(Duration::from_millis(2100));
    assert!(layr(&["--json", "status"]).contains("tracked"));
    assert_eq!(rows(), 1, "the command trusts the mount its host vouches for");

    backdated_rewrite(&live.join("tracked"), "AAAA");
    std::thread::sleep(Duration::from_millis(2100));
    assert!(!layr(&["--json", "status"]).contains("tracked"), "the rewrite back to HEAD is seen");
    backdated_rewrite(&live.join("tracked"), "BBBB");
    assert!(layr(&["--json", "status"]).contains("tracked"), "the second rewrite is seen too");
    drop(host);
}
layr_testkit::backends!(backdated_rewrite_on_layrfs, [fuse], a_backdated_same_size_rewrite_on_layrfs_is_never_missed);

/// `layr-cc`, through the host's daemon and in its own process, reuses digests of sources on a
/// LayrFS line, yet a same-size header rewrite that puts the old `mtime` back is never a hit.
fn a_backdated_header_rewrite_on_layrfs_misses_the_action_cache(backend: Backend) {
    if !std::process::Command::new("cc").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: cc unavailable");
        return;
    }
    let sb = sandbox_for("real-ctime-cc", backend);
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    let _host = Host::for_backend(&sb, backend);
    fs::write(main.join("a.c"), "#include \"h.h\"\nint v = V;\n").unwrap();
    fs::write(main.join("h.h"), "#define V 1\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();
    sb.layr(layr_bin(), Some(&main), ["fork", "live"]).ok().unwrap();
    let live = main.with_file_name("live");
    let wrapper = sb.home().join("layr-cc");
    std::os::unix::fs::symlink(layr_bin(), &wrapper).unwrap();
    let hits = || -> u64 {
        let out = sb.layr(layr_bin(), Some(&live), ["cache", "stats", "--json"]).ok().unwrap();
        serde_json::from_str::<serde_json::Value>(&out.stdout).unwrap()["action_cache"]["hits"].as_u64().unwrap()
    };
    for (round, daemon) in [(1, true), (2, false)] {
        let compile = || {
            let mut cmd = sb.cmd(&wrapper, Some(&live), ["cc", "-c", "a.c", "-o", "a.o"]).env("LAYR_ROOT", sb.layr_root());
            if !daemon { cmd = cmd.env("LAYR_CC_NO_DAEMON", "1"); }
            let out = cmd.run().unwrap();
            assert!(out.success, "{}\n{}", out.stdout, out.stderr);
            fs::read(live.join("a.o")).unwrap()
        };
        let header = format!("#define V {round}\n");
        backdated_rewrite(&live.join("h.h"), &header);
        std::thread::sleep(Duration::from_millis(2100));
        let first = compile();
        let before = hits();
        assert_eq!(compile(), first);
        assert_eq!(hits(), before + 1, "daemon={daemon}: an unchanged header is a hit");
        backdated_rewrite(&live.join("h.h"), &format!("#define V {}\n", round + 5));
        std::thread::sleep(Duration::from_millis(2100));
        assert_ne!(compile(), first, "daemon={daemon}: the rewritten header is compiled");
        assert_eq!(hits(), before + 1, "daemon={daemon}: the rewritten header is a miss");
    }
}
layr_testkit::backends!(backdated_header_on_layrfs, [fuse], a_backdated_header_rewrite_on_layrfs_misses_the_action_cache);

/// A foreign FUSE mount over a line is never trusted, even while the host vouches for its own.
fn a_foreign_fuse_mount_is_never_trusted(backend: Backend) {
    if !std::process::Command::new("fuse-overlayfs").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: fuse-overlayfs unavailable");
        return;
    }
    let sb = sandbox_for("foreign-fuse", backend);
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    let _host = Host::for_backend(&sb, backend);
    fs::write(main.join("tracked"), "AAAA").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();
    sb.layr(layr_bin(), Some(&main), ["fork", "live"]).ok().unwrap();
    let (upper, work) = (sb.home().join("foreign/upper"), sb.home().join("foreign/work"));
    for dir in [&upper, &work] { fs::create_dir_all(dir).unwrap(); }
    let opts = format!("lowerdir={},upperdir={},workdir={}", main.display(), upper.display(), work.display());
    let mounted = sb.cmd("fuse-overlayfs", None, ["-o", &opts, &main.to_string_lossy()]).run().unwrap();
    assert!(mounted.success, "{}", mounted.stderr);
    let unmount = || { let _ = sb.cmd("fusermount3", None, ["-uz", &main.to_string_lossy()]).run(); };

    fs::write(main.join("tracked"), "BBBB").unwrap();
    std::thread::sleep(Duration::from_millis(2100));
    let status = sb.layr(layr_bin(), Some(&main), ["--json", "status"]).run().unwrap();
    let repo = layr_core::Repo::open(sb.home(), "demo").unwrap();
    let rows: i64 = repo.db.read(|c| Ok(c.query_row("SELECT count(*) FROM stat_cache WHERE line_name = 'main'", [], |r| r.get(0))?)).unwrap();
    unmount();
    assert!(status.success && status.stdout.contains("tracked"), "{}\n{}", status.stdout, status.stderr);
    assert_eq!(rows, 0, "a foreign FUSE mount gets no stat keys");
}
layr_testkit::backends!(foreign_fuse_is_untrusted, [fuse], a_foreign_fuse_mount_is_never_trusted);
