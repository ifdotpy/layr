//! End-to-end `layr git ref` (`set`, `list`, `delete`) and `layr git tag` CLI scenarios.
// # ci: macos overlayfs

use std::fs;

use crate::support::{layr_bin, sandbox};

/// Create, list, and delete mutable refs while verifying tags remain immutable.
#[test]
fn git_ref_and_tag_lifecycle() {
    let sb = sandbox("git-ref-tag");
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    fs::write(main.join("hello.txt"), "hi\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "initial"]).ok().unwrap();

    sb.layr(layr_bin(), Some(&main), ["git", "tag", "v0.1.0"])
        .ok()
        .unwrap();
    sb.layr(layr_bin(), Some(&main), ["git", "ref", "set", "refs/heads/scratch", "@"])
        .ok()
        .unwrap();

    let refs = sb
        .layr(layr_bin(), Some(&main), ["git", "ref", "list", "--json"])
        .ok()
        .unwrap();
    assert!(refs.stdout.contains("refs/tags/v0.1.0"), "missing tag: {}", refs.stdout);
    assert!(refs.stdout.contains("refs/heads/scratch"), "missing ref: {}", refs.stdout);

    // Immutable tag cannot be deleted; mutable branch ref can.
    let del_tag = sb
        .layr(layr_bin(), Some(&main), ["git", "ref", "delete", "refs/tags/v0.1.0"])
        .run()
        .unwrap();
    assert!(!del_tag.success && del_tag.stderr.contains("immutable"), "got stderr: {}", del_tag.stderr);

    sb.layr(layr_bin(), Some(&main), ["git", "ref", "delete", "refs/heads/scratch"])
        .ok()
        .unwrap();

    let after = sb
        .layr(layr_bin(), Some(&main), ["git", "ref", "list", "--json"])
        .ok()
        .unwrap();
    assert!(
        !after.stdout.contains("refs/heads/scratch"),
        "deleted ref still listed: {}",
        after.stdout
    );
}

/// Landing `main` while an older FUSE line has `main` checked out preserves HEAD and warns with age plus detach/remount hints.
#[test]
#[cfg(unix)]
fn live_fuse_line_on_main_warns_with_age_and_detach_hint() {
    let sb = sandbox("fuse-main-warn");
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    crate::support::legacy_mirrors(&layr_core::Repo::open(sb.home(), "demo").unwrap());
    let main = sb.home().join("projects/demo/lines/main");
    fs::write(main.join("a.txt"), "base\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();
    sb.layr(layr_bin(), Some(&main), ["fork", "stale-fuse"]).ok().unwrap();
    let stale = sb.home().join("projects/demo/lines/stale-fuse");

    // Simulate a 12-day-old attached FUSE line (live `.git` link -> mirror) whose mirror HEAD points at `refs/heads/main`.
    let repo = layr_core::Repo::open(sb.home(), "demo").unwrap();
    let rec = repo.get_line("stale-fuse").unwrap().unwrap();
    let mirror = repo.project_dir.join("git").join(format!("{}.git", rec.storage_key()));
    fs::create_dir_all(mirror.parent().unwrap()).unwrap();
    fs::rename(stale.join(".git"), &mirror).unwrap();
    std::os::unix::fs::symlink(&mirror, stale.join(".git")).unwrap();
    fs::write(mirror.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let old_ts = layr_core::now_unix() - 12 * 86_400;
    let conn = rusqlite::Connection::open(repo.project_dir.join("meta.sqlite")).unwrap();
    conn.execute("UPDATE lines SET mount_kind = 'fuse', is_attached = 1, created_at = ?1 WHERE name = 'stale-fuse'", [old_ts]).unwrap();
    drop(conn);

    sb.layr(layr_bin(), Some(&main), ["fork", "work"]).ok().unwrap();
    let work = sb.home().join("projects/demo/lines/work");
    fs::write(work.join("a.txt"), "next\n").unwrap();
    sb.layr(layr_bin(), Some(&work), ["snap", "-m", "next"]).ok().unwrap();
    let landed = sb.layr(layr_bin(), Some(&work), ["land", "--close"]).ok().unwrap();
    assert!(landed.stderr.contains("warning: main is checked out in live line 'stale-fuse' (12d old), preserving HEAD"), "{}", landed.stderr);
    assert!(landed.stderr.contains("layr close stale-fuse") && landed.stderr.contains("checkout --detach"), "{}", landed.stderr);
    assert_eq!(fs::read_to_string(mirror.join("HEAD")).unwrap().trim(), "ref: refs/heads/main");

    // When the FUSE line is offline (no managed `.git` link), suggest remount instead of `git -C`.
    fs::remove_file(stale.join(".git")).unwrap();
    sb.layr(layr_bin(), Some(&main), ["fork", "work2"]).ok().unwrap();
    let work2 = sb.home().join("projects/demo/lines/work2");
    fs::write(work2.join("a.txt"), "next2\n").unwrap();
    sb.layr(layr_bin(), Some(&work2), ["snap", "-m", "next2"]).ok().unwrap();
    let landed2 = sb.layr(layr_bin(), Some(&work2), ["land", "--close"]).ok().unwrap();
    assert!(landed2.stderr.contains("remount and detach HEAD") && !landed2.stderr.contains("git -C"), "{}", landed2.stderr);
}
