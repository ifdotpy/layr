// Symlinks and executable bits are part of what this checks.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::support::{layr_ok, tmp_dir};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// `layr new --from-git` copies a whole history (deltified pack, loose objects and an alternate)
/// as one verified pack: the line matches the source tree hash, commit and every file byte and
/// mode, and Git reads the full history through the pool alternate.
#[test]
fn from_git_bulk_import_writes_one_pack_matching_source_tree_and_files() {
    // An alternate holds one blob that the source history uses but never stores itself.
    let alt = tmp_dir("from-git-pack-alt");
    git(&alt, &["init", "-q", "--bare"]);
    fs::write(alt.join("shared.txt"), "kept only in the alternate\n").unwrap();
    let shared = git(&alt, &["hash-object", "-w", alt.join("shared.txt").to_str().unwrap()]).trim().to_owned();

    let src = tmp_dir("from-git-pack-src");
    git(&src, &["init", "-q", "-b", "main"]);
    for round in 0..3 {
        for i in 0..60 {
            let dir = src.join(format!("pkg_{}/sub_{}", i % 6, i % 2));
            fs::create_dir_all(&dir).unwrap();
            let body: String = (0..50)
                .map(|l| if l == round { format!("round {round} file {i}\n") } else { format!("line {l} file {i}\n") })
                .collect();
            fs::write(dir.join(format!("f_{i}.txt")), body).unwrap();
        }
        git(&src, &["add", "-A"]);
        git(&src, &["commit", "-q", "-m", &format!("round {round}")]);
    }
    git(&src, &["gc", "-q", "--aggressive"]);
    fs::write(src.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
    git(&src, &["add", "run.sh"]);
    git(&src, &["update-index", "--chmod=+x", "run.sh"]);
    std::os::unix::fs::symlink("pkg_0/sub_0/f_0.txt", src.join("link")).unwrap();
    fs::write(src.join("bin.dat"), (0..=255u8).cycle().take(5000).collect::<Vec<u8>>()).unwrap();
    fs::write(src.join(".git/objects/info/alternates"), format!("{}\n", alt.join("objects").display())).unwrap();
    git(&src, &["update-index", "--add", "--cacheinfo", &format!("100644,{shared},shared.txt")]);
    git(&src, &["checkout", "-q", "--", "shared.txt"]);
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-q", "-m", "loose objects on top of the pack"]);

    let home = tmp_dir("from-git-pack-home");
    let cost_path = home.join("import.cost.json");
    layr_ok(&home, None, &["--cost-out", cost_path.to_str().unwrap(), "new", "--from-git", src.to_str().unwrap(), "imp"]);
    let line = home.join("projects/imp/lines/main");

    // Same commit and tree hash as the source.
    assert_eq!(git(&line, &["rev-parse", "HEAD"]), git(&src, &["rev-parse", "HEAD"]));
    assert_eq!(git(&line, &["rev-parse", "HEAD^{tree}"]), git(&src, &["rev-parse", "HEAD^{tree}"]));

    // Every tracked file matches the source checkout byte for byte, with the same mode.
    let tree = git(&src, &["ls-tree", "-r", "HEAD"]);
    let mut files = 0;
    for entry in tree.lines() {
        let (meta, path) = entry.split_once('\t').unwrap();
        let mode = meta.split(' ').next().unwrap();
        let (a, b) = (src.join(path), line.join(path));
        match mode {
            "120000" => assert_eq!(fs::read_link(&b).unwrap(), fs::read_link(&a).unwrap(), "{path}"),
            _ => {
                assert_eq!(fs::read(&b).unwrap(), fs::read(&a).unwrap(), "{path}");
                use std::os::unix::fs::PermissionsExt;
                let exec = fs::metadata(&b).unwrap().permissions().mode() & 0o111 != 0;
                assert_eq!(exec, mode == "100755", "{path} mode");
            }
        }
        files += 1;
    }
    assert_eq!(files, 64);
    assert_eq!(git(&line, &["status", "--porcelain"]), "");
    assert_eq!(fs::read_to_string(line.join("shared.txt")).unwrap(), "kept only in the alternate\n");

    // One pack holds the whole reachable history; no loose objects were written for it.
    let reachable = git(&src, &["rev-list", "--objects", "HEAD"]).lines().count();
    let cost: serde_json::Value = serde_json::from_str(&fs::read_to_string(&cost_path).unwrap()).unwrap();
    let counter = |name: &str| cost["counters"][name].as_u64().unwrap_or(0);
    assert_eq!(counter("GitPacksWritten"), 1, "{cost}");
    assert_eq!(counter("GitObjectsPacked"), reachable as u64, "{cost}");
    assert_eq!(counter("ObjectsWritten"), 0, "{cost}");
    let pack_dir = home.join("objects/git/pack");
    let idx: Vec<_> = fs::read_dir(&pack_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "idx"))
        .collect();
    assert_eq!(idx.len(), 1);
    git(&line, &["verify-pack", idx[0].to_str().unwrap()]);

    // Git reads every reachable object of every commit through the line's alternates.
    git(&line, &["fsck", "--full", "--strict", "--no-dangling"]);
    assert_eq!(git(&line, &["rev-list", "--objects", "HEAD"]).lines().count(), reachable);
    assert_eq!(git(&line, &["log", "--format=%s"]).lines().count(), 4);

    for d in [alt, src, home] {
        let _ = fs::remove_dir_all(d);
    }
}
