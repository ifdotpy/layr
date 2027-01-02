//! `status` on a live LayrFS line reads only the paths its host saw written; every other file is
//! its head entry. When the host's lower trees are not the line's heads, every file is read.
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::support::{Host, layr_bin, sandbox_for};
use layr_testkit::{Backend, Cost, CostSnapshot, Sandbox};

/// `(path, kind)` of every change `status` reports in `dir`, and what it cost.
fn status(sb: &Sandbox, dir: &Path) -> (BTreeSet<(String, String)>, CostSnapshot) {
    let (out, cost) = sb.layr(layr_bin(), Some(dir), ["--json", "status"]).measure().unwrap();
    assert!(out.success, "{}\n{}", out.stdout, out.stderr);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let changes = v["changes_by_layer"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|f| f.as_array().unwrap().iter())
        .map(|f| (f["path"].as_str().unwrap().to_owned(), f["kind"].as_str().unwrap().to_owned()))
        .collect();
    (changes, cost)
}

fn set(items: &[(&str, &str)]) -> BTreeSet<(String, String)> {
    items.iter().map(|(p, k)| (p.to_string(), k.to_string())).collect()
}

fn status_reads_only_written_paths(backend: Backend) {
    let sb = sandbox_for("live-status", backend);
    let _host = Host::for_backend(&sb, backend);
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    fs::create_dir_all(main.join("src")).unwrap();
    fs::create_dir_all(main.join("dir")).unwrap();
    for i in 0..200 {
        fs::write(main.join(format!("src/f{i}")), format!("{i}")).unwrap();
    }
    for name in ["edit", "gone", "old", "keep.sh", "dir/a", "dir/b"] {
        fs::write(main.join(name), name).unwrap();
    }
    fs::write(main.join(".gitignore"), "*.log\n").unwrap();
    std::os::unix::fs::symlink("edit", main.join("link")).unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();
    sb.layr(layr_bin(), Some(&main), ["fork", "live"]).ok().unwrap();
    let live = main.with_file_name("live");
    let repo = layr_core::Repo::open(sb.home(), "demo").unwrap();
    assert_eq!(repo.get_line("live").unwrap().unwrap().mount_kind, "fuse");

    let (changes, cost) = status(&sb, &live);
    assert!(changes.is_empty(), "{changes:?}");
    // A clean live line stats nothing: every file is its head entry.
    assert_eq!((cost.get(Cost::FilesHashed), cost.get(Cost::FilesStat)), (0, 0));

    // A newly created directory whose leaves are snapped must leave dirty_paths empty
    // so an immediate second `status` stats and hashes zero files.
    fs::create_dir_all(live.join("fresh_dir/nested")).unwrap();
    fs::write(live.join("fresh_dir/nested/x.txt"), "hello").unwrap();
    sb.layr(layr_bin(), Some(&live), ["snap", "-m", "add fresh_dir"]).ok().unwrap();
    let (changes, cost) = status(&sb, &live);
    assert!(changes.is_empty(), "expected clean line after snapping new dir, got {changes:?}");
    assert_eq!((cost.get(Cost::FilesHashed), cost.get(Cost::FilesStat)), (0, 0));

    fs::write(live.join("edit"), "B").unwrap();
    fs::remove_file(live.join("gone")).unwrap();
    fs::rename(live.join("old"), live.join("new")).unwrap();
    fs::rename(live.join("dir"), live.join("moved")).unwrap();
    fs::write(live.join("untracked"), "u").unwrap();
    fs::write(live.join("x.log"), "ignored").unwrap();
    fs::set_permissions(live.join("keep.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(live.join("link")).unwrap();
    std::os::unix::fs::symlink("keep.sh", live.join("link")).unwrap();
    // Written back with the same bytes: read again, and no change.
    fs::write(live.join("src/f0"), "0").unwrap();
    let written = set(&[
        ("dir/a", "Deleted"),
        ("dir/b", "Deleted"),
        ("edit", "Modified"),
        ("gone", "Deleted"),
        ("keep.sh", "Modified"),
        ("link", "Modified"),
        ("moved/a", "Added"),
        ("moved/b", "Added"),
        ("new", "Added"),
        ("old", "Deleted"),
        ("untracked", "Added"),
    ]);
    let (changes, cost) = status(&sb, &live);
    assert_eq!(changes, written);
    // edit, new, moved/a, moved/b, untracked, keep.sh, link and src/f0: not the 200 others.
    assert_eq!((cost.get(Cost::FilesHashed), cost.get(Cost::FilesStat)), (8, 8));

    // The line's head moves without the host: its dirty paths no longer say what differs. The
    // line's ref moves with it, as any head move does, so a snap may advance it.
    fs::write(main.join("src/f1"), "changed").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "next"]).ok().unwrap();
    let next = repo.get_line("main").unwrap().unwrap().layer_heads;
    repo.db
        .write(|tx| {
            tx.execute("UPDATE lines SET layer_heads_json = ?1 WHERE name = 'live'", [serde_json::to_string(&next)?])?;
            let moved =
                tx.execute("UPDATE refs SET target_oid = ?1 WHERE layer = 'main' AND name = 'refs/heads/live'", [&next["main"]])?;
            assert_eq!(moved, 1, "the line's ref");
            Ok(())
        })
        .unwrap();
    // Publish the new HEAD and index in the shared store without resetting the host's lower tree.
    repo.refresh_line_git("live").unwrap();
    let (changes, cost) = status(&sb, &live);
    let mut expected = written;
    expected.insert(("fresh_dir/nested/x.txt".into(), "Added".into()));
    expected.insert(("src/f1".into(), "Modified".into()));
    assert_eq!(changes, expected);
    assert!(cost.get(Cost::FilesHashed) >= 208 && cost.get(Cost::FilesStat) >= 208, "{cost:?}");
    // `snap` reads every file too, and says why instead of falling back without a word.
    let out = sb.layr(layr_bin(), Some(&live), ["snap", "-m", "after the head moved"]).ok().unwrap();
    assert!(
        out.stderr.contains("read every file of this live line: the line's head moved without its LayrFS host"),
        "{}",
        out.stderr
    );
}
layr_testkit::backends!(live_status_reads_written_paths, [fuse], status_reads_only_written_paths);
