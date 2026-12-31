// Symlinks and executable bits are part of what this checks.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::support::{layr_ok, run_layr, tmp_dir};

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

/// SHA-256 Git repositories (`extensions.objectFormat = sha256`) work end-to-end across bulk
/// packed import, native `.git` index sync, `layr snap`, `layr git blame`, encrypted private
/// layer zero-leak `layr push`, remote clone (`layr new <url>`), GC, and side-by-side SHA-1
/// projects in the same `LAYR_HOME`.
#[test]
fn from_git_sha256_import_snap_private_zero_leak_push_and_clone() {
    let src = tmp_dir("from-git-sha256-src");
    git(&src, &["init", "-q", "--object-format=sha256", "-b", "main"]);
    for round in 0..2 {
        for i in 0..55 {
            let dir = src.join(format!("pkg_{}", i % 5));
            fs::create_dir_all(&dir).unwrap();
            let body: String = (0..30)
                .map(|l| if l == round { format!("round {round} file {i}\n") } else { format!("line {l} file {i}\n") })
                .collect();
            fs::write(dir.join(format!("f_{i}.txt")), body).unwrap();
        }
        git(&src, &["add", "-A"]);
        git(&src, &["commit", "-q", "-m", &format!("sha256 round {round}")]);
    }
    git(&src, &["gc", "-q", "--aggressive"]);
    fs::write(src.join("run.sh"), "#!/bin/sh\necho sha256\n").unwrap();
    git(&src, &["add", "run.sh"]);
    git(&src, &["update-index", "--chmod=+x", "run.sh"]);
    std::os::unix::fs::symlink("pkg_0/f_0.txt", src.join("link")).unwrap();
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-q", "-m", "sha256 loose on pack"]);

    let home = tmp_dir("from-git-sha256-home");
    layr_ok(&home, None, &["new", "--from-git", src.to_str().unwrap(), "sha256proj"]);
    let line = home.join("projects/sha256proj/lines/main");

    // 1. Exact SHA-256 commit/tree parity, clean index, verified pack in `objects/git-sha256/pack`.
    assert_eq!(git(&line, &["rev-parse", "--show-object-format"]).trim(), "sha256");
    assert_eq!(git(&line, &["rev-parse", "HEAD"]), git(&src, &["rev-parse", "HEAD"]));
    assert_eq!(git(&line, &["rev-parse", "HEAD^{tree}"]), git(&src, &["rev-parse", "HEAD^{tree}"]));
    assert_eq!(git(&line, &["status", "--porcelain"]), "");
    let pack_dir = home.join("objects/git-sha256/pack");
    let idx: Vec<_> = fs::read_dir(&pack_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "idx"))
        .collect();
    assert_eq!(idx.len(), 1);
    git(&line, &["verify-pack", idx[0].to_str().unwrap()]);
    git(&line, &["fsck", "--full", "--strict", "--no-dangling"]);

    // 2. Coexisting SHA-1 project in the same LAYR_HOME stays completely isolated.
    let sha1_src = tmp_dir("from-git-sha1-coexist");
    git(&sha1_src, &["init", "-q", "-b", "main"]);
    fs::write(sha1_src.join("a.txt"), "sha1\n").unwrap();
    git(&sha1_src, &["add", "a.txt"]);
    git(&sha1_src, &["commit", "-q", "-m", "sha1 init"]);
    layr_ok(&home, None, &["new", "--from-git", sha1_src.to_str().unwrap(), "sha1proj"]);
    let sha1_line = home.join("projects/sha1proj/lines/main");
    assert_eq!(git(&sha1_line, &["rev-parse", "--show-object-format"]).trim(), "sha1");
    git(&sha1_line, &["fsck", "--full", "--strict", "--no-dangling"]);

    // 3. Private E2EE overlay + new SHA-256 commit + blame + diff + zero-leak push to bare SHA-256 remote.
    layr_ok(&home, Some(&line), &["layer", "create", "private", "--visibility", "private", "--paths", "secret.json"]);
    fs::write(line.join("secret.json"), r#"{"token":"never-push"}"#).unwrap();
    layr_ok(&home, Some(&line), &["snap", "--layer", "private", "-m", "add private secret"]);
    fs::write(line.join("pkg_0/f_0.txt"), "updated on sha256\n").unwrap();
    layr_ok(&home, Some(&line), &["snap", "-m", "sha256 public edit"]);
    let tip = git(&line, &["rev-parse", "HEAD"]).trim().to_owned();
    assert_eq!(tip.len(), 64);

    let blame = layr_ok(&home, Some(&line), &["git", "blame", "pkg_0/f_0.txt"]);
    assert!(blame.contains("updated on sha256"), "blame output: {blame}");
    let diff = layr_ok(&home, Some(&line), &["diff", "HEAD~1"]);
    assert!(diff.contains("+updated on sha256"), "diff output: {diff}");

    let bare = tmp_dir("from-git-sha256-bare");
    git(&bare, &["init", "-q", "--bare", "--object-format=sha256", "-b", "main"]);
    layr_ok(&home, Some(&line), &["trust", "remote", "add", "--local", "origin", bare.to_str().unwrap()]);
    layr_ok(&home, Some(&line), &["push", "origin"]);
    assert_eq!(git(&bare, &["rev-parse", "refs/heads/main"]).trim(), tip);
    let remote_tree = git(&bare, &["ls-tree", "-r", "--name-only", "refs/heads/main"]);
    assert!(remote_tree.contains("pkg_0/f_0.txt"));
    assert!(!remote_tree.contains("secret.json"), "private layer must never leak to Git remote");
    git(&bare, &["fsck", "--full", "--strict"]);

    // 4. Fresh remote clone via file:// + incremental SHA-256 pull + GC preserves live SHA-256 objects.
    let remote_url = format!("file://{}", bare.display());
    layr_ok(&home, None, &["new", "--full", &remote_url, "sha256clone"]);
    let clone_line = home.join("projects/sha256clone/lines/main");
    assert_eq!(git(&clone_line, &["rev-parse", "--show-object-format"]).trim(), "sha256");
    assert_eq!(git(&clone_line, &["rev-parse", "HEAD"]).trim(), tip);
    assert_eq!(fs::read_to_string(clone_line.join("pkg_0/f_0.txt")).unwrap(), "updated on sha256\n");

    // Incremental fetch + pull of a follow-up SHA-256 commit.
    fs::write(line.join("pkg_0/f_1.txt"), "second sha256 edit\n").unwrap();
    layr_ok(&home, Some(&line), &["snap", "-m", "second sha256 edit"]);
    layr_ok(&home, Some(&line), &["push", "origin"]);
    let tip2 = git(&line, &["rev-parse", "HEAD"]).trim().to_owned();
    layr_ok(&home, Some(&clone_line), &["pull", "origin"]);
    assert_eq!(git(&clone_line, &["rev-parse", "HEAD"]).trim(), tip2);
    assert_eq!(fs::read_to_string(clone_line.join("pkg_0/f_1.txt")).unwrap(), "second sha256 edit\n");

    layr_ok(&home, Some(&line), &["sys", "gc", "--grace-secs", "0"]);
    git(&line, &["fsck", "--full", "--strict", "--no-dangling"]);
    git(&sha1_line, &["fsck", "--full", "--strict", "--no-dangling"]);

    for d in [src, sha1_src, bare, home] {
        let _ = fs::remove_dir_all(d);
    }
}

fn make_git_repo(prefix: &str, sha256: bool) -> std::path::PathBuf {
    let dir = tmp_dir(prefix);
    let mut args = vec!["init", "-q", "-b", "main"];
    if sha256 {
        args.push("--object-format=sha256");
    }
    git(&dir, &args);
    fs::write(dir.join("base.txt"), "base-v1\n").unwrap();
    fs::write(dir.join("keep.txt"), "keep-v1\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "initial commit"]);
    dir
}

/// SHA-256 projects support `land`, `undo`, `git stash`, `git cherry-pick`, and survive moving `LAYR_HOME`.
#[test]
fn sha256_land_undo_stash_cherry_pick_and_relocated_home() {
    let src = make_git_repo("sha256-ops-src", true);
    let home_a = tmp_dir("sha256-ops-home-a");
    layr_ok(&home_a, None, &["new", "--from-git", src.to_str().unwrap(), "p256"]);
    let main_line = home_a.join("projects/p256/lines/main");

    // 1. Feature line -> edit -> snap -> land onto main -> undo on main.
    layr_ok(&home_a, Some(&main_line), &["line", "new", "feat"]);
    let feat_line = home_a.join("projects/p256/lines/feat");
    fs::write(feat_line.join("base.txt"), "feat-edit\n").unwrap();
    layr_ok(&home_a, Some(&feat_line), &["snap", "-m", "feat change"]);
    let feat_tip = git(&feat_line, &["rev-parse", "HEAD"]).trim().to_owned();
    assert_eq!(feat_tip.len(), 64);

    layr_ok(&home_a, Some(&feat_line), &["land"]);
    assert_eq!(fs::read_to_string(main_line.join("base.txt")).unwrap(), "feat-edit\n");
    assert_eq!(git(&main_line, &["status", "--porcelain"]), "");

    layr_ok(&home_a, Some(&main_line), &["undo"]);
    assert_eq!(fs::read_to_string(main_line.join("base.txt")).unwrap(), "base-v1\n");
    assert_eq!(git(&main_line, &["status", "--porcelain"]), "");

    // 2. git stash push + pop + cherry-pick on SHA-256 lines.
    fs::write(main_line.join("keep.txt"), "stashed-work\n").unwrap();
    layr_ok(&home_a, Some(&main_line), &["git", "stash", "push", "-m", "wip"]);
    assert_eq!(fs::read_to_string(main_line.join("keep.txt")).unwrap(), "keep-v1\n");
    layr_ok(&home_a, Some(&main_line), &["git", "stash", "pop"]);
    assert_eq!(fs::read_to_string(main_line.join("keep.txt")).unwrap(), "stashed-work\n");
    layr_ok(&home_a, Some(&main_line), &["snap", "-m", "commit stashed work"]);

    layr_ok(&home_a, Some(&main_line), &["git", "cherry-pick", &feat_tip]);
    assert_eq!(fs::read_to_string(main_line.join("base.txt")).unwrap(), "feat-edit\n");
    assert_eq!(fs::read_to_string(main_line.join("keep.txt")).unwrap(), "stashed-work\n");
    git(&main_line, &["fsck", "--full", "--strict", "--no-dangling"]);

    // 3. Relocate LAYR_HOME -> alternates auto-repair to <new_home>/objects/git-sha256.
    let home_b = tmp_dir("sha256-ops-home-b");
    let _ = fs::remove_dir_all(&home_b);
    fs::rename(&home_a, &home_b).unwrap();
    let moved_main = home_b.join("projects/p256/lines/main");
    fs::write(moved_main.join("moved.txt"), "after-relocate\n").unwrap();
    layr_ok(&home_b, Some(&moved_main), &["snap", "-m", "snap after home move"]);
    let log_out = git(&moved_main, &["log", "--oneline", "-n", "2"]);
    assert!(log_out.contains("snap after home move"), "git log: {log_out}");
    let layr_log = layr_ok(&home_b, Some(&moved_main), &["log"]);
    assert!(layr_log.contains("snap after home move"), "layr log: {layr_log}");
    let alt = fs::read_to_string(home_b.join("projects/p256/common.git/objects/info/alternates")).unwrap();
    assert!(
        alt.lines().any(|l| l.ends_with("objects/git-sha256") && l.starts_with(home_b.to_str().unwrap())),
        "alternates not repaired to moved home: {alt}"
    );
    git(&moved_main, &["fsck", "--full", "--strict", "--no-dangling"]);

    for d in [src, home_b] {
        let _ = fs::remove_dir_all(d);
    }
}

/// SHA-256 projects push and clone (`--full` and `--lazy`) cleanly over both `s3+file://` and `peer://`.
#[test]
fn sha256_peer_and_s3_full_and_lazy_clones() {
    use layr_core::{CacheSyncPolicy, GlobalConfig, RemotePolicyConfig, SyncMode};
    use layr_net::{DEFAULT_PAIR_TTL_SECS, PeerPairState, PeerServer, pair_with_peer_async};
    use std::sync::Arc;

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let src = make_git_repo("sha256-net-src", true);
    let home_a = tmp_dir("sha256-net-a");
    let home_srv = tmp_dir("sha256-net-srv");
    let home_b = tmp_dir("sha256-net-b");
    let s3_dir = tmp_dir("sha256-net-s3");

    layr_ok(&home_a, None, &["new", "--from-git", src.to_str().unwrap(), "demo256"]);
    let main_a = home_a.join("projects/demo256/lines/main");
    fs::write(main_a.join("base.txt"), "sha256-networked\n").unwrap();
    layr_ok(&home_a, Some(&main_a), &["snap", "-m", "sha256 net commit"]);
    let tip = git(&main_a, &["rev-parse", "HEAD"]).trim().to_owned();
    assert_eq!(tip.len(), 64);

    // 1. S3 push + full clone + lazy clone.
    let s3_url = format!("s3+file://{}", s3_dir.display());
    layr_ok(&home_a, Some(&main_a), &["trust", "remote", "add", "--local", "s3r", &s3_url]);
    layr_ok(&home_a, Some(&main_a), &["push", "s3r"]);

    layr_ok(&home_b, None, &["new", "--full", &s3_url, "demo256"]);
    let b_s3 = home_b.join("projects/demo256/lines/main");
    assert_eq!(git(&b_s3, &["rev-parse", "--show-object-format"]).trim(), "sha256");
    assert_eq!(git(&b_s3, &["rev-parse", "HEAD"]).trim(), tip);
    assert_eq!(fs::read_to_string(b_s3.join("base.txt")).unwrap(), "sha256-networked\n");
    fs::write(b_s3.join("s3_edit.txt"), "ok\n").unwrap();
    layr_ok(&home_b, Some(&b_s3), &["snap", "-m", "snap on s3 full clone"]);
    git(&b_s3, &["fsck", "--full", "--strict", "--no-dangling"]);

    let home_b_lazy = tmp_dir("sha256-net-b-lazy");
    layr_ok(&home_b_lazy, None, &["new", &s3_url, "demo256"]);
    let lazy_s3_common = home_b_lazy.join("projects/demo256/common.git");
    assert_eq!(git(&lazy_s3_common, &["rev-parse", "--show-object-format"]).trim(), "sha256");
    assert!(
        fs::read_to_string(lazy_s3_common.join("objects/info/alternates")).unwrap().contains("objects/git-sha256"),
        "lazy S3 clone alternates must point to objects/git-sha256"
    );

    // 2. Peer push + full clone + lazy clone.
    let _ = GlobalConfig::load_or_init(&home_srv).unwrap();
    let _ = GlobalConfig::load_or_init(&home_a).unwrap();
    let home_c = tmp_dir("sha256-net-c");
    let home_c_lazy = tmp_dir("sha256-net-c-lazy");
    let _ = GlobalConfig::load_or_init(&home_c).unwrap();
    let _ = GlobalConfig::load_or_init(&home_c_lazy).unwrap();

    let pair_a = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec!["*".into()], Some("demo256".into())));
    let code_a = pair_a.code();
    let server = rt.block_on(PeerServer::bind(&home_srv, "127.0.0.1:0", Some(pair_a), None)).unwrap();
    let peer_url = server.peer_url();
    rt.block_on(pair_with_peer_async(&home_a, Some("demo256"), &server.local_addr().to_string(), &code_a, vec!["*".into()]))
        .unwrap();

    for client_home in [&home_c, &home_c_lazy] {
        let pair_x = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec!["*".into()], Some("demo256".into())));
        let code_x = pair_x.code();
        let srv_x = rt.block_on(PeerServer::bind(&home_srv, "127.0.0.1:0", Some(pair_x), None)).unwrap();
        rt.block_on(pair_with_peer_async(
            client_home,
            Some("demo256"),
            &srv_x.local_addr().to_string(),
            &code_x,
            vec!["*".into()],
        ))
        .unwrap();
        srv_x.shutdown();
        let mut cfg = GlobalConfig::load_or_init(client_home).unwrap();
        cfg.remotes.insert(
            "hub".into(),
            RemotePolicyConfig {
                url: peer_url.clone(),
                priority: 1,
                caches: CacheSyncPolicy::OnDemand,
                layers: vec!["*".into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        cfg.save(client_home).unwrap();
    }

    layr_ok(&home_a, Some(&main_a), &["trust", "remote", "add", "--local", "hub", &peer_url]);
    layr_ok(&home_a, Some(&main_a), &["push", "hub"]);

    layr_ok(&home_c, None, &["new", "--full", "hub", "demo256"]);
    let c_peer = home_c.join("projects/demo256/lines/main");
    assert_eq!(git(&c_peer, &["rev-parse", "--show-object-format"]).trim(), "sha256");
    assert_eq!(git(&c_peer, &["rev-parse", "HEAD"]).trim(), tip);
    assert_eq!(fs::read_to_string(c_peer.join("base.txt")).unwrap(), "sha256-networked\n");
    fs::write(c_peer.join("peer_edit.txt"), "ok\n").unwrap();
    layr_ok(&home_c, Some(&c_peer), &["snap", "-m", "snap on peer full clone"]);
    git(&c_peer, &["fsck", "--full", "--strict", "--no-dangling"]);

    layr_ok(&home_c_lazy, None, &["new", "hub", "demo256"]);
    let lazy_peer_common = home_c_lazy.join("projects/demo256/common.git");
    assert_eq!(git(&lazy_peer_common, &["rev-parse", "--show-object-format"]).trim(), "sha256");
    assert!(
        fs::read_to_string(lazy_peer_common.join("objects/info/alternates")).unwrap().contains("objects/git-sha256"),
        "lazy peer clone alternates must point to objects/git-sha256"
    );

    server.shutdown();
    for d in [src, home_a, home_srv, home_b, home_b_lazy, home_c, home_c_lazy, s3_dir] {
        let _ = fs::remove_dir_all(d);
    }
}

/// Mixing SHA-1 and SHA-256 across git layers, empty-main switches, peer push, or S3 push is refused.
#[test]
fn sha256_and_sha1_mixed_hash_types_are_refused() {
    use layr_core::{GlobalConfig, Repo};
    use layr_net::{DEFAULT_PAIR_TTL_SECS, PeerPairState, PeerServer, pair_with_peer_async};
    use std::sync::Arc;

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let src1 = make_git_repo("mix-src-sha1", false);
    let src256 = make_git_repo("mix-src-sha256", true);
    let home = tmp_dir("mix-home");

    // 1. Refuse importing a SHA-1 git layer into a SHA-256 project, and vice versa.
    layr_ok(&home, None, &["new", "--from-git", src256.to_str().unwrap(), "p256"]);
    let r256 = Repo::open(&home, "p256").unwrap();
    assert!(r256.import_git_layer("bad1", vec!["sub/**".into()], &src1, None).is_err());

    layr_ok(&home, None, &["new", "--from-git", src1.to_str().unwrap(), "p1"]);
    let r1 = Repo::open(&home, "p1").unwrap();
    assert!(r1.import_git_layer("bad256", vec!["sub/**".into()], &src256, None).is_err());

    // 2. Empty `main` with a SHA-1 git layer must refuse switching to SHA-256.
    layr_ok(&home, None, &["new", "layeronly"]);
    let rl = Repo::open(&home, "layeronly").unwrap();
    rl.import_git_layer("ext1", vec!["ext/**".into()], &src1, None).unwrap();
    assert!(
        rl.configure_git_hash_algo(layr_objects::GitHashAlgo::Sha256).is_err(),
        "project with SHA-1 git layer must refuse switching to SHA-256"
    );

    // 3. Peer push of SHA-256 commits + tag into an existing SHA-1 peer project must be refused cleanly
    //    without storing any SHA-256 commit or tag.
    let home_srv = tmp_dir("mix-srv");
    let home_256 = tmp_dir("mix-client-256");
    layr_ok(&home_srv, None, &["new", "--from-git", src1.to_str().unwrap(), "sameproj"]);
    layr_ok(&home_256, None, &["new", "--from-git", src256.to_str().unwrap(), "sameproj"]);
    let main_256 = home_256.join("projects/sameproj/lines/main");
    let tip256 = git(&main_256, &["rev-parse", "HEAD"]).trim().to_owned();
    let repo_256 = Repo::open(&home_256, "sameproj").unwrap();
    repo_256.set_ref("main", "refs/tags/v256", &tip256, false).unwrap();

    let _ = GlobalConfig::load_or_init(&home_srv).unwrap();
    let _ = GlobalConfig::load_or_init(&home_256).unwrap();
    let pair = Arc::new(PeerPairState::generate(DEFAULT_PAIR_TTL_SECS, vec!["*".into()], Some("sameproj".into())));
    let code = pair.code();
    let server = rt.block_on(PeerServer::bind(&home_srv, "127.0.0.1:0", Some(pair), None)).unwrap();
    let peer_url = server.peer_url();
    rt.block_on(pair_with_peer_async(&home_256, Some("sameproj"), &server.local_addr().to_string(), &code, vec!["*".into()]))
        .unwrap();

    layr_ok(&home_256, Some(&main_256), &["trust", "remote", "add", "--local", "srv", &peer_url]);
    let push_out = run_layr(&home_256, Some(&main_256), &["push", "srv"]);
    assert!(!push_out.status.success(), "peer push of SHA-256 into SHA-1 project must fail");
    let srv_repo = Repo::open(&home_srv, "sameproj").unwrap();
    assert!(srv_repo.get_commit(&tip256).unwrap().is_none(), "refused SHA-256 commit must NOT be stored");
    assert!(srv_repo.get_ref("main", "refs/tags/v256").unwrap().is_none(), "refused SHA-256 tag must NOT be stored");

    // 4. S3 push of SHA-256 project into S3 remote holding a SHA-1 project must be refused.
    let s3_dir = tmp_dir("mix-s3");
    let s3_url = format!("s3+file://{}", s3_dir.display());
    let main_srv = home_srv.join("projects/sameproj/lines/main");
    layr_ok(&home_srv, Some(&main_srv), &["trust", "remote", "add", "--local", "s3r", &s3_url]);
    layr_ok(&home_srv, Some(&main_srv), &["push", "s3r"]);
    layr_ok(&home_256, Some(&main_256), &["trust", "remote", "add", "--local", "s3r", &s3_url]);
    let s3_push = run_layr(&home_256, Some(&main_256), &["push", "s3r"]);
    assert!(!s3_push.status.success(), "S3 push of SHA-256 into SHA-1 bucket must fail");

    server.shutdown();
    for d in [src1, src256, home, home_srv, home_256, s3_dir] {
        let _ = fs::remove_dir_all(d);
    }
}
